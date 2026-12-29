//! 用 Major 代币换贴纸:存着的价格,和一次给几个账号换的任务。
//! 一个个账号、一种种贴纸换,不自动重发;发现涨价就全部停下,等用户重新确认。

use std::sync::Arc;

use chrono::{DateTime, Local, Utc};
use serde::{Deserialize, Serialize};
use steam::gc::Game;
use steam::session::Wire;
use steam::shop::items;
use steam::shop::major::{self, MAX_REDEEM, NAME, Redeemed, Redemption, StickerPrice, Tokens};
use store::{Outcome, Paying, RedemptionRecord, UnsurePayment, account_key};

use super::{Answer, Lease, MajorTurn, PurchaseEvent, Stage, lock};
use crate::core::{Core, Event, Shared};
use crate::log::Level;

const PRICES_FILE: &str = "major-stickers.json";

/// 贴纸价格,便宜的在前。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Prices {
    /// 哪届 Major;换届后旧的不能用
    major: String,
    pub stickers: Vec<StickerPrice>,
    /// 什么时候从 GC 查的,秒;0 是没查过
    pub fetched_at: i64,
}

impl Prices {
    pub fn new(stickers: Vec<StickerPrice>) -> Self {
        Self { major: NAME.to_owned(), stickers, fetched_at: Utc::now().timestamp() }
    }

    pub fn find(&self, sticker: u32) -> Option<&StickerPrice> {
        self.stickers.iter().find(|one| one.id == sticker)
    }

    pub fn at(&self) -> Option<DateTime<Local>> {
        let at = DateTime::from_timestamp(self.fetched_at, 0).filter(|_| self.fetched_at > 0);
        at.map(|at| at.with_timezone(&Local))
    }

    /// 没查全时,这次没有的留着旧价。
    fn keep_missing(&mut self, old: Self) {
        let missing: Vec<_> = old.stickers.into_iter().filter(|one| self.find(one.id).is_none()).collect();
        self.stickers.extend(missing);
        self.stickers.sort_by_key(|one| one.price);
    }
}

/// 一个账号要换的,价格是用户确认过的。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StickerCart {
    pub name: String,
    pub orders: Vec<Redemption>,
}

impl StickerCart {
    pub fn cost(&self) -> u32 {
        cost(&self.orders)
    }

    pub fn units(&self) -> u32 {
        self.orders.iter().map(|order| order.quantity).sum()
    }
}

pub fn cost(orders: &[Redemption]) -> u32 {
    orders.iter().fold(0, |sum, order| sum.saturating_add(order.cost()))
}

/// 一个账号换得怎么样。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swap {
    pub name: String,
    pub stage: Stage,
    /// 要换几张
    pub wanted: u32,
    /// 确认换到的张数和花掉的枚数
    pub done: u32,
    pub spent: u32,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwapTask {
    pub running: bool,
    pub accounts: Vec<Swap>,
}

impl Core {
    /// 上次查到的价格;没有或是别届的就是空的。
    pub fn saved_sticker_prices(&self) -> Prices {
        self.shared.saved_prices()
    }

    /// 让这个账号进 CS2,查一次全部贴纸的价格。
    pub fn load_sticker_prices(&mut self, name: String) {
        let shared = Arc::clone(&self.shared);
        self.spawn(async move {
            let key = account_key(&name);
            let work = async {
                let _turn = MajorTurn::take(&shared.purchase, &key)?;
                let (wire, _lease) = shared.enter(&name, Game::Cs2).await?;
                let (stickers, missing) = major::sticker_prices(&wire).await?;
                let count = stickers.len();
                shared.learn_prices(stickers, missing.is_empty());
                Ok((count, missing))
            };
            let result = work.await;
            shared.send(Event::Purchase(PurchaseEvent::PricesRead(key, result)));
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
    pub fn redeem_stickers(&mut self, carts: Vec<StickerCart>) -> Answer<SwapTask> {
        if carts.is_empty() || carts.iter().any(|cart| cart.orders.is_empty()) {
            return Err("购物车是空的".to_owned());
        }
        if carts.iter().flat_map(|cart| &cart.orders).any(|order| !(1..=MAX_REDEEM).contains(&order.quantity)) {
            return Err(format!("同一种贴纸一次只能换 1 到 {MAX_REDEEM} 张"));
        }
        let accounts = carts.iter().map(|cart| Swap {
            name: cart.name.clone(),
            stage: Stage::Queued,
            wanted: cart.units(),
            done: 0,
            spent: 0,
            error: String::new(),
        });
        let task = SwapTask { running: true, accounts: accounts.collect() };
        let (shared, running) = (Arc::clone(&self.shared), task.clone());
        self.spawn_work("换贴纸", async move { run(&shared, &shared, carts, running).await });
        Ok(task)
    }
}

/// 已经进了 CS2、能换贴纸的账号;占着这个账号,丢掉就放开。
trait Booth: Send + Sync {
    fn prices(&self) -> impl Future<Output = Answer<(Vec<StickerPrice>, String)>> + Send;
    fn tokens(&self) -> Tokens;
    fn redeem(&self, tokens: Tokens, order: &Redemption) -> impl Future<Output = Answer<Redeemed>> + Send;
}

trait Hall: Sync {
    type Booth: Booth;
    fn seat(&self, name: &str) -> impl Future<Output = Answer<Self::Booth>> + Send;
}

struct Counter {
    shared: Arc<Shared>,
    key: String,
    wire: Wire,
    _lease: Lease,
    _turn: MajorTurn,
}

impl Hall for Arc<Shared> {
    type Booth = Counter;

    async fn seat(&self, name: &str) -> Answer<Counter> {
        let key = account_key(name);
        let turn = MajorTurn::take(&self.purchase, &key)?;
        let (wire, lease) = Shared::enter(self, name, Game::Cs2).await?;
        Ok(Counter { shared: Self::clone(self), key, wire, _lease: lease, _turn: turn })
    }
}

impl Booth for Counter {
    async fn prices(&self) -> Answer<(Vec<StickerPrice>, String)> {
        major::sticker_prices(&self.wire).await
    }

    fn tokens(&self) -> Tokens {
        lock(&self.shared.purchase.tokens).get(&self.key).cloned().unwrap_or_default()
    }

    async fn redeem(&self, tokens: Tokens, order: &Redemption) -> Answer<Redeemed> {
        major::redeem(&self.wire, tokens, order).await
    }
}

/// 为什么没有发出去。
struct Refusal {
    text: String,
    /// 比用户确认过的贵了
    dearer: bool,
}

impl From<String> for Refusal {
    fn from(text: String) -> Self {
        Self { text, dearer: false }
    }
}

async fn run(hall: &impl Hall, shared: &Shared, carts: Vec<StickerCart>, mut task: SwapTask) {
    let update = |task: &SwapTask| shared.send(Event::Purchase(PurchaseEvent::Swaps(task.clone())));
    let mut halted = false;
    for (at, StickerCart { name, orders }) in carts.into_iter().enumerate() {
        if halted {
            task.accounts[at].stage = Stage::Failed;
            task.accounts[at].error = "有贴纸涨价，这个账号没有开始换".to_owned();
            continue;
        }
        task.accounts[at].stage = Stage::Running;
        update(&task);
        let account = &mut task.accounts[at];
        match hall.seat(&name).await {
            Ok(booth) => halted = shared.serve(&booth, orders, account).await,
            Err(error) => {
                for order in &orders {
                    shared.settle_record(new_record(&name, order), order, &Err(error.clone()));
                }
                shared.log(Level::Error, format!("{name}：贴纸没换：{error}"));
                (account.stage, account.error) = (Stage::Failed, error);
            }
        }
        update(&task);
    }
    task.running = false;
    let [done, spent] = [|one: &Swap| one.done, |one: &Swap| one.spent]
        .map(|count| task.accounts.iter().map(count).fold(0, u32::saturating_add));
    let all = task.accounts.iter().all(|account| account.stage == Stage::Completed);
    let level = if all { Level::Success } else { Level::Warn };
    let count = task.accounts.len();
    shared.log(level, format!("{count} 个账号换贴纸结束：确认换到 {done} 张，花了 {spent} 枚"));
    update(&task);
}

impl Shared {
    fn saved_prices(&self) -> Prices {
        self.purchase.read::<Prices>(PRICES_FILE).filter(|prices| prices.major == NAME).unwrap_or_default()
    }

    /// 存下新价格,也告诉界面。
    fn learn_prices(&self, stickers: Vec<StickerPrice>, complete: bool) {
        let mut prices = Prices::new(stickers);
        if !complete {
            prices.keep_missing(self.saved_prices());
        }
        if let Err(error) = self.purchase.write(PRICES_FILE, &prices) {
            self.log(Level::Warn, format!("贴纸价格没存上：{error}"));
        }
        self.send(Event::Purchase(PurchaseEvent::Prices(prices)));
    }

    /// 给一个账号换。返回 true 是有贴纸涨价了,后面的账号也不能接着换。
    async fn serve(&self, booth: &impl Booth, orders: Vec<Redemption>, account: &mut Swap) -> bool {
        let name = account.name.clone();
        let (mut balance, mut errors, mut dearer) = (None, Vec::new(), false);
        account.stage = Stage::Completed;
        for mut order in orders {
            let mut record = new_record(&name, &order);
            let result = self.redeem_kind(booth, &mut record, &mut order, balance).await;
            // 编号只写在日志里
            let what = format!("{} 张「{}」", order.quantity, order.name);
            let logged = format!("{name}：{what}（编号 {}）", order.sticker);
            let result = result.map_err(|refusal| {
                dearer = refusal.dearer;
                refusal.text
            });
            self.settle_record(record, &order, &result);
            if result.is_ok() {
                self.send(Event::Purchase(PurchaseEvent::Sent(account_key(&name), order.sticker)));
            }
            match result {
                Ok(done) if done.confirmed => {
                    account.done += order.quantity;
                    account.spent += order.cost();
                    // 推来的余额可能还没记到共用的那份上,下一种贴纸用这次看到的
                    balance = done.balance;
                    let left = done.balance.unwrap_or(0);
                    self.log(Level::Success, format!("{logged} 换到了，花了 {} 枚，还剩 {left} 枚", order.cost()));
                }
                Ok(done) => {
                    self.log(Level::Warn, format!("{logged} 待核实：{}{}", unclear(&done, &order), strays(&done)));
                    errors.push(format!("{what}：兑换请求已发出，但没等到完整结果。先核实，不要重复兑换"));
                    account.stage = Stage::Unsure;
                    break;
                }
                Err(error) => {
                    self.log(Level::Error, format!("{logged} 没换：{error}"));
                    errors.push(format!("{what} 没换：{error}"));
                    account.stage = Stage::Failed;
                    if dearer {
                        break;
                    }
                }
            }
        }
        if account.stage != Stage::Unsure && !errors.is_empty() {
            account.stage = if account.done > 0 { Stage::Partial } else { Stage::Failed };
        }
        account.error = errors.join("；");
        dearer
    }

    /// 核对价格、先记下再换。返回错误时没有发出去;说不清的留在待核实里。降价了就按新价换。
    async fn redeem_kind(
        &self,
        booth: &impl Booth,
        record: &mut RedemptionRecord,
        order: &mut Redemption,
        balance: Option<u32>,
    ) -> Result<Redeemed, Refusal> {
        let (stickers, missing) = booth.prices().await?;
        let now = stickers.iter().find(|one| one.id == order.sticker).map(|one| one.price);
        self.learn_prices(stickers, missing.is_empty());
        let now = now.ok_or_else(|| "这次没查到这张贴纸的价格，没有兑换".to_owned())?;
        if now > order.price {
            let text = format!("涨价了（{} → {now} 枚），没有兑换；看过新价格再提交", order.price);
            return Err(Refusal { text, dearer: true });
        }
        order.price = now;
        record.cost = order.cost();
        let mut tokens = booth.tokens();
        tokens.balance = balance.or(tokens.balance);

        let RedemptionRecord { id, name, .. } = &*record;
        let held = self.store().unsure_payments(Paying::Tokens);
        let held = held.map_err(|error| format!("读不出有没有待核实的兑换：{error}"))?;
        let key = account_key(name);
        if held.iter().any(|one| account_key(&one.name) == key) {
            return Err("上次兑换还没核实，先核实再换".to_owned().into());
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
        Ok(result?)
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
        id: format!("major-{}-{}", now.timestamp_micros(), order.sticker),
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
        let names = items::sticker_names(&done.others);
        let name = |id: &u32| names.get(id).map_or("不认得的贴纸", |(_, name)| name.as_str());
        let others: Vec<&str> = done.others.iter().map(name).collect();
        seen.push(format!("还收到别的贴纸（{}）", others.join("、")));
    }
    format!("没等到完整结果（{}）", seen.join("，"))
}

/// 收到的别的贴纸的编号,只写进日志。
fn strays(done: &Redeemed) -> String {
    if done.others.is_empty() {
        return String::new();
    }
    let ids: Vec<String> = done.others.iter().map(u32::to_string).collect();
    format!("；别的贴纸编号 {}", ids.join("、"))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use super::*;

    /// 假的 GC:每个账号的余额,每次查价轮流给的价格,和兑换要不要确认。
    struct Fake {
        shared: Arc<Shared>,
        prices: Vec<u32>,
        checks: Mutex<usize>,
        confirm: bool,
        balances: HashMap<&'static str, u32>,
        /// 账号、发出去的和那时写的余额
        sent: Mutex<Vec<(String, Redemption, u32)>>,
    }

    impl Fake {
        fn new(core: &Core, prices: &[u32], confirm: bool) -> Self {
            Self {
                shared: Arc::clone(&core.shared),
                prices: prices.to_vec(),
                checks: Mutex::new(0),
                confirm,
                balances: [("a", 50), ("b", 9)].into(),
                sent: Mutex::default(),
            }
        }
    }

    struct Spot<'a>(&'a Fake, String);

    impl<'a> Hall for &'a Fake {
        type Booth = Spot<'a>;

        async fn seat(&self, name: &str) -> Answer<Spot<'a>> {
            let known = self.balances.contains_key(name);
            known.then(|| Spot(self, name.to_owned())).ok_or_else(|| "账号不在线".to_owned())
        }
    }

    impl Booth for Spot<'_> {
        async fn prices(&self) -> Answer<(Vec<StickerPrice>, String)> {
            let mut checks = lock(&self.0.checks);
            let price = self.0.prices[(*checks).min(self.0.prices.len() - 1)];
            *checks += 1;
            Ok(([1, 2].map(|id| sticker(id, price)).into(), String::new()))
        }

        /// 推来的余额一直没更新
        fn tokens(&self) -> Tokens {
            Tokens { balance: Some(self.0.balances[self.1.as_str()]), ..Tokens::default() }
        }

        async fn redeem(&self, tokens: Tokens, order: &Redemption) -> Answer<Redeemed> {
            let had = tokens.balance.unwrap();
            let left = had.checked_sub(order.cost()).ok_or("代币不够")?;
            let held = self.0.shared.store().unsure_payments(Paying::Tokens).unwrap();
            let record = self.0.shared.store().redemptions().unwrap().remove(0);
            assert!(held.last().unwrap().reason.ends_with("兑换时软件关了"), "发出去之前就要记下");
            assert_eq!(record.id, held.last().unwrap().transaction, "两边是同一个编号");
            lock(&self.0.sent).push((self.1.clone(), order.clone(), had));
            Ok(Redeemed { confirmed: self.0.confirm, balance: Some(left), ..Redeemed::default() })
        }
    }

    fn sticker(id: u32, price: u32) -> StickerPrice {
        StickerPrice { id, name: format!("贴纸{id}"), price, regular: price }
    }

    /// 每个账号换 2 张 1 号和 1 张 2 号,确认时都是 5 枚。
    async fn swap(core: &Core, fake: &Fake, names: &[&str]) -> Vec<Swap> {
        let order = |sticker, quantity| Redemption { sticker, name: format!("贴纸{sticker}"), quantity, price: 5 };
        let cart = |name: &&str| StickerCart { name: (*name).to_owned(), orders: vec![order(1, 2), order(2, 1)] };
        let accounts = names.iter().map(|name| Swap {
            name: (*name).to_owned(),
            stage: Stage::Queued,
            wanted: 3,
            done: 0,
            spent: 0,
            error: String::new(),
        });
        let task = SwapTask { running: true, accounts: accounts.collect() };
        run(&fake, &core.shared, names.iter().map(cart).collect(), task).await;
        let mut updates = core.drain().into_iter().filter_map(|event| match event {
            Event::Purchase(PurchaseEvent::Swaps(task)) => Some(task),
            _ => None,
        });
        let task = updates.next_back().unwrap();
        assert!(!task.running);
        task.accounts
    }

    /// 价格文件写到临时文件夹,不碰真的。
    fn core(name: &str) -> Core {
        let mut core = Core::new(store::Store::in_memory().unwrap());
        let dir = std::env::temp_dir().join(format!("steam-tools-{name}-{}", std::process::id()));
        Arc::get_mut(&mut Arc::get_mut(&mut core.shared).unwrap().purchase).unwrap().dir = dir;
        core
    }

    #[tokio::test]
    async fn every_account_gets_its_stickers_one_kind_at_a_time() {
        let core = core("swap-each");
        let fake = Fake::new(&core, &[5, 4], true);
        let accounts = swap(&core, &fake, &["a", "gone", "b"]).await;
        let seen: Vec<_> = accounts.iter().map(|one| (one.stage, one.done, one.spent)).collect();
        assert_eq!(seen, [(Stage::Completed, 3, 14), (Stage::Failed, 0, 0), (Stage::Partial, 2, 8)]);
        let sent = lock(&fake.sent).clone();
        let sent: Vec<_> =
            sent.iter().map(|(name, one, had)| (&**name, one.sticker, one.quantity, one.price, *had)).collect();
        assert_eq!(sent, [("a", 1, 2, 5, 50), ("a", 2, 1, 4, 40), ("b", 1, 2, 4, 9)], "降价按新价,余额接着算");
        assert!(accounts[2].error.contains("代币不够") && accounts[1].error.contains("不在线"));
        let costs: Vec<_> = core.redemptions().unwrap().iter().map(|one| (one.outcome, one.cost)).collect();
        assert_eq!(costs[costs.len() - 2..], [(Outcome::Done, 4), (Outcome::Done, 10)]);
        assert!(core.unsure_redemptions().unwrap().is_empty());
        assert_eq!(core.saved_sticker_prices().find(2).unwrap().price, 4, "查到的新价存下来");
        std::fs::remove_dir_all(&core.shared.purchase.dir).unwrap();
    }

    #[tokio::test]
    async fn a_dearer_sticker_stops_everyone() {
        let core = core("swap-dearer");
        let fake = Fake::new(&core, &[5, 6], true);
        let accounts = swap(&core, &fake, &["a", "b"]).await;
        assert_eq!((accounts[0].stage, accounts[0].done), (Stage::Partial, 2));
        assert!(accounts[0].error.contains("5 → 6") && accounts[1].error.contains("没有开始换"));
        assert_eq!(lock(&fake.sent).len(), 1);
        std::fs::remove_dir_all(&core.shared.purchase.dir).unwrap();
    }

    #[tokio::test]
    async fn an_unsure_redemption_blocks_only_its_account() {
        let core = core("swap-unsure");
        let accounts = swap(&core, &Fake::new(&core, &[5], false), &["a"]).await;
        assert_eq!((accounts[0].stage, accounts[0].done), (Stage::Unsure, 0));
        let held = core.unsure_redemptions().unwrap();
        assert_eq!((held.len(), held[0].before), (1, Some(50)), "后面的贴纸不接着换");
        let seen = "没等到完整结果（等完时余额 40 枚，收到 0/2 张）";
        assert_eq!(held[0].reason, format!("换 2 张「贴纸1」，花 10 枚，{seen}"));

        let mut good = Fake::new(&core, &[2], true);
        good.balances = [("A", 50), ("b", 9)].into();
        let accounts = swap(&core, &good, &["A", "b"]).await;
        assert!(accounts[0].stage == Stage::Failed && accounts[0].error.contains("先核实"));
        assert_eq!(accounts[1].stage, Stage::Completed);

        core.forget_redemption(&held[0].transaction).unwrap();
        let records = core.redemptions().unwrap();
        let checked = records.iter().find(|one| one.id == held[0].transaction).unwrap();
        assert_eq!((checked.outcome, checked.note.as_str()), (Outcome::Checked, seen));
        assert_eq!(swap(&core, &good, &["A"]).await[0].stage, Stage::Completed);
        std::fs::remove_dir_all(&core.shared.purchase.dir).unwrap();
    }

    #[test]
    fn prices_not_answered_keep_the_old_ones() {
        let mut new = Prices::new(vec![sticker(1, 9)]);
        new.keep_missing(Prices::new(vec![sticker(1, 5), sticker(2, 3)]));
        assert_eq!(new.stickers, [sticker(2, 3), sticker(1, 9)]);
        assert_eq!(Prices::default().at(), None);
    }
}
