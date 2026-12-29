//! 悠悠发货:绑了 token 的账号(开关、状态、统计),和还没绑到账号的 token。布局照网页版。

mod token;

use std::collections::BTreeSet;
use std::time::Duration;

use chrono::Local;
use cpui::{IconName, Style, Ui};

use super::{Cx, footer, icon_button, natural};
use crate::core::uu::{Account, INTERVAL_MAX, INTERVAL_MIN, Job, JobView, Loose, Outcome, UuEvent, View};
use crate::core::{Row, Status};
use crate::log::Level;
use token::TokenForm;

/// 窗口比这窄时在线状态写到名字下面,统计放到展开里
const NARROW: f32 = 1200.0;
const HEAD: f32 = 36.0;
const ROW: f32 = 48.0;

enum Act {
    Set(String, Job, bool),
    LogIn(String),
    List(String),
    /// 账号键、账号名
    RemoveAccount(String, String),
    RemoveToken(String),
}

#[derive(Default)]
pub struct UuPage {
    view: View,
    /// 数据可能变了,下次画之前重新读
    stale: bool,
    entered: bool,
    /// 轮询间隔输入框,分钟
    minutes: f64,
    open: BTreeSet<String>,
    form: TokenForm,
    removing: (String, String),
    /// 上次画出来所有行一共多高
    tall: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tone {
    Plain,
    Good,
    Warn,
    Bad,
}

fn badge(ui: &mut Ui<'_>, text: &str, tone: Tone, tip: &str) {
    let badge = ui.badge(text);
    let badge = match tone {
        Tone::Plain => badge,
        Tone::Good => badge.success(),
        Tone::Warn => badge.warning(),
        Tone::Bad => badge.danger(),
    };
    if !tip.is_empty() {
        badge.tooltip(tip);
    }
}

fn interval_text(interval: Duration) -> String {
    let seconds = interval.as_secs();
    if seconds < 60 {
        format!("{seconds} 秒")
    } else if seconds.is_multiple_of(60) {
        format!("{} 分钟", seconds / 60)
    } else {
        format!("{:.1} 分钟", seconds as f64 / 60.0)
    }
}

/// 在线但缺网页登录或 maFile 也发不了货,一起提示。
fn online_hint(row: Option<&Row>, status: &Status, web: bool) -> (&'static str, Tone, &'static str) {
    let Some(row) = row else {
        return ("没有此账号", Tone::Plain, "「账户管理」里没有这个账号");
    };
    match status {
        Status::Online if !web => ("在线·缺网页登录", Tone::Warn, "Steam 网页登录还没好，暂时发不了货"),
        Status::Online if !row.can_confirm => {
            ("在线·缺 maFile", Tone::Warn, "没有导入 maFile（identity_secret），不能确认发货")
        }
        Status::Online => ("在线", Tone::Good, ""),
        status if status.is_active() => (status.label(), Tone::Warn, ""),
        _ => ("离线", Tone::Bad, "Steam 账号不在线，发不了货"),
    }
}

/// 没绑到账号的 token 为什么用不了:标签和说明。
fn loose_hint(token: &Loose, rows: &[Row], accounts: &[Account]) -> (&'static str, String) {
    if token.steam_id.is_empty() {
        return ("未匹配", "这个 Token 在悠悠那边没绑定 Steam 账号，不能发货".to_owned());
    }
    let Some(row) = rows.iter().find(|row| row.steam_id == token.steam_id) else {
        let text = format!("它绑定的 SteamID {} 不在「账户管理」里，先添加并登录一次那个账号", token.steam_id);
        return ("未匹配", text);
    };
    if accounts.iter().any(|account| account.key == row.key) {
        let text = format!("账号 {} 已经绑了另一个 Token。要换用这个，先删掉那个账号的 Token", row.name);
        return ("账号已绑定", text);
    }
    if token.error.is_empty() {
        ("待绑定", format!("对应账号 {}，正在绑定", row.name))
    } else {
        ("绑定失败", format!("对应账号 {}，没绑上：{}（点刷新再试）", row.name, token.error))
    }
}

fn stats_text(account: &Account) -> String {
    let (cs2, tf2, counts) = (account.job(Job::Cs2), account.job(Job::Tf2), account.counts);
    let mut text = format!(
        "CS2发货 {} · TF2发货 {} · 失败 {} · 上架 {}",
        cs2.delivered,
        tf2.delivered,
        cs2.failed + tf2.failed,
        counts.listed
    );
    for (label, count) in
        [("改价", counts.repriced), ("上架失败", counts.failed), ("跳过", counts.skipped), ("无磨损", counts.no_wear)]
    {
        if count > 0 {
            text.push_str(&format!(" · {label} {count}"));
        }
    }
    if let Some(last) = cs2.last.max(tf2.last) {
        text.push_str(&format!(" · {}", last.format("%H:%M:%S")));
    }
    text
}

/// 各列的宽度;名字和统计两列分剩下的。
struct Widths {
    online: f32,
    switch: f32,
    actions: f32,
    narrow: bool,
}

impl Widths {
    fn of(window: f32) -> Self {
        let narrow = window < NARROW;
        Self {
            online: 116.0,
            switch: if narrow { 72.0 } else { 104.0 },
            actions: if narrow { 152.0 } else { 172.0 },
            narrow,
        }
    }
}

impl UuPage {
    pub fn handle(&mut self, event: UuEvent, cx: &mut Cx<'_>) {
        self.stale = true;
        self.form.handle(event, cx);
    }

    /// 账号变了:可能有 token 能绑了。
    pub fn changed(&mut self, cx: &mut Cx<'_>) {
        if self.entered {
            cx.core.match_uu(false);
        }
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        if !self.entered || self.stale {
            self.view = cx.core.uu();
            self.view.accounts.sort_by(|a, b| natural(&a.key, &b.key));
            self.stale = false;
        }
        if !self.entered {
            self.entered = true;
            self.minutes = minutes(self.view.interval);
            cx.core.match_uu(false);
        }
        let mut act = None;
        ui.column().fill().p(24).gap(14).children(|ui| {
            self.header(ui, cx);
            if self.view.accounts.is_empty() && self.view.loose.is_empty() {
                ui.empty("还没有悠悠 Token")
                    .icon(IconName::Truck)
                    .description("点右上角「获取 Token」。拿到后按它绑定的 SteamID 自动找「账户管理」里的账号。")
                    .children(|_| {});
                return;
            }
            self.offline(ui, cx);
            let widths = Widths::of(ui.window_size().0);
            // 有几行就多高,放不下才滚动;3 是边框和表头下面的线
            let frame = ui.container(Style::column().w_fill().h_fill().max_h(HEAD + self.tall + 3.0));
            frame.bg_surface().bordered().rounded_lg().overflow_hidden().children(|ui| {
                head(ui, &widths);
                ui.separator();
                ui.scroll().fill().children(|ui| {
                    let (_, rows) = ui.column().w_fill().children_with_response(|ui| {
                        let mut first = true;
                        for account in &self.view.accounts {
                            if !std::mem::take(&mut first) {
                                ui.separator();
                            }
                            ui.key(&account.key, |ui| account_row(ui, cx, account, &widths, &mut self.open, &mut act));
                        }
                        for token in &self.view.loose {
                            if !std::mem::take(&mut first) {
                                ui.separator();
                            }
                            ui.key(&token.id, |ui| loose_row(ui, cx, token, &self.view.accounts, &widths, &mut act));
                        }
                    });
                    let tall = rows.rect().h;
                    if (tall - self.tall).abs() > 0.5 {
                        self.tall = tall;
                        ui.request_repaint_after(Duration::ZERO);
                    }
                });
            });
            footer(ui, "软件开着才会自动发货和上架。网页版的自动发货要关掉，两边别同时开");
        });
        self.form.show(ui, cx);
        self.dialogs(ui, cx);
        if let Some(act) = act {
            self.act(ui, cx, act);
        }
    }

    fn header(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let accounts = &self.view.accounts;
        let online = accounts.iter().filter(|account| *cx.status(&account.key) == Status::Online).count();
        let delivered: u32 = accounts.iter().flat_map(|account| &account.jobs).map(|job| job.delivered).sum();
        let count = accounts.len();
        let text = format!(
            "已绑定 {count}　在线 {online} / {count}　这次发货 {delivered}　轮询 {}",
            interval_text(self.view.interval)
        );
        let narrow = ui.window_size().0 < 1100.0;
        ui.row().w_fill().gap(8).items_end().children(|ui| {
            ui.column().gap(2).children(|ui| {
                ui.title("UU发货");
                ui.text(text).text_sm().muted();
            });
            ui.spacer();
            if !narrow {
                self.interval(ui, cx);
            }
            if ui.button("刷新").icon(IconName::Refresh).outline().clicked() {
                self.stale = true;
                cx.core.match_uu(true);
            }
            if ui.button("获取 Token").icon(IconName::Plus).primary().clicked() {
                self.form.open(ui, cx);
            }
        });
        if narrow {
            self.interval(ui, cx);
        }
    }

    /// 开着自动发货却没登录的账号:每次打开软件都要自己登录,忘了就不会发货。
    fn offline(&self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let names: Vec<String> = self
            .view
            .accounts
            .iter()
            .filter(|account| account.job(Job::Cs2).on || account.job(Job::Tf2).on)
            .filter(|account| !cx.status(&account.key).is_active())
            .filter(|account| cx.data.rows.iter().any(|row| row.key == account.key))
            .map(|account| account.name.clone())
            .collect();
        if names.is_empty() {
            return;
        }
        let theme = ui.theme();
        let color = theme.warning;
        let card = ui.row().w_fill().px(12).py(8).gap(10).items_center().rounded_md().bg(color.alpha(0.12));
        card.border(1, color.alpha(0.4)).children(|ui| {
            ui.icon(IconName::Warning).text_color(color);
            let text = format!("{} 个账号开着自动发货但没登录，登录后才会发货", names.len());
            ui.text(text).truncate().w_fill().tooltip(names.join("、"));
            if ui.button("登录这些账号").small().outline().clicked() {
                cx.core.log_in(names);
            }
        });
    }

    fn interval(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        ui.row().gap(8).items_center().children(|ui| {
            ui.text("轮询间隔").text_sm().muted();
            let range = minutes(INTERVAL_MIN)..=minutes(INTERVAL_MAX);
            ui.number_input(&mut self.minutes, range).step(1.0).decimals(1).no_steppers().small().w(64);
            ui.text("分钟").text_sm().muted();
            if ui.button("保存").small().outline().clicked() {
                match cx.core.set_uu_interval(Duration::from_secs_f64(self.minutes.max(0.0) * 60.0)) {
                    Ok(interval) => {
                        self.minutes = minutes(interval);
                        self.stale = true;
                        cx.done(ui, format!("悠悠轮询间隔已设为 {}", interval_text(interval)));
                    }
                    Err(error) => cx.failed(ui, format!("没存上：{error}")),
                }
            }
        });
    }

    fn dialogs(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let (id, name) = &self.removing;
        let dialog = ui
            .alert_dialog("uu-remove-account", format_args!("删除 {name} 的悠悠 Token？"))
            .description("自动发货和上架会停下。以后要用得重新获取 Token。");
        if dialog.confirm("删除").cancel("取消").danger().confirmed() {
            match cx.core.remove_uu_account(id) {
                Ok(()) => cx.done(ui, format!("{name}：悠悠 Token 已删除")),
                Err(error) => cx.failed(ui, format!("没删掉：{error}")),
            }
            self.stale = true;
        }
        let dialog = ui
            .alert_dialog("uu-remove-token", "删除这个悠悠 Token？")
            .description("它还没绑到账号，删掉不影响别的账号。");
        if dialog.confirm("删除").cancel("取消").danger().confirmed() {
            match cx.core.remove_uu_token(id) {
                Ok(()) => cx.done(ui, "悠悠 Token 已删除"),
                Err(error) => cx.failed(ui, format!("没删掉：{error}")),
            }
            self.stale = true;
        }
    }

    fn act(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, act: Act) {
        self.stale = true;
        match act {
            Act::Set(key, job, on) => {
                if let Err(error) = cx.core.set_uu_job(&key, job, on) {
                    cx.failed(ui, format!("没改成：{error}"));
                }
            }
            Act::LogIn(name) => cx.core.log_in(vec![name]),
            Act::List(key) => cx.core.list_now(&key),
            Act::RemoveAccount(key, name) => {
                self.removing = (key, name);
                ui.open_dialog("uu-remove-account");
            }
            Act::RemoveToken(id) => {
                self.removing = (id, String::new());
                ui.open_dialog("uu-remove-token");
            }
        }
    }

    /// 编一些数据来看样子。
    #[cfg(test)]
    pub fn put_sample(&mut self) {
        use crate::core::uu::{ListCounts, Record};
        let job = |on, running, error: &str, delivered| JobView {
            on,
            running,
            error: error.into(),
            last: Some(Local::now()),
            delivered,
            failed: 1,
        };
        let account = |name: &str, jobs| Account {
            key: name.into(),
            name: name.into(),
            nickname: "悠悠卖家".into(),
            user_id: "1".into(),
            expires: Some(Local::now()),
            jobs,
            counts: ListCounts { listed: 12, repriced: 3, ..ListCounts::default() },
            ..Account::default()
        };
        let mut first = account(
            "demo_user01",
            [job(true, true, "", 7), job(false, false, "", 0), job(true, false, "悠悠登录已失效，请重新获取 Token", 0)],
        );
        let record = |outcome, reason: &str| Record {
            at: Local::now(),
            order: "202612270001".into(),
            item: "AK-47 | 红线（久经沙场）".into(),
            outcome,
            reason: reason.into(),
        };
        first.records =
            [record(Outcome::Done, ""), record(Outcome::Failed, "报价和订单对不上，没有接受：报价现在过期了")].into();
        first.logs = [
            (Local::now(), Level::Success, "CS2发货：订单 202612270001「AK-47 | 红线」发货成功".into()),
            (Local::now(), Level::Info, "CS2发货：有 1 笔报价要确认，开始发货".into()),
        ]
        .into();
        self.open.insert(first.key.clone());
        let loose = Loose { id: "9".into(), user_id: "9".into(), nickname: "另一个".into(), ..Loose::default() };
        self.view = View {
            accounts: vec![first, account("demo_user02", Default::default()), account("gone", Default::default())],
            loose: vec![loose],
            interval: Duration::from_secs(300),
        };
        (self.entered, self.minutes) = (true, 5.0);
    }
}

fn minutes(interval: Duration) -> f64 {
    (interval.as_secs_f64() / 6.0).round() / 10.0
}

fn head(ui: &mut Ui<'_>, widths: &Widths) {
    let label = |ui: &mut Ui<'_>, text: &str, width: f32| drop(ui.text(text).text_sm().muted().w(width));
    ui.row().w_fill().h(HEAD).px(12).gap(8).items_center().children(|ui| {
        ui.column().w(24).children(|_| {});
        ui.text("账号").text_sm().muted().w_fill();
        if !widths.narrow {
            label(ui, "在线", widths.online);
        }
        for text in ["CS2发货", "TF2发货", "自动上架"] {
            label(ui, text, widths.switch);
        }
        if !widths.narrow {
            ui.text("统计").text_sm().muted().w_fill();
        }
        label(ui, "操作", widths.actions);
    });
}

fn account_row(
    ui: &mut Ui<'_>,
    cx: &Cx<'_>,
    account: &Account,
    widths: &Widths,
    open: &mut BTreeSet<String>,
    act: &mut Option<Act>,
) {
    let row = cx.data.rows.iter().find(|row| row.key == account.key);
    let status = cx.status(&account.key);
    let opened = open.contains(&account.key);
    let (text, tone, tip) = online_hint(row, status, cx.core.has_web(&account.key));
    ui.row().w_fill().h(ROW).px(12).gap(8).items_center().children(|ui| {
        ui.column().w(24).children(|ui| {
            let (icon, tip) =
                if opened { (IconName::ChevronDown, "收起") } else { (IconName::ChevronRight, "展开") };
            if icon_button(ui, icon, tip, true) {
                if opened {
                    open.remove(&account.key)
                } else {
                    open.insert(account.key.clone())
                };
            }
        });
        ui.column().w_fill().children(|ui| {
            ui.text(&account.name).font_medium().truncate().tooltip(&account.name);
            ui.row().gap(6).items_center().children(|ui| {
                if widths.narrow {
                    badge(ui, text, tone, tip);
                } else {
                    seller(ui, account);
                }
            });
        });
        if !widths.narrow {
            ui.row().w(widths.online).children(|ui| badge(ui, text, tone, tip));
        }
        for job in [Job::Cs2, Job::Tf2, Job::List] {
            let view = account.job(job);
            ui.row().w(widths.switch).gap(6).items_center().children(|ui| {
                let mut on = view.on;
                if ui.switch(&mut on, "").aria_label(job.label()).changed() {
                    *act = Some(Act::Set(account.key.clone(), job, on));
                }
                if widths.narrow {
                    // 放不下字,用图标
                    job_icon(ui, view);
                } else if view.running {
                    badge(ui, if job == Job::List { "上架中" } else { "发货中" }, Tone::Warn, "");
                } else if !view.error.is_empty() {
                    badge(ui, "错误", Tone::Bad, &view.error);
                }
            });
        }
        if !widths.narrow {
            let stats = stats_text(account);
            ui.text(&stats).text_sm().muted().truncate().w_fill().tooltip(&stats);
        }
        ui.row().w(widths.actions).gap(6).items_center().children(|ui| {
            if row.is_some() && !status.is_active() && ui.button("登录").small().primary().clicked() {
                *act = Some(Act::LogIn(account.name.clone()));
            }
            let busy = account.job(Job::List).running;
            if ui.button("立即上架").small().outline().loading(busy).clicked() && !busy {
                *act = Some(Act::List(account.key.clone()));
            }
            ui.spacer();
            if icon_button(ui, IconName::Trash, "删除 Token", true) {
                *act = Some(Act::RemoveAccount(account.key.clone(), account.name.clone()));
            }
        });
    });
    if opened {
        details(ui, account, widths.narrow);
    }
}

/// 悠悠昵称,token 过期了标出来。
fn seller(ui: &mut Ui<'_>, account: &Account) {
    let nickname = if account.nickname.is_empty() { "（无昵称）" } else { &account.nickname };
    let text = ui.text(format_args!("悠悠：{nickname}")).text_sm().muted().truncate();
    if let Some(expires) = account.expires {
        text.tooltip(format_args!("Token 有效期到 {}", expires.format("%Y-%m-%d %H:%M")));
        if expires < Local::now() {
            badge(ui, "已过期", Tone::Bad, "重新获取 Token");
        }
    }
}

fn job_icon(ui: &mut Ui<'_>, job: &JobView) {
    let theme = ui.theme();
    let (icon, color, tip) = match () {
        () if job.running => (IconName::Clock, theme.warning, "正在做"),
        () if !job.error.is_empty() => (IconName::Warning, theme.danger, job.error.as_str()),
        () => return,
    };
    let (_, response) = ui.row().children_with_response(|ui| drop(ui.icon(icon).text_color(color)));
    ui.tooltip(&response, tip);
}

/// 展开的部分:错误、最近发货、最近日志。
fn details(ui: &mut Ui<'_>, account: &Account, narrow: bool) {
    let theme = ui.theme();
    ui.column().w_fill().pl(44).pr(12).pb(12).gap(8).children(|ui| {
        ui.flow().w_fill().gap(12).items_center().children(|ui| {
            if narrow {
                seller(ui, account);
            }
            ui.text(stats_text(account)).text_sm().muted();
        });
        for job in Job::ALL {
            let error = &account.job(job).error;
            if !error.is_empty() {
                ui.text(format_args!("{}：{error}", job.label())).text_sm().text_color(theme.danger);
            }
        }
        ui.row().w_fill().gap(24).items_start().children(|ui| {
            ui.column().w_fill().gap(4).children(|ui| {
                ui.text("最近发货").text_sm().font_semibold();
                if account.records.is_empty() {
                    ui.text("暂无").text_sm().muted();
                }
                for record in &account.records {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.text(record.at.format("%H:%M:%S")).text_sm().muted();
                        let (label, tone) = match record.outcome {
                            Outcome::Done => ("成功", Tone::Good),
                            Outcome::Failed => ("失败", Tone::Bad),
                            Outcome::Skipped => ("跳过", Tone::Plain),
                        };
                        badge(ui, label, tone, "");
                        let item = if record.item.is_empty() { &record.order } else { &record.item };
                        let text =
                            if record.reason.is_empty() { item.clone() } else { format!("{item}：{}", record.reason) };
                        ui.text(text).text_sm().w_fill();
                    });
                }
            });
            ui.column().w_fill().gap(4).children(|ui| {
                ui.text("最近日志").text_sm().font_semibold();
                if account.logs.is_empty() {
                    ui.text("暂无").text_sm().muted();
                }
                for (at, level, text) in &account.logs {
                    let color = match level {
                        Level::Info => theme.foreground,
                        Level::Success => theme.success,
                        Level::Warn => theme.warning,
                        Level::Error => theme.danger,
                    };
                    ui.text(format_args!("{} {text}", at.format("%H:%M:%S"))).text_sm().text_color(color).w_fill();
                }
            });
        });
    });
}

fn loose_row(
    ui: &mut Ui<'_>,
    cx: &Cx<'_>,
    token: &Loose,
    accounts: &[Account],
    widths: &Widths,
    act: &mut Option<Act>,
) {
    let (tag, hint) = loose_hint(token, &cx.data.rows, accounts);
    ui.row().w_fill().h(ROW).px(12).gap(8).items_center().children(|ui| {
        ui.column().w(24).children(|_| {});
        let name = [&token.nickname, &token.user_id].into_iter().find(|name| !name.is_empty());
        ui.column().w(if widths.narrow { 110 } else { 170 }).children(|ui| {
            ui.text(name.map_or("（无昵称）", String::as_str)).truncate();
            ui.text("悠悠 Token").text_sm().muted();
        });
        ui.row().w(80).children(|ui| badge(ui, tag, Tone::Plain, ""));
        ui.text(&hint).text_sm().muted().truncate().w_fill().tooltip(&hint);
        if icon_button(ui, IconName::Trash, "删除 Token", true) {
            *act = Some(Act::RemoveToken(token.id.clone()));
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_say_why_it_cannot_deliver() {
        let row = Row { key: "a".into(), name: "A".into(), steam_id: "765".into(), ..Row::default() };
        assert_eq!(online_hint(None, &Status::Online, true).0, "没有此账号");
        assert_eq!(online_hint(Some(&row), &Status::Offline, true).0, "离线");
        assert_eq!(online_hint(Some(&row), &Status::Online, false).0, "在线·缺网页登录");
        assert_eq!(online_hint(Some(&row), &Status::Online, true).0, "在线·缺 maFile");
        let ready = Row { can_confirm: true, ..row.clone() };
        assert_eq!(online_hint(Some(&ready), &Status::Online, true).1, Tone::Good);

        let rows = [row];
        let token =
            |steam_id: &str, error: &str| Loose { steam_id: steam_id.into(), error: error.into(), ..Loose::default() };
        let held = [Account { key: "a".into(), ..Account::default() }];
        for (token, accounts, tag) in [
            (token("", ""), &[][..], "未匹配"),
            (token("999", ""), &[], "未匹配"),
            (token("765", ""), &held, "账号已绑定"),
            (token("765", "登录过期"), &[], "绑定失败"),
            (token("765", ""), &[], "待绑定"),
        ] {
            assert_eq!(loose_hint(&token, &rows, accounts).0, tag);
        }
    }

    #[test]
    fn intervals_read_well() {
        for (seconds, text) in [(300, "5 分钟"), (90, "1.5 分钟"), (30, "30 秒")] {
            assert_eq!(interval_text(Duration::from_secs(seconds)), text);
        }
        assert!((minutes(Duration::from_secs(90)) - 1.5).abs() < 1e-9);
    }
}
