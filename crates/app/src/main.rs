//! Rsteam 入口。
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod core;
mod log;
mod logo;
mod memory;
mod money;
mod pages;
mod shell;
mod theme;

use cpui::{Bitmap, Options};

/// 软件的名字,也是窗口标题
const TITLE: &str = "Rsteam";

fn main() -> Result<(), cpui::Error> {
    let home = core::home();
    // 一直占到进程退出:更新后重启的新版会等到这时才打开数据
    let Some(_claim) = core::single::claim(&home, TITLE) else { return Ok(()) };
    let (light, dark) = theme::themes();
    let options = Options::new(TITLE).size(1300, 820).min_size(860, 560).centered().themes(light, dark);
    let options = match Bitmap::from_rgba(128, 128, logo::rasterize(128)) {
        Some(icon) => options.icon(icon),
        None => options,
    };
    let mut app = app::ToolApp::new(store::Store::open(&home));
    app.restore();
    cpui::run(options, app)?;
    // 到这里窗口和数据库都关好了
    core::update::launch();
    Ok(())
}
