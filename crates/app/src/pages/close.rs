//! 关窗口:有任务没做完、或开着自动发货时先问一下。

use std::time::Duration;

use cpui::Ui;

use super::Cx;
use crate::core::Core;

const DIALOG: &str = "close";
/// 窗口开着时多久看一次任务做完没有
const REFRESH: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Stage {
    #[default]
    Open,
    Asking,
    /// 不再开始新任务,手上的做完就关
    Waiting,
}

#[derive(Default)]
pub struct Closing {
    stage: Stage,
}

impl Closing {
    /// 用户点了关闭。返回能不能马上关,不能就先问。
    pub fn requested(&mut self, core: &Core) -> bool {
        if self.stage == Stage::Waiting {
            return false;
        }
        if !core.delivering() && core.close_work() {
            return true;
        }
        self.stage = Stage::Asking;
        false
    }

    /// 选了「做完再关」,现在都做完了。
    pub fn finished(&self, core: &Core) -> bool {
        self.stage == Stage::Waiting && core.close_work()
    }

    pub fn dialog(&mut self, ui: &mut Ui<'_>, cx: &mut Cx<'_>) {
        if self.stage != Stage::Open && !ui.is_dialog_open(DIALOG) {
            ui.open_dialog(DIALOG);
        }
        let (working, waiting) = (cx.core.working(), self.stage == Stage::Waiting);
        let delivering = cx.core.delivering();
        let title = match (waiting, working.is_empty()) {
            (true, _) => "做完就关闭",
            (false, false) => "还有任务没做完",
            (false, true) => "关闭软件？",
        };
        let (mut cancel, mut wait, mut quit) = (false, false, false);
        ui.dialog(DIALOG).title(title).children(|ui| {
            ui.column().w(472).gap(12).children(|ui| {
                if !working.is_empty() {
                    ui.alert(format_args!("正在做：{}。", working.join("、")));
                }
                if waiting {
                    ui.text("不再开始新任务，手上的做完后自动关闭。");
                } else if !working.is_empty() {
                    ui.text("「做完再关」不再开始新任务，手上的做完后自动关闭。");
                } else if !delivering {
                    ui.text("任务都做完了，可以关闭。");
                }
                if delivering {
                    ui.text("关闭后不再自动发货，下次打开软件才接着发。");
                }
                if !working.is_empty() {
                    ui.text("「仍然关闭」马上退出，没做完的会中断；正在付款的话，付款结果可能没记下来。")
                        .text_sm()
                        .muted();
                }
                ui.row().w_fill().gap(8).children(|ui| {
                    ui.spacer();
                    if waiting {
                        // 「做完再关」的位置换成不要紧的按钮,连点两下不会变成强行关闭
                        quit = ui.button("仍然关闭").danger().clicked();
                        cancel = ui.button("先不关了").outline().clicked();
                        return;
                    }
                    cancel = ui.button("取消").outline().clicked();
                    if working.is_empty() {
                        quit = ui.button("关闭").primary().clicked() && cx.core.close_work();
                        return;
                    }
                    quit = ui.button("仍然关闭").danger().clicked();
                    wait = ui.button("做完再关").primary().clicked();
                });
            });
        });
        if self.stage == Stage::Open {
            return;
        }
        ui.request_repaint_after(REFRESH);
        // 等着关的时候点到外面不算数,要点「先不关了」
        cancel |= !waiting && ui.dialog_dismissed(DIALOG);
        if quit {
            ui.quit();
        } else if wait {
            cx.core.drain_work();
            self.stage = Stage::Waiting;
        } else if cancel {
            cx.core.reopen_work();
            self.stage = Stage::Open;
            ui.close_dialog(DIALOG);
        }
    }
}
