//! 多选账号的框:平时只占一行,写着选了几个;点开是能搜索、勾选的列表。

use cpui::{CursorIcon, IconName, Ui};

/// 列表里一行多高,最多露出几行
const ROW: f32 = 32.0;
const SHOWN: usize = 9;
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

impl AccountPicker {
    /// 占满剩下的宽度。`hint` 是一个都没选时写的。
    pub fn show(&mut self, ui: &mut Ui<'_>, picked: &mut Vec<String>, choices: &[Choice], hint: &str) {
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
        ui.popover(&trigger).w(width).children(|ui| self.list(ui, picked, choices));
    }

    fn list(&mut self, ui: &mut Ui<'_>, picked: &mut Vec<String>, choices: &[Choice]) {
        ui.column().w_fill().gap(8).children(|ui| {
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
            ui.text(format_args!("已选 {} 个，共 {} 个", picked.len(), choices.len())).text_sm().muted();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_says_how_many_are_picked() {
        let choice = |key: &str| Choice { key: key.into(), name: key.into(), note: "余额 1".into(), locked: "" };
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
}
