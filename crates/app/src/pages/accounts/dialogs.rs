//! 账户页的弹窗:导入、新建分组、手机确认、代理设置、删除。

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use chrono::{Local, TimeZone};
use cpui::{FileDialog, IconName, Ui};
use steam::confirm::Confirmation;
use store::proxies::Binding;
use store::{NewAccount, account_key, accounts_to_csv, logins_to_csv, mafile, parse_accounts_csv, parse_accounts_text};

use super::{AccountsPage, View, export_row};
use crate::core::Event;
use crate::log::Level;
use crate::pages::{Cx, read_text, tick};

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Route {
    #[default]
    Pool,
    Direct,
    Bind,
}

/// 手机确认窗口。
#[derive(Default)]
pub struct Confirming {
    name: String,
    loading: bool,
    busy: bool,
    list: Vec<Confirmation>,
    picked: BTreeSet<String>,
    error: String,
}

#[derive(Default)]
pub struct ProxyForm {
    names: Vec<String>,
    route: Route,
    proxies: BTreeSet<String>,
    groups: BTreeSet<String>,
    /// 几个账号平分选的代理,每个账号绑一个
    spread: bool,
    /// 原来指定的都删了
    lost: bool,
}

#[derive(Default)]
pub struct TextImport {
    text: String,
    error: String,
}

/// 选好的 CSV:先说有几个账号,确认了才写进名单。
#[derive(Default)]
pub struct CsvPlan {
    file: String,
    items: Vec<NewAccount>,
    error: String,
}

/// 导出成哪种文件。
#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum Format {
    /// 账号、密码、sharedSecret,能再导入
    #[default]
    Logins,
    /// 给人看的,没有密码
    List,
}

/// 正在导出的账号。
#[derive(Default)]
pub struct Export {
    pub(super) keys: Vec<String>,
    /// 存了密码的有几个
    logins: usize,
    format: Format,
}

impl Export {
    pub fn of(keys: Vec<String>, logins: usize) -> Self {
        let format = if logins == 0 { Format::List } else { Format::Logins };
        Self { keys, logins, format }
    }
}

#[derive(Default)]
pub struct NewGroup {
    name: String,
    /// 建好后移进去的账号
    names: Vec<String>,
}

impl NewGroup {
    pub fn with(names: Vec<String>) -> Self {
        Self { name: String::new(), names }
    }
}

pub fn pick_csv(ui: &mut Ui<'_>) {
    ui.show_file_dialog("csv", FileDialog::open_file().title("选 CSV 文件").filter("CSV", &["csv"]));
}

impl Confirming {
    /// 打开一个账号的手机确认,开始读列表。
    pub fn start(cx: &mut Cx<'_>, name: String) -> Self {
        cx.core.load_confirmations(name.clone());
        Self { name, loading: true, ..Self::default() }
    }

    pub fn handle(&mut self, event: Event, cx: &mut Cx<'_>) {
        match event {
            Event::Confirmations(key, result) if key == account_key(&self.name) => {
                self.loading = false;
                match result {
                    Ok(list) => {
                        self.error.clear();
                        self.picked.retain(|id| list.iter().any(|item| item.id == *id));
                        self.list = list;
                    }
                    Err(error) => self.error = error,
                }
            }
            Event::Responded(key, result) => {
                let shown = key == account_key(&self.name);
                if shown {
                    self.busy = false;
                }
                match result {
                    Ok(text) => {
                        if shown {
                            self.error.clear();
                        }
                        cx.log.push(Level::Success, text);
                    }
                    Err(error) => {
                        cx.log.push(Level::Error, format!("{key}：{error}"));
                        if shown {
                            self.error = error;
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl AccountsPage {
    pub(super) fn files(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        if let Some([path]) = ui.file_dialog_result("csv").map(<[PathBuf]>::to_vec).as_deref() {
            let parsed = read_text(path).and_then(|text| parse_accounts_csv(&text).map_err(|error| error.to_string()));
            let (items, error) = match parsed {
                Ok(items) => (items, String::new()),
                Err(error) => (Vec::new(), error),
            };
            let file = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            self.csv = CsvPlan { file, items, error };
            ui.open_dialog("import-csv");
        }
        if let Some(paths) = ui.file_dialog_result("mafiles").map(<[PathBuf]>::to_vec) {
            import_mafiles(ui, cx, &paths);
        }
        if let Some([path]) = ui.file_dialog_result("export").map(<[PathBuf]>::to_vec).as_deref() {
            self.write_export(ui, cx, path);
        }
    }

    fn write_export(&self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, path: &Path) {
        let Export { keys, format, .. } = &self.export;
        let written = match format {
            Format::Logins => {
                let logins = cx.core.store().logins(keys);
                logins.map_err(|error| error.to_string()).and_then(|logins| {
                    std::fs::write(path, logins_to_csv(&logins)).map_err(|error| error.to_string())?;
                    Ok(format!("已导出 {} 个账户，文件里有明文密码，请收好", logins.len()))
                })
            }
            Format::List => {
                let find = |key: &String| cx.data.rows.iter().find(|row| row.key == *key);
                let rows: Vec<_> = keys.iter().filter_map(find).map(|row| export_row(cx, row)).collect();
                std::fs::write(path, accounts_to_csv(&rows))
                    .map(|()| format!("已导出 {} 个账户的列表（不含密码和密钥）", rows.len()))
                    .map_err(|error| error.to_string())
            }
        };
        match written {
            Ok(text) => cx.done(ui, text),
            Err(error) => cx.failed(ui, format!("导出失败：{error}")),
        }
    }

    fn export_dialog(&mut self, ui: &mut Ui<'_>) {
        let Export { keys, logins, format } = &mut self.export;
        let (total, logins) = (keys.len(), *logins);
        ui.dialog("export-accounts").title(format_args!("导出 {total} 个账户")).children(|ui| {
            ui.segmented(format).children(|formats| {
                formats.item(Format::Logins, "能再导入的文件");
                formats.item(Format::List, "账户列表");
            });
            ui.column().w(460).gap(10).children(|ui| match format {
                Format::Logins => {
                    ui.text("有账号、密码和 sharedSecret，用「导入 CSV」可以直接导回来。maFile 不在里面，要另外备份。")
                        .muted();
                    if logins > 0 {
                        ui.alert("密码是明文，拿到文件的人就能登录这些账号，不要发给别人。").warning();
                    }
                    if logins < total {
                        let lost = format!("有 {} 个账户没存密码，不会写进文件。", total - logins);
                        ui.alert(lost).danger();
                    }
                }
                Format::List => {
                    let hint = "有账号、分组、会话、SteamID、国家和余额，给人看的。没有密码，不能再导入。";
                    ui.text(hint).muted();
                }
            });
            ui.row().w_fill().gap(8).children(|ui| {
                ui.spacer();
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("export-accounts");
                }
                let (count, name) = match format {
                    Format::Logins => (logins, "账户导入文件"),
                    Format::List => (total, "账户列表"),
                };
                let save = ui.button(format_args!("导出 {count} 个")).primary().disabled(count == 0);
                if save.clicked() {
                    ui.close_dialog("export-accounts");
                    let name = format!("{name}-{}.csv", Local::now().format("%Y-%m-%d"));
                    ui.show_file_dialog("export", FileDialog::save_file().file_name(name).filter("CSV", &["csv"]));
                }
            });
        });
    }

    pub(super) fn dialogs(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        self.import_dialog(ui, cx);
        self.csv_dialog(ui, cx);
        self.export_dialog(ui);
        self.new_group_dialog(ui, cx);
        self.confirm_dialog(ui, cx);
        self.proxy_dialog(ui, cx);
        self.history.show(ui, cx);
        self.remove_dialogs(ui, cx);
    }

    fn remove_dialogs(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let removed = ui
            .alert_dialog("remove-accounts", format_args!("删除 {} 个账户？", self.removing.len()))
            .description("密码、maFile 和登录状态会一起从这个软件里删掉，不能恢复。没有备份的 maFile 请先备份。")
            .confirm("删除")
            .cancel("取消")
            .danger()
            .confirmed();
        if removed {
            let names = std::mem::take(&mut self.removing);
            names.iter().for_each(|name| cx.core.log_out(name));
            if cx.change(ui, |store| store.remove_accounts(&names)).is_some() {
                cx.done(ui, format!("已删除 {} 个账户", names.len()));
            }
        }
        let id = &self.removing_group;
        let count = cx.data.rows.iter().filter(|row| row.group_id == *id).count();
        let name = cx.group_name(id).to_owned();
        let removed = ui
            .alert_dialog("remove-group", format_args!("删除分组「{name}」？"))
            .description(format_args!("组里的 {count} 个账户会变成未分组，账户本身不删。"))
            .confirm("删除")
            .cancel("取消")
            .danger()
            .confirmed();
        if removed && cx.change(ui, |store| store.remove_group(id)).is_some() {
            cx.done(ui, format!("已删除分组「{name}」"));
        }
    }

    fn import(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, items: &[NewAccount], source: &str) {
        if let Some((added, updated)) = cx.change(ui, |store| store.import_accounts(items, source)) {
            cx.done(ui, format!("导入完成：新增 {added} 个，更新 {updated} 个"));
        }
    }

    fn import_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let form = &mut self.text_import;
        let mut items = None;
        ui.dialog("import").title("导入账户").children(|ui| {
            ui.text("账号----密码，一行一个。已有的账号会更新密码，其它账号不受影响。").muted();
            let input = ui.text_input(&mut form.text).multiline(8).max_rows(12).mono();
            input.placeholder("account1----password1").w(460).autofocus();
            if !form.error.is_empty() {
                ui.alert(&form.error).danger();
            }
            ui.row().w_fill().gap(8).children(|ui| {
                ui.spacer();
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("import");
                }
                if ui.button("导入").primary().clicked() {
                    match parse_accounts_text(&form.text) {
                        Ok(parsed) => {
                            items = Some(parsed);
                            ui.close_dialog("import");
                        }
                        Err(error) => form.error = error.to_string(),
                    }
                }
            });
        });
        if !ui.is_dialog_open("import") {
            // 密码不留在内存里
            self.text_import = TextImport::default();
        }
        if let Some(items) = items {
            self.import(ui, cx, &items, "text");
        }
    }

    fn csv_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let plan = &self.csv;
        let mut go = false;
        ui.dialog("import-csv").title("导入 CSV").children(|ui| {
            let hint = "第一行是表头 username,password,sharedSecret，之后一行一个账号；sharedSecret 可以留空。";
            ui.column().w(460).gap(8).children(|ui| {
                ui.text(hint).muted();
                if !plan.error.is_empty() {
                    ui.text(format_args!("{} 没有导入，改好后重新选择：", plan.file));
                    ui.alert(&plan.error).danger();
                    return;
                }
                let total = plan.items.len();
                let known = |item: &&NewAccount| cx.data.rows.iter().any(|row| row.key == account_key(&item.name));
                let existing = plan.items.iter().filter(known).count();
                let secrets = plan.items.iter().filter(|item| !item.shared_secret.is_empty()).count();
                let added = total - existing;
                ui.text(format_args!(
                    "{}：共 {total} 个账号，新增 {added} 个，已有 {existing} 个；{secrets} 个带 sharedSecret。",
                    plan.file
                ));
                if existing > 0 {
                    ui.text("已有的账号会更新密码和 sharedSecret（文件里留空的不动），其它账号不受影响。");
                }
            });
            ui.row().w_fill().gap(8).children(|ui| {
                ui.spacer();
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("import-csv");
                }
                if plan.items.is_empty() {
                    if ui.button("重新选择").primary().clicked() {
                        ui.close_dialog("import-csv");
                        pick_csv(ui);
                    }
                } else if ui.button("导入").primary().clicked() {
                    go = true;
                    ui.close_dialog("import-csv");
                }
            });
        });
        if go {
            let plan = std::mem::take(&mut self.csv);
            self.import(ui, cx, &plan.items, "csv");
        } else if !ui.is_dialog_open("import-csv") {
            self.csv = CsvPlan::default();
        }
    }

    fn new_group_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let form = &mut self.new_group;
        let mut create = false;
        ui.dialog("new-group").title("创建账户分组").children(|ui| {
            match &form.names[..] {
                [] => {}
                [one] => drop(ui.text(format_args!("建好后把 {one} 移进去")).muted()),
                many => drop(ui.text(format_args!("建好后把选中的 {} 个账户移进去", many.len())).muted()),
            }
            let input = ui.text_input(&mut form.name).placeholder("分组名称").max_length(20).w(460).autofocus();
            let entered = input.submitted();
            ui.row().w_fill().gap(8).children(|ui| {
                ui.spacer();
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("new-group");
                }
                let label = if form.names.is_empty() { "创建" } else { "创建并移入" };
                let ready = !form.name.trim().is_empty();
                create = (ui.button(label).primary().disabled(!ready).clicked() || entered) && ready;
            });
        });
        if !create {
            return;
        }
        let (name, names) = (form.name.clone(), form.names.clone());
        let created = cx.change(ui, |store| {
            let group = store.create_group(&name)?;
            if !names.is_empty() {
                store.assign_group(&names, &group.id)?;
            }
            Ok(group)
        });
        if let Some(group) = created {
            ui.close_dialog("new-group");
            if names.is_empty() {
                ui.toast(format_args!("已创建分组「{}」", group.name)).success();
                self.go(ui, cx, View::Group(group.id));
            } else {
                ui.toast(format_args!("已创建分组「{}」，移入 {} 个账户", group.name, names.len())).success();
            }
        }
    }

    fn confirm_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let state = &mut self.confirming;
        let mut answer = None;
        ui.dialog("confirmations").title(format_args!("手机确认：{}", state.name)).children(|ui| {
            let idle = !state.loading && !state.busy;
            // 和下面每条的勾选框对齐
            ui.row().w(464).pl(CARD_INSET).gap(8).items_center().children(|ui| {
                let all = !state.list.is_empty() && state.picked.len() == state.list.len();
                let mut check = all;
                if ui.checkbox(&mut check, "全选").disabled(state.list.is_empty() || !idle).changed() {
                    state.picked =
                        if check { state.list.iter().map(|item| item.id.clone()).collect() } else { BTreeSet::new() };
                }
                ui.spacer();
                if ui.button("刷新").icon(IconName::Refresh).small().outline().loading(state.loading).clicked() && idle
                {
                    state.loading = true;
                    cx.core.load_confirmations(state.name.clone());
                }
            });
            if !state.error.is_empty() {
                ui.alert(&state.error).danger();
            }
            if state.list.is_empty() {
                ui.text(if state.loading { "正在读取…" } else { "没有待确认的内容" }).muted();
            }
            ui.scroll().w_fill().max_h(380).gap(6).children(|ui| {
                for item in &state.list {
                    confirmation(ui, item, &mut state.picked, idle);
                }
            });
            ui.row().w_fill().gap(8).children(|ui| {
                ui.spacer();
                let ready = idle && !state.picked.is_empty();
                let count = state.picked.len();
                if ui.button(format_args!("拒绝所选（{count}）")).outline().disabled(!ready).clicked() {
                    answer = Some(false);
                }
                if ui
                    .button(format_args!("确认所选（{count}）"))
                    .primary()
                    .disabled(!ready)
                    .loading(state.busy)
                    .clicked()
                {
                    answer = Some(true);
                }
            });
        });
        if let Some(accept) = answer.filter(|_| !state.busy) {
            state.busy = true;
            cx.core.respond(state.name.clone(), state.picked.iter().cloned().collect(), accept);
        }
    }

    fn proxy_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let form = &mut self.proxy_form;
        let mut save = false;
        let title = match &form.names[..] {
            [one] => format!("代理设置：{one}"),
            many => format!("代理设置：{} 个账号", many.len()),
        };
        ui.dialog("account-proxy").title(title).children(|ui| {
            ui.segmented(&mut form.route).children(|routes| {
                routes.item(Route::Pool, "自动（代理池）");
                routes.item(Route::Direct, "直连");
                routes.item(Route::Bind, "指定代理");
            });
            let hint = match form.route {
                Route::Pool => "账户分组关联了代理组就用那些，否则从没被单独绑定的代理里自动分。连不上会自动换；添加过代理后，没有可用的就拒绝登录，不直连。",
                Route::Direct => "这些账号不走代理。",
                Route::Bind => "选代理或代理组。连不上时只在选的里面换；全停用或删光时会拒绝登录，不会改用别的代理，也不会直连。",
            };
            ui.column().w(440).children(|ui| {
                ui.text(hint).muted();
            });
            if form.route == Route::Bind {
                if form.lost {
                    ui.alert("原来指定的代理已删除，请重新选，或改成自动、直连。").warning();
                }
                if cx.data.proxies.proxies.is_empty() {
                    ui.alert("还没有代理，请先到代理管理添加。").warning();
                }
                ui.scroll().w_fill().max_h(300).gap(6).children(|ui| {
                    for group in &cx.data.proxies.groups {
                        tick(ui, &mut form.groups, &group.id, &format!("代理组 {}", group.name));
                    }
                    for proxy in &cx.data.proxies.proxies {
                        let off = if proxy.enabled { "" } else { "（已停用）" };
                        tick(ui, &mut form.proxies, &proxy.id, &format!("{}{off}", proxy.address()));
                    }
                });
                if form.names.len() > 1 && form.proxies.len() > 1 {
                    ui.checkbox(&mut form.spread, "把选的代理平均分给这些账号，每个账号只绑一个");
                }
            }
            ui.row().w_fill().gap(8).children(|ui| {
                ui.spacer();
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog("account-proxy");
                }
                let ready = form.route != Route::Bind || !form.proxies.is_empty() || !form.groups.is_empty();
                save = ui.button("保存").primary().disabled(!ready).clicked();
            });
        });
        if save {
            let saved = cx.change_proxies(ui, |config| {
                let proxy_ids: Vec<String> = form.proxies.iter().cloned().collect();
                let binding = match form.route {
                    Route::Pool => None,
                    Route::Direct => Some(Binding::Direct),
                    Route::Bind if form.spread && form.names.len() > 1 && proxy_ids.len() > 1 => {
                        return config.distribute(&form.names, &proxy_ids);
                    }
                    Route::Bind => Some(Binding::Bind { proxy_ids, group_ids: form.groups.iter().cloned().collect() }),
                };
                config.bind(&form.names, binding.as_ref());
                Ok(())
            });
            if saved.is_some() {
                ui.close_dialog("account-proxy");
                cx.done(ui, "代理设置已保存，在线的账号下次连接时生效");
            }
        }
    }
}

impl ProxyForm {
    /// 只选了一个账号时显示它现在的设置。
    pub fn of(cx: &Cx<'_>, names: Vec<String>) -> Self {
        let mut form = Self::default();
        if let [name] = &names[..] {
            match cx.data.proxies.accounts.get(&account_key(name)) {
                Some(Binding::Direct) => form.route = Route::Direct,
                Some(Binding::Bind { proxy_ids, group_ids }) => {
                    form.route = Route::Bind;
                    let config = &cx.data.proxies;
                    let group = |id: &&String| config.groups.iter().any(|group| group.id == **id);
                    form.proxies = proxy_ids.iter().filter(|id| config.find(id).is_some()).cloned().collect();
                    form.groups = group_ids.iter().filter(group).cloned().collect();
                    form.lost = form.proxies.is_empty() && form.groups.is_empty();
                }
                None => {}
            }
        }
        form.names = names;
        form
    }
}

/// 一条手机确认的左右留白。
const CARD_INSET: f32 = 12.0;

fn confirmation(ui: &mut Ui<'_>, item: &Confirmation, picked: &mut BTreeSet<String>, enabled: bool) {
    ui.column().w_fill().px(CARD_INSET).py(8).gap(4).bordered().rounded_md().disabled(!enabled).children(|ui| {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            tick(ui, picked, &item.id, &item.headline);
            ui.spacer();
            if let Some(at) = Local.timestamp_opt(item.created_at, 0).single().filter(|_| item.created_at > 0) {
                ui.text(at.format("%m-%d %H:%M")).text_sm().muted();
            }
            ui.badge(item.kind_label());
        });
        for line in &item.summary {
            ui.text(line).text_sm().muted();
        }
        if !item.warning.is_empty() {
            ui.alert(&item.warning).warning();
        }
    });
}

/// 返回导入成功的账号名和文件里带的密码(一般没有)。
pub fn import_mafiles(ui: &mut Ui<'_>, cx: &mut Cx<'_>, paths: &[PathBuf]) -> Vec<(String, String)> {
    let mut done = Vec::new();
    for path in paths {
        let file = path.file_name().unwrap_or_default().to_string_lossy();
        let result = read_text(path).and_then(|text| {
            let (name, value) = mafile::parse(&text).map_err(|error| format!("{file}：{error}"))?;
            cx.core.store().import_mafile(&name, &value).map_err(|error| format!("{file}：{error}"))?;
            Ok((name, value["password"].as_str().unwrap_or_default().to_owned()))
        });
        match result {
            Ok(account) => done.push(account),
            Err(error) => cx.failed(ui, error),
        }
    }
    cx.reload();
    if !done.is_empty() {
        cx.done(ui, format!("已导入 {} 个 maFile", done.len()));
    }
    done
}
