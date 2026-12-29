//! 账户分组:列表,和单个分组的编辑页(改名、关联代理组、添加和移出账户)。

use crate::pages::hug;
use std::collections::BTreeSet;

use cpui::{Container, CursorIcon, IconName, Side, Style, TableColumn, Ui};

use super::{Act, View, found, status_badge};
use crate::core::{Row, Status};
use crate::pages::{Cx, TICK_INSET, footer, icon_button, tick};

const ADD: &str = "add-accounts";
const ALL: &str = "*";

/// 分组列表的表头、每行多高,代理组和按钮两列的宽度
const HEAD: f32 = 36.0;
const GROUP_ROW: f32 = 64.0;
const PROXIES: f32 = 220.0;
const ACTIONS: f32 = 112.0;
/// 关联的代理组最多列几个名字,再多只写数量
const SHOWN: usize = 2;
/// 卡片圆角里面那一圈
const ROUND: f32 = 11.0;

/// 「添加账户到…」窗口。
#[derive(Default)]
struct Adding {
    /// 只看哪个分组的;`ALL` 不限,空是未分组
    from: String,
    search: String,
    picked: BTreeSet<String>,
    pasting: bool,
    text: String,
    /// 粘贴列表的结果,和要不要用警告色
    result: (String, bool),
}

#[derive(Default)]
pub struct Groups {
    search: String,
    name: String,
    /// 关联的代理组
    links: BTreeSet<String>,
    member_search: String,
    picked: BTreeSet<String>,
    adding: Adding,
}

/// 粘贴的列表拆成一个个账号名或 SteamID,小写,去重。
fn names_in(text: &str) -> Vec<String> {
    let separator = |c: char| c.is_whitespace() || matches!(c, ',' | '，' | ';' | '；' | '、');
    let mut names = Vec::new();
    for name in text.split(separator).filter(|name| !name.is_empty()).map(str::to_lowercase) {
        if !names.contains(&name) {
            names.push(name);
        }
    }
    names
}

impl Adding {
    /// 粘贴的账号里,能加的选上,其余的说明原因。
    fn apply(&mut self, rows: &[Row], group: &str) {
        let names = names_in(&self.text);
        if names.is_empty() {
            self.result = ("先粘贴账号名或 SteamID".to_owned(), true);
            return;
        }
        let (mut added, mut inside, mut unknown) = (0, 0, Vec::new());
        for name in names {
            match rows.iter().find(|row| row.key == name || row.steam_id == name) {
                None => unknown.push(name),
                Some(row) if row.group_id == group => inside += 1,
                Some(row) => {
                    added += 1;
                    self.picked.insert(row.key.clone());
                }
            }
        }
        let mut parts = vec![format!("选上 {added} 个")];
        if inside > 0 {
            parts.push(format!("{inside} 个已经在这个分组里"));
        }
        if !unknown.is_empty() {
            let shown = unknown.iter().take(5).map(String::as_str).collect::<Vec<_>>().join("、");
            let more = if unknown.len() > 5 { "…" } else { "" };
            parts.push(format!("没找到 {} 个：{shown}{more}", unknown.len()));
        }
        self.result = (parts.join("，"), !unknown.is_empty());
    }
}

impl Groups {
    /// 打开编辑页时填上现在的设置。
    pub fn edit(&mut self, cx: &Cx<'_>, id: &str) {
        cx.group_name(id).clone_into(&mut self.name);
        self.links = linked(cx, id);
        self.member_search.clear();
        self.picked.clear();
    }

    pub fn list(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, act: &mut Option<Act>) {
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let (groups, all) = (cx.data.groups.len(), cx.data.rows.len());
            let grouped = cx.data.rows.iter().filter(|row| !cx.group_name(&row.group_id).is_empty()).count();
            let left = all - grouped;
            ui.text(format_args!("共 {groups} 个分组 · {grouped} 个账户已分组 · {left} 个未分组")).muted().truncate();
            ui.spacer();
            let search = ui.text_input(&mut self.search).placeholder("请输入关键词").icon(IconName::Search);
            search.clearable().small().w(240);
        });
        let search = self.search.trim().to_lowercase();
        let shown: Vec<usize> =
            (0..cx.data.groups.len()).filter(|at| cx.data.groups[*at].name.to_lowercase().contains(&search)).collect();
        if shown.is_empty() {
            let text = if search.is_empty() {
                "还没有分组，点右上角「创建账户分组」"
            } else {
                "没有匹配的分组"
            };
            ui.empty(text).icon(IconName::Folder).children(|_| {});
            return;
        }
        let mut moved = None;
        // 分组不多,卡片有几行就多高;放不下时整块滚动
        ui.scroll().w_fill().h_fill().children(|ui| {
            ui.column().w_fill().bg_surface().bordered().rounded_lg().children(|ui| {
                line(ui).h(HEAD).children(|ui| {
                    ui.text("分组").text_sm().muted().w_fill();
                    ui.text("代理组").text_sm().muted().w(PROXIES);
                    ui.row().w(ACTIONS).justify_end().children(|ui| {
                        ui.text("操作").text_sm().muted();
                    });
                });
                let bottom = shown.last().copied();
                for at in shown {
                    ui.separator();
                    ui.key(&cx.data.groups[at].id, |ui| {
                        let place = Place { at, bottom: Some(at) == bottom, movable: search.is_empty() };
                        group_row(ui, cx, &place, &mut moved, act);
                    });
                }
            });
        });
        // 右下角留给运行日志的按钮
        footer(ui, "");
        if let Some((id, up)) = moved {
            cx.change(ui, |store| store.move_group(&id, up));
        }
    }

    pub fn editor(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, id: &str, act: &mut Option<Act>) {
        ui.column().w_fill().p(16).gap(12).bg_surface().bordered().rounded_lg().children(|ui| {
            let mut entered = false;
            let buttons = ui.row().w_fill().gap(8).items_center();
            let save = buttons.children(|ui| {
                ui.text("分组详情").font_semibold();
                ui.spacer();
                if ui.button("返回").small().outline().clicked() {
                    *act = Some(Act::Go(View::Groups));
                }
                let ready = self.ready(cx, id);
                ui.button("保存").small().primary().disabled(!ready).clicked()
            });
            ui.row().w_fill().gap(24).items_start().children(|ui| {
                ui.column().w(260).gap(6).children(|ui| {
                    ui.text("名称").text_sm().muted();
                    entered = ui.text_input(&mut self.name).max_length(20).w_fill().submitted();
                });
                ui.column().w_fill().gap(6).children(|ui| {
                    ui.text("代理组").text_sm().muted();
                    if cx.data.proxies.groups.is_empty() {
                        ui.text("还没有代理组，到「代理管理」里建。").muted();
                    }
                    ui.flow().w_fill().py(6).gap(12).children(|ui| {
                        for group in &cx.data.proxies.groups {
                            let inside = |proxy: &&store::proxies::Proxy| proxy.group_ids.contains(&group.id);
                            let count = cx.data.proxies.proxies.iter().filter(inside).count();
                            tick(ui, &mut self.links, &group.id, &format!("{}（{count} 个代理）", group.name));
                        }
                        for id in &gone(cx, &self.links) {
                            tick(ui, &mut self.links, id, "已删除的代理组");
                        }
                    });
                });
            });
            if !gone(cx, &self.links).is_empty() {
                ui.alert("关联的代理组已删除，没单独指定代理的成员会拒绝登录。请重新选，或取消勾选改用代理池。")
                    .warning();
            }
            let help = "成员会通过勾选的代理组登录，和账户自己绑定的代理合在一起用。不勾就只用账户自己的，没有就用代理池。\
                        代理组删了或空了会拒绝登录，不会改用代理池。";
            ui.text(help).text_sm().muted().w_fill();
            if (save || entered) && self.ready(cx, id) {
                self.save(ui, cx, id);
            }
        });
        self.members(ui, cx, id, act);
        self.add_sheet(ui, cx, id, act);
    }

    /// 有改动、能保存。
    fn ready(&self, cx: &Cx<'_>, id: &str) -> bool {
        let name = self.name.trim();
        !name.is_empty() && (name != cx.group_name(id) || self.links != linked(cx, id))
    }

    fn save(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>, id: &str) {
        let name = self.name.trim().to_owned();
        if name != cx.group_name(id) && cx.change(ui, |store| store.rename_group(id, &name)).is_none() {
            return;
        }
        let links: Vec<String> = self.links.iter().cloned().collect();
        let linked_now = self.links == linked(cx, id)
            || cx
                .change_proxies(ui, |config| {
                    config.link_account_group(id, links);
                    Ok(())
                })
                .is_some();
        if linked_now {
            ui.toast("已保存").success();
            self.links = linked(cx, id);
        }
        self.name = name;
    }

    fn members(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>, id: &str, act: &mut Option<Act>) {
        let search = self.member_search.trim().to_lowercase();
        let all = cx.data.rows.iter().filter(|row| row.group_id == id);
        let rows: Vec<&Row> = all.clone().filter(|row| found(row, &search)).collect();
        self.picked.retain(|key| rows.iter().any(|row| row.key == *key));
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if !rows.is_empty() {
                ui.row().pl(TICK_INSET).children(|ui| tick_all(ui, &mut self.picked, &rows));
            }
            ui.text(format_args!("账户 {}", all.count())).font_semibold();
            if !self.picked.is_empty() {
                let accent = ui.theme().accent;
                ui.text(format_args!("已选 {} 个", self.picked.len())).font_semibold().text_color(accent);
                if ui.button("移出分组").small().danger().clicked() {
                    *act = Some(Act::Group(names_of(&rows, &self.picked), String::new()));
                }
            }
            ui.spacer();
            let input = ui.text_input(&mut self.member_search).placeholder("请输入关键词").icon(IconName::Search);
            input.clearable().small().w(200);
            if ui.button("添加账户").icon(IconName::Plus).small().primary().clicked() {
                self.adding = Adding::default();
                ui.open_dialog(ADD);
            }
        });
        if rows.is_empty() {
            let text = if search.is_empty() {
                "这个分组还没有账户，点「添加账户」"
            } else {
                "没有匹配的账户"
            };
            ui.empty(text).icon(IconName::Users).children(|_| {});
            return;
        }
        let columns = [
            TableColumn::new("").w(20),
            TableColumn::new("用户名").w_fill(),
            TableColumn::new("会话").w(96),
            TableColumn::new("SteamID").w(180),
            TableColumn::new("").w(32),
        ];
        hug(ui, rows.len(), 38.0, |ui| {
            ui.table(&columns, rows.len()).row_height(38).h_fill().selected(&mut None).show(|line, index| {
                let row = rows[index];
                line.cell(|ui| tick(ui, &mut self.picked, &row.key, ""));
                line.text(&row.name).font_medium();
                line.cell(|ui| status_badge(ui, cx.status(&row.key)));
                line.text(dash(&row.steam_id)).mono();
                line.cell(|ui| {
                    if icon_button(ui, IconName::Close, "移出这个分组", true) {
                        *act = Some(Act::Group(vec![row.name.clone()], String::new()));
                    }
                });
            })
        });
        footer(ui, "");
    }

    fn add_sheet(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>, id: &str, act: &mut Option<Act>) {
        let form = &mut self.adding;
        let title = format!("添加账户到「{}」", cx.group_name(id));
        let width = 680.0_f32.min(ui.window_size().0 - 80.0);
        ui.sheet(ADD).title(title).side(Side::Right).size(width).children(|ui| {
            let others: Vec<&Row> = cx.data.rows.iter().filter(|row| row.group_id != id).collect();
            let count = |group: &str| others.iter().filter(|row| group == ALL || row.group_id == group).count();
            let mut options = vec![
                (ALL.to_owned(), format!("全部（{}）", count(ALL))),
                (String::new(), format!("未分组（{}）", count(""))),
            ];
            for group in cx.data.groups.iter().filter(|group| group.id != id) {
                options.push((group.id.clone(), format!("{}（{}）", group.name, count(&group.id))));
            }
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.select(&mut form.from, &options).small().w(170);
                let input = ui.text_input(&mut form.search).placeholder("搜索账号名或 SteamID").icon(IconName::Search);
                input.clearable().small().w_fill();
                if ui.button("粘贴列表").small().outline().clicked() {
                    form.pasting = !form.pasting;
                }
            });
            if form.pasting {
                let input = ui.text_input(&mut form.text).multiline(4).max_rows(6);
                input.placeholder("粘贴账号名或 SteamID，用空格、逗号或换行分隔").w_fill();
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if ui.button("选上匹配的").small().primary().clicked() {
                        form.apply(&cx.data.rows, id);
                    }
                    let (text, warn) = &form.result;
                    let color = if *warn { ui.theme().warning } else { ui.theme().muted_foreground };
                    ui.text(text).text_sm().text_color(color);
                });
            }
            let search = form.search.trim().to_lowercase();
            let shown = |row: &&&Row| (form.from == ALL || row.group_id == form.from) && found(row, &search);
            let rows: Vec<&Row> = others.iter().filter(shown).copied().collect();
            if rows.is_empty() {
                ui.empty("没有可以添加的账户").icon(IconName::Users).children(|_| {});
                ui.spacer();
            } else {
                ui.row().pl(TICK_INSET).children(|ui| tick_all(ui, &mut form.picked, &rows));
                let columns = [
                    TableColumn::new("").w(20),
                    TableColumn::new("账号").w_fill(),
                    TableColumn::new("当前分组").w(110),
                    TableColumn::new("状态").w(80),
                    TableColumn::new("SteamID").w(160),
                ];
                ui.table(&columns, rows.len()).row_height(38).h_fill().selected(&mut None).show(|line, index| {
                    let row = rows[index];
                    line.cell(|ui| tick(ui, &mut form.picked, &row.key, ""));
                    line.text(&row.name).font_medium();
                    line.text(dash(cx.group_name(&row.group_id)));
                    line.cell(|ui| status_badge(ui, cx.status(&row.key)));
                    line.text(dash(&row.steam_id)).mono().text_sm();
                });
            }
            let names = names_of(&others, &form.picked);
            let moving = others.iter().filter(|row| form.picked.contains(&row.key) && !row.group_id.is_empty()).count();
            if moving > 0 {
                ui.text(format_args!("有 {moving} 个现在在别的分组，添加后会移过来（一个账户只能在一个分组）。"))
                    .text_sm()
                    .muted();
            }
            // 右下角留给运行日志的按钮
            ui.row().w_fill().pr(48).gap(8).items_center().children(|ui| {
                ui.text(format_args!("已选 {} 个 · 共 {} 个可添加", names.len(), others.len())).muted();
                ui.spacer();
                if ui.button("取消").outline().clicked() {
                    ui.close_dialog(ADD);
                }
                let add = ui.button(format_args!("添加 {} 个", names.len())).primary().disabled(names.is_empty());
                if add.clicked() {
                    *act = Some(Act::Group(names, id.to_owned()));
                    ui.close_dialog(ADD);
                }
            });
        });
    }
}

fn line<'u, 'a>(ui: &'u mut Ui<'a>) -> Container<'u, 'a> {
    ui.row().w_fill().px(16).gap(12).items_center()
}

/// 一行在列表的什么位置。
struct Place {
    at: usize,
    /// 卡片最下面一行,底色跟着卡片的圆角
    bottom: bool,
    /// 没在搜索,能调顺序
    movable: bool,
}

/// 分组列表的一行,点哪里都能打开。
fn group_row(ui: &mut Ui<'_>, cx: &Cx<'_>, place: &Place, moved: &mut Option<(String, bool)>, act: &mut Option<Act>) {
    let &Place { at, bottom, movable } = place;
    let theme = ui.theme();
    let group = &cx.data.groups[at];
    let members = || cx.data.rows.iter().filter(|row| row.group_id == group.id);
    let online = members().filter(|row| *cx.status(&row.key) == Status::Online).count();
    let frame = line(ui).h(GROUP_ROW).hover(|style| {
        let style = style.bg(theme.muted.alpha(0.4));
        if bottom { style.rounded_b(ROUND) } else { style }
    });
    let (_, row) = frame.children_with_response(|ui| {
        ui.row().w_fill().gap(12).items_center().children(|ui| {
            let tile = ui.row().w(36).h(36).items_center().justify_center().rounded_md();
            tile.bg(theme.accent.alpha(0.12)).children(|ui| {
                ui.icon(IconName::Folder).size(18).text_color(theme.accent);
            });
            ui.column().w_fill().gap(2).children(|ui| {
                ui.text(&group.name).font_semibold().truncate();
                let text = match members().count() {
                    0 => "还没有账户".to_owned(),
                    count => format!("{count} 个账户 · {online} 个在线"),
                };
                ui.text(text).text_sm().muted().truncate();
            });
        });
        // 名字太长就截掉,不挤到按钮上
        ui.container(Style::row().w(PROXIES).gap(4).items_center().overflow_hidden()).children(|ui| {
            let links = linked(cx, &group.id);
            if links.is_empty() {
                ui.text("未关联").text_sm().muted();
            }
            if !gone(cx, &links).is_empty() {
                ui.badge("已删除").danger();
            }
            let names = cx.data.proxies.groups.iter().filter(|proxies| links.contains(&proxies.id));
            let names: Vec<&str> = names.map(|proxies| proxies.name.as_str()).collect();
            if names.len() > SHOWN {
                ui.badge(format_args!("{} 个代理组", names.len())).tooltip(names.join("、"));
            } else {
                for name in names {
                    ui.badge(name).tooltip(name);
                }
            }
        });
        ui.row().w(ACTIONS).justify_end().children(|ui| {
            // 只有一个分组时没有顺序可调
            let last = cx.data.groups.len() - 1;
            if last > 0 {
                if icon_button(ui, IconName::ArrowUp, "上移一位", movable && at > 0) {
                    *moved = Some((group.id.clone(), true));
                }
                if icon_button(ui, IconName::ArrowDown, "下移一位", movable && at < last) {
                    *moved = Some((group.id.clone(), false));
                }
            }
            if icon_button(ui, IconName::Edit, "编辑：改名、添加和移出账户", true) {
                *act = Some(Act::Go(View::Group(group.id.clone())));
            }
            if icon_button(ui, IconName::Trash, "删除分组（组里的账户不删，变成未分组）", true) {
                *act = Some(Act::RemoveGroup(group.id.clone()));
            }
        });
    });
    if row.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if row.clicked() {
        *act = Some(Act::Go(View::Group(group.id.clone())));
    }
}

/// 其中已经删掉的代理组。
fn gone(cx: &Cx<'_>, links: &BTreeSet<String>) -> Vec<String> {
    links.iter().filter(|id| !cx.data.proxies.groups.iter().any(|group| group.id == **id)).cloned().collect()
}

fn linked(cx: &Cx<'_>, id: &str) -> BTreeSet<String> {
    cx.data.proxies.account_groups.get(id).map(|links| links.iter().cloned().collect()).unwrap_or_default()
}

fn names_of(rows: &[&Row], picked: &BTreeSet<String>) -> Vec<String> {
    rows.iter().filter(|row| picked.contains(&row.key)).map(|row| row.name.clone()).collect()
}

/// 勾上或去掉列出来的这些,其它的不动。
fn tick_all(ui: &mut Ui<'_>, picked: &mut BTreeSet<String>, rows: &[&Row]) {
    let count = rows.iter().filter(|row| picked.contains(&row.key)).count();
    let mut all = count == rows.len();
    let partly = count > 0 && !all;
    if ui.checkbox(&mut all, "全选").indeterminate(partly).changed() {
        for row in rows {
            if all {
                picked.insert(row.key.clone());
            } else {
                picked.remove(&row.key);
            }
        }
    }
}

fn dash(text: &str) -> &str {
    if text.is_empty() { "—" } else { text }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pasted_lists_pick_what_matches() {
        let row = |key: &str, id: &str, group: &str| Row {
            key: key.into(),
            steam_id: id.into(),
            group_id: group.into(),
            ..Row::default()
        };
        let rows = [row("a", "7651", ""), row("b", "7652", "other"), row("c", "7653", "g")];
        let mut form = Adding { text: "A，7652\n c;nobody a".into(), ..Adding::default() };
        form.apply(&rows, "g");
        assert_eq!(form.picked, ["a", "b"].map(str::to_owned).into());
        assert_eq!(form.result, ("选上 2 个，1 个已经在这个分组里，没找到 1 个：nobody".into(), true));
        form.text = " , ".into();
        form.apply(&rows, "g");
        assert!(form.result.1);
    }
}
