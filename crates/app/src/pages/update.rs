//! 软件更新:侧边栏的提示、更新窗口、「运行设置」里的一栏。点了更新才下载。

use std::time::Duration;

use cpui::{IconName, Ui};
use tokio_util::sync::CancellationToken;

use super::Cx;
use crate::core::update::{self, Found, UpdateEvent};
use crate::log::Level;

const DIALOG: &str = "update";
/// 等任务做完时多久看一次
const WAIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Stage {
    #[default]
    Idle,
    Checking,
    /// 下载了多少字节
    Downloading(u64),
    /// 下载好了,等重启
    Ready,
}

#[derive(Default)]
pub struct Updates {
    stage: Stage,
    found: Option<Found>,
    /// 查过,没有新版本
    latest: bool,
    error: String,
    stop: CancellationToken,
    /// 刚查到,还没弹提示
    announce: bool,
    /// 刚下载好,窗口还开着就直接重启
    fresh: bool,
}

#[cfg(test)]
impl Updates {
    pub fn pretend_downloading(&mut self) {
        self.stage = Stage::Downloading(0);
    }

    pub fn is_ready(&self) -> bool {
        self.stage == Stage::Ready
    }
}

fn megabytes(bytes: u64) -> f64 {
    bytes as f64 / 1024.0 / 1024.0
}

fn percent(got: u64, size: u64) -> u64 {
    got * 100 / size.max(1)
}

impl Updates {
    pub fn check(&mut self, cx: &mut Cx<'_>) {
        if self.stage == Stage::Idle {
            self.stage = Stage::Checking;
            self.error.clear();
            cx.core.check_update();
        }
    }

    pub fn handle(&mut self, event: UpdateEvent, cx: &mut Cx<'_>) {
        match event {
            UpdateEvent::Checked(result) => {
                self.stage = Stage::Idle;
                self.latest = matches!(result, Ok(None));
                match result {
                    Ok(Some(found)) => {
                        cx.log.push(Level::Info, format!("有新版本 {}，点左下角更新", found.version));
                        self.announce = self.found.as_ref() != Some(&found);
                        self.found = Some(found);
                    }
                    Ok(None) => self.found = None,
                    Err(error) => {
                        cx.log.push(Level::Info, format!("没查到有没有新版本：{error}。不影响使用"));
                        self.error = format!("没查到有没有新版本：{error}");
                    }
                }
            }
            UpdateEvent::Progress(got) => {
                if let Stage::Downloading(now) = &mut self.stage {
                    *now = got;
                }
            }
            UpdateEvent::Downloaded(Ok(())) => {
                (self.stage, self.fresh) = (Stage::Ready, true);
                cx.log.push(Level::Success, "新版本下载好了，校验通过");
            }
            UpdateEvent::Downloaded(Err(error)) => {
                self.stage = Stage::Idle;
                if !self.stop.is_cancelled() {
                    cx.log.push(Level::Warn, format!("新版本没下载成：{error}"));
                    self.error = format!("没下载成：{error}");
                }
            }
        }
    }

    /// 侧边栏最下面,版本号上面;没有新版本就不占地方。侧边栏收起时(`folded`)只有图标。
    pub fn sidebar(&mut self, ui: &mut Ui<'_>, folded: bool) {
        let Some(found) = &self.found else { return };
        if std::mem::take(&mut self.announce) {
            ui.toast(format_args!("有新版本 {}，点左下角更新", found.version));
        }
        let label = match self.stage {
            Stage::Downloading(got) => format!("正在下载 {}%", percent(got, found.size)),
            Stage::Ready => "重启完成更新".to_owned(),
            _ => format!("更新到 {}", found.version),
        };
        if folded {
            let button = ui.button(&label).icon(IconName::Refresh).icon_only().small().outline();
            if button.tooltip(&label).clicked() {
                ui.open_dialog(DIALOG);
            }
            return;
        }
        ui.row().w_fill().px(8).children(|ui| {
            if ui.button(label).icon(IconName::Refresh).small().outline().clicked() {
                ui.open_dialog(DIALOG);
            }
        });
    }

    pub fn dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        let Some(found) = self.found.clone() else { return };
        let working = cx.core.working();
        let mut restart = std::mem::take(&mut self.fresh) && working.is_empty() && ui.is_dialog_open(DIALOG);
        ui.dialog(DIALOG).title(format_args!("更新到 {}", found.version)).children(|ui| {
            ui.column().w(472).gap(12).children(|ui| {
                let size = megabytes(found.size);
                ui.text(format_args!("现在是 v{}，新版本 {size:.1} MB。", env!("CARGO_PKG_VERSION"))).muted();
                if !found.notes.is_empty() {
                    ui.scroll().w_fill().max_h(240).children(|ui| {
                        ui.text(&found.notes);
                    });
                }
                ui.text(format_args!(
                    "更新会重启软件，账号数据不动，但购物车和没保存的输入会清空。旧版留作 {}，新版打不开时可以用它。",
                    update::old_name()
                ))
                .text_sm()
                .muted();
                if !self.error.is_empty() {
                    ui.alert(&self.error).danger();
                }
                match self.stage {
                    Stage::Downloading(got) => {
                        ui.progress(got as f64 / found.size as f64);
                        ui.text(format_args!("已下载 {:.1} / {size:.1} MB", megabytes(got))).text_sm().muted();
                    }
                    Stage::Ready if !working.is_empty() => {
                        ui.alert(format_args!("正在做：{}。做完才能重启。", working.join("、")))
                            .title("新版本下载好了");
                        ui.request_repaint_after(WAIT);
                    }
                    _ => {}
                }
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.spacer();
                    if let Stage::Downloading(_) = self.stage {
                        let stopping = self.stop.is_cancelled();
                        if ui.button("取消下载").outline().disabled(stopping).clicked() {
                            self.stop.cancel();
                        }
                        return;
                    }
                    if ui.button("以后再说").outline().clicked() {
                        ui.close_dialog(DIALOG);
                    }
                    if self.stage == Stage::Ready {
                        restart |= ui.button("重启").primary().disabled(!working.is_empty()).clicked();
                    } else if ui.button("更新并重启").primary().disabled(self.stage != Stage::Idle).clicked() {
                        self.error.clear();
                        self.stop = CancellationToken::new();
                        self.stage = Stage::Downloading(0);
                        cx.core.download_update(found.clone(), self.stop.clone());
                    }
                });
            });
        });
        // 关上之后不会再有新的付款、发货开始;刚好又有活在做就先不重启
        if restart && cx.core.close_work() {
            match update::install() {
                Ok(()) => ui.quit(),
                Err(error) => {
                    cx.core.reopen_work();
                    cx.log.push(Level::Error, format!("没更新成：{error}"));
                    (self.stage, self.error) = (Stage::Idle, format!("没更新成：{error}"));
                }
            }
        }
    }

    pub fn settings(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        ui.card().children(|ui| {
            ui.heading("软件更新");
            let text = match &self.found {
                Some(found) => format!("现在是 v{}，有新版本 {}", env!("CARGO_PKG_VERSION"), found.version),
                None if self.latest => format!("现在是 v{}，已经是最新版本", env!("CARGO_PKG_VERSION")),
                None => format!("现在是 v{}", env!("CARGO_PKG_VERSION")),
            };
            ui.text(text);
            ui.text("打开软件时会去 GitHub 看一次有没有新版本，点了更新才下载。").muted();
            let mut routes = vec![(String::new(), "跟随系统代理".to_owned())];
            routes.extend(cx.data.proxies.proxies.iter().filter(|proxy| proxy.enabled).map(|proxy| {
                let notes = if proxy.notes.is_empty() { String::new() } else { format!("（{}）", proxy.notes) };
                (proxy.id.clone(), format!("{}{notes}", proxy.address()))
            }));
            let mut route = cx.core.update_proxy();
            if !routes.iter().any(|(id, _)| *id == route) {
                route.clear();
            }
            ui.field("连 GitHub 用的代理").description("连不上或太慢时，可以换成代理管理里的一个。").children(|ui| {
                if ui.select(&mut route, &routes).w(320).changed()
                    && let Err(error) = cx.core.set_update_proxy(&route)
                {
                    cx.failed(ui, format!("没存上：{error}"));
                }
            });
            if !self.error.is_empty() {
                ui.alert(&self.error).danger();
            }
            ui.row().gap(8).children(|ui| {
                let checking = self.stage == Stage::Checking;
                let button = ui.button("检查更新").icon(IconName::Refresh).outline().loading(checking);
                if button.disabled(!matches!(self.stage, Stage::Idle | Stage::Checking)).clicked() {
                    self.check(cx);
                }
                if self.found.is_some() && ui.button("查看新版本").primary().clicked() {
                    ui.open_dialog(DIALOG);
                }
            });
        });
    }
}
