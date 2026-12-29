//! CS2 Major 代币:各在线账号的余额、激活买来的代币、查贴纸价格、用代币换贴纸。

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Local};
use cpui::{Side, Sort, TableColumn, Ui};
use steam::gc::Game;
use steam::shop::major::{MAX_REDEEM, NAME, Redemption, StickerPrice, Tokens};
use store::{Outcome, RedemptionRecord, UnsurePayment, account_key};

use super::{ROW, Seat, head, line, list_height};
use crate::core::Gc;
use crate::core::purchase::PurchaseEvent;
use crate::log::Level;
use crate::pages::Cx;

pub const SHEET: &str = "major";
const CONFIRM: &str = "activate-tokens";
const REDEEM: &str = "redeem-sticker";

/// 要激活的一份代币。
struct Activation {
    key: String,
    name: String,
    item: u64,
    amount: u32,
}

/// 确认框里要换的贴纸。
struct Choice {
    /// 换到哪个账号的键;没选是空的
    key: String,
    sticker: StickerPrice,
    quantity: u32,
}

/// 窗口下半边看什么。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum View {
    #[default]
    Prices,
    Records,
}

#[derive(Default)]
pub struct MajorSheet {
    view: View,
    tokens: HashMap<String, Tokens>,
    /// 正在读取、激活或查价格的账号
    busy: HashSet<String>,
    error: String,
    prices: Vec<StickerPrice>,
    priced_at: Option<DateTime<Local>>,
    loading_prices: bool,
    search: String,
    sort: Option<Sort>,
    pending: Option<Activation>,
    choice: Option<Choice>,
    /// 发出去了、还没核实的兑换
    unsure: Vec<UnsurePayment>,
    /// 换过的,新的在前
    records: Vec<RedemptionRecord>,
}

impl MajorSheet {
    /// 读出兑换记录,和上次关软件前没核实的兑换。
    pub fn restore(&mut self, cx: &mut Cx<'_>) {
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
            PurchaseEvent::Redeemed(key, order, result) => {
                self.busy.remove(&key);
                let name = name(&key);
                let what = format!("{} 张「{}」", order.quantity, order.name);
                match result {
                    Ok(done) if done.confirmed => {
                        let left = done.balance.unwrap_or(0);
                        let text = format!("{name}：换到 {what}，花了 {} 枚，还剩 {left} 枚", order.cost());
                        cx.log.push(Level::Success, text);
                    }
                    Ok(_) => {
                        let text = "兑换请求已发出，但没等到完整结果。先核实，不要重复兑换";
                        problem = Some((Level::Warn, format!("{name}：{what}：{text}")));
                    }
                    Err(error) => problem = Some((Level::Error, format!("{name}：{what} 没换：{error}"))),
                }
                self.load_redemptions(cx);
            }
            PurchaseEvent::Stickers(key, result) => {
                self.busy.remove(&key);
                self.loading_prices = false;
                match result {
                    Ok((prices, missing)) => {
                        cx.log.push(Level::Success, format!("已查到 {} 种贴纸的代币价格", prices.len()));
                        (self.prices, self.priced_at) = (prices, Some(Local::now()));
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

    pub fn show(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat]) {
        let width = 760.0_f32.min(ui.window_size().0 - 60.0);
        ui.sheet(SHEET).title(format_args!("Major 代币 {NAME}")).side(Side::Right).size(width).children(|ui| {
            if !self.error.is_empty() && ui.alert(&self.error).danger().closable().closed() {
                self.error.clear();
            }
            self.unsure_list(ui, cx);
            ui.column().w_fill().children(|ui| self.accounts(ui, cx, seats));
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let records = match self.records.len() {
                    0 => "兑换记录".to_owned(),
                    count => format!("兑换记录 {count}"),
                };
                ui.tabs(&mut self.view, &[(View::Prices, "贴纸价格".to_owned()), (View::Records, records)]).line();
                if self.view == View::Prices
                    && let Some(at) = self.priced_at
                {
                    ui.text(at.format("%Y-%m-%d %H:%M:%S")).text_sm().muted();
                }
                ui.spacer();
                let hint =
                    if self.view == View::Prices { "搜索贴纸名称 / 编号" } else { "搜索账号 / 贴纸" };
                ui.text_input(&mut self.search).placeholder(hint).clearable().w(260);
            });
            match self.view {
                View::Prices => self.stickers(ui, seats),
                View::Records => self.history(ui),
            }
        });
        self.redeem_dialog(ui, cx, seats);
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

    /// 能换贴纸的账号:连着 CS2、读到了余额、没在忙、没有待核实的。键、名称、余额。
    fn redeemers(&self, seats: &[Seat]) -> Vec<(String, String, u32)> {
        let held = |key: &str| self.unsure.iter().any(|one| account_key(&one.name) == key);
        let ready = seats
            .iter()
            .filter(|seat| seat.gc == Gc::On(Game::Cs2) && !self.busy.contains(&seat.key) && !held(&seat.key));
        ready
            .filter_map(|seat| {
                let balance = self.tokens.get(&seat.key)?.balance?;
                Some((seat.key.clone(), seat.name.clone(), balance))
            })
            .collect()
    }

    /// 选账号和数量,也是确认框:点了「确认兑换」才换。
    fn redeem_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat]) {
        if self.choice.is_none() {
            return;
        }
        let ready = self.redeemers(seats);
        let Some(choice) = &mut self.choice else { return };
        if !ready.iter().any(|(key, ..)| *key == choice.key) {
            choice.key.clear();
        }
        let (mut go, mut cancel) = (false, false);
        let mut order = None;
        ui.dialog(REDEEM).title("用代币换贴纸").children(|ui| {
            ui.column().w(472).gap(12).children(|ui| {
                ui.text(&choice.sticker.name).w_fill();
                let mut options = vec![(String::new(), "请选择账号".to_owned())];
                options.extend(ready.iter().map(|(key, name, left)| (key.clone(), format!("{name}（{left} 枚）"))));
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("账号").muted().w(48);
                    ui.select(&mut choice.key, &options).w_fill();
                });
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.text("数量").muted().w(48);
                    ui.number_input(&mut choice.quantity, 1..=MAX_REDEEM).w(90);
                    ui.text(format_args!("每张 {} 枚", choice.sticker.price)).muted();
                });
                let StickerPrice { id, name, price, .. } = &choice.sticker;
                let made = Redemption { sticker: *id, name: name.clone(), quantity: choice.quantity, price: *price };
                let picked = ready.iter().find(|(key, ..)| *key == choice.key);
                let enough = picked.is_some_and(|(_, _, left)| *left >= made.cost());
                match picked {
                    Some((_, name, left)) if enough => {
                        let (cost, rest) = (made.cost(), left - made.cost());
                        ui.text(format_args!("{name} 换 {} 张，共花 {cost} 枚，换完剩 {rest} 枚。", made.quantity));
                    }
                    Some((_, _, left)) => {
                        ui.text(format_args!("代币不够：要 {} 枚，只有 {left} 枚。", made.cost()));
                    }
                    None if ready.is_empty() => {
                        ui.text("没有能换的账号：先点「读取」读到余额；有待核实的要先核实。");
                    }
                    None => drop(ui.text("选好账号再确认。").muted()),
                }
                ui.text("代币花掉退不回来。").text_sm().muted();
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.spacer();
                    cancel = ui.button("取消").outline().clicked();
                    go = ui.button("确认兑换").danger().disabled(!enough).clicked() && enough;
                });
                order = picked.map(|(key, name, _)| (key.clone(), name.clone(), made));
            });
        });
        if go && let Some((key, name, order)) = order {
            self.error.clear();
            self.busy.insert(key);
            cx.core.redeem_sticker(name, order);
        }
        if go || cancel {
            ui.close_dialog(REDEEM);
        }
        if go || cancel || ui.dialog_dismissed(REDEEM) {
            self.choice = None;
        }
    }

    fn accounts(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, seats: &[Seat]) {
        head(ui, &[("账号", 150.0), ("代币余额", 80.0), ("未激活", 0.0), ("操作", 170.0)]);
        if seats.is_empty() {
            ui.row().p(8).children(|ui| drop(ui.text("没有在线账号").muted()));
            return;
        }
        ui.list(seats.len()).row_height(ROW).h(list_height(seats.len(), 220.0)).show(|ui, at| {
            let seat = &seats[at];
            let busy = self.busy.contains(&seat.key);
            // 换了游戏或重新登录之后,旧的数不能当真
            let connected = seat.gc == Gc::On(Game::Cs2);
            let tokens = self.tokens.get(&seat.key).filter(|_| connected);
            line(ui).children(|ui| {
                ui.text(&seat.name).w(150).truncate();
                match tokens.and_then(|tokens| tokens.balance) {
                    Some(balance) => ui.text(balance).w(80),
                    None => ui.text("未读取").muted().w(80),
                };
                ui.row().w_fill().gap(4).items_center().overflow_hidden().children(|ui| {
                    let Some(tokens) = tokens.filter(|tokens| !tokens.unused.is_empty()) else {
                        ui.text("—").muted();
                        return;
                    };
                    for (item, amount) in &tokens.unused {
                        let clicked = ui.key(item, |ui| {
                            ui.button(format!("激活 {amount} 枚")).small().outline().disabled(busy).clicked()
                        });
                        if clicked {
                            let (key, name) = (seat.key.clone(), seat.name.clone());
                            self.pending = Some(Activation { key, name, item: *item, amount: *amount });
                            ui.open_dialog(CONFIRM);
                        }
                    }
                });
                ui.row().w(170).gap(4).children(|ui| {
                    let tip = "进 CS2 连上 GC，读代币余额";
                    if ui.button("读取").small().outline().loading(busy).tooltip(tip).clicked() && !busy {
                        self.error.clear();
                        self.busy.insert(seat.key.clone());
                        cx.core.load_tokens(seat.name.clone());
                    }
                    let ready = connected && !busy && !self.loading_prices;
                    if ui.button("查贴纸价格").small().outline().disabled(!ready).clicked() {
                        self.error.clear();
                        self.busy.insert(seat.key.clone());
                        self.loading_prices = true;
                        cx.core.load_sticker_prices(seat.name.clone());
                    }
                });
            });
        });
    }

    fn stickers(&mut self, ui: &mut Ui<'_>, seats: &[Seat]) {
        let needle = self.search.trim().to_lowercase();
        let hit =
            |one: &&StickerPrice| one.name.to_lowercase().contains(&needle) || one.id.to_string().contains(&needle);
        let mut found: Vec<&StickerPrice> = self.prices.iter().filter(hit).collect();
        if found.is_empty() {
            let text = match () {
                () if self.loading_prices => "正在查贴纸价格…",
                () if self.prices.is_empty() => "选一个连着 CS2 的账号，点「查贴纸价格」",
                () => "没有匹配的贴纸",
            };
            ui.text(text).muted();
            return;
        }
        if let Some(sort) = self.sort {
            found.sort_by(|a, b| match sort.column {
                2 => sort.order(a.price.cmp(&b.price)),
                _ => Ordering::Equal,
            });
        }
        let columns = [
            TableColumn::new("贴纸").w_fill(),
            TableColumn::new("编号").w(80),
            TableColumn::new("现价(枚)").w(100).sortable(),
            TableColumn::new("原价(枚)").w(100),
            TableColumn::new("").w(76),
        ];
        let mut wanted = None;
        ui.table(&columns, found.len()).row_height(36).h_fill().sort(&mut self.sort).show(|line, at| {
            let one = found[at];
            line.text(&one.name).truncate();
            line.text(one.id).muted();
            line.text(one.price);
            if one.regular > one.price {
                line.text(one.regular).muted();
            } else {
                line.text("—").muted();
            }
            if line.cell(|ui| ui.button("兑换").small().outline().clicked()) {
                wanted = Some(one.clone());
            }
        });
        if let Some(sticker) = wanted {
            // 只有一个账号能换时才替用户选好
            let key = match self.redeemers(seats).as_slice() {
                [(key, ..)] => key.clone(),
                _ => String::new(),
            };
            self.choice = Some(Choice { key, sticker, quantity: 1 });
            ui.open_dialog(REDEEM);
        }
    }

    /// 兑换记录,新的在前。
    fn history(&self, ui: &mut Ui<'_>) {
        let needle = self.search.trim().to_lowercase();
        let hit = |one: &&RedemptionRecord| {
            one.name.to_lowercase().contains(&needle)
                || one.sticker_name.to_lowercase().contains(&needle)
                || one.sticker.to_string().contains(&needle)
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
            name: format!("印花 | 队伍 {id}（全息）"),
            price: 20 + id * 7 % 50,
            regular: if id % 3 == 0 { 100 } else { 20 },
        };
        self.major.prices = (1..80).map(price).collect();
        self.major.priced_at = Some(Local::now());
    }

    pub fn redeeming(&self) -> Option<(&str, u32)> {
        self.major.choice.as_ref().map(|choice| (choice.key.as_str(), choice.sticker.id))
    }

    pub fn major_state(&self) -> (usize, usize, &str) {
        (self.major.busy.len(), self.major.unsure.len(), &self.major.error)
    }

    pub fn show_redemptions(&mut self) -> &[RedemptionRecord] {
        self.major.view = View::Records;
        &self.major.records
    }

    pub fn activating(&self) -> bool {
        self.major.pending.is_some()
    }
}
