//! CS2 Major 代币:左边贴纸价格和兑换记录,右边每个账号的代币和要换的贴纸。
//! 激活和兑换都要先确认。贴纸编号只写进日志,界面上不显示。

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap, HashSet};

use chrono::{DateTime, Local};
use cpui::{Side, Sort, TableColumn, Ui};
use steam::gc::Game;
use steam::shop::major::{MAX_REDEEM, NAME, Redemption, StickerPrice, Tokens};
use store::{Outcome, RedemptionRecord, UnsurePayment, account_key};

use super::cart::right;
use super::tasks::badge;
use super::{ROW, Seat, arrow, line, list_height};
use crate::core::Gc;
use crate::core::purchase::{Prices, PurchaseEvent, Stage, StickerCart, SwapTask, sticker_cost};
use crate::log::Level;
use crate::pages::picker::{AccountPicker, Choice};
use crate::pages::{Cx, log_in_first};

pub const SHEET: &str = "major";
const CONFIRM: &str = "activate-tokens";
const REDEEM: &str = "redeem-stickers";
/// 枚数、张数和右边按钮几列的宽度
const COUNT: f32 = 64.0;
const UNITS: f32 = 36.0;
const CLEAR: f32 = 52.0;
/// 确认框里账号和贴纸各最多列几行
const LISTED: usize = 6;

/// 要激活的一份代币。
struct Activation {
    key: String,
    name: String,
    item: u64,
    amount: u32,
}

/// 左边看什么。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum View {
    #[default]
    Prices,
    Records,
}

/// 购物车里的一种贴纸;价格总是用最新查到的。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Pick {
    sticker: u32,
    name: String,
    quantity: u32,
}

/// 账号那张表里的一行。
#[derive(Clone, Copy)]
enum Row {
    Account,
    Unused,
    Pick(usize),
}

#[derive(Default)]
pub struct MajorSheet {
    view: View,
    tokens: HashMap<String, Tokens>,
    /// 正在读取、激活、查价格或换贴纸的账号
    busy: HashSet<String>,
    error: String,
    prices: Prices,
    loading_prices: bool,
    search: String,
    sort: Option<Sort>,
    pending: Option<Activation>,
    picker: AccountPicker,
    /// 账号键 → 要换的贴纸
    carts: BTreeMap<String, Vec<Pick>>,
    expanded: HashSet<String>,
    /// 点了提交、等确认的,和说明
    submitting: Option<(Vec<StickerCart>, String)>,
    /// 这次或上次兑换
    task: Option<SwapTask>,
    /// 发出去了、还没核实的兑换
    unsure: Vec<UnsurePayment>,
    /// 换过的,新的在前
    records: Vec<RedemptionRecord>,
}

/// 每一行一句,多了只列前几行。
fn listed(lines: Vec<String>, what: &str) -> String {
    let count = lines.len();
    let mut shown: Vec<String> = lines.into_iter().take(LISTED).map(|line| format!("· {line}")).collect();
    if count > LISTED {
        shown.push(format!("· …一共 {count} {what}"));
    }
    shown.join("\n")
}

/// 确认框里的话。`left` 是换之前每个账号有多少枚,`skipped` 是这次不换的账号和原因。
fn spell(carts: &[StickerCart], left: &[u32], skipped: &[(String, String)]) -> String {
    let units: u32 = carts.iter().map(StickerCart::units).sum();
    let cost = carts.iter().fold(0, |sum: u32, cart| sum.saturating_add(cart.cost()));
    let mut stickers: Vec<(&str, u32, u32)> = Vec::new();
    for order in carts.iter().flat_map(|cart| &cart.orders) {
        match stickers.iter_mut().find(|(name, price, _)| *name == order.name && *price == order.price) {
            Some(known) => known.2 += order.quantity,
            None => stickers.push((&order.name, order.price, order.quantity)),
        }
    }
    let stickers = stickers.iter().map(|(name, price, count)| format!("{name}，每张 {price} 枚 ×{count}"));
    let accounts = carts.iter().zip(left).map(|(cart, left)| {
        let (cost, rest) = (cart.cost(), left.saturating_sub(cart.cost()));
        format!("{}：{} 张，{cost} 枚，换完剩 {rest} 枚", cart.name, cart.units())
    });
    let mut parts = vec![
        format!("{} 个账号一共换 {units} 张，花 {cost} 枚。", carts.len()),
        listed(stickers.collect(), "种"),
        listed(accounts.collect(), "个账号"),
    ];
    if !skipped.is_empty() {
        let skipped = skipped.iter().map(|(name, why)| format!("{name}：{why}")).collect();
        parts.push(format!("这些账号这次不换：\n{}", listed(skipped, "个账号")));
    }
    parts.push("代币花掉退不回来。换之前会再查一次价格，涨价了就停下来，不会多花。".to_owned());
    parts.join("\n\n")
}

impl MajorSheet {
    /// 读出存着的价格、兑换记录,和上次关软件前没核实的兑换。
    pub fn restore(&mut self, cx: &mut Cx<'_>) {
        self.prices = cx.core.saved_sticker_prices();
        self.load_redemptions(cx);
        for UnsurePayment { name, reason, .. } in &self.unsure {
            let text = format!("{name}：换贴纸可能已经花了代币（{reason}），先到「内购任务」的「Major 代币」核实");
            cx.log.push(Level::Warn, text);
        }
    }

    fn load_redemptions(&mut self, cx: &mut Cx<'_>) {
        match cx.core.redemptions() {
            Ok(records) => self.records = records,
            Err(error) => cx.log.push(Level::Error, format!("读不出兑换记录：{error}")),
        }
        match cx.core.unsure_redemptions() {
            Ok(held) => self.unsure = held,
            Err(error) => cx.log.push(Level::Error, format!("读不出待核实的兑换：{error}")),
        }
    }

    pub fn handle(&mut self, event: PurchaseEvent, cx: &mut Cx<'_>) {
        let name = |key: &str| {
            cx.data.rows.iter().find(|row| row.key == key).map_or_else(|| key.to_owned(), |row| row.name.clone())
        };
        let mut problem = None;
        match event {
            PurchaseEvent::Tokens(key, tokens) => {
                self.tokens.insert(key, tokens);
            }
            PurchaseEvent::TokensRead(key, result) => {
                self.busy.remove(&key);
                problem = result.err().map(|error| (Level::Error, format!("{}：代币没读到：{error}", name(&key))));
            }
            PurchaseEvent::Activated(key, amount, result) => {
                self.busy.remove(&key);
                let name = name(&key);
                match result {
                    Ok(true) => cx.log.push(Level::Success, format!("{name}：已激活 {amount} 枚代币")),
                    Ok(false) => {
                        let text = "激活请求已发出，但没等到 GC 确认。请先到游戏里核对，不要直接重复激活";
                        problem = Some((Level::Warn, format!("{name}：{text}")));
                    }
                    Err(error) => problem = Some((Level::Error, format!("{name}：代币没激活：{error}"))),
                }
            }
            PurchaseEvent::Swaps(task) => {
                for account in &task.accounts {
                    if !matches!(account.stage, Stage::Queued | Stage::Running) {
                        self.busy.remove(&account_key(&account.name));
                    }
                }
                self.task = Some(task);
                self.load_redemptions(cx);
            }
            PurchaseEvent::Sent(key, sticker) => {
                // 发出去的从购物车拿掉,没换的留着
                if let Some(picks) = self.carts.get_mut(&key) {
                    picks.retain(|pick| pick.sticker != sticker);
                }
            }
            PurchaseEvent::Prices(prices) => self.prices = prices,
            PurchaseEvent::PricesRead(key, result) => {
                self.busy.remove(&key);
                self.loading_prices = false;
                match result {
                    Ok((count, missing)) => {
                        cx.log.push(Level::Success, format!("已查到 {count} 种贴纸的代币价格"));
                        if !missing.is_empty() {
                            problem = Some((Level::Warn, format!("贴纸价格没查全：{missing}")));
                        }
                    }
                    Err(error) => {
                        problem = Some((Level::Error, format!("{}：贴纸价格没查到：{error}", name(&key))));
                    }
                }
            }
            _ => {}
        }
        if let Some((level, text)) = problem {
            self.error.clone_from(&text);
            cx.log.push(level, text);
        }
    }

    /// `selected` 是选中账号的键,和内购的购物车共用。
    pub fn show(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat], selected: &mut Vec<String>) {
        let window = ui.window_size().0;
        let sheet = ui.sheet(SHEET).title(format_args!("Major 代币 {NAME}")).side(Side::Right);
        sheet.size(1160.0_f32.min(window - 60.0)).children(|ui| {
            if !self.error.is_empty() && ui.alert(&self.error).danger().closable().closed() {
                self.error.clear();
            }
            if window >= 1150.0 {
                ui.row().fill().gap(20).children(|ui| {
                    ui.column().w(cpui::Sizing::Grow(1.2)).h_fill().gap(10).children(|ui| {
                        self.goods(ui, cx, seats, selected);
                    });
                    ui.scroll().fill().gap(10).children(|ui| self.side(ui, cx, seats, selected));
                });
            } else {
                ui.scroll().fill().gap(12).children(|ui| {
                    self.side(ui, cx, seats, selected);
                    ui.column().w_fill().h(420).gap(10).children(|ui| self.goods(ui, cx, seats, selected));
                });
            }
        });
        self.confirm(ui, cx);
        let Some(Activation { key, name, item, amount }) = &self.pending else { return };
        let text = format!("给 {name} 激活 {amount} 枚代币？激活后不能退款。");
        let dialog = ui.alert_dialog(CONFIRM, "激活代币").description(text);
        if dialog.confirm("激活").cancel("取消").danger().confirmed() {
            if self.busy.insert(key.clone()) {
                self.error.clear();
                cx.core.activate_tokens(name.clone(), *item);
            }
            self.pending = None;
        }
    }

    /// 确认框。确认了才换。
    fn confirm(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let Some((_, text)) = &self.submitting else { return };
        let dialog = ui.alert_dialog(REDEEM, "用代币换贴纸？").description(text);
        if !dialog.confirm("确认兑换").cancel("取消").danger().confirmed() {
            return;
        }
        let Some((carts, _)) = self.submitting.take() else { return };
        match cx.core.redeem_stickers(carts) {
            Ok(task) => {
                self.error.clear();
                self.busy.extend(task.accounts.iter().map(|account| account_key(&account.name)));
                self.task = Some(task);
            }
            Err(error) => cx.failed(ui, format!("没有兑换：{error}")),
        }
    }

    fn unsure_list(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        if self.unsure.is_empty() {
            return;
        }
        let note = "下面的兑换可能已经花了代币。先在游戏里看库存有没有新贴纸、余额有没有变少，看清楚后点「我已核实」。";
        ui.alert(note).title("先别重复兑换").warning();
        let mut verified = None;
        for one in &self.unsure {
            ui.key(&one.transaction, |ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let count =
                        |count: Option<i64>| count.map_or_else(|| "未知".to_owned(), |count| format!("{count} 枚"));
                    let now = self.tokens.get(&account_key(&one.name)).and_then(|tokens| tokens.balance);
                    let balances = format!("兑换前余额 {} · 现在余额 {}", count(one.before), count(now.map(i64::from)));
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text(format_args!("{} · {}", one.name, one.reason)).text_sm().w_fill();
                        ui.text(balances).text_sm().muted().w_fill();
                    });
                    if ui.button("我已核实").small().outline().clicked() {
                        verified = Some(one.transaction.clone());
                    }
                });
            });
        }
        if let Some(id) = verified {
            match cx.core.forget_redemption(&id) {
                Ok(()) => {}
                Err(error) => cx.failed(ui, format!("没存上：{error}")),
            }
            self.load_redemptions(cx);
        }
    }

    fn running(&self) -> bool {
        self.task.as_ref().is_some_and(|task| task.running)
    }

    /// 读到过的代币。换了游戏或重新登录之后,旧的数不能当真。
    fn known(&self, seat: &Seat) -> Option<&Tokens> {
        self.tokens.get(&seat.key).filter(|_| seat.gc == Gc::On(Game::Cs2))
    }

    fn balance(&self, seat: &Seat) -> Option<u32> {
        self.known(seat)?.balance
    }

    /// 按现价算的这个账号要换的;没有价格的不在里面。
    fn orders(&self, key: &str) -> Vec<Redemption> {
        let picks = self.carts.get(key).map_or(&[][..], Vec::as_slice);
        let priced = picks.iter().filter_map(|pick| {
            let price = self.prices.find(pick.sticker)?.price;
            Some(Redemption { sticker: pick.sticker, name: pick.name.clone(), quantity: pick.quantity, price })
        });
        priced.collect()
    }

    /// 现在为什么不能换;能换是 `Ok`,带着余额。
    fn ready(&self, seat: &Seat) -> Result<u32, String> {
        if self.unsure.iter().any(|one| account_key(&one.name) == seat.key) {
            return Err("上次兑换还没核实".to_owned());
        }
        if self.busy.contains(&seat.key) {
            return Err("正在处理…".to_owned());
        }
        let left = self.balance(seat).ok_or("还没读余额")?;
        let orders = self.orders(&seat.key);
        if orders.len() < self.carts.get(&seat.key).map_or(0, Vec::len) {
            return Err("有贴纸没有价格，移除后再换".to_owned());
        }
        match sticker_cost(&orders).checked_sub(left) {
            Some(short) if short > 0 => Err(format!("代币不够，差 {short} 枚")),
            _ => Ok(left),
        }
    }

    /// 左边:贴纸价格或兑换记录。
    fn goods(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat], selected: &[String]) {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let records = match self.records.len() {
                0 => "兑换记录".to_owned(),
                count => format!("兑换记录 {count}"),
            };
            ui.tabs(&mut self.view, &[(View::Prices, "贴纸价格".to_owned()), (View::Records, records)]).line();
            ui.spacer();
            let hint = if self.view == View::Prices { "搜索贴纸" } else { "搜索账号 / 贴纸" };
            ui.text_input(&mut self.search).placeholder(hint).clearable().w(220);
        });
        if self.view == View::Records {
            return self.history(ui);
        }
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let at = self.prices.at().map(|at| at.format("价格更新于 %Y-%m-%d %H:%M:%S").to_string());
            ui.text(at.as_deref().unwrap_or("还没查过价格")).text_sm().muted();
            ui.spacer();
            let tip = "用一个在线账号进 CS2 查最新价格。查到的会存下来，兑换前也会自动再核对";
            let button = ui.button("刷新价格").small().outline().loading(self.loading_prices);
            if button.tooltip(tip).clicked() && !self.loading_prices {
                self.refresh_prices(ui, cx, seats, selected);
            }
        });
        self.stickers(ui, cx, seats, selected);
    }

    /// 查价格:先找选中的、已经连着 CS2 的账号。
    fn refresh_prices(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat], selected: &[String]) {
        let free = seats.iter().filter(|seat| !self.busy.contains(&seat.key));
        let rank = |seat: &&Seat| {
            let gc = match seat.gc {
                Gc::On(Game::Cs2) => 0,
                Gc::Connecting(Game::Cs2) => 1,
                Gc::Off => 2,
                _ => 3,
            };
            (gc, !selected.contains(&seat.key))
        };
        let Some(seat) = free.min_by_key(rank) else {
            return cx.failed(ui, "没有空闲的在线账号，登录后才能查贴纸价格");
        };
        self.error.clear();
        self.busy.insert(seat.key.clone());
        self.loading_prices = true;
        cx.core.load_sticker_prices(seat.name.clone());
    }

    fn stickers(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat], selected: &[String]) {
        let needle = self.search.trim().to_lowercase();
        let hit = |one: &&StickerPrice| one.name.to_lowercase().contains(&needle);
        let mut found: Vec<&StickerPrice> = self.prices.stickers.iter().filter(hit).collect();
        if found.is_empty() {
            let text = match () {
                () if self.loading_prices => "正在查贴纸价格…",
                () if self.prices.stickers.is_empty() => "点「刷新价格」查一次，以后打开软件都能直接用",
                () => "没有匹配的贴纸",
            };
            ui.text(text).muted();
            return;
        }
        if let Some(sort) = self.sort {
            found.sort_by(|a, b| match sort.column {
                1 => sort.order(a.price.cmp(&b.price)),
                _ => Ordering::Equal,
            });
        }
        let columns = [
            TableColumn::new("贴纸").w_fill(),
            TableColumn::new("现价(枚)").w(80).sortable(),
            TableColumn::new("原价(枚)").w(70),
            TableColumn::new("").w(92),
        ];
        let picked: Vec<&Seat> = seats.iter().filter(|seat| selected.contains(&seat.key)).collect();
        let mut wanted = None;
        ui.table(&columns, found.len()).row_height(36).h_fill().sort(&mut self.sort).show(|line, at| {
            let one = found[at];
            line.cell(|ui| drop(ui.text(&one.name).truncate().tooltip(&one.name)));
            line.text(one.price);
            if one.regular > one.price {
                line.text(one.regular).muted();
            } else {
                line.text("—").muted();
            }
            let add = line.cell(|ui| {
                let button = ui.button("加入购物车").small().outline().disabled(picked.is_empty());
                let tip = if picked.is_empty() { "先选择兑换账户" } else { "给每个选中的账户加一张" };
                button.tooltip(tip).clicked()
            });
            if add {
                wanted = Some((one.id, one.name.clone()));
            }
        });
        if let Some((sticker, name)) = wanted {
            self.add(ui, cx, &picked, sticker, &name);
        }
    }

    /// 给每个选中的账号加一张。
    fn add(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, picked: &[&Seat], sticker: u32, name: &str) {
        let mut full = 0;
        for seat in picked {
            let picks = self.carts.entry(seat.key.clone()).or_default();
            match picks.iter_mut().find(|pick| pick.sticker == sticker) {
                Some(pick) if pick.quantity >= MAX_REDEEM => full += 1,
                Some(pick) => pick.quantity += 1,
                None => picks.push(Pick { sticker, name: name.to_owned(), quantity: 1 }),
            }
        }
        if let [only] = picked {
            self.expanded.insert(only.key.clone());
        }
        if full > 0 {
            let text = format!("{full} 个账号的「{name}」已经有 {MAX_REDEEM} 张，一次最多换这么多");
            ui.toast(&text).warning();
            cx.log.push(Level::Warn, text);
        }
    }

    /// 右边:选账户、购物车、提交和结果。
    fn side(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat], selected: &mut Vec<String>) {
        self.unsure_list(ui, cx);
        let picked: Vec<&Seat> = seats.iter().filter(|seat| selected.contains(&seat.key)).collect();
        let filled = |seat: &&&Seat| self.carts.get(&seat.key).is_some_and(|picks| !picks.is_empty());
        let filled: Vec<&Seat> = picked.iter().filter(filled).copied().collect();
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.heading("兑换购物车");
            ui.spacer();
            let idle: Vec<&&Seat> = picked.iter().filter(|seat| !self.busy.contains(&seat.key)).collect();
            let tip = "让选中的账户进 CS2 连上 GC，读代币余额";
            if ui.button("读取余额").small().outline().disabled(idle.is_empty()).tooltip(tip).clicked() {
                self.error.clear();
                for seat in idle {
                    self.busy.insert(seat.key.clone());
                    cx.core.load_tokens(seat.name.clone());
                }
            }
            let none = filled.is_empty() || self.running();
            if ui.button("清空").small().outline().disabled(none).clicked() {
                filled.iter().for_each(|seat| drop(self.carts.remove(&seat.key)));
            }
            if ui.button("提交兑换").small().primary().loading(self.running()).disabled(none).clicked() {
                self.submit(ui, cx, &filled);
            }
        });
        if seats.is_empty() {
            return log_in_first(ui, cx);
        }
        let choices = seats.iter().map(|seat| Choice {
            key: seat.key.clone(),
            name: seat.name.clone(),
            note: self.balance(seat).map_or_else(|| "没读余额".to_owned(), |left| format!("{left} 枚")),
            locked: "",
            kind: 0,
        });
        let choices: Vec<Choice> = choices.collect();
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text("兑换账户").text_sm().muted();
            self.picker.show(ui, cx, selected, &choices, "请选择在线账户");
            if ui.button("全选").small().ghost().clicked() {
                *selected = seats.iter().map(|seat| seat.key.clone()).collect();
            }
            if ui.button("清空选择").small().ghost().disabled(selected.is_empty()).clicked() {
                selected.clear();
            }
        });
        if picked.is_empty() {
            ui.row().w_fill().py(20).justify_center().children(|ui| {
                ui.text("先选择兑换账户，再从贴纸列表加入购物车").text_sm().muted();
            });
        } else {
            ui.column().w_fill().children(|ui| self.table(ui, &picked));
            self.summary(ui, &filled);
        }
        self.results(ui);
    }

    /// 打开确认框;不能换的账号先挑出来说明。
    fn submit(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, filled: &[&Seat]) {
        let (mut carts, mut left, mut skipped) = (Vec::new(), Vec::new(), Vec::new());
        for seat in filled {
            match self.ready(seat) {
                Ok(balance) => {
                    carts.push(StickerCart { name: seat.name.clone(), orders: self.orders(&seat.key) });
                    left.push(balance);
                }
                Err(why) => skipped.push((seat.name.clone(), why)),
            }
        }
        if carts.is_empty() {
            let (name, why) = &skipped[0];
            return cx.failed(ui, format!("没有能换的账号。{name}：{why}"));
        }
        let text = spell(&carts, &left, &skipped);
        self.submitting = Some((carts, text));
        ui.open_dialog(REDEEM);
    }

    /// 账号一行,有没激活的代币另起一行,展开后每种贴纸一行。
    fn table(&mut self, ui: &mut Ui<'_>, picked: &[&Seat]) {
        let mut rows: Vec<(&Seat, Row)> = Vec::new();
        for seat in picked {
            rows.push((seat, Row::Account));
            if self.known(seat).is_some_and(|tokens| !tokens.unused.is_empty()) {
                rows.push((seat, Row::Unused));
            }
            if self.expanded.contains(&seat.key) {
                rows.extend((0..self.carts.get(&seat.key).map_or(0, Vec::len)).map(|at| (*seat, Row::Pick(at))));
            }
        }
        line(ui).children(|ui| {
            ui.text("账户名").text_sm().muted().w_fill();
            for (title, width) in [("余额(枚)", COUNT), ("要花(枚)", COUNT), ("张数", UNITS)] {
                right(ui, width, |ui| drop(ui.text(title).text_sm().muted()));
            }
            ui.row().w(CLEAR).children(|_| {});
        });
        ui.separator();
        let theme = ui.theme();
        let running = self.running();
        let (mut toggled, mut clear, mut change, mut activate) = (None, None, None, None);
        ui.list(rows.len()).row_height(ROW).h(list_height(rows.len(), 360.0)).show(|ui, at| match rows[at] {
            (seat, Row::Account) => {
                let orders = self.orders(&seat.key);
                let state = self.ready(seat);
                line(ui).rounded_md().hover(|style| style.bg(theme.muted.alpha(0.6))).children(|ui| {
                    let name = ui.row().w_fill().gap(6).items_center().rounded_sm();
                    let (_, name) = name.children_with_response(|ui| {
                        arrow(ui, self.expanded.contains(&seat.key));
                        ui.column().w_fill().children(|ui| {
                            ui.text(&seat.name).font_medium().truncate().w_fill();
                            if let Err(why) = &state {
                                let color = if self.busy.contains(&seat.key) || orders.is_empty() {
                                    theme.muted_foreground
                                } else {
                                    theme.danger
                                };
                                ui.text(why).text_sm().text_color(color).truncate().w_fill();
                            }
                        });
                    });
                    if name.clicked() {
                        toggled = Some(seat.key.clone());
                    }
                    let left = self.balance(seat).map_or_else(|| "—".to_owned(), |left| left.to_string());
                    right(ui, COUNT, |ui| drop(ui.text(left).muted()));
                    right(ui, COUNT, |ui| drop(ui.text(sticker_cost(&orders)).font_semibold()));
                    let units: u32 = orders.iter().map(|order| order.quantity).sum();
                    right(ui, UNITS, |ui| drop(ui.text(units)));
                    right(ui, CLEAR, |ui| {
                        if ui.button("清空").small().ghost().disabled(orders.is_empty() || running).clicked() {
                            clear = Some(seat.key.clone());
                        }
                    });
                });
            }
            (seat, Row::Unused) => {
                let busy = self.busy.contains(&seat.key);
                line(ui).pl(30).children(|ui| {
                    ui.text("没激活的").text_sm().muted();
                    ui.row().w_fill().gap(4).items_center().overflow_hidden().children(|ui| {
                        for (item, amount) in self.known(seat).iter().flat_map(|tokens| &tokens.unused) {
                            let clicked = ui.key((&seat.key, item), |ui| {
                                ui.button(format!("激活 {amount} 枚")).small().outline().disabled(busy).clicked()
                            });
                            if clicked {
                                let (key, name) = (seat.key.clone(), seat.name.clone());
                                activate = Some(Activation { key, name, item: *item, amount: *amount });
                                ui.open_dialog(CONFIRM);
                            }
                        }
                    });
                });
            }
            (seat, Row::Pick(at)) => {
                let Some(pick) = self.carts.get(&seat.key).and_then(|picks| picks.get(at)) else { return };
                ui.key((&seat.key, pick.sticker), |ui| {
                    line(ui).pl(30).children(|ui| {
                        ui.text(&pick.name).text_sm().truncate().w_fill().tooltip(&pick.name);
                        let price = self.prices.find(pick.sticker);
                        let price = price.map_or_else(|| "没有价格".to_owned(), |one| one.price.to_string());
                        right(ui, COUNT, |ui| drop(ui.text(price).text_sm().muted()));
                        let mut quantity = pick.quantity;
                        let input = ui.number_input(&mut quantity, 0..=MAX_REDEEM).small().w(60).disabled(running);
                        if input.changed() {
                            change = Some((seat.key.clone(), at, quantity));
                        }
                        right(ui, CLEAR, |ui| {
                            if ui.button("移除").small().ghost().disabled(running).clicked() {
                                change = Some((seat.key.clone(), at, 0));
                            }
                        });
                    });
                });
            }
        });
        if activate.is_some() {
            self.pending = activate;
        }
        if let Some(key) = toggled
            && !self.expanded.remove(&key)
        {
            self.expanded.insert(key);
        }
        if let Some(key) = clear {
            self.carts.remove(&key);
        }
        if let Some((key, at, quantity)) = change
            && let Some(picks) = self.carts.get_mut(&key)
        {
            if quantity == 0 {
                picks.remove(at);
            } else {
                picks[at].quantity = quantity;
            }
        }
    }

    fn summary(&self, ui: &mut Ui<'_>, filled: &[&Seat]) {
        let orders: Vec<Redemption> = filled.iter().flat_map(|seat| self.orders(&seat.key)).collect();
        let units: u32 = orders.iter().map(|order| order.quantity).sum();
        let stuck = filled.iter().filter(|seat| self.ready(seat).is_err()).count();
        ui.separator();
        ui.row().w_fill().px(8).gap(12).items_center().children(|ui| {
            ui.text(format_args!("{} 个账户 · {units} 张", filled.len())).text_sm().muted();
            if stuck > 0 && !self.running() {
                let color = ui.theme().danger;
                ui.text(format_args!("{stuck} 个还不能换")).text_sm().text_color(color);
            }
            ui.spacer();
            ui.text(format_args!("合计 {} 枚", sticker_cost(&orders))).font_semibold();
        });
    }

    /// 这次或上次兑换,每个账号的结果。
    fn results(&mut self, ui: &mut Ui<'_>) {
        let Some(task) = &self.task else { return };
        let mut close = false;
        ui.row().w_fill().pt(8).gap(6).items_center().children(|ui| {
            ui.heading(if task.running { "正在兑换" } else { "兑换结果" });
            ui.spacer();
            close = !task.running && ui.button("收起").small().ghost().clicked();
        });
        let danger = ui.theme().danger;
        ui.scroll().w_fill().max_h(280).children(|ui| {
            for (at, account) in task.accounts.iter().enumerate() {
                ui.key(at, |ui| {
                    line(ui).children(|ui| {
                        ui.text(&account.name).truncate().w_fill();
                        let text = format!("换到 {}/{} 张 · 花了 {} 枚", account.done, account.wanted, account.spent);
                        ui.text(text).text_sm().muted();
                        ui.row().w(64).justify_end().children(|ui| badge(ui, account.stage));
                    });
                    if !account.error.is_empty() {
                        ui.row().w_fill().px(8).pb(8).children(|ui| {
                            ui.text(&account.error).text_sm().text_color(danger).w_fill();
                        });
                    }
                });
            }
        });
        if close {
            self.task = None;
        }
    }

    /// 兑换记录,新的在前。
    fn history(&self, ui: &mut Ui<'_>) {
        let needle = self.search.trim().to_lowercase();
        let hit = |one: &&RedemptionRecord| {
            one.name.to_lowercase().contains(&needle) || one.sticker_name.to_lowercase().contains(&needle)
        };
        let found: Vec<&RedemptionRecord> = self.records.iter().filter(hit).collect();
        if found.is_empty() {
            ui.text(if self.records.is_empty() { "还没有兑换记录" } else { "没有匹配的记录" }).muted();
            return;
        }
        let columns = [
            TableColumn::new("时间").w(96),
            TableColumn::new("账号").w(100),
            TableColumn::new("贴纸").w_fill(),
            TableColumn::new("张数").w(36),
            TableColumn::new("花费(枚)").w(62),
            TableColumn::new("结果").w(60),
        ];
        ui.table(&columns, found.len()).row_height(48).h_fill().show(|line, at| {
            let one = found[at];
            let time = DateTime::from_timestamp(one.at, 0).map(|at| at.with_timezone(&Local));
            line.text(time.map(|at| at.format("%m-%d %H:%M:%S").to_string()).unwrap_or_default()).muted();
            line.text(&one.name).truncate();
            line.cell(|ui| {
                ui.column().w_fill().children(|ui| {
                    ui.text(&one.sticker_name).truncate().w_fill().tooltip(&one.sticker_name);
                    ui.text(&one.note).text_sm().muted().truncate().w_fill().tooltip(&one.note);
                });
            });
            line.text(one.quantity);
            // 没换的没花代币
            if one.outcome == Outcome::Failed {
                line.text("—").muted();
            } else {
                line.text(one.cost);
            }
            line.cell(|ui| match one.outcome {
                Outcome::Done => drop(ui.badge("成功").success()),
                Outcome::Unsure => drop(ui.badge("待核实").warning()),
                Outcome::Checked => drop(ui.badge("已核实")),
                Outcome::Failed => drop(ui.badge("没换").danger()),
            });
        });
    }
}

#[cfg(test)]
impl super::PurchasePage {
    pub fn put_major_sample(&mut self, key: &str) {
        let tokens = Tokens { balance: Some(350), unused: [(5, 300), (6, 100)].into() };
        self.major.tokens.insert(key.to_owned(), tokens);
        let price = |id: u32| StickerPrice {
            id,
            name: format!("印花 | 队伍{}（全息）| 2026年新加坡锦标赛", char::from(b'A' + (id % 26) as u8)),
            price: 20 + id * 7 % 50,
            regular: if id % 3 == 0 { 100 } else { 20 },
        };
        self.major.prices = Prices::new((1..80).map(price).collect());
    }

    /// 选上这些账号,每个的购物车放两种贴纸;第二个账号代币不够。
    pub fn put_major_cart(&mut self, keys: &[String]) {
        self.selected = keys.to_vec();
        for (at, key) in keys.iter().enumerate() {
            let balance = Some(if at == 1 { 30 } else { 350 });
            self.major.tokens.insert(key.clone(), Tokens { balance, ..Tokens::default() });
            let picks = self.major.prices.stickers[..2].iter().map(|one| Pick {
                sticker: one.id,
                name: one.name.clone(),
                quantity: 2,
            });
            self.major.carts.insert(key.clone(), picks.collect());
        }
        self.major.expanded.extend(keys.first().cloned());
    }

    pub fn major_units(&self) -> u32 {
        self.major.carts.values().flatten().map(|pick| pick.quantity).sum()
    }

    /// 确认框里要换的账号数。
    pub fn redeeming(&self) -> Option<usize> {
        self.major.submitting.as_ref().map(|(carts, _)| carts.len())
    }

    pub fn swaps(&self) -> Option<&SwapTask> {
        self.major.task.as_ref()
    }

    pub fn unsure_swaps(&self) -> usize {
        self.major.unsure.len()
    }

    pub fn show_redemptions(&mut self) -> &[RedemptionRecord] {
        self.major.view = View::Records;
        &self.major.records
    }

    pub fn activating(&self) -> bool {
        self.major.pending.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirmation_lists_stickers_accounts_and_the_skipped() {
        let order = |name: &str, quantity, price| Redemption { sticker: 77, name: name.into(), quantity, price };
        let cart = |name: &str| StickerCart { name: name.into(), orders: vec![order("甲", 2, 5), order("乙", 1, 8)] };
        let text = spell(&[cart("a"), cart("b")], &[50, 18], &[("c".into(), "代币不够，差 3 枚".into())]);
        for part in [
            "2 个账号一共换 6 张，花 36 枚",
            "· 甲，每张 5 枚 ×4",
            "· a：3 张，18 枚，换完剩 32 枚",
            "· c：代币不够，差 3 枚",
        ] {
            assert!(text.contains(part), "{text}");
        }
        assert!(!text.contains("77"), "编号不显示");
        let many = listed((0..9).map(|at| at.to_string()).collect(), "种");
        assert!(many.ends_with("· 5\n· …一共 9 种"), "{many}");
    }
}
