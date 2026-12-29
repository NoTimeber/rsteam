//! 代理管理:代理池、代理组、检测。

use std::collections::{BTreeSet, HashSet};

use chrono::{Local, TimeZone};
use cpui::{Align, Color, IconName, Style, TableColumn, Ui};
use store::proxies::{Candidates, CheckStatus, Config, Kind, Protocol, Proxy, ProxyGroup};

use super::{Cx, footer, icon_button, tick, to_ids, to_rows};

const ALL: &str = "*";
/// 代理列表每行多高,表头也一样
const ROW: f32 = 48.0;
/// 弹窗里内容的宽度
const FORM: f32 = 472.0;
const COLORS: [(&str, u32); 8] = [
    ("amber", 0xf5_9e0b),
    ("blue", 0x3b_82f6),
    ("green", 0x22_c55e),
    ("red", 0xef_4444),
    ("violet", 0x8b_5cf6),
    ("cyan", 0x06_b6d4),
    ("pink", 0xec_4899),
    ("gray", 0x6b_7280),
];
const PROTOCOLS: [(Protocol, &str); 3] =
    [(Protocol::Http, "HTTP"), (Protocol::Https, "HTTPS"), (Protocol::Socks5, "SOCKS5")];

enum Act {
    Edit(Box<Proxy>),
    Check(Vec<Proxy>),
    Enable(String, bool),
    Remove(BTreeSet<String>),
}

pub struct ProxiesPage {
    search: String,
    group: String,
    picked: BTreeSet<String>,
    checking: HashSet<String>,
    form: Proxy,
    form_groups: BTreeSet<String>,
    import_text: String,
    error: String,
    removing: BTreeSet<String>,
    /// 要删的代理组:id 和名字
    removing_group: (String, String),
    /// 删了会影响哪些账号;打开确认框时算好
    impact: String,
    /// 正在改的代理组;id 为空是新建
    group_form: Option<(String, String, String)>,
}

impl Default for ProxiesPage {
    fn default() -> Self {
        Self {
            search: String::new(),
            group: ALL.to_owned(),
            picked: BTreeSet::new(),
            checking: HashSet::new(),
            form: Proxy::default(),
            form_groups: BTreeSet::new(),
            import_text: String::new(),
            error: String::new(),
            removing: BTreeSet::new(),
            removing_group: (String::new(), String::new()),
            impact: String::new(),
            group_form: None,
        }
    }
}

fn color_of(name: &str) -> Color {
    let known = COLORS.iter().find(|(known, _)| *known == name).unwrap_or(&COLORS[7]);
    Color::hex(known.1)
}

fn dot(ui: &mut Ui<'_>, color: Color) {
    ui.column().w(10).h(10).rounded_full().bg(color).children(|_| {});
}

/// 上次检测看到的出口 IP。
fn exit(proxy: &Proxy) -> Option<String> {
    let check = proxy.check.as_ref().filter(|check| !check.ip.is_empty())?;
    Some(match check.ips.len() {
        0 | 1 => format!("{} {}", check.ip, check.country),
        count => format!("{} 等 {count} 个 {}", check.ip, check.country),
    })
}

/// 列表每行开头的方块,颜色看检测结果。
fn tile(ui: &mut Ui<'_>, proxy: &Proxy) {
    let theme = ui.theme();
    let color = match &proxy.check {
        _ if !proxy.enabled => theme.muted_foreground,
        Some(check) if check.status == CheckStatus::Healthy => theme.success,
        Some(_) => theme.danger,
        None => theme.muted_foreground,
    };
    let tile = ui.row().w(32).h(32).items_center().justify_center().rounded_md().bg(color.alpha(0.12));
    tile.children(|ui| {
        ui.icon(IconName::Globe).text_color(color);
    });
}

impl ProxiesPage {
    #[cfg(test)]
    pub fn picked(&self) -> usize {
        self.picked.len()
    }

    #[cfg(test)]
    pub fn impact(&self) -> &str {
        &self.impact
    }

    pub fn checked(&mut self, id: &str) {
        self.checking.remove(id);
    }

    pub fn show(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        self.picked.retain(|id| cx.data.proxies.find(id).is_some());
        if self.group != ALL && !cx.data.proxies.groups.iter().any(|group| group.id == self.group) {
            ALL.clone_into(&mut self.group);
        }
        let mut act = None;
        ui.column().fill().p(24).gap(14).children(|ui| {
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.title("代理管理");
                ui.spacer();
                if ui.button("代理组").icon(IconName::Folder).outline().clicked() {
                    ui.open_dialog("proxy-groups");
                }
                if ui.button("批量导入").icon(IconName::Upload).outline().clicked() {
                    self.open_form(ui, "proxy-import", Proxy::default());
                }
                if ui.button("添加代理").icon(IconName::Plus).primary().clicked() {
                    self.open_form(ui, "proxy", Proxy::default());
                }
            });
            if cx.data.proxies.proxies.is_empty() && cx.data.proxies.used() {
                ui.empty("代理都删了")
                    .icon(IconName::Globe)
                    .description("为免暴露真实 IP，没设成直连的账号现在不登录、不发 Steam 请求。添加代理后恢复，指定过代理的账号要重新选。")
                    .children(|ui| {
                        if ui.button("不用代理了，改回直连").outline().clicked() {
                            ui.open_dialog("go-direct");
                        }
                    });
                return;
            }
            if cx.data.proxies.proxies.is_empty() {
                ui.empty("还没有代理")
                    .icon(IconName::Globe)
                    .description(
                        "没有代理时所有账号都直连 Steam。支持 HTTP、HTTPS 和 SOCKS5 代理，只有 Steam 的流量走代理。",
                    )
                    .children(|_| {});
                return;
            }
            stats(ui, cx);
            self.filters(ui, cx, &mut act);
            self.table(ui, cx, &mut act);
            footer(ui, "没单独绑定的账号自动从启用的代理里分，同一个账号一直用同一个，连不上 Steam 才自动换");
        });
        self.proxy_dialog(ui, cx);
        self.import_dialog(ui, cx);
        self.groups_dialog(ui, cx);
        self.remove_dialog(ui, cx);
        let direct = ui
            .alert_dialog("go-direct", "改回直连？")
            .description(
                "没指定过代理的账号会用你的真实 IP 连 Steam。指定过代理的账号仍会拒绝登录，要到账户管理重新设置。",
            )
            .confirm("改回直连")
            .cancel("取消")
            .danger()
            .confirmed();
        if direct {
            cx.change_proxies(ui, |config| {
                config.go_direct();
                Ok(())
            });
        }
        match act {
            Some(Act::Edit(proxy)) => self.open_form(ui, "proxy", *proxy),
            Some(Act::Check(proxies)) => {
                let fresh: Vec<Proxy> =
                    proxies.into_iter().filter(|proxy| self.checking.insert(proxy.id.clone())).collect();
                cx.core.check_proxies(fresh);
            }
            Some(Act::Enable(id, on)) => {
                cx.change_proxies(ui, |config| {
                    if let Some(proxy) = config.proxies.iter_mut().find(|proxy| proxy.id == id) {
                        proxy.enabled = on;
                    }
                    Ok(())
                });
            }
            Some(Act::Remove(ids)) => {
                self.impact = impact(cx, |config| config.remove_proxies(&ids));
                self.removing = ids;
                ui.open_dialog("remove-proxies");
            }
            None => {}
        }
    }

    fn open_form(&mut self, ui: &mut Ui<'_>, dialog: &str, proxy: Proxy) {
        self.form_groups = proxy.group_ids.iter().cloned().collect();
        self.form = proxy;
        self.error.clear();
        ui.open_dialog(dialog);
    }

    fn filters(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>, act: &mut Option<Act>) {
        let config = &cx.data.proxies;
        let mut groups = vec![(ALL.to_owned(), "全部代理组".to_owned())];
        groups.extend(config.groups.iter().map(|group| (group.id.clone(), group.name.clone())));
        ui.row().w_fill().gap(8).items_center().children(|ui| {
            ui.text_input(&mut self.search).placeholder("搜索地址或备注").icon(IconName::Search).clearable().w(220);
            ui.select(&mut self.group, &groups).w(150);
            ui.spacer();
            if !self.picked.is_empty() {
                ui.text(format_args!("已选 {}", self.picked.len())).muted();
                if ui.button("删除").icon(IconName::Trash).small().outline().clicked() {
                    *act = Some(Act::Remove(self.picked.clone()));
                }
            }
            let label = if self.picked.is_empty() { "检测全部" } else { "检测所选" };
            let busy = !self.checking.is_empty();
            let button = ui.button(label).icon(IconName::Refresh).small().outline().loading(busy);
            let tip = "点一行选中，按住 Ctrl 或 Shift 多选，就能只检测或删除选中的";
            if button.tooltip(tip).clicked() && !busy {
                let wanted = |proxy: &&Proxy| self.picked.is_empty() || self.picked.contains(&proxy.id);
                *act = Some(Act::Check(config.proxies.iter().filter(wanted).cloned().collect()));
            }
        });
    }

    fn table(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>, act: &mut Option<Act>) {
        let config = &cx.data.proxies;
        let search = self.search.trim().to_lowercase();
        let rows: Vec<&Proxy> = config
            .proxies
            .iter()
            .filter(|proxy| {
                (self.group == ALL || proxy.group_ids.contains(&self.group))
                    && (search.is_empty()
                        || proxy.address().to_lowercase().contains(&search)
                        || proxy.notes.to_lowercase().contains(&search))
            })
            .collect();
        if rows.is_empty() {
            ui.empty("没有符合条件的代理").icon(IconName::Search).children(|_| {});
            return;
        }
        let ids: Vec<&str> = rows.iter().map(|proxy| proxy.id.as_str()).collect();
        let mut selected = to_rows(&self.picked, &ids);
        let slots = cx.core.slots();
        // 窄窗口放不下出口这一列,写到地址下面那行
        let wide = ui.window_size().0 >= 1080.0;
        let mut columns = vec![
            TableColumn::new("代理").w_fill(),
            TableColumn::new("代理组").w(90),
            TableColumn::new("检测").w(68),
            TableColumn::new("出口").w(136),
            TableColumn::new("账号").w(40).align(Align::End),
            TableColumn::new("启用").w(44),
            TableColumn::new("操作").w(80).align(Align::End),
        ];
        if !wide {
            columns.remove(3);
        }
        // 有几行就多高,放不下才滚动;3 是边框和表头下面的线
        let height = (rows.len() + 1) as f32 * ROW + 3.0;
        let frame = ui.container(Style::column().w_fill().h_fill().max_h(height));
        let changed = frame.children(|ui| {
            let table = ui.table(&columns, rows.len()).row_height(ROW).h_fill().selection(&mut selected);
            let table = table.show(|line, index| {
                let proxy = rows[index];
                let kind = match proxy.kind {
                    Kind::Static => "静态".to_owned(),
                    Kind::Rotating if proxy.is_sticky() => format!("轮换 {} IP", proxy.pool_size),
                    Kind::Rotating => "轮换".to_owned(),
                };
                let mut about = format!("{} · {kind}", proxy.protocol.name().to_uppercase());
                if let Some(exit) = exit(proxy).filter(|_| !wide) {
                    about.push_str(&format!(" · 出口 {exit}"));
                }
                if !proxy.notes.is_empty() {
                    about.push_str(" · ");
                    about.push_str(&proxy.notes);
                }
                line.cell(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        tile(ui, proxy);
                        ui.column().w_fill().children(|ui| {
                            let theme = ui.theme();
                            let color = if proxy.enabled { theme.foreground } else { theme.muted_foreground };
                            ui.text(proxy.address()).font_medium().text_color(color).truncate();
                            ui.text(&about).text_sm().muted().truncate().tooltip(&about);
                        });
                    });
                });
                line.cell(|ui| {
                    ui.row().gap(4).items_center().children(|ui| {
                        for group in config.groups.iter().filter(|group| proxy.group_ids.contains(&group.id)) {
                            dot(ui, color_of(&group.color));
                            ui.text(&group.name).text_sm().truncate();
                        }
                    });
                });
                let check = proxy.check.as_ref();
                line.cell(|ui| {
                    if self.checking.contains(&proxy.id) {
                        ui.badge("检测中").primary();
                        return;
                    }
                    let when = check
                        .and_then(|check| Local.timestamp_millis_opt(check.checked_at).single())
                        .map(|at| at.format("%m-%d %H:%M 检测").to_string())
                        .unwrap_or_default();
                    match check {
                        None => drop(ui.badge("没测过")),
                        Some(check) if check.status == CheckStatus::Healthy => {
                            drop(ui.badge(format_args!("{} ms", check.latency_ms)).success().tooltip(when));
                        }
                        Some(check) => {
                            drop(ui.badge("不通").danger().tooltip(format_args!("{}\n{when}", check.error)));
                        }
                    }
                });
                if wide {
                    match exit(proxy) {
                        Some(exit) => line.text(exit).truncate(),
                        None => line.text("—").muted(),
                    };
                }
                line.text(slots.values().filter(|slot| slot.proxy_id == proxy.id).count());
                line.cell(|ui| {
                    let mut on = proxy.enabled;
                    if ui.switch(&mut on, "").aria_label("启用").changed() {
                        *act = Some(Act::Enable(proxy.id.clone(), on));
                    }
                });
                line.cell(|ui| {
                    ui.row().gap(0).children(|ui| {
                        if icon_button(ui, IconName::Refresh, "检测", !self.checking.contains(&proxy.id)) {
                            *act = Some(Act::Check(vec![proxy.clone()]));
                        }
                        if icon_button(ui, IconName::Edit, "编辑", true) {
                            *act = Some(Act::Edit(Box::new(proxy.clone())));
                        }
                        if icon_button(ui, IconName::Trash, "删除", true) {
                            *act = Some(Act::Remove(BTreeSet::from([proxy.id.clone()])));
                        }
                    });
                });
            });
            table.response().changed()
        });
        if changed {
            self.picked = to_ids(&selected, &ids);
        } else {
            self.picked.retain(|id| ids.contains(&id.as_str()));
        }
    }

    /// 单个和批量共用的设置:类型、IP 数、限速、代理组。
    fn shared_fields(&mut self, ui: &mut Ui<'_>, cx: &Cx<'_>) {
        let form = &mut self.form;
        ui.row().w_fill().gap(12).items_start().children(|ui| {
            half(ui, |ui| {
                ui.field("类型").children(|ui| {
                    ui.segmented(&mut form.kind).children(|kinds| {
                        kinds.item(Kind::Static, "静态 IP");
                        kinds.item(Kind::Rotating, "轮换 IP");
                    });
                });
            });
            half(ui, |ui| {
                ui.field("每分钟最多登录几次").description("超过就排队，0 为不限。").children(|ui| {
                    ui.number_input(&mut form.logins_per_minute, 0..=10_000).no_steppers().w_fill();
                });
            });
        });
        if form.kind == Kind::Rotating {
            ui.field("IP 数量")
                .description("填了就给每个账号固定一个 IP：地址或用户名里用 {n} 写编号的位置，webshare 的 -rotate 会自动换。0 为每次连接都换。")
                .children(|ui| {
                    ui.number_input(&mut form.pool_size, 0..=100_000).no_steppers().w(230);
                });
        }
        if !cx.data.proxies.groups.is_empty() {
            ui.field("代理组").children(|ui| {
                ui.flow().w_fill().gap(10).children(|ui| {
                    for group in &cx.data.proxies.groups {
                        tick(ui, &mut self.form_groups, &group.id, &group.name);
                    }
                });
            });
        }
        if !self.error.is_empty() {
            ui.alert(&self.error).danger();
        }
    }

    fn proxy_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let mut save = false;
        let title = if self.form.id.is_empty() { "添加代理" } else { "编辑代理" };
        ui.dialog("proxy").title(title).children(|ui| {
            ui.column().w(FORM).gap(14).children(|ui| {
                let form = &mut self.form;
                ui.row().w_fill().gap(12).children(|ui| {
                    ui.column().w(100).children(|ui| {
                        ui.field("协议").children(|ui| {
                            ui.select(&mut form.protocol, &PROTOCOLS).w_fill();
                        });
                    });
                    ui.column().w_fill().children(|ui| {
                        ui.field("主机").children(|ui| {
                            ui.text_input(&mut form.host).placeholder("proxy.example.com").w_fill();
                        });
                    });
                    ui.column().w(90).children(|ui| {
                        ui.field("端口").children(|ui| {
                            ui.number_input(&mut form.port, 0..=u16::MAX).no_steppers().w_fill();
                        });
                    });
                });
                ui.row().w_fill().gap(12).children(|ui| {
                    half(ui, |ui| {
                        ui.field("用户名").children(|ui| {
                            ui.text_input(&mut form.username).placeholder("没有就不填").w_fill();
                        });
                    });
                    half(ui, |ui| {
                        ui.field("密码").children(|ui| {
                            ui.text_input(&mut form.password).password().revealable().w_fill();
                        });
                    });
                });
                ui.field("备注").children(|ui| {
                    ui.text_input(&mut form.notes).placeholder("选填，会显示在列表里").w_fill();
                });
                self.shared_fields(ui, cx);
            });
            save = buttons(ui, "proxy", "保存");
        });
        if save {
            let mut proxy = self.form.clone();
            proxy.group_ids = self.form_groups.iter().cloned().collect();
            let result = {
                let store = cx.core.store();
                store.proxies().and_then(|mut config| {
                    // 表单打开期间开关可能被拨过
                    if let Some(current) = config.find(&proxy.id) {
                        proxy.enabled = current.enabled;
                        proxy.check.clone_from(&current.check);
                    }
                    config.save_proxy(proxy)?;
                    store.set_proxies(&config)
                })
            };
            match result {
                Ok(()) => {
                    cx.reload();
                    ui.close_dialog("proxy");
                    cx.done(ui, "代理已保存");
                }
                Err(error) => self.error = error.to_string(),
            }
        }
        if !ui.is_dialog_open("proxy") && !ui.is_dialog_open("proxy-import") {
            self.form = Proxy::default();
        }
    }

    fn import_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let mut save = false;
        ui.dialog("proxy-import").title("批量导入代理").children(|ui| {
            ui.column().w(FORM).gap(14).children(|ui| {
                ui.text("每行一个：host:port、host:port:用户名:密码，或 socks5://用户名:密码@host:port。").muted();
                ui.text_input(&mut self.import_text).multiline(7).max_rows(10).mono().w_fill();
                ui.field("默认协议").description("没写 http://、https:// 或 socks5:// 前缀的行用这个。").children(
                    |ui| {
                        ui.select(&mut self.form.protocol, &PROTOCOLS).w(120);
                    },
                );
                self.shared_fields(ui, cx);
            });
            save = buttons(ui, "proxy-import", "导入");
        });
        if save {
            let mut template = self.form.clone();
            template.group_ids = self.form_groups.iter().cloned().collect();
            let text = std::mem::take(&mut self.import_text);
            if let Some(result) = cx.change_proxies(ui, |config| config.import(&text, &template)) {
                if result.errors.is_empty() {
                    ui.close_dialog("proxy-import");
                } else {
                    let lines: Vec<String> =
                        result.errors.iter().take(8).map(|(line, error)| format!("第 {line} 行：{error}")).collect();
                    self.error = lines.join("\n");
                    // 只留下没导进去的行,改了可以直接再导
                    let failed: Vec<&str> =
                        result.errors.iter().filter_map(|(line, _)| text.lines().nth(line - 1)).collect();
                    self.import_text = failed.join("\n");
                }
                cx.done(ui, format!("新增 {} 个代理，跳过 {} 个重复的", result.added, result.duplicates));
            }
        }
        if !ui.is_dialog_open("proxy-import") {
            self.import_text = String::new();
        }
    }

    fn remove_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let confirmed = ui
            .alert_dialog("remove-proxies", format_args!("删除 {} 个代理？", self.removing.len()))
            .description(&self.impact)
            .confirm("删除")
            .cancel("取消")
            .danger()
            .confirmed();
        if confirmed {
            let ids = std::mem::take(&mut self.removing);
            cx.change_proxies(ui, |config| {
                config.remove_proxies(&ids);
                Ok(())
            });
        }
        let (id, name) = &self.removing_group;
        let confirmed = ui
            .alert_dialog("remove-proxy-group", format_args!("删除代理组「{name}」？"))
            .description(&self.impact)
            .confirm("删除")
            .cancel("取消")
            .danger()
            .confirmed();
        if confirmed {
            cx.change_proxies(ui, |config| {
                config.remove_group(id);
                Ok(())
            });
        }
    }

    fn groups_dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let (mut save, mut remove, mut link) = (false, None, None);
        ui.dialog("proxy-groups").title("代理组").children(|ui| {
            ui.column().w(FORM).gap(14).children(|ui| match &mut self.group_form {
                Some((id, name, color)) => {
                    ui.field("名字").children(|ui| {
                        ui.text_input(name).w_fill().autofocus();
                    });
                    ui.field("颜色").children(|ui| {
                        ui.row().gap(8).children(|ui| {
                            for (key, _) in COLORS {
                                let on = color == key;
                                let ring = if on { ui.theme().foreground } else { ui.theme().border };
                                let swatch = ui.canvas(24, 24).focusable().aria_label(key).paint(|p| {
                                    p.rounded(cpui::Rect::new(0.0, 0.0, 24.0, 24.0), 12.0, ring);
                                    p.rounded(cpui::Rect::new(2.0, 2.0, 20.0, 20.0), 10.0, color_of(key));
                                });
                                if swatch.clicked() {
                                    key.clone_into(color);
                                }
                            }
                        });
                    });
                    if !id.is_empty() && !cx.data.groups.is_empty() {
                        ui.field("给这些账户分组用").description("里面没单独设置代理的账号会用这个代理组。").children(
                            |ui| {
                                ui.flow().w_fill().gap(10).children(|ui| {
                                    for group in &cx.data.groups {
                                        let linked = cx.data.proxies.account_groups.get(&group.id);
                                        let mut on = linked.is_some_and(|linked| linked.contains(id));
                                        if ui.checkbox(&mut on, &group.name).changed() {
                                            link = Some((group.id.clone(), id.clone(), on));
                                        }
                                    }
                                });
                            },
                        );
                    }
                    ui.row().w_fill().gap(8).children(|ui| {
                        ui.spacer();
                        if ui.button("返回").outline().clicked() {
                            save = false;
                            remove = Some(String::new());
                        }
                        if ui.button("保存").primary().disabled(name.trim().is_empty()).clicked() {
                            save = true;
                        }
                    });
                }
                None => {
                    if cx.data.proxies.groups.is_empty() {
                        ui.text("还没有代理组。建好以后，可以给账户分组或单个账号指定用哪一组代理。").muted();
                    } else {
                        ui.column().w_fill().bordered().rounded_lg().children(|ui| {
                            for (at, group) in cx.data.proxies.groups.iter().enumerate() {
                                if at > 0 {
                                    ui.separator();
                                }
                                match group_row(ui, &cx.data.proxies, group) {
                                    Some(GroupAct::Edit) => {
                                        self.group_form =
                                            Some((group.id.clone(), group.name.clone(), group.color.clone()));
                                    }
                                    Some(GroupAct::Remove) => remove = Some(group.id.clone()),
                                    None => {}
                                }
                            }
                        });
                    }
                    if ui.button("新建代理组").icon(IconName::Plus).outline().clicked() {
                        let color = COLORS[cx.data.proxies.groups.len() % COLORS.len()].0;
                        self.group_form = Some((String::new(), String::new(), color.to_owned()));
                    }
                }
            });
        });
        if save
            && let Some((id, name, color)) = &self.group_form
            && cx.change_proxies(ui, |config| config.save_group(id, name, color)).is_some()
        {
            self.group_form = None;
        }
        if let Some((account_group, id, on)) = link {
            cx.change_proxies(ui, |config| {
                let mut linked = config.account_groups.get(&account_group).cloned().unwrap_or_default();
                linked.retain(|other| *other != id);
                if on {
                    linked.push(id);
                }
                config.link_account_group(&account_group, linked);
                Ok(())
            });
        }
        match remove {
            Some(id) if id.is_empty() => self.group_form = None,
            Some(id) => {
                self.impact = format!("组里的代理会保留。\n{}", impact(cx, |config| config.remove_group(&id)));
                let name = cx.data.proxies.groups.iter().find(|group| group.id == id).map(|group| group.name.clone());
                self.removing_group = (id, name.unwrap_or_default());
                ui.open_dialog("remove-proxy-group");
            }
            None => {}
        }
        if !ui.is_dialog_open("proxy-groups") {
            self.group_form = None;
        }
    }
}

/// 弹窗里并排的两项,各占一半。
fn half(ui: &mut Ui<'_>, content: impl FnOnce(&mut Ui<'_>)) {
    ui.column().w((FORM - 12.0) / 2.0).children(content);
}

enum GroupAct {
    Edit,
    Remove,
}

/// 「代理组」窗口里的一行。
fn group_row(ui: &mut Ui<'_>, config: &Config, group: &ProxyGroup) -> Option<GroupAct> {
    let count = config.proxies.iter().filter(|proxy| proxy.group_ids.contains(&group.id)).count();
    let linked = config.account_groups.values().filter(|links| links.contains(&group.id)).count();
    let mut about = format!("{count} 个代理");
    if linked > 0 {
        about.push_str(&format!(" · {linked} 个账户分组在用"));
    }
    let mut act = None;
    ui.row().w_fill().h(56).px(14).gap(12).items_center().children(|ui| {
        dot(ui, color_of(&group.color));
        ui.column().w_fill().children(|ui| {
            ui.text(&group.name).font_medium().truncate();
            ui.text(about).text_sm().muted().truncate();
        });
        if icon_button(ui, IconName::Edit, "编辑", true) {
            act = Some(GroupAct::Edit);
        }
        if icon_button(ui, IconName::Trash, "删除代理组（代理保留）", true) {
            act = Some(GroupAct::Remove);
        }
    });
    act
}

/// 名字多了只列前面的。
fn list_names(names: &[&str]) -> String {
    const SHOWN: usize = 20;
    let more = if names.len() > SHOWN { "……".to_owned() } else { String::new() };
    format!("{}{more}", names[..names.len().min(SHOWN)].join("、"))
}

/// 这样删了以后哪些账号会受影响。
fn impact(cx: &Cx<'_>, remove: impl FnOnce(&mut Config)) -> String {
    let before = &cx.data.proxies;
    let mut after = before.clone();
    remove(&mut after);
    let slots = cx.core.slots();
    let pool_emptied = !before.pool().is_empty() && after.pool().is_empty();
    let (mut refused, mut fewer, mut moved, mut pool) = (vec![], vec![], vec![], vec![]);
    for row in &cx.data.rows {
        let name = row.name.as_str();
        if let Some(had) = before.chosen(name, &row.group_id) {
            let left = after.chosen(name, &row.group_id).unwrap_or_default();
            if left.len() == had.len() {
                continue;
            }
            if left.iter().any(|proxy| proxy.enabled) { fewer.push(name) } else { refused.push(name) }
        } else if before.candidates(name, &row.group_id) != Candidates::Direct {
            if pool_emptied {
                pool.push(name);
            } else if slots.get(&row.key).is_some_and(|slot| after.find(&slot.proxy_id).is_none()) {
                moved.push(name);
            }
        }
    }
    let lines: Vec<String> = [
        (refused, "个账号指定的代理就没有能用的了，会拒绝登录，要重新选代理"),
        (pool, "个账号用的代理池就空了，会拒绝登录，不会直连"),
        (fewer, "个账号指定的代理会变少，只用剩下的"),
        (moved, "个账号正自动用着它们，会换成代理池里别的代理"),
    ]
    .into_iter()
    .filter(|(names, _)| !names.is_empty())
    .map(|(names, what)| format!("{} {what}：{}。", names.len(), list_names(&names)))
    .collect();
    if lines.is_empty() { "不影响现有的账号。".to_owned() } else { lines.join("\n") }
}

fn stats(ui: &mut Ui<'_>, cx: &Cx<'_>) {
    let proxies = &cx.data.proxies.proxies;
    let count = |status: Option<CheckStatus>| {
        proxies.iter().filter(|proxy| proxy.check.as_ref().map(|check| check.status) == status).count()
    };
    let theme = ui.theme();
    let (good, bad) = (count(Some(CheckStatus::Healthy)), count(Some(CheckStatus::Unreachable)));
    let cells = [
        ("代理", proxies.len(), None),
        ("已启用", proxies.iter().filter(|proxy| proxy.enabled).count(), None),
        ("能用", good, (good > 0).then_some(theme.success)),
        ("不通", bad, (bad > 0).then_some(theme.danger)),
        ("没测过", count(None), None),
        ("用着的账号", cx.core.slots().len(), None),
    ];
    // 一整条,每格一样宽,中间用竖线隔开
    ui.row().w_fill().h(64).bg_surface().bordered().rounded_lg().items_center().children(|ui| {
        for (at, (label, value, color)) in cells.into_iter().enumerate() {
            if at > 0 {
                ui.column().w(1).h(32).bg(theme.border).children(|_| {});
            }
            ui.column().w_fill().px(16).gap(2).children(|ui| {
                ui.text(label).text_sm().muted().truncate();
                ui.text(value).text_size(18).font_semibold().text_color(color.unwrap_or(theme.foreground));
            });
        }
    });
}

fn buttons(ui: &mut Ui<'_>, dialog: &str, label: &str) -> bool {
    ui.row().w_fill().gap(8).children(|ui| {
        ui.spacer();
        if ui.button("取消").outline().clicked() {
            ui.close_dialog(dialog);
        }
        ui.button(label).primary().clicked()
    })
}
