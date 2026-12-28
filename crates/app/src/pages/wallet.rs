//! 充值码兑换:左边账户(账号----密码,可导入 maFile),右边充值码,按行 1:1 对应;下面是逐条结果。布局照网页版。
//! 输入框里的密码只在内存里,不存。运行日志里不写完整的充值码。

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use chrono::{DateTime, Local};
use cpui::{FileDialog, TableColumn, Ui};
use store::{UnsureCode, account_key, code_key};

use super::Cx;
use super::accounts::import_mafiles;
use super::buygame::THREADS;
use super::market::table_height;
use crate::core::wallet::{Job, State, WalletEvent};
use crate::log::Level;

/// 左边导航的宽度,含分隔线
const SIDEBAR: f32 = 209.0;
/// 一次最多兑换几条
const MAX: usize = 500;
/// 错位的行最多列几条
const LISTED: usize = 10;
const ROWS_SHOWN: usize = 10;
const MAFILES: &str = "wallet-mafiles";

#[derive(Debug, PartialEq)]
struct Pair {
    line: usize,
    name: String,
    password: String,
    code: String,
}

/// 两个输入框对出来的结果。
#[derive(Default)]
struct Parsed {
    pairs: Vec<Pair>,
    /// 不能兑的行号和原因;有一条就都不开始,免得把码兑到错的账号上
    issues: Vec<(usize, String)>,
    accounts: usize,
    codes: usize,
}

/// 严格按行号对,空行也占位;两边都空的行跳过。
fn parse(accounts: &str, codes: &str) -> Parsed {
    let mut parsed = Parsed::default();
    let mut used: HashMap<String, usize> = HashMap::new();
    let (mut accounts, mut codes) = (accounts.lines(), codes.lines());
    for line in 1.. {
        let (account, code) = match (accounts.next(), codes.next()) {
            (None, None) => break,
            (account, code) => (account.unwrap_or_default().trim(), code.unwrap_or_default().trim()),
        };
        parsed.accounts += usize::from(!account.is_empty());
        parsed.codes += usize::from(!code.is_empty());
        let (name, password) = account.split_once("----").unwrap_or((account, ""));
        let mut issue = |reason: String| parsed.issues.push((line, reason));
        match (account.is_empty(), code.is_empty()) {
            (true, true) => {}
            (false, true) => issue("左侧有账户，右侧缺少对应充值码".to_owned()),
            (true, false) => issue("右侧有充值码，左侧缺少对应账户".to_owned()),
            (false, false) if name.trim().is_empty() => issue("账户名为空".to_owned()),
            (false, false) => {
                if let Some(first) = used.insert(code_key(code), line) {
                    issue(format!("充值码和第 {first} 行重复"));
                    continue;
                }
                parsed.pairs.push(Pair {
                    line,
                    name: name.trim().to_owned(),
                    password: password.to_owned(),
                    code: code.to_owned(),
                });
            }
        }
    }
    parsed
}

/// 表里的充值码只露头尾。
fn mask(code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    if chars.len() <= 8 {
        return code.to_owned();
    }
    let part = |range: &[char]| range.iter().collect::<String>();
    format!("{}…{}", part(&chars[..5]), part(&chars[chars.len() - 4..]))
}

/// 日志里怎么称呼一个码:只写行号和尾号,太短的不写尾号。
fn called(line: usize, code: &str) -> String {
    let chars: Vec<char> = code.chars().collect();
    match chars.len() {
        0..=8 => format!("第 {line} 行的充值码"),
        count => format!("第 {line} 行的充值码（尾号 {}）", chars[count - 4..].iter().collect::<String>()),
    }
}

/// 导入 maFile 的账号补进账户框,已有的不重复加。
fn merge(text: &str, fresh: &[(String, String)]) -> String {
    let mut lines: Vec<String> = text.lines().filter(|line| !line.trim().is_empty()).map(str::to_owned).collect();
    let name_of = |line: &str| account_key(line.split("----").next().unwrap_or_default());
    let mut seen: HashSet<String> = lines.iter().map(|line| name_of(line)).collect();
    for (name, password) in fresh {
        if seen.insert(account_key(name)) {
            lines.push(format!("{name}----{password}"));
        }
    }
    lines.join("\n")
}

struct Line {
    pair: Pair,
    state: State,
}

impl Line {
    fn detail(&self) -> String {
        match &self.state {
            State::Queued => "排队中…".to_owned(),
            State::Running(step) => format!("{step}…"),
            State::Done(balance) if balance.is_empty() => "兑换成功".to_owned(),
            State::Done(balance) => format!("兑换成功，余额 {balance}"),
            State::Failed(reason) => reason.clone(),
            State::Unsure(reason) => format!("已提交，可能已经兑换（{reason}）"),
        }
    }
}

pub struct WalletPage {
    /// 侧边栏收起后多出来的宽度
    pub gained: f32,
    accounts: String,
    codes: String,
    threads: usize,
    lines: Vec<Line>,
    /// 没开始的原因
    problem: String,
    /// 提交了、没等到结果的
    holds: Vec<UnsureCode>,
}

impl Default for WalletPage {
    fn default() -> Self {
        Self {
            gained: 0.0,
            accounts: String::new(),
            codes: String::new(),
            threads: 3,
            lines: Vec::new(),
            problem: String::new(),
            holds: Vec::new(),
        }
    }
}

impl WalletPage {
    /// 读出上次关软件前没核实的充值码。
    pub fn restore(&mut self, cx: &mut Cx<'_>) {
        match cx.core.unsure_codes() {
            Ok(codes) => self.holds = codes,
            Err(error) => cx.log.push(Level::Error, format!("充值码兑换：读不出待核实的充值码：{error}")),
        }
        if !self.holds.is_empty() {
            let text = format!("有 {} 个充值码提交后没等到结果，先到「充值码兑换」核实", self.holds.len());
            cx.log.push(Level::Warn, text);
        }
    }

    pub fn handle(&mut self, event: WalletEvent, cx: &mut Cx<'_>) {
        let WalletEvent::Progress(at, state) = event;
        let Some(line) = self.lines.get_mut(at) else { return };
        line.state = state;
        let level = match &line.state {
            State::Queued | State::Running(_) => return,
            State::Done(_) => Level::Success,
            State::Failed(_) => Level::Error,
            State::Unsure(reason) => {
                let (name, code) = (line.pair.name.clone(), line.pair.code.clone());
                let at = Local::now().timestamp();
                self.holds.push(UnsureCode { name, code, reason: reason.clone(), at });
                Level::Warn
            }
        };
        let pair = &line.pair;
        cx.log.push(level, format!("{}：{}：{}", pair.name, called(pair.line, &pair.code), line.detail()));
        if !self.running() {
            let [good, bad, unsure] = self.tally();
            let mut text = format!("充值码兑换完成：成功 {good}，失败 {bad}");
            if unsure > 0 {
                text.push_str(&format!("，待核实 {unsure}"));
            }
            cx.log.push(if bad + unsure > 0 { Level::Warn } else { Level::Success }, text);
        }
    }

    fn count(&self, wanted: impl Fn(&State) -> bool) -> usize {
        self.lines.iter().filter(|line| wanted(&line.state)).count()
    }

    /// 成功、失败、待核实各几个。
    fn tally(&self) -> [usize; 3] {
        [
            self.count(|state| matches!(state, State::Done(_))),
            self.count(|state| matches!(state, State::Failed(_))),
            self.count(|state| matches!(state, State::Unsure(_))),
        ]
    }

    fn running(&self) -> bool {
        self.count(|state| matches!(state, State::Queued | State::Running(_))) > 0
    }

    fn start(&mut self, cx: &mut Cx<'_>, parsed: Parsed) {
        self.problem = if parsed.accounts == 0 {
            "请先在左侧填写账户".to_owned()
        } else if parsed.codes == 0 {
            "请先在右侧填写充值码".to_owned()
        } else if !parsed.issues.is_empty() {
            let count = parsed.issues.len();
            let mut text = vec![format!("账户和充值码没有一一对应，有 {count} 处要改：")];
            text.extend(parsed.issues.iter().take(LISTED).map(|(line, reason)| format!("第 {line} 行：{reason}")));
            if count > LISTED {
                text.push(format!("…还有 {} 处", count - LISTED));
            }
            text.join("\n")
        } else if parsed.pairs.len() > MAX {
            format!("单次最多兑换 {MAX} 条")
        } else {
            String::new()
        };
        if !self.problem.is_empty() {
            return;
        }
        self.lines = parsed.pairs.into_iter().map(|pair| Line { pair, state: State::Queued }).collect();
        self.submit(cx, "开始兑换充值码");
    }

    /// 没兑成的再来一次。待核实的不在里面。
    fn retry(&mut self, cx: &mut Cx<'_>) {
        for line in self.lines.iter_mut().filter(|line| matches!(line.state, State::Failed(_))) {
            line.state = State::Queued;
        }
        self.submit(cx, "重试没兑成的充值码");
    }

    /// 把排着队的都交出去。
    fn submit(&mut self, cx: &mut Cx<'_>, label: &str) {
        let queued = self.lines.iter().enumerate().filter(|(_, line)| line.state == State::Queued);
        let jobs: Vec<Job> = queued
            .map(|(at, Line { pair, .. })| Job {
                at,
                name: pair.name.clone(),
                password: pair.password.clone(),
                code: pair.code.clone(),
            })
            .collect();
        cx.log.push(Level::Info, format!("{label}：{} 条（{} 线程）", jobs.len(), self.threads));
        cx.core.redeem_codes(jobs, self.threads);
    }

    fn clear(&mut self) {
        self.accounts.clear();
        self.codes.clear();
        self.lines.clear();
        self.problem.clear();
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        if let Some(paths) = ui.file_dialog_result(MAFILES).map(<[PathBuf]>::to_vec) {
            let fresh = import_mafiles(ui, cx, &paths);
            self.accounts = merge(&self.accounts, &fresh);
        }
        let parsed = parse(&self.accounts, &self.codes);
        ui.scroll().fill().px(24).pt(24).pb(56).gap(14).children(|ui| {
            self.head(ui, cx, parsed);
            if !self.problem.is_empty() && ui.alert(&self.problem).title("没有开始兑换").danger().closable().closed()
            {
                self.problem.clear();
            }
            // 和网页版一样,窗口够宽才分左右两栏
            if ui.window_size().0 >= 1100.0 {
                let half = (ui.window_size().0 + self.gained - SIDEBAR - 2.0 * 24.0 - 16.0) / 2.0;
                ui.row().w_fill().gap(16).items_start().children(|ui| {
                    ui.column().w(half).children(|ui| self.account_box(ui));
                    ui.column().w(half).children(|ui| self.code_box(ui));
                });
            } else {
                self.account_box(ui);
                self.code_box(ui);
            }
            self.results(ui, cx);
        });
    }

    fn head(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, parsed: Parsed) {
        let running = self.running();
        let [good, bad, _] = self.tally();
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.column().gap(4).children(|ui| {
                ui.title("充值码兑换");
                ui.row().gap(16).children(|ui| {
                    let wrong = match parsed.issues.len() {
                        0 => String::new(),
                        count => format!("（错位 {count}）"),
                    };
                    let counts = [
                        ("账户", parsed.accounts.to_string()),
                        ("充值码", parsed.codes.to_string()),
                        ("配对", format!("{}{wrong}", parsed.pairs.len())),
                        ("成功", good.to_string()),
                        ("失败", bad.to_string()),
                        ("待核实", self.holds.len().to_string()),
                    ];
                    for (label, count) in counts {
                        ui.text(format_args!("{label}：{count}")).text_sm().muted();
                    }
                });
            });
            ui.spacer();
            ui.text("线程").text_sm().muted();
            let threads = ui.select(&mut self.threads, &THREADS).small().w(64).disabled(running);
            threads.tooltip("同时兑换几个账号（默认 3）");
            if ui.button("清空").outline().disabled(running).clicked() {
                self.clear();
            }
            if ui.button("重试失败").outline().disabled(running || bad == 0).clicked() {
                self.retry(cx);
            }
            if ui.button("开始兑换").primary().loading(running).clicked() && !running {
                self.start(cx, parsed);
            }
        });
    }

    fn account_box(&mut self, ui: &mut Ui<'_>) {
        let running = self.running();
        ui.card().p(16).gap(10).children(|ui| {
            ui.row().w_fill().h(28).items_center().children(|ui| {
                ui.heading("账户");
                ui.spacer();
                if ui.button("导入 maFile").small().outline().disabled(running).clicked() {
                    let dialog = FileDialog::open_files().title("选 maFile，可以多选");
                    ui.show_file_dialog(MAFILES, dialog.filter("maFile", &["maFile", "json"]));
                }
            });
            let hint = "每行一个，格式：账号----密码；不填密码时用已登录的账号或保存的登录";
            ui.text(hint).text_sm().muted().truncate().tooltip(hint);
            let input = ui.text_input(&mut self.accounts).multiline(10).max_rows(10).no_wrap().mono().w_fill();
            input.placeholder("account1----password1").disabled(running);
        });
    }

    fn code_box(&mut self, ui: &mut Ui<'_>) {
        let running = self.running();
        ui.card().p(16).gap(10).children(|ui| {
            ui.row().w_fill().h(28).items_center().children(|ui| {
                ui.heading("充值码");
                ui.spacer();
                ui.text("与左侧账户按行 1:1 对应").text_sm().muted();
            });
            ui.text("每行一个充值码").text_sm().muted();
            let input = ui.text_input(&mut self.codes).multiline(10).max_rows(10).no_wrap().mono().w_fill();
            input.placeholder("XXXXX-XXXXX-XXXXX").disabled(running);
        });
    }

    fn results(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        ui.card().p(16).gap(10).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.heading("兑换结果");
                ui.spacer();
                let done = self.tally().iter().sum::<usize>();
                let progress = match (self.lines.len(), self.running()) {
                    (0, _) => "未开始".to_owned(),
                    (all, true) => format!("{done} / {all}"),
                    (all, false) => format!("完成 {done} / {all}"),
                };
                ui.text(progress).text_sm().muted();
            });
            self.hold_list(ui, cx);
            if self.lines.is_empty() {
                ui.row().w_fill().py(20).justify_center().children(|ui| {
                    ui.text("填写账户与充值码后点击「开始兑换」").text_sm().muted();
                });
                return;
            }
            let columns = [
                TableColumn::new("#").w(40),
                TableColumn::new("账号").w(160),
                TableColumn::new("充值码").w(160),
                TableColumn::new("状态").w(80),
                TableColumn::new("详情").w_fill(),
            ];
            let height = table_height(self.lines.len().min(ROWS_SHOWN));
            ui.table(&columns, self.lines.len()).row_height(40).h(height).show(|row, at| {
                let line = &self.lines[at];
                row.text(at + 1).muted();
                row.text(&line.pair.name).truncate().tooltip(&line.pair.name);
                row.text(mask(&line.pair.code)).mono().tooltip(&line.pair.code);
                row.cell(|ui| {
                    match line.state {
                        State::Queued => ui.badge("待处理"),
                        State::Running(_) => ui.badge("处理中").primary(),
                        State::Done(_) => ui.badge("成功").success(),
                        State::Failed(_) => ui.badge("失败").danger(),
                        State::Unsure(_) => ui.badge("待核实").warning(),
                    };
                });
                let detail = line.detail();
                row.text(&detail).truncate().tooltip(&detail);
            });
        });
    }

    /// 提交了、没等到结果的码:核实之前不再提交。
    fn hold_list(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        if self.holds.is_empty() {
            return;
        }
        let note = "充值码已经提交，但没等到 Steam 的结果，可能已经兑换成功。核实之前不会再提交这些码。\
                    先看这个账号的余额或「消费记录」，看清楚后点「我已核实」；确实没兑上的，复制出来重新兑换。";
        ui.alert(note).title("先别把这些码兑给别的账号").warning();
        let mut verified = None;
        for (at, hold) in self.holds.iter().enumerate() {
            ui.key(at, |ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    let time = DateTime::from_timestamp(hold.at, 0).unwrap_or_default().with_timezone(&Local);
                    let time = time.format("%m-%d %H:%M");
                    let text = format!("{} · {} · {time} · {}", hold.name, hold.code, hold.reason);
                    ui.text(&text).text_sm().truncate().w_fill().tooltip(&text);
                    if ui.button("复制充值码").small().outline().clicked() {
                        ui.copy_text(&hold.code);
                        ui.toast("已复制充值码").success();
                    }
                    if ui.button("我已核实").small().ghost().clicked() {
                        verified = Some(at);
                    }
                });
            });
        }
        if let Some(at) = verified {
            match cx.core.forget_code(&self.holds[at].code) {
                Ok(()) => drop(self.holds.remove(at)),
                Err(error) => cx.failed(ui, format!("没存上：{error}")),
            }
        }
    }
}

#[cfg(test)]
impl WalletPage {
    pub fn put_text(&mut self, accounts: &str, codes: &str) {
        (self.accounts, self.codes) = (accounts.to_owned(), codes.to_owned());
    }

    /// 编的一批结果。
    pub fn put_results(&mut self) {
        let states = [
            State::Done("¥ 115.00".into()),
            State::Failed("充值码已被使用（代码 15）".into()),
            State::Unsure("超时".into()),
            State::Running("正在兑换"),
            State::Queued,
        ];
        let line = |(at, state): (usize, State)| {
            let (name, code) = (format!("demo_user0{}", at + 1), format!("AAAA{at}-BBBBB-CCCC{at}"));
            Line { pair: Pair { line: at + 1, name, password: String::new(), code }, state }
        };
        self.lines = states.into_iter().enumerate().map(line).collect();
    }

    /// 结果有几条、待核实几个、没开始的原因
    pub fn state(&self) -> (usize, usize, &str) {
        (self.lines.len(), self.holds.len(), &self.problem)
    }

    pub fn is_running(&self) -> bool {
        self.running()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_are_paired_by_number() {
        let parsed = parse("a----p----w \r\n\r\nb\n\n", " AAAAA \n\nBBBBB");
        let pair = |line, name: &str, password: &str, code: &str| Pair {
            line,
            name: name.into(),
            password: password.into(),
            code: code.into(),
        };
        assert_eq!(parsed.pairs, [pair(1, "a", "p----w", "AAAAA"), pair(3, "b", "", "BBBBB")]);
        assert_eq!((parsed.issues.len(), parsed.accounts, parsed.codes), (0, 2, 2));
    }

    #[test]
    fn shifted_or_repeated_lines_are_reported() {
        let parsed = parse("a\nb\n\n----x\ne\n", "AAAAA-1\n\nCCCCC\nDDDDD\naaaaa1");
        let lines: Vec<usize> = parsed.issues.iter().map(|(line, _)| *line).collect();
        assert_eq!((lines, parsed.pairs.len()), (vec![2, 3, 4, 5], 1));
        assert!(parsed.issues[3].1.contains("第 1 行重复"));
    }

    #[test]
    fn codes_are_hidden() {
        assert_eq!(mask("AAAAA-BBBBB-CCCCC"), "AAAAA…CCCC");
        assert_eq!(mask("SHORT"), "SHORT");
        assert_eq!(called(3, "AAAAA-BBBBB-C1234"), "第 3 行的充值码（尾号 1234）");
        assert_eq!(called(3, "SHORT"), "第 3 行的充值码");
    }

    #[test]
    fn imported_accounts_are_added_once() {
        let fresh = [("alice".to_owned(), String::new()), ("Bob".to_owned(), "pw".to_owned())];
        assert_eq!(merge("Alice----x\n\n", &fresh), "Alice----x\nBob----pw");
    }
}
