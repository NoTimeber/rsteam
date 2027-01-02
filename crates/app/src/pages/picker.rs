//! 多选账号的框:平时只占一行,写着选了几个;点开是能搜索、勾选的列表。

use std::collections::HashMap;

use cpui::{CursorIcon, IconName, Ui};

use super::Cx;

/// 列表里一行多高,最多露出几行
const ROW: f32 = 32.0;
const SHOWN: usize = 9;
/// 分组最多占多高,再多就滚动
const GROUPS: f32 = 84.0;
/// 收起时最多列几个名字,后面的反正看不见
const NAMED: usize = 12;

/// 能选的一个账号。
pub struct Choice {
    pub key: String,
    pub name: String,
    /// 名字后面的说明,比如余额;可以是空的
    pub note: String,
    /// 不能选的原因;能选是空的。已经选上的总能取消
    pub locked: &'static str,
    /// 整组选时只选同一种的(求购是币种);不分的都写 0
    pub kind: i64,
}

impl Choice {
    /// 随便选的。
    pub fn new(key: &str, name: &str, note: String) -> Self {
        Self { key: key.to_owned(), name: name.to_owned(), note, locked: "", kind: 0 }
    }
}

#[derive(Default)]
pub struct AccountPicker {
    search: String,
    only_picked: bool,
}

/// 收起时写的:选了几个(只选一个时不写)和名字。
fn summary(picked: &[String], choices: &[Choice]) -> (Option<usize>, String) {
    let chosen = picked.iter().filter_map(|key| choices.iter().find(|choice| choice.key == *key));
    let names: Vec<&str> = chosen.clone().take(NAMED).map(|choice| choice.name.as_str()).collect();
    match (picked.len(), chosen.clone().next()) {
        (1, Some(only)) if !only.note.is_empty() => (None, format!("{} · {}", only.name, only.note)),
        (0 | 1, _) => (None, names.join("、")),
        (count, _) => (Some(count), names.join("、")),
    }
}

/// 勾上放到最后面:有的页面按第一个选的定币种。
fn toggle(picked: &mut Vec<String>, key: &str) {
    match picked.iter().position(|one| one == key) {
        Some(at) => drop(picked.remove(at)),
        None => picked.push(key.to_owned()),
    }
}

/// 整组勾选:能选的都选上了就全取消,不然补齐;原来选着的不动。
/// 只补和第一个选的同一种的:还没选时,一组里可能有几种。
fn toggle_group(picked: &mut Vec<String>, members: &[&Choice], choices: &[Choice]) {
    if members.iter().all(|choice| picked.contains(&choice.key)) {
        picked.retain(|key| !members.iter().any(|choice| choice.key == *key));
        return;
    }
    let first = picked.first().and_then(|key| choices.iter().find(|choice| choice.key == *key));
    let kind = first.or(members.first().copied()).map_or(0, |choice| choice.kind);
    for choice in members {
        if choice.kind == kind && !picked.contains(&choice.key) {
            picked.push(choice.key.clone());
        }
    }
}

impl AccountPicker {
    /// 占满剩下的宽度。`hint` 是一个都没选时写的。
    pub fn show(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>, picked: &mut Vec<String>, choices: &[Choice], hint: &str) {
        let theme = ui.theme();
        let (count, names) = summary(picked, choices);
        let frame = ui.row().w_fill().h(theme.control_height).px(10).gap(8).items_center().rounded_md();
        let frame = frame.border(1, theme.border).hover(|style| style.border(1, theme.border_strong));
        let (_, trigger) = frame.children_with_response(|ui| {
            if let Some(count) = count {
                ui.badge(format_args!("已选 {count} 个")).primary();
            }
            if picked.is_empty() {
                ui.text(hint).muted().truncate().w_fill();
            } else {
                ui.text(names).truncate().w_fill();
            }
            ui.icon(IconName::ChevronDown).text_color(theme.muted_foreground);
        });
        if trigger.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if trigger.clicked() {
            (self.search, self.only_picked) = (String::new(), false);
        }
        let width = trigger.rect().w.max(300.0);
        ui.popover(&trigger).w(width).children(|ui| self.list(ui, cx, picked, choices));
    }

    /// 选在线账户,后面带「全选」「清空选择」;放在一行里。
    pub fn show_online(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>, picked: &mut Vec<String>, choices: Vec<Choice>) {
        self.show(ui, cx, picked, &choices, "请选择在线账户");
        if ui.button("全选").small().ghost().clicked() {
            *picked = choices.into_iter().map(|choice| choice.key).collect();
        }
        if ui.button("清空选择").small().ghost().disabled(picked.is_empty()).clicked() {
            picked.clear();
        }
    }

    /// 账户分组,点一下整组勾选。数字是选了几个、能选几个。
    fn groups(ui: &mut Ui<'_>, cx: &Cx<'_>, picked: &mut Vec<String>, choices: &[Choice]) {
        if cx.data.groups.is_empty() {
            return;
        }
        let of: HashMap<&str, &str> =
            cx.data.rows.iter().map(|row| (row.key.as_str(), row.group_id.as_str())).collect();
        ui.scroll().w_fill().max_h(GROUPS).children(|ui| {
            ui.flow().w_fill().gap(6).children(|ui| {
                for group in &cx.data.groups {
                    let inside = |choice: &&Choice| of.get(choice.key.as_str()) == Some(&group.id.as_str());
                    let online: Vec<&Choice> = choices.iter().filter(inside).collect();
                    let free = |choice: &&Choice| choice.locked.is_empty() || picked.contains(&choice.key);
                    let members: Vec<&Choice> = online.iter().copied().filter(free).collect();
                    let on = members.iter().filter(|choice| picked.contains(&choice.key)).count();
                    let name = &group.name;
                    let button = ui.button(format_args!("{name} {on}/{}", members.len())).small();
                    let button = if on > 0 && on == members.len() { button.primary() } else { button.outline() };
                    let button = button.disabled(members.is_empty());
                    let button = match (online.first(), members.is_empty()) {
                        (None, _) => button.tooltip("组里没有在线的账号"),
                        (Some(choice), true) => button.tooltip(choice.locked),
                        _ => button,
                    };
                    if button.clicked() {
                        toggle_group(picked, &members, choices);
                    }
                }
            });
        });
    }

    fn list(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>, picked: &mut Vec<String>, choices: &[Choice]) {
        ui.column().w_fill().gap(8).children(|ui| {
            Self::groups(ui, cx, picked, choices);
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                let input = ui.text_input(&mut self.search).placeholder("搜索账号").icon(IconName::Search);
                input.clearable().small().autofocus().w_fill();
                ui.checkbox(&mut self.only_picked, "只看已选");
            });
            let search = self.search.trim().to_lowercase();
            let shown: Vec<&Choice> = choices
                .iter()
                .filter(|choice| choice.name.to_lowercase().contains(&search))
                .filter(|choice| !self.only_picked || picked.contains(&choice.key))
                .collect();
            if shown.is_empty() {
                ui.row().w_fill().py(16).justify_center().children(|ui| {
                    ui.text("没有账号").text_sm().muted();
                });
            }
            let theme = ui.theme();
            let height = shown.len().min(SHOWN) as f32 * ROW;
            ui.list(shown.len()).row_height(ROW).h(height).show(|ui, at| {
                let choice = shown[at];
                let mut on = picked.contains(&choice.key);
                let locked = !on && !choice.locked.is_empty();
                let row = ui.row().w_fill().h(ROW).px(8).gap(8).items_center().rounded_md();
                let row = row.disabled(locked).hover(|style| style.bg(theme.muted));
                let (ticked, row) = row.children_with_response(|ui| {
                    let ticked = ui.checkbox(&mut on, "").aria_label(&choice.name).changed();
                    ui.text(&choice.name).truncate().w_fill();
                    let note = if locked { choice.locked } else { &choice.note };
                    ui.text(note).text_sm().muted();
                    ticked
                });
                if (ticked || row.clicked()) && !locked {
                    toggle(picked, &choice.key);
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_how_many_are_picked() {
        let choice =
            |key: &str| Choice { key: key.into(), name: key.into(), note: "余额 1".into(), locked: "", kind: 0 };
        let choices: Vec<Choice> = ["a", "b", "c"].map(choice).into();
        let mut picked = Vec::new();
        assert_eq!(summary(&picked, &choices), (None, String::new()));
        toggle(&mut picked, "c");
        assert_eq!(summary(&picked, &choices), (None, "c · 余额 1".into()));
        toggle(&mut picked, "a");
        assert_eq!(summary(&picked, &choices), (Some(2), "c、a".into()), "按选的先后");
        toggle(&mut picked, "c");
        assert_eq!(picked, ["a"]);
    }

    #[test]
    fn groups_are_picked_as_a_whole() {
        let choice = |(key, kind): (&str, i64)| Choice {
            key: key.into(),
            name: key.into(),
            note: String::new(),
            locked: "",
            kind,
        };
        let choices: Vec<Choice> = [("a", 1), ("b", 23), ("c", 23), ("d", 1)].map(choice).into();
        let group: Vec<&Choice> = choices[1..].iter().collect();
        let mut picked = Vec::new();
        toggle_group(&mut picked, &group, &choices);
        assert_eq!(picked, ["b", "c"], "币种跟着组里第一个");
        // 选好以后别的币种就锁上了,不算组里能选的
        toggle_group(&mut picked, &group[..2], &choices);
        assert!(picked.is_empty());
        let mut picked = vec!["a".to_owned()];
        toggle_group(&mut picked, &group, &choices);
        assert_eq!(picked, ["a", "d"], "先选的还在最前面");
        toggle_group(&mut picked, &group[2..], &choices);
        assert_eq!(picked, ["a"], "不动组外的");
    }
}
