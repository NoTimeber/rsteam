//! 内购任务:在 CS2、TF2 的游戏内商店用钱包余额下单,和 Major 代币。
//! 花钱、激活代币、换贴纸只由界面上点了确认才开始,出错不自动重试。

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Local, Utc};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use steam::gc::Game;
use steam::session::Wire;
use steam::shop::items::{self, Item};
use steam::shop::major::{self, Redeemed, Redemption, StickerPrice, Tokens};
use steam::shop::{self, Bought, BuyError, MAX_UNITS_PER_ORDER, OrderLine, StoreData, Wallet};
use store::{Outcome, Paying, RedemptionRecord, UnsurePayment, account_key};
use tokio::sync::oneshot;
use tokio::time::{sleep, timeout};

use super::online::{Lease, Order};
use super::{Core, Event, Shared, home, online};
use crate::log::Level;
use crate::money;

/// 单个商品最多几件;真正的限制是余额,这里只防填错
pub const MAX_QUANTITY: u32 = 9999;
const GC_TIMEOUT: Duration = Duration::from_secs(20);
/// 上一笔成交后,最多等多久让推来的余额存进数据库
const BALANCE_TIMEOUT: Duration = Duration::from_secs(30);
const RATES_TTL: i64 = 6 * 3600;

/// 一个游戏的商品目录。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Catalog {
    pub items: Vec<Item>,
    /// 什么时候从 GC 查的,秒;0 是随程序带的
    pub fetched_at: i64,
}

impl Catalog {
    pub fn find(&self, def_index: u32) -> Option<&Item> {
        self.items.iter().find(|item| item.def_index == def_index)
    }
}

/// 1 美元能换多少。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Rates {
    pub rates: BTreeMap<String, f64>,
    pub fetched_at: i64,
}

impl Rates {
    pub fn is_fresh(&self) -> bool {
        !self.rates.is_empty() && Utc::now().timestamp() - self.fetched_at < RATES_TTL
    }

    pub fn convert(&self, cents: i64, from: &str, to: &str) -> Option<i64> {
        if from == to {
            return Some(cents);
        }
        Some((cents as f64 / self.rates.get(from)? * self.rates.get(to)?).round() as i64)
    }
}

/// 购物车里的一种商品。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Goods {
    pub def_index: u32,
    pub name: String,
    pub quantity: u32,
    /// 单价,最小单位
    pub price: i64,
}

pub fn units(goods: &[Goods]) -> u32 {
    goods.iter().map(|one| one.quantity).sum()
}

pub fn cost(goods: &[Goods]) -> i64 {
    goods.iter().map(|one| one.price * i64::from(one.quantity)).sum()
}

/// 按余额从前往后裁数量:前面的先占余额,一件都买不起的去掉。
pub fn afford(goods: &[Goods], balance: i64) -> Vec<Goods> {
    let mut left = balance.max(0);
    let mut kept = Vec::new();
    for one in goods {
        let most = if one.price > 0 { left / one.price } else { i64::from(MAX_QUANTITY) };
        let quantity = one.quantity.min(MAX_QUANTITY).min(u32::try_from(most).unwrap_or(MAX_QUANTITY));
        if quantity > 0 {
            left -= one.price * i64::from(quantity);
            kept.push(Goods { quantity, ..one.clone() });
        }
    }
    kept
}

/// 一个账号要买的,价格是用户确认过的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cart {
    pub name: String,
    pub currency: String,
    pub goods: Vec<Goods>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stage {
    Queued,
    Running,
    Completed,
    /// 只有整个任务会这样
    Partial,
    Failed,
    /// 不知道扣没扣款,要用户核实;任务里有一个账号这样,整个任务也算
    Unsure,
}

impl Stage {
    pub fn label(self) -> &'static str {
        match self {
            Self::Queued => "排队中",
            Self::Running => "执行中",
            Self::Completed => "已完成",
            Self::Partial => "部分成功",
            Self::Failed => "失败",
            Self::Unsure => "待核实",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskAccount {
    pub cart: Cart,
    pub stage: Stage,
    /// 真的花掉的
    pub spent: i64,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    pub id: u64,
    pub game: Game,
    pub created_at: DateTime<Local>,
    pub stage: Stage,
    pub accounts: Vec<TaskAccount>,
}

impl Task {
    pub fn units(&self) -> u32 {
        self.accounts.iter().map(|account| units(&account.cart.goods)).sum()
    }

    pub fn count(&self, stage: Stage) -> usize {
        self.accounts.iter().filter(|account| account.stage == stage).count()
    }
}

type Answer<T> = Result<T, String>;

/// 账号都用账号键。
pub enum PurchaseEvent {
    Task(Task),
    Catalog(Game, Answer<Catalog>),
    Rates(Answer<Rates>),
    /// 代币有变
    Tokens(String, Tokens),
    /// 读代币完了
    TokensRead(String, Answer<()>),
    /// 激活完了:多少枚;false 是没等到 GC 确认
    Activated(String, u32, Answer<bool>),
    /// 换贴纸完了
    Redeemed(String, Redemption, Answer<Redeemed>),
    /// 查价格的账号、价格和没查全的说明
    Stickers(String, Answer<(Vec<StickerPrice>, String)>),
}

/// 各个内购操作共用的状态。
pub struct State {
    dir: PathBuf,
    /// 在排队或正在跑的任务里的账号
    buying: Mutex<HashSet<String>>,
    /// 正在读代币、激活或查贴纸价格的账号
    major: Mutex<HashSet<String>>,
    tokens: Mutex<HashMap<String, Tokens>>,
    next: AtomicU64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            dir: home().join("data"),
            buying: Mutex::default(),
            major: Mutex::default(),
            tokens: Mutex::default(),
            next: AtomicU64::new(1),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl State {
    pub fn forget_tokens(&self, key: &str) {
        lock(&self.tokens).remove(key);
    }

    fn read<T: DeserializeOwned>(&self, file: &str) -> Option<T> {
        serde_json::from_slice(&std::fs::read(self.dir.join(file)).ok()?).ok()
    }

    /// 先写到旁边再换过去,写一半断电也不会留下坏文件。
    fn write(&self, file: &str, value: &impl Serialize) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let fresh = self.dir.join(format!("{file}.new"));
        std::fs::write(&fresh, serde_json::to_vec(value)?)?;
        std::fs::rename(fresh, self.dir.join(file))
    }

    /// 都没在买时一起占上;有一个在买就一个都不占。
    fn reserve(self: &Arc<Self>, carts: &[Cart]) -> Answer<Vec<Buying>> {
        let mut buying = lock(&self.buying);
        let mut keys = HashSet::new();
        for cart in carts {
            let key = account_key(&cart.name);
            if buying.contains(&key) || !keys.insert(key) {
                return Err(format!("{} 还有没跑完的内购任务，等它结束再提交", cart.name));
            }
        }
        buying.extend(keys);
        Ok(carts.iter().map(|cart| Buying { state: Arc::clone(self), key: account_key(&cart.name) }).collect())
    }
}

/// 占着一个账号,丢掉就放开。
struct Buying {
    state: Arc<State>,
    key: String,
}

impl Drop for Buying {
    fn drop(&mut self) {
        lock(&self.state.buying).remove(&self.key);
    }
}

struct MajorTurn {
    state: Arc<State>,
    key: String,
}

impl MajorTurn {
    fn take(state: &Arc<State>, key: &str) -> Answer<Self> {
        if !lock(&state.major).insert(key.to_owned()) {
            return Err("这个账号的上一个代币操作还没完".to_owned());
        }
        Ok(Self { state: Arc::clone(state), key: key.to_owned() })
    }
}

impl Drop for MajorTurn {
    fn drop(&mut self) {
        lock(&self.state.major).remove(&self.key);
    }
}

fn catalog_file(game: Game) -> &'static str {
    match game {
        Game::Cs2 => "purchase-cs2.json",
        Game::Tf2 => "purchase-tf2.json",
    }
}
const RATES_FILE: &str = "exchange-rates.json";

impl Core {
    /// 上次存下的目录;没有时 TF2 用随程序带的,CS2 是 `None`。
    pub fn saved_catalog(&self, game: Game) -> Option<Catalog> {
        let saved: Option<Catalog> = self.shared.purchase.read(catalog_file(game));
        saved
            .filter(|catalog| !catalog.items.is_empty())
            .or_else(|| (game == Game::Tf2).then(|| Catalog { items: items::tf2_default(), fetched_at: 0 }))
    }

    pub fn saved_rates(&self) -> Rates {
        self.shared.purchase.read(RATES_FILE).unwrap_or_default()
    }

    /// 让这个账号进游戏,从 GC 查一份新的目录。
    pub fn refresh_catalog(&mut self, name: String, game: Game) {
        let shared = Arc::clone(&self.shared);
        self.spawn(async move {
            let work = async {
                let (wire, _lease) = shared.enter(&name, game).await?;
                let data = shop::store_data(&wire, game).await?;
                items::catalog(game, &data.sheet)
            };
            match work.await {
                Ok(items) if items.is_empty() => {
                    let error = "GC 给的价目表里没有认得的商品".to_owned();
                    shared.send(Event::Purchase(PurchaseEvent::Catalog(game, Err(error))));
                }
                Ok(items) => shared.learn_items(game, items),
                Err(error) => shared.send(Event::Purchase(PurchaseEvent::Catalog(game, Err(error)))),
            }
        });
    }

    pub fn refresh_rates(&mut self) {
        let shared = Arc::clone(&self.shared);
        self.spawn(async move {
            let result = steam::rates::fetch().await.map(|mut rates| {
                rates.retain(|iso, _| money::id(iso).is_some());
                let rates = Rates { rates, fetched_at: Utc::now().timestamp() };
                if let Err(error) = shared.purchase.write(RATES_FILE, &rates) {
                    shared.log(Level::Warn, format!("汇率没存上：{error}"));
                }
                rates
            });
            shared.send(Event::Purchase(PurchaseEvent::Rates(result)));
        });
    }

    /// 开始一个内购任务,会真的扣余额。有账号还在别的任务里就整个不收。
    pub fn submit_purchase(&mut self, game: Game, carts: Vec<Cart>) -> Answer<Task> {
        let carts: Vec<Cart> = carts.into_iter().filter(|cart| units(&cart.goods) > 0).collect();
        if carts.is_empty() {
            return Err("购物车是空的".to_owned());
        }
        let turns = self.shared.purchase.reserve(&carts)?;
        for cart in &carts {
            let held = self.store().has_unsure_payment(Paying::InGame, &cart.name);
            if held.map_err(|error| format!("读不出有没有待核实的付款：{error}"))? {
                return Err(format!("{} 上次下单可能已经扣款，先核实再买", cart.name));
            }
        }
        let accounts =
            carts.into_iter().map(|cart| TaskAccount { cart, stage: Stage::Queued, spent: 0, error: String::new() });
        let task = Task {
            id: self.shared.purchase.next.fetch_add(1, Ordering::Relaxed),
            game,
            created_at: Local::now(),
            stage: Stage::Queued,
            accounts: accounts.collect(),
        };
        let (shared, running) = (Arc::clone(&self.shared), task.clone());
        self.spawn_work("内购任务", async move { run(&*shared, running, turns).await });
        Ok(task)
    }

    /// 可能已经扣款、还没核实的订单;正在买的不算。
    pub fn unsure_orders(&self) -> Answer<Vec<UnsurePayment>> {
        let buying = lock(&self.shared.purchase.buying).clone();
        let mut orders = self.store().unsure_payments(Paying::InGame).map_err(|error| error.to_string())?;
        orders.retain(|order| !buying.contains(&account_key(&order.name)));
        Ok(orders)
    }

    /// 用户说这笔已经核实过了。
    pub fn forget_order(&self, id: &str) -> Answer<()> {
        self.store().remove_unsure_payment(Paying::InGame, id).map_err(|error| error.to_string())
    }

    /// 连上 CS2,读这个账号的代币。
    pub fn load_tokens(&mut self, name: String) {
        let shared = Arc::clone(&self.shared);
        self.spawn(async move {
            let key = account_key(&name);
            let work = async {
                let _turn = MajorTurn::take(&shared.purchase, &key)?;
                let _wire = shared.enter(&name, Game::Cs2).await?;
                let known = lock(&shared.purchase.tokens).get(&key).is_some_and(|tokens| tokens.balance.is_some());
                known.then_some(()).ok_or_else(|| "GC 没有给出代币资料，过会再试".to_owned())
            };
            let result = work.await;
            shared.send(Event::Purchase(PurchaseEvent::TokensRead(key, result)));
        });
    }

    /// 激活一份买来的代币。不能撤销。
    pub fn activate_tokens(&mut self, name: String, item: u64) {
        let shared = Arc::clone(&self.shared);
        self.spawn_work("激活代币", async move {
            let key = account_key(&name);
            let mut amount = 0;
            let work = async {
                let _turn = MajorTurn::take(&shared.purchase, &key)?;
                let (wire, _lease) = shared.enter(&name, Game::Cs2).await?;
                let tokens = lock(&shared.purchase.tokens).get(&key).cloned().unwrap_or_default();
                amount = tokens.unused.get(&item).copied().unwrap_or(0);
                major::activate(&wire, tokens, item).await.map(|done| done.confirmed)
            };
            let result = work.await;
            shared.send(Event::Purchase(PurchaseEvent::Activated(key, amount, result)));
        });
    }

    /// 发出去了、还没核实的兑换;正在换的不算。
    pub fn unsure_redemptions(&self) -> Answer<Vec<UnsurePayment>> {
        let working = lock(&self.shared.purchase.major).clone();
        let mut held = self.store().unsure_payments(Paying::Tokens).map_err(|error| error.to_string())?;
        held.retain(|one| !working.contains(&account_key(&one.name)));
        Ok(held)
    }

    pub fn forget_redemption(&self, id: &str) -> Answer<()> {
        self.store().remove_unsure_payment(Paying::Tokens, id).map_err(|error| error.to_string())?;
        self.store().check_redemption(id).map_err(|error| error.to_string())
    }

    /// 换贴纸的记录,新的在前;正在换的不算。
    pub fn redemptions(&self) -> Answer<Vec<RedemptionRecord>> {
        let working = lock(&self.shared.purchase.major).clone();
        let mut records = self.store().redemptions().map_err(|error| error.to_string())?;
        records.retain(|one| one.outcome != Outcome::Unsure || !working.contains(&account_key(&one.name)));
        Ok(records)
    }

    /// 用代币换贴纸。不能撤销。
    pub fn redeem_sticker(&mut self, name: String, order: Redemption) {
        let shared = Arc::clone(&self.shared);
        self.spawn_work("换贴纸", async move {
            let key = account_key(&name);
            let record = new_record(&name, &order);
            let work = async {
                let _turn = MajorTurn::take(&shared.purchase, &key)?;
                let (wire, _lease) = shared.enter(&name, Game::Cs2).await?;
                shared.redeem_stickers(&(wire, &*shared, key.as_str()), &record, &order).await
            };
            let result = work.await;
            shared.settle_record(record, &order, &result);
            shared.send(Event::Purchase(PurchaseEvent::Redeemed(key, order, result)));
        });
    }

    pub fn load_sticker_prices(&mut self, name: String) {
        let shared = Arc::clone(&self.shared);
        self.spawn(async move {
            let key = account_key(&name);
            let work = async {
                let _turn = MajorTurn::take(&shared.purchase, &key)?;
                let (wire, _lease) = shared.enter(&name, Game::Cs2).await?;
                major::sticker_prices(&wire).await
            };
            let result = work.await;
            shared.send(Event::Purchase(PurchaseEvent::Stickers(key, result)));
        });
    }
}

impl Shared {
    pub(super) fn learn_tokens(&self, key: &str, tokens: Tokens) {
        lock(&self.purchase.tokens).insert(key.to_owned(), tokens.clone());
        self.send(Event::Purchase(PurchaseEvent::Tokens(key.to_owned(), tokens)));
    }

    /// 让账号进游戏,连上 GC 后拿到线路;拿着 [`Lease`] 时账号不会换游戏。
    async fn enter(&self, name: &str, game: Game) -> online::Admission {
        let offline = || "账号不在线，登录后再试".to_owned();
        let orders = {
            let live = lock(&self.live);
            live.get(&account_key(name)).map(online::Live::orders).ok_or_else(offline)?
        };
        let (sender, answer) = oneshot::channel();
        orders.send(Order::Enter(game, sender)).map_err(|_| offline())?;
        match timeout(GC_TIMEOUT, answer).await {
            Ok(Ok(admission)) => admission,
            Ok(Err(_)) => Err("和 Steam 的连接断了，重连后再试".to_owned()),
            Err(_) => Err(format!("{} GC 没连上（超时），过会再试", game.label())),
        }
    }
}

/// 已经进了 CS2、能换贴纸的账号。
trait Booth: Sync {
    fn check_price(&self, order: &Redemption) -> impl Future<Output = Answer<()>> + Send;
    fn tokens(&self) -> Tokens;
    fn redeem(&self, tokens: Tokens, order: &Redemption) -> impl Future<Output = Answer<Redeemed>> + Send;
}

impl Booth for (Wire, &Shared, &str) {
    async fn check_price(&self, order: &Redemption) -> Answer<()> {
        major::check_price(&self.0, order).await
    }

    fn tokens(&self) -> Tokens {
        lock(&self.1.purchase.tokens).get(self.2).cloned().unwrap_or_default()
    }

    async fn redeem(&self, tokens: Tokens, order: &Redemption) -> Answer<Redeemed> {
        major::redeem(&self.0, tokens, order).await
    }
}

impl Shared {
    /// 核对价格、先记下再换。返回错误时没有发出去;说不清的留在待核实里。
    async fn redeem_stickers(
        &self,
        booth: &impl Booth,
        record: &RedemptionRecord,
        order: &Redemption,
    ) -> Answer<Redeemed> {
        booth.check_price(order).await?;
        let tokens = booth.tokens();
        let RedemptionRecord { id, name, .. } = record;
        let held = self.store().unsure_payments(Paying::Tokens);
        let held = held.map_err(|error| format!("读不出有没有待核实的兑换：{error}"))?;
        let key = account_key(name);
        if held.iter().any(|one| account_key(&one.name) == key) {
            return Err("上次兑换还没核实，先核实再换".to_owned());
        }

        let what = format!("换 {} 张「{}」，花 {} 枚", order.quantity, order.name, order.cost());
        let unsure = |reason: &str| UnsurePayment {
            name: name.clone(),
            transaction: id.clone(),
            reason: format!("{what}，{reason}"),
            before: tokens.balance.map(i64::from),
            ..UnsurePayment::default()
        };
        let saved = self.store().save_unsure_payment(Paying::Tokens, unsure("兑换时软件关了"));
        saved.map_err(|error| format!("存不下兑换记录，没有兑换：{error}"))?;
        self.save_record(record.clone());
        let result = booth.redeem(tokens.clone(), order).await;
        let settled = match &result {
            Ok(done) if !done.confirmed => {
                self.store().save_unsure_payment(Paying::Tokens, unsure(&unclear(done, order)))
            }
            _ => self.store().remove_unsure_payment(Paying::Tokens, id),
        };
        if let Err(error) = settled {
            self.log(Level::Warn, format!("{name}：待核实的兑换记录没改成：{error}"));
        }
        result
    }

    /// 把结果写进兑换记录。
    fn settle_record(&self, record: RedemptionRecord, order: &Redemption, result: &Answer<Redeemed>) {
        let (outcome, note) = match result {
            Ok(done) if done.confirmed => {
                (Outcome::Done, done.balance.map(|left| format!("换完剩 {left} 枚")).unwrap_or_default())
            }
            Ok(done) => (Outcome::Unsure, unclear(done, order)),
            Err(error) => (Outcome::Failed, error.clone()),
        };
        self.save_record(RedemptionRecord { outcome, note, ..record });
    }

    fn save_record(&self, record: RedemptionRecord) {
        let name = record.name.clone();
        let saved = self.store().save_redemption(record);
        if let Err(error) = saved {
            self.log(Level::Warn, format!("{name}：兑换记录没存上：{error}"));
        }
    }
}

/// 还没有结果的兑换记录。
fn new_record(name: &str, order: &Redemption) -> RedemptionRecord {
    let now = Utc::now();
    RedemptionRecord {
        id: format!("major-{}", now.timestamp_micros()),
        at: now.timestamp(),
        name: name.to_owned(),
        sticker: order.sticker,
        sticker_name: order.name.clone(),
        quantity: order.quantity,
        cost: order.cost(),
        outcome: Outcome::Unsure,
        note: "兑换时软件关了".to_owned(),
    }
}

/// 没确认的兑换看到了什么。
fn unclear(done: &Redeemed, order: &Redemption) -> String {
    let mut seen = Vec::new();
    if !done.error.is_empty() {
        seen.push(format!("发送时出错：{}", done.error));
    }
    if let Some(balance) = done.balance {
        seen.push(format!("等完时余额 {balance} 枚"));
    }
    seen.push(format!("收到 {}/{} 张", done.arrived, order.quantity));
    if !done.others.is_empty() {
        let ids: Vec<String> = done.others.iter().map(u32::to_string).collect();
        seen.push(format!("还收到别的贴纸（编号 {}）", ids.join("、")));
    }
    format!("没等到完整结果（{}）", seen.join("，"))
}

/// 钱包和国家,下单要用。
#[derive(Debug, Clone, Default, PartialEq)]
struct Payer {
    /// 最小单位;没有钱包是 `None`
    balance: Option<i64>,
    /// 不知道是空的
    currency: String,
    country: String,
}

/// 已经进了游戏、能下单的账号。
trait Till: Send + Sync {
    fn store_data(&self, game: Game) -> impl Future<Output = Answer<StoreData>> + Send;
    fn buy(&self, order: &shop::Order) -> impl Future<Output = Result<Bought, BuyError>> + Send;
}

impl Till for (Wire, Lease) {
    async fn store_data(&self, game: Game) -> Answer<StoreData> {
        shop::store_data(&self.0, game).await
    }

    async fn buy(&self, order: &shop::Order) -> Result<Bought, BuyError> {
        shop::buy(&self.0, order).await
    }
}

/// 跑任务要用到的外部东西。真的是 [`Shared`],测试里用假的。
trait Desk: Sync {
    type Till: Till;
    fn enter(&self, name: &str, game: Game) -> impl Future<Output = Answer<Self::Till>> + Send;
    fn payer(&self, name: &str) -> Payer;
    fn learn_items(&self, game: Game, items: Vec<Item>);
    fn update(&self, task: &Task);
    /// 把这笔订单记成待核实;下单前就记,软件中途关了也还在。
    fn hold(&self, order: UnsurePayment) -> Answer<()>;
    /// 有明确结果了,划掉。
    fn release(&self, id: &str) -> Answer<()>;
    fn log(&self, level: Level, text: String);
}

impl Desk for Shared {
    type Till = (Wire, Lease);

    async fn enter(&self, name: &str, game: Game) -> Answer<Self::Till> {
        Self::enter(self, name, game).await
    }

    fn payer(&self, name: &str) -> Payer {
        let key = account_key(name);
        let accounts = self.store().accounts().unwrap_or_default();
        let Some(account) = accounts.into_iter().find(|account| account.key() == key) else {
            return Payer::default();
        };
        let login = self.facts().get(&key).map(|facts| facts.login_country.clone()).unwrap_or_default();
        // 「EU」只是从欧元猜的,知道登录地区就用登录地区
        let country = if account.country.is_empty() || (account.country == "EU" && !login.is_empty()) {
            login
        } else {
            account.country
        };
        Payer {
            balance: account.balance.filter(|_| account.has_wallet).map(|balance| (balance * 100.0).round() as i64),
            currency: account.currency.map_or("", money::iso).to_owned(),
            country,
        }
    }

    fn learn_items(&self, game: Game, items: Vec<Item>) {
        let catalog = Catalog { items, fetched_at: Utc::now().timestamp() };
        if let Err(error) = self.purchase.write(catalog_file(game), &catalog) {
            Self::log(self, Level::Warn, format!("商品目录没存上：{error}"));
        }
        self.send(Event::Purchase(PurchaseEvent::Catalog(game, Ok(catalog))));
    }

    fn update(&self, task: &Task) {
        self.send(Event::Purchase(PurchaseEvent::Task(task.clone())));
    }

    fn hold(&self, order: UnsurePayment) -> Answer<()> {
        self.store().save_unsure_payment(Paying::InGame, order).map_err(|error| error.to_string())
    }

    fn release(&self, id: &str) -> Answer<()> {
        self.store().remove_unsure_payment(Paying::InGame, id).map_err(|error| error.to_string())
    }

    fn log(&self, level: Level, text: String) {
        Self::log(self, level, text);
    }
}

/// 一个个账号跑;`turns` 和账号一一对应,跑完一个放开一个。
async fn run(desk: &impl Desk, mut task: Task, turns: Vec<Buying>) {
    let label = task.game.label();
    task.stage = Stage::Running;
    for (at, turn) in turns.into_iter().enumerate() {
        task.accounts[at].stage = Stage::Running;
        desk.update(&task);
        let account = &mut task.accounts[at];
        let result = buy(desk, task.game, account).await;
        let (name, currency) = (&account.cart.name, &account.cart.currency);
        match result {
            Ok(()) => {
                account.stage = Stage::Completed;
                let (spent, count) = (money::cents(account.spent, currency), units(&account.cart.goods));
                desk.log(Level::Success, format!("{name}：{label} 内购成功 {spent}，共 {count} 件"));
            }
            Err(Stop { text, unsure: false }) => {
                account.stage = Stage::Failed;
                desk.log(Level::Error, format!("{name}：{label} 内购失败：{text}"));
                account.error = text;
            }
            Err(Stop { text, unsure: true }) => {
                account.stage = Stage::Unsure;
                desk.log(Level::Error, format!("{name}：{label} 内购待核实：{text}"));
                account.error = text;
            }
        }
        drop(turn);
        desk.update(&task);
    }
    let [done, failed, unsure] = [Stage::Completed, Stage::Failed, Stage::Unsure].map(|stage| task.count(stage));
    let (stage, level) = match (done, failed, unsure) {
        (_, 0, 0) => (Stage::Completed, Level::Success),
        (0, _, 0) => (Stage::Failed, Level::Error),
        (_, _, 0) => (Stage::Partial, Level::Warn),
        _ => (Stage::Unsure, Level::Warn),
    };
    task.stage = stage;
    let mut text = format!("{label} 内购任务{}：成功 {done}，失败 {failed}", stage.label());
    if unsure > 0 {
        text.push_str(&format!("，待核实 {unsure}"));
    }
    desk.log(level, text);
    desk.update(&task);
}

/// 一个账号为什么没买完。
struct Stop {
    text: String,
    /// 有一笔不知道扣没扣款
    unsure: bool,
}

impl<T: Into<String>> From<T> for Stop {
    fn from(text: T) -> Self {
        Self { text: text.into(), unsure: false }
    }
}

/// 一笔成交后的余额,给下一笔当「下单前余额」。要等账号那边也存好这次推送,不然它会晚到,
/// 被当成下一笔之后才推来的。等不到就说不准。
async fn balance_after(desk: &impl Desk, name: &str, wallet: Option<Wallet>) -> Option<i64> {
    let cents = wallet.filter(|wallet| wallet.has_wallet)?.cents;
    let stored = async {
        while desk.payer(name).balance != Some(cents) {
            sleep(Duration::from_millis(50)).await;
        }
    };
    timeout(BALANCE_TIMEOUT, stored).await.ok().map(|()| cents)
}

/// 给一个账号买。花的钱不会超过用户确认过的:涨价了就不买。
async fn buy(desk: &impl Desk, game: Game, account: &mut TaskAccount) -> Result<(), Stop> {
    let name = account.cart.name.clone();
    let till = desk.enter(&name, game).await?;
    let payer = desk.payer(&name);
    let balance = payer.balance.ok_or("没有可用的钱包余额")?;
    let data = till.store_data(game).await.map_err(|error| format!("查商品目录失败：{error}"))?;
    let items = items::catalog(game, &data.sheet)?;
    let currency = if payer.currency.is_empty() { data.currency.to_owned() } else { payer.currency };
    let country = [&payer.country, &data.country].into_iter().find(|country| !country.is_empty()).cloned();
    let country = country.unwrap_or_else(|| money::id(&currency).map_or("", money::country).to_owned());

    let mut problem = None;
    for goods in &mut account.cart.goods {
        let checked = check(goods, &items, &currency, &account.cart.currency);
        match checked {
            Ok(price) if price < goods.price => {
                let (old, new) = (money::cents(goods.price, &currency), money::cents(price, &currency));
                desk.log(Level::Info, format!("{name}：{} 降价了，{old} → {new}", goods.name));
                goods.price = price;
            }
            Ok(_) => {}
            Err(error) => {
                problem = Some(error);
                break;
            }
        }
    }
    desk.learn_items(game, items);
    if let Some(problem) = problem {
        return Err(problem.into());
    }

    let wanted = units(&account.cart.goods);
    account.cart.goods = afford(&account.cart.goods, balance);
    let total = units(&account.cart.goods);
    if total == 0 {
        return Err(format!("余额 {} 一件都买不起", money::cents(balance, &currency)).into());
    }
    if total < wanted {
        desk.log(Level::Warn, format!("{name}：余额不够买 {wanted} 件，改成 {total} 件"));
    }

    let lines: Vec<OrderLine> = account
        .cart
        .goods
        .iter()
        .map(|one| OrderLine { def_index: one.def_index, quantity: one.quantity, price: one.price })
        .collect();
    let orders = shop::split(&lines);
    let count = orders.len();
    if count > 1 {
        desk.log(
            Level::Info,
            format!("{name}：共 {total} 件，分 {count} 笔下单（每笔最多 {MAX_UNITS_PER_ORDER} 件，代币每份单独一笔）"),
        );
    }
    let mut bought = 0;
    let mut before = Some(balance);
    for (at, lines) in (1..).zip(orders) {
        let amount: u32 = lines.iter().map(|line| line.quantity).sum();
        let cents: i64 = lines.iter().map(|line| line.price * i64::from(line.quantity)).sum();
        let order = shop::Order { game, country: country.clone(), currency: currency.clone(), lines };
        let id = format!("{}-{}-{at}", game.label(), Utc::now().timestamp_millis());
        let what = format!("{} {amount} 件 {}", game.label(), money::cents(cents, &currency));
        let unsure = |reason: &str| UnsurePayment {
            name: name.clone(),
            transaction: id.clone(),
            reason: format!("{what}，{reason}"),
            currency: currency.clone(),
            before,
            pushed: None,
        };
        let held = desk.hold(unsure("下单时软件关了"));
        let result = match held {
            Ok(()) => till.buy(&order).await,
            Err(error) => {
                Err(BuyError { text: format!("存不下订单记录，没有下单：{error}"), maybe_paid: false })
            }
        };
        let settled = match &result {
            // 存不上也不要紧,前面那条还在
            Err(error) if error.maybe_paid => desk.hold(unsure(&error.text)),
            _ => desk.release(&id),
        };
        if let Err(error) = settled {
            desk.log(Level::Warn, format!("{name}：待核实的记录没改成：{error}"));
        }
        match result {
            Ok(done) => {
                bought += amount;
                account.spent += cents;
                let cents = money::cents(cents, &currency);
                desk.log(
                    Level::Info,
                    format!("{name}：第 {at}/{count} 笔成交，{amount} 件 {cents}，交易 {}", done.transaction),
                );
                if at < count {
                    before = balance_after(desk, &name, done.wallet).await;
                }
            }
            Err(error) => {
                let mut text = error.text;
                if error.maybe_paid {
                    text.push_str("。这一笔可能已经扣款，点「我已核实」之前这个账号不能再内购");
                }
                if bought > 0 {
                    let spent = money::cents(account.spent, &currency);
                    text = format!(
                        "已成交 {bought}/{total} 件（{} 笔，{spent}）后第 {at} 笔{}：{text}",
                        at - 1,
                        if error.maybe_paid { "待核实" } else { "失败" }
                    );
                }
                return Err(Stop { text, unsure: error.maybe_paid });
            }
        }
    }
    Ok(())
}

/// 这件商品现在的单价。
fn check(goods: &Goods, items: &[Item], currency: &str, confirmed: &str) -> Answer<i64> {
    let item = items.iter().find(|item| item.def_index == goods.def_index);
    let item = item.ok_or_else(|| format!("{} 现在不卖了，没有购买", goods.name))?;
    if currency != confirmed {
        return Err(format!("钱包币种是 {currency}，和确认时的 {confirmed} 不一样，没有购买"));
    }
    let price = item.prices.get(currency).filter(|price| *price > 0);
    let price = price.ok_or_else(|| format!("{} 没有 {currency} 价格，没有购买", goods.name))?;
    if price > goods.price {
        let (old, new) = (money::cents(goods.price, currency), money::cents(price, currency));
        return Err(format!("{} 涨价了（{old} → {new}），没有购买；请按新价格重新加入购物车", goods.name));
    }
    Ok(price)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 假的账号和商店:回答事先排好,订单都记下来。
    #[derive(Default)]
    struct Fake {
        /// 目录里的 (编号, 人民币价)
        prices: Vec<(u32, i32)>,
        payer: Payer,
        /// 每笔订单的结果;用完了就都成功
        results: Mutex<Vec<Result<(), BuyError>>>,
        orders: Arc<Mutex<Vec<shop::Order>>>,
        /// 每次更新时任务和账号的状态
        updates: Mutex<Vec<(Stage, Vec<Stage>)>>,
        last: Mutex<Option<Task>>,
        logs: Mutex<Vec<String>>,
        held: Arc<Mutex<Vec<UnsurePayment>>>,
        /// 成交后推来的余额
        wallet: Option<Wallet>,
        full: bool,
    }

    struct FakeTill {
        sheet: Vec<u8>,
        results: Mutex<Vec<Result<(), BuyError>>>,
        orders: Arc<Mutex<Vec<shop::Order>>>,
        held: Arc<Mutex<Vec<UnsurePayment>>>,
        wallet: Option<Wallet>,
    }

    impl Till for FakeTill {
        async fn store_data(&self, _game: Game) -> Answer<StoreData> {
            Ok(StoreData { country: "CN".into(), currency: "CNY", sheet: self.sheet.clone() })
        }

        async fn buy(&self, order: &shop::Order) -> Result<Bought, BuyError> {
            let written = lock(&self.held).last().is_some_and(|held| held.reason.ends_with("下单时软件关了"));
            assert!(written, "下单前就要记下");
            lock(&self.orders).push(order.clone());
            let result = lock(&self.results).pop().unwrap_or(Ok(()));
            result.map(|()| Bought { transaction: 7, items: vec![], wallet: self.wallet })
        }
    }

    impl Desk for Fake {
        type Till = FakeTill;

        async fn enter(&self, name: &str, _game: Game) -> Answer<FakeTill> {
            if name == "offline" {
                return Err("账号不在线".to_owned());
            }
            let results = Mutex::new(std::mem::take(&mut *lock(&self.results)));
            Ok(FakeTill {
                sheet: sheet(&self.prices),
                results,
                orders: Arc::clone(&self.orders),
                held: Arc::clone(&self.held),
                wallet: self.wallet,
            })
        }

        fn payer(&self, _name: &str) -> Payer {
            self.payer.clone()
        }

        fn learn_items(&self, _game: Game, _items: Vec<Item>) {}

        fn update(&self, task: &Task) {
            let stages = task.accounts.iter().map(|account| account.stage).collect();
            lock(&self.updates).push((task.stage, stages));
            *lock(&self.last) = Some(task.clone());
        }

        fn hold(&self, order: UnsurePayment) -> Answer<()> {
            if self.full {
                return Err("磁盘满了".to_owned());
            }
            let mut held = lock(&self.held);
            held.retain(|one| one.transaction != order.transaction);
            held.push(order);
            Ok(())
        }

        fn release(&self, id: &str) -> Answer<()> {
            lock(&self.held).retain(|one| one.transaction != id);
            Ok(())
        }

        fn log(&self, _level: Level, text: String) {
            lock(&self.logs).push(text);
        }
    }

    /// 一份 BinaryKV 价目表。
    fn sheet(prices: &[(u32, i32)]) -> Vec<u8> {
        let mut out = b"\0store\0\0entries\0".to_vec();
        for (def_index, price) in prices {
            out.extend(format!("\0item{def_index}\0\x02item_def\0").bytes());
            out.extend(def_index.to_le_bytes());
            out.extend(b"\0prices\0\x02CNY\0");
            out.extend(price.to_le_bytes());
            out.extend([8, 8]);
        }
        out.extend([8, 8, 8]);
        out
    }

    fn fake(prices: &[(u32, i32)], balance: i64) -> Fake {
        let payer = Payer { balance: Some(balance), currency: "CNY".into(), country: String::new() };
        Fake { prices: prices.to_vec(), payer, ..Fake::default() }
    }

    fn cart(name: &str, goods: &[(u32, u32, i64)]) -> Cart {
        let goods = goods.iter().map(|(def_index, quantity, price)| Goods {
            def_index: *def_index,
            name: format!("商品{def_index}"),
            quantity: *quantity,
            price: *price,
        });
        Cart { name: name.into(), currency: "CNY".into(), goods: goods.collect() }
    }

    async fn finish(fake: &Fake, carts: &[Cart]) -> Task {
        let state = Arc::new(State::default());
        let turns = state.reserve(carts).unwrap();
        let accounts = carts.iter().cloned();
        let accounts =
            accounts.map(|cart| TaskAccount { cart, stage: Stage::Queued, spent: 0, error: String::new() }).collect();
        let task = Task { id: 1, game: Game::Cs2, created_at: Local::now(), stage: Stage::Queued, accounts };
        run(fake, task, turns).await;
        assert!(lock(&state.buying).is_empty(), "跑完要放开账号");
        lock(&fake.last).clone().unwrap()
    }

    fn quantities(fake: &Fake) -> Vec<Vec<(u32, u32, i64)>> {
        let line = |line: &OrderLine| (line.def_index, line.quantity, line.price);
        lock(&fake.orders).iter().map(|order| order.lines.iter().map(line).collect()).collect()
    }

    #[test]
    fn an_account_is_never_in_two_tasks() {
        let state = Arc::new(State::default());
        let first = state.reserve(&[cart("Alice", &[]), cart("bob", &[])]).unwrap();
        assert!(state.reserve(&[cart("carol", &[]), cart("ALICE", &[])]).is_err());
        assert_eq!(lock(&state.buying).len(), 2, "被拒的任务不能占着别的账号");
        assert!(state.reserve(&[cart("dave", &[]), cart("dave", &[])]).is_err());
        drop(first);
        assert_eq!(state.reserve(&[cart("alice", &[])]).unwrap().len(), 1);
    }

    #[test]
    fn one_token_action_at_a_time() {
        let state = Arc::new(State::default());
        let turn = MajorTurn::take(&state, "a").unwrap();
        assert!(MajorTurn::take(&state, "a").is_err() && MajorTurn::take(&state, "b").is_ok());
        drop(turn);
        assert!(MajorTurn::take(&state, "a").is_ok());
    }

    #[tokio::test]
    async fn big_carts_become_several_orders() {
        let shop = fake(&[(1, 100), (2, 50)], 100_000);
        let task = finish(&shop, &[cart("a", &[(1, 25, 100), (2, 3, 60)])]).await;
        assert_eq!(quantities(&shop), [vec![(1, 20, 100)], vec![(1, 5, 100), (2, 3, 50)]], "降价按新价");
        assert_eq!((task.stage, task.accounts[0].spent), (Stage::Completed, 2650));
        let order = lock(&shop.orders)[0].clone();
        assert_eq!((order.country.as_str(), order.currency.as_str()), ("CN", "CNY"));
    }

    #[tokio::test]
    async fn the_balance_is_the_limit() {
        let shop = fake(&[(1, 300), (2, 100)], 750);
        finish(&shop, &[cart("a", &[(1, 2, 300), (2, 5, 100)])]).await;
        assert_eq!(quantities(&shop), [vec![(1, 2, 300), (2, 1, 100)]]);

        let poor = fake(&[(1, 300)], 299);
        let task = finish(&poor, &[cart("a", &[(1, 1, 300)])]).await;
        assert_eq!(task.stage, Stage::Failed);
        assert!(quantities(&poor).is_empty());
    }

    /// 和用户确认的不一样时,一件都不买。
    #[tokio::test]
    async fn surprises_stop_the_purchase() {
        let cases = [
            (fake(&[(1, 101), (2, 1)], 9999), "涨价了（¥1.00 → ¥1.01）"),
            (fake(&[(2, 100)], 9999), "不卖了"),
            (
                Fake { payer: Payer { currency: "EUR".into(), ..fake(&[], 9999).payer }, ..fake(&[(1, 100)], 0) },
                "不一样",
            ),
            (Fake { payer: Payer::default(), ..fake(&[(1, 100)], 0) }, "没有可用的钱包余额"),
        ];
        for (shop, reason) in cases {
            let task =
                finish(&shop, &[cart("a", &[(2, 1, 100), (1, 1, 100)][usize::from(shop.prices.len() < 2)..])]).await;
            assert_eq!((task.stage, task.accounts[0].stage), (Stage::Failed, Stage::Failed));
            assert!(task.accounts[0].error.contains(reason), "{}", task.accounts[0].error);
            assert!(quantities(&shop).is_empty(), "{reason}");
        }
    }

    #[tokio::test]
    async fn a_failed_order_stops_that_account_only() {
        let shop = fake(&[(1, 100)], 100_000);
        let error = BuyError { text: "等成交回应超时".into(), maybe_paid: true };
        // 从后面取:第一笔成功,第二笔失败
        lock(&shop.results).extend([Err(error), Ok(())]);
        let task =
            finish(&shop, &[cart("a", &[(1, 50, 100)]), cart("offline", &[(1, 1, 100)]), cart("b", &[(1, 1, 100)])])
                .await;
        let orders: Vec<u32> = quantities(&shop).iter().map(|order| order[0].1).collect();
        assert_eq!(orders, [20, 20, 1], "失败的那笔不重试,剩下的 10 件不再买");
        let stages: Vec<Stage> = task.accounts.iter().map(|account| account.stage).collect();
        assert_eq!((task.stage, stages), (Stage::Unsure, vec![Stage::Unsure, Stage::Failed, Stage::Completed]));
        let failed = &task.accounts[0];
        assert_eq!(failed.spent, 2000);
        assert!(failed.error.starts_with("已成交 20/50 件（1 笔，¥20.00）后第 2 笔待核实"), "{}", failed.error);
        assert!(failed.error.contains("可能已经扣款"));
        let held = lock(&shop.held);
        assert_eq!(held.len(), 1, "只有可能扣了款的那笔要核实");
        assert_eq!((held[0].name.as_str(), held[0].reason.as_str()), ("a", "CS2 20 件 ¥20.00，等成交回应超时"));
        assert_eq!((held[0].before, held[0].currency.as_str()), (None, "CNY"), "没收到第一笔之后的余额");
        let updates = lock(&shop.updates);
        assert_eq!(updates[0], (Stage::Running, vec![Stage::Running, Stage::Queued, Stage::Queued]));
    }

    /// 明确拒绝的可以再买,不留待核实的记录。
    #[tokio::test]
    async fn a_clear_refusal_needs_no_check() {
        let shop = fake(&[(1, 100)], 1000);
        lock(&shop.results).push(Err(BuyError { text: "余额不足".into(), maybe_paid: false }));
        let task = finish(&shop, &[cart("a", &[(1, 1, 100)])]).await;
        assert_eq!((task.stage, task.accounts[0].error.as_str()), (Stage::Failed, "余额不足"));
        assert!(lock(&shop.held).is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn the_balance_before_the_order_is_written_down() {
        let unsure = || BuyError { text: "超时".into(), maybe_paid: true };
        let shop = fake(&[(1, 100)], 5000);
        lock(&shop.results).push(Err(unsure()));
        finish(&shop, &[cart("a", &[(1, 30, 100)])]).await;
        assert_eq!(lock(&shop.held)[0].before, Some(5000));

        // 第二笔用第一笔之后推来的余额;账号那边一直没存上就不写
        for (cents, before) in [(5000, Some(5000)), (3000, None)] {
            let wallet = Some(Wallet { has_wallet: true, cents, currency: 23 });
            let shop = Fake { wallet, ..fake(&[(1, 100)], 5000) };
            lock(&shop.results).extend([Err(unsure()), Ok(())]);
            finish(&shop, &[cart("a", &[(1, 30, 100)])]).await;
            assert_eq!(lock(&shop.held)[0].before, before);
        }
    }

    #[tokio::test]
    async fn nothing_is_ordered_when_it_cannot_be_written_down() {
        let shop = Fake { full: true, ..fake(&[(1, 100)], 1000) };
        let task = finish(&shop, &[cart("a", &[(1, 1, 100)])]).await;
        assert!(task.accounts[0].error.contains("没有下单") && quantities(&shop).is_empty());
    }

    /// 没核实之前不收新任务。
    #[test]
    fn unsure_orders_block_new_ones() {
        let mut core = Core::new(store::Store::in_memory().unwrap());
        let order = |name: &str| UnsurePayment {
            name: name.into(),
            transaction: "1".into(),
            reason: "超时".into(),
            ..UnsurePayment::default()
        };
        core.shared.hold(order("Alice")).unwrap();
        assert_eq!(core.unsure_orders().unwrap(), [order("Alice")]);
        let carts = || vec![cart("bob", &[(1, 1, 100)]), cart("alice", &[(1, 1, 100)])];
        assert!(core.submit_purchase(Game::Cs2, carts()).unwrap_err().contains("先核实"));
        assert!(lock(&core.shared.purchase.buying).is_empty(), "没收的任务不能占着账号");
        core.forget_order("1").unwrap();
        assert!(core.unsure_orders().unwrap().is_empty());
        core.submit_purchase(Game::Cs2, carts()).unwrap();
    }

    /// 假的兑换:价格核对和结果事先排好。
    struct FakeBooth<'a> {
        shared: &'a Shared,
        price: Answer<()>,
        result: Answer<Redeemed>,
        sent: Mutex<u32>,
    }

    impl Booth for FakeBooth<'_> {
        async fn check_price(&self, _order: &Redemption) -> Answer<()> {
            self.price.clone()
        }

        fn tokens(&self) -> Tokens {
            Tokens { balance: Some(50), ..Tokens::default() }
        }

        async fn redeem(&self, _tokens: Tokens, _order: &Redemption) -> Answer<Redeemed> {
            let held = self.shared.store().unsure_payments(Paying::Tokens).unwrap();
            assert!(held.last().unwrap().reason.ends_with("兑换时软件关了"), "发出去之前就要记下");
            let known = self.shared.store().redemptions().unwrap();
            assert_eq!(known[0].id, held.last().unwrap().transaction, "两边是同一个编号");
            *lock(&self.sent) += 1;
            self.result.clone()
        }
    }

    #[tokio::test]
    async fn redeeming_is_recorded_and_stops_when_unsure() {
        let core = Core::new(store::Store::in_memory().unwrap());
        let shared = &*core.shared;
        let booth = |price: Answer<()>, result| FakeBooth { shared, price, result, sent: Mutex::new(0) };
        let sent = |booth: &FakeBooth<'_>| *lock(&booth.sent);
        let done = |confirmed| Ok(Redeemed { confirmed, balance: Some(50), ..Redeemed::default() });
        // 和 redeem_sticker 一样:换完写下结果
        let redeem = async |booth: &FakeBooth<'_>, name: &str, quantity| {
            let order = Redemption { sticker: 1, name: "甲".into(), quantity, price: 5 };
            let record = new_record(name, &order);
            let result = shared.redeem_stickers(booth, &record, &order).await;
            shared.settle_record(record, &order, &result);
            result
        };
        let newest = || {
            let one = core.redemptions().unwrap().remove(0);
            (one.name, one.quantity, one.cost, one.outcome, one.note)
        };

        let dearer = booth(Err("价格变了".into()), done(true));
        assert!(redeem(&dearer, "a", 1).await.is_err() && sent(&dearer) == 0);
        assert_eq!(newest(), ("a".into(), 1, 5, Outcome::Failed, "价格变了".into()));
        let refused = booth(Ok(()), Err("代币不够".into()));
        assert!(redeem(&refused, "a", 1).await.is_err());
        assert_eq!(newest(), ("a".into(), 1, 5, Outcome::Failed, "代币不够".into()));
        assert!(core.unsure_redemptions().unwrap().is_empty(), "没发出去的不用核实");

        let good = booth(Ok(()), done(true));
        assert!(redeem(&good, "a", 3).await.unwrap().confirmed);
        assert_eq!(newest(), ("a".into(), 3, 15, Outcome::Done, "换完剩 50 枚".into()));

        let unclear = booth(Ok(()), done(false));
        assert!(!redeem(&unclear, "a", 1).await.unwrap().confirmed);
        let seen = "没等到完整结果（等完时余额 50 枚，收到 0/1 张）";
        let held = core.unsure_redemptions().unwrap();
        assert_eq!((held.len(), held[0].name.as_str(), held[0].before), (1, "a", Some(50)));
        assert_eq!(held[0].reason, format!("换 1 张「甲」，花 5 枚，{seen}"));
        assert_eq!(newest(), ("a".into(), 1, 5, Outcome::Unsure, seen.into()));

        // 一个账号待核实只拦自己
        assert!(redeem(&good, "A", 1).await.is_err());
        redeem(&good, "b", 1).await.unwrap();
        assert_eq!(sent(&good), 2);
        core.forget_redemption(&held[0].transaction).unwrap();
        let records = core.redemptions().unwrap();
        let checked = records.iter().find(|one| one.id == held[0].transaction).unwrap();
        assert_eq!((records.len(), checked.outcome), (6, Outcome::Checked));
        redeem(&good, "a", 1).await.unwrap();
    }

    #[test]
    fn rates_convert_through_dollars() {
        let rates = Rates { rates: [("CNY".to_owned(), 7.0), ("EUR".to_owned(), 0.5)].into(), fetched_at: 0 };
        assert_eq!((rates.convert(700, "CNY", "EUR"), rates.convert(5, "XXX", "XXX")), (Some(50), Some(5)));
        assert_eq!(rates.convert(5, "XXX", "CNY"), None);
        assert!(!rates.is_fresh());
    }

    #[test]
    fn saved_files_come_back() {
        let dir = std::env::temp_dir().join(format!("steam-tools-purchase-{}", std::process::id()));
        let state = State { dir: dir.join("data"), ..State::default() };
        assert_eq!(state.read::<Rates>("x.json"), None);
        let rates = Rates { rates: [("CNY".to_owned(), 7.0)].into(), fetched_at: 5 };
        state.write("x.json", &Rates::default()).unwrap();
        state.write("x.json", &rates).unwrap();
        assert_eq!(state.read("x.json"), Some(rates));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
