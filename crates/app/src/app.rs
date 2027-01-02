//! 界面骨架:左侧导航、右侧页面、右下角的运行日志。

use crate::pages::{LOG_ROOM, setting};
use std::collections::HashMap;
use std::time::Duration;

use cpui::{App, AppControl, Appearance, Color, ColorStop, GradientShape, IconName, Motion, Rect, Side, Ui, Window};
use store::Store;

use crate::TITLE;
use crate::core::{Core, Event, Gc, Snapshot, Status};
use crate::log::{Level, Log};
use crate::logo;
use crate::memory;
use crate::pages::buygame::BuyGamePage;
use crate::pages::close::Closing;
use crate::pages::list::{self, PAGES, Page};
use crate::pages::purchase::PurchasePage;
use crate::pages::update::Updates;
use crate::pages::uu::UuPage;
use crate::pages::wallet::WalletPage;
use crate::pages::{Cx, accounts::AccountsPage, inventory::InventoryPage, market::MarketPage, proxies::ProxiesPage};

const APPEARANCES: [(Appearance, &str); 3] =
    [(Appearance::System, "跟随系统"), (Appearance::Light, "浅色"), (Appearance::Dark, "深色")];

const MEMORY_REFRESH: Duration = Duration::from_secs(2);

/// 侧边栏展开和收起时的宽度
const NAV: (f32, f32) = (208.0, 48.0);
/// 收起、展开用的秒数
const FOLD_SECONDS: f32 = 0.2;
const FOLDED_KEY: &str = "sidebar-folded";

pub struct ToolApp {
    page: Page,
    /// 侧边栏收起来,只剩图标
    folded: bool,
    appearance: Appearance,
    log: Log,
    core: Core,
    data: Snapshot,
    statuses: HashMap<String, Status>,
    /// 在线账号的 GC 连接
    gcs: HashMap<String, Gc>,
    /// 页面要求换到的那一页,画完再换
    go: Option<Page>,
    accounts: AccountsPage,
    proxies: ProxiesPage,
    inventory: InventoryPage,
    market: MarketPage,
    purchase: PurchasePage,
    uu: UuPage,
    buygame: BuyGamePage,
    wallet: WalletPage,
    updates: Updates,
    /// 窗口出来过了
    shown: bool,
    closing: Closing,
    probing: bool,
    /// 数据打不开的原因;有的话账号和代理都不能用
    broken: Option<String>,
    /// 测试时下一帧要打开的窗口
    #[cfg(test)]
    open_first: Option<&'static str>,
}

impl ToolApp {
    /// `store` 打不开时带着原因启动,界面上说明,不动原来的文件。
    pub fn new(store: store::Result<Store>) -> Self {
        let (store, mut broken) = match store {
            Ok(store) => (store, None),
            Err(error) => (Store::in_memory().expect("内存数据库"), Some(error.to_string())),
        };
        let core = Core::new(store);
        let data = core.snapshot().unwrap_or_else(|error| {
            broken = Some(error.to_string());
            Snapshot::default()
        });
        let folded = core.store().setting(FOLDED_KEY).ok().flatten().unwrap_or_default();
        let mut app = Self {
            page: Page::Accounts,
            folded,
            appearance: Appearance::System,
            log: Log::default(),
            core,
            data,
            statuses: HashMap::new(),
            gcs: HashMap::new(),
            go: None,
            accounts: AccountsPage::default(),
            proxies: ProxiesPage::default(),
            inventory: InventoryPage::default(),
            market: MarketPage::default(),
            purchase: PurchasePage::default(),
            uu: UuPage::default(),
            buygame: BuyGamePage::default(),
            wallet: WalletPage::default(),
            updates: Updates::default(),
            shown: false,
            closing: Closing::default(),
            probing: false,
            broken,
            #[cfg(test)]
            open_first: None,
        };
        app.write(Level::Info, format!("{TITLE} v{} 已启动", env!("CARGO_PKG_VERSION")));
        if let Some(error) = &app.broken {
            app.log.push(Level::Error, format!("数据打不开：{error}"));
        }
        app
    }

    /// 接着上次没核实的付款和开着的悠悠开关,再看看有没有新版本。账号不自动登录。
    pub fn restore(&mut self) {
        if self.broken.is_none() {
            self.core.check_time();
            self.core.start_uu();
            let Self { core, data, statuses, gcs, go, log, buygame, purchase, wallet, .. } = self;
            let mut cx = Cx { core, data, statuses, gcs, go, log };
            buygame.restore(&mut cx);
            purchase.restore(&mut cx);
            wallet.restore(&mut cx);
        }
        // 数据打不开时也查:新版本可能就是来修这个的
        let Self { core, data, statuses, gcs, go, log, updates, .. } = self;
        updates.check(&mut Cx { core, data, statuses, gcs, go, log });
    }

    fn write(&mut self, level: Level, text: impl Into<String>) {
        self.log.push(level, text);
    }

    /// 收下后台送来的。数据都是先存好再送来的,所以名单变了几次都只要读一次、处理一次。
    fn receive(&mut self) {
        let mut changed = false;
        let events = self.core.drain();
        if events.iter().any(|event| matches!(event, Event::Changed | Event::Checked(_))) {
            self.reload();
        }
        for event in events {
            let again = matches!(event, Event::Changed) && std::mem::replace(&mut changed, true);
            if !again {
                self.handle(event);
            }
        }
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::ProbeFinished(result) => {
                self.probing = false;
                match result {
                    Ok(probe) => {
                        let route =
                            if probe.used_fallback { "，目录服务不可用，走备用服务器" } else { "" };
                        let country = if probe.country.is_empty() { "未知" } else { &probe.country };
                        let text = format!(
                            "可以连上 Steam，用时 {:.1} 秒，出口地区 {country}{route}",
                            probe.elapsed.as_secs_f64()
                        );
                        self.write(Level::Success, text);
                    }
                    Err(error) => self.write(Level::Error, error),
                }
            }
            Event::Log(level, text) => self.write(level, text),
            Event::Status(key, status) => {
                // 每次上线都从没连开始
                self.gcs.remove(&key);
                self.statuses.insert(key, status);
            }
            Event::Gc(key, gc) => {
                self.gcs.insert(key, gc);
            }
            Event::Changed => {
                self.accounts.changed();
                let Self { core, data, statuses, gcs, go, log, uu, purchase, .. } = self;
                let cx = &mut Cx { core, data, statuses, gcs, go, log };
                uu.changed(cx);
                purchase.changed(cx);
            }
            Event::Session => self.accounts.changed(),
            Event::Checked(id) => self.proxies.checked(&id),
            Event::Icon(url, bitmap) => {
                let Self { core, data, statuses, gcs, go, log, inventory, market, .. } = self;
                let mut cx = Cx { core, data, statuses, gcs, go, log };
                inventory.handle(Event::Icon(url.clone(), bitmap.clone()), &mut cx);
                market.handle(Event::Icon(url, bitmap), &mut cx);
            }
            Event::Purchase(event) => {
                let Self { core, data, statuses, gcs, go, log, purchase, .. } = self;
                purchase.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
            Event::Uu(event) => {
                let Self { core, data, statuses, gcs, go, log, uu, .. } = self;
                uu.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
            Event::Market(_) => {
                let Self { core, data, statuses, gcs, go, log, market, .. } = self;
                market.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
            Event::BuyGame(event) => {
                let Self { core, data, statuses, gcs, go, log, buygame, .. } = self;
                buygame.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
            Event::Wallet(event) => {
                let Self { core, data, statuses, gcs, go, log, wallet, .. } = self;
                wallet.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
            Event::Update(event) => {
                let Self { core, data, statuses, gcs, go, log, updates, .. } = self;
                updates.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
            Event::Inventory(..) => {
                if let Event::Inventory(key, Ok(items)) = &event {
                    self.accounts.inventory_read(key, items.len());
                }
                let Self { core, data, statuses, gcs, go, log, inventory, .. } = self;
                inventory.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
            event @ (Event::Profile(..)
            | Event::Confirmations(..)
            | Event::Responded(..)
            | Event::HistoryPage(..)
            | Event::HistoryDone(..)) => {
                let Self { core, data, statuses, gcs, go, log, accounts, .. } = self;
                accounts.handle(event, &mut Cx { core, data, statuses, gcs, go, log });
            }
        }
    }

    fn reload(&mut self) {
        match self.core.snapshot() {
            Ok(data) => self.data = data,
            Err(error) => self.write(Level::Error, format!("读数据失败：{error}")),
        }
    }

    /// `open` 从 0(只剩图标)到 1(完全展开),收起、展开的动画途中是中间值。
    /// 图标的横向位置始终不变,只有宽度、文字和分栏标题跟着变。
    fn sidebar(&mut self, ui: &mut Ui<'_>, open: f32) {
        let width = between(NAV.1, NAV.0, open);
        ui.column().w(width).h_fill().p(8).gap(2).overflow_hidden().bg_surface().children(|ui| {
            self.nav_head(ui, open, width);
            let mut group = "";
            for entry in &PAGES {
                if entry.group != group {
                    let first = group.is_empty();
                    group = entry.group;
                    nav_group(ui, group, open, first);
                }
                ui.stack().w_fill().children(|ui| {
                    let item = ui.sidebar_item(&mut self.page, entry.page, "").icon(entry.icon).aria_label(entry.label);
                    let item = item.response();
                    if self.folded {
                        ui.tooltip_with(&item, entry.label).side(Side::Right);
                    }
                    nav_text(ui, open, 32.0, |ui| {
                        ui.text(entry.label);
                    });
                });
            }
            ui.spacer();
            self.updates.sidebar(ui, open);
            ui.stack().w_fill().h(32.0 * open).overflow_hidden().children(|ui| {
                nav_text(ui, open, 8.0, |ui| {
                    ui.text(format_args!("v{}", env!("CARGO_PKG_VERSION"))).muted();
                });
            });
        });
    }

    /// 图标、名字和收起按钮。收起后按钮挪到图标下面。
    fn nav_head(&mut self, ui: &mut Ui<'_>, open: f32, width: f32) {
        ui.stack().w_fill().h(between(78.0, 48.0, open)).children(|ui| {
            ui.column().absolute().left(between(2.0, 8.0, open)).top(10).children(|ui| brand(ui, 28.0));
            ui.row().absolute().left(46).top(0).w(116).h(48).items_center().opacity(open * open).children(|ui| {
                if open > 0.0 {
                    ui.heading(TITLE).truncate();
                }
            });
            let (label, icon) = if self.folded {
                ("展开侧边栏", IconName::SidebarCollapsed)
            } else {
                ("收起侧边栏", IconName::Sidebar)
            };
            let left = width - 16.0 - between(28.0, 24.0, open);
            ui.column().absolute().left(left).top(between(46.0, 12.0, open)).children(|ui| {
                self.fold_button(ui, label, icon);
            });
        });
    }

    fn fold_button(&mut self, ui: &mut Ui<'_>, label: &str, icon: IconName) {
        if ui.button(label).icon(icon).icon_only().small().ghost().tooltip(label).clicked() {
            self.folded = !self.folded;
            let saved = self.core.store().set_setting(FOLDED_KEY, &self.folded);
            if let Err(error) = saved {
                self.write(Level::Warn, format!("侧边栏的样子没存下来：{error}"));
            }
        }
    }

    fn content(&mut self, ui: &mut Ui<'_>, open: f32) {
        // 侧边栏收起后页面多出来的宽度
        let gained = NAV.0 - between(NAV.1, NAV.0, open);
        self.accounts.set_gained(gained);
        self.buygame.gained = gained;
        self.wallet.gained = gained;
        let entry = list::find(self.page);
        if self.page == Page::BuyGame && self.broken.is_none() {
            let Self { core, data, statuses, gcs, go, log, buygame, .. } = self;
            return buygame.show(ui, &mut Cx { core, data, statuses, gcs, go, log });
        }
        if matches!(
            self.page,
            Page::Accounts
                | Page::Library
                | Page::Proxies
                | Page::Inventory
                | Page::Market
                | Page::Purchase
                | Page::Uu
                | Page::BuyGame
                | Page::Wallet
        ) {
            if let Some(error) = &self.broken {
                ui.column().fill().p(24).gap(16).children(|ui| {
                    ui.title(entry.label);
                    ui.alert(error).title("数据打不开，原来的文件没有动过").danger();
                });
                return;
            }
            let Self {
                core,
                data,
                statuses,
                gcs,
                go,
                log,
                accounts,
                proxies,
                inventory,
                market,
                purchase,
                uu,
                wallet,
                page,
                ..
            } = self;
            let mut cx = Cx { core, data, statuses, gcs, go, log };
            match page {
                Page::Accounts => accounts.show(ui, &mut cx),
                Page::Library => accounts.show_library(ui, &mut cx),
                Page::Inventory => inventory.show(ui, &mut cx),
                Page::Market => market.show(ui, &mut cx),
                Page::Purchase => purchase.show(ui, &mut cx),
                Page::Uu => uu.show(ui, &mut cx),
                Page::Wallet => wallet.show(ui, &mut cx),
                _ => proxies.show(ui, &mut cx),
            }
            return;
        }
        ui.scroll().fill().p(24).pb(LOG_ROOM).gap(16).children(|ui| {
            ui.title(entry.label);
            self.settings(ui);
        });
    }

    fn settings(&mut self, ui: &mut Ui<'_>) {
        // 太宽的话右边的按钮离左边的说明太远
        ui.column().w_fill().max_w(860).bg_surface().bordered().rounded_lg().children(|ui| {
            setting(ui, "外观", |ui| {
                if ui.select(&mut self.appearance, &APPEARANCES).w(160).changed() {
                    ui.set_appearance(self.appearance);
                }
            });
            ui.separator();
            let Self { core, data, statuses, gcs, go, log, updates, .. } = self;
            updates.settings(ui, &mut Cx { core, data, statuses, gcs, go, log });
            ui.separator();
            let usage = match memory::usage() {
                Some(usage) => {
                    let (set, private) = (memory::megabytes(usage.working_set), memory::megabytes(usage.private));
                    format!("{set:.1} MB（专用 {private:.1} MB）")
                }
                None => "读不到".to_owned(),
            };
            setting(ui, "内存占用", |ui| drop(ui.text(&usage).muted()));
            ui.separator();
            setting(ui, "Steam 连接", |ui| {
                let button = ui.button("检测").icon(IconName::Globe).outline().loading(self.probing);
                if button.tooltip("不登录账号，结果写在运行日志里").clicked() && !self.probing {
                    self.core.probe();
                    self.probing = true;
                    self.write(Level::Info, "正在连接 Steam…");
                }
            });
        });
        ui.request_repaint_after(MEMORY_REFRESH);
    }
}

fn between(folded: f32, open: f32, at: f32) -> f32 {
    folded + (open - folded) * at
}

/// 侧边栏里会淡出的文字。宽度固定,收起途中只被裁掉,不换行也不出省略号。
fn nav_text(ui: &mut Ui<'_>, open: f32, left: f32, text: impl FnOnce(&mut Ui<'_>)) {
    if open > 0.0 {
        let row = ui.row().absolute().left(left).top(0).w(NAV.0 - 16.0 - left).h_fill();
        row.items_center().opacity(open).children(text);
    }
}

/// 展开时是分栏标题,收起时是一条分隔线(第一栏上面没有)。
fn nav_group(ui: &mut Ui<'_>, label: &str, open: f32, first: bool) {
    let folded = if first { 0.0 } else { 11.0 };
    ui.stack().w_fill().h(between(folded, 28.0, open)).overflow_hidden().children(|ui| {
        nav_text(ui, open, 0.0, |ui| ui.sidebar_label(label));
        if open < 1.0 && !first {
            ui.column().absolute().left(0).top(5).w_fill().opacity(1.0 - open).children(|ui| ui.separator());
        }
    });
}

fn brand(ui: &mut Ui<'_>, size: f32) {
    let scale = size / logo::GRID;
    ui.canvas(size, size).pointer_events_none().paint(|p| {
        let [from, to] = logo::PLATE_RGB.map(Color::hex);
        let plate = [ColorStop::new(from, 0.0), ColorStop::new(to, 1.0)];
        let radius = logo::PLATE_RADIUS * scale;
        p.fill_gradient(Rect::new(0.0, 0.0, size, size), radius, GradientShape::Linear(135.0), &plate);
        for shape in &logo::SHAPES {
            let rect = Rect::new(shape.x * scale, shape.y * scale, shape.w * scale, shape.h * scale);
            p.rounded(rect, shape.radius * scale, Color::hex(shape.rgb).alpha(shape.alpha));
        }
    });
}

impl App for ToolApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        #[cfg(test)]
        if let Some(dialog) = self.open_first.take() {
            ui.open_dialog(dialog);
        }
        self.core.set_waker(|| ui.waker());
        self.receive();
        // 数据打不开时先留着旧版,可能要换回去
        if !std::mem::replace(&mut self.shown, true) && self.broken.is_none() {
            self.core.tidy_update();
        }
        // 先画运行日志的按钮,打开的弹窗才能盖住它
        self.log.show(ui);
        // 到位后就不再要求重画
        let motion = Motion::new(FOLD_SECONDS).cubic_bezier(0.2, 0.0, 0.0, 1.0);
        let open = ui.animate_with("sidebar", if self.folded { 0.0 } else { 1.0 }, motion);
        ui.row().fill().children(|ui| {
            self.sidebar(ui, open);
            ui.vertical_separator();
            self.content(ui, open);
            self.accounts.tidy(&mut self.core);
        });
        let Self { core, data, statuses, gcs, go, log, updates, closing, .. } = self;
        let mut cx = Cx { core, data, statuses, gcs, go, log };
        updates.dialog(ui, &mut cx);
        closing.dialog(ui, &mut cx);
        if let Some(page) = self.go.take() {
            self.page = page;
            if page == Page::Accounts {
                self.accounts.home();
            }
            ui.request_repaint_after(Duration::ZERO);
        }
        if self.log.changed() {
            // 按钮已经画过了,再画一次才看得到新的条数
            ui.request_repaint_after(Duration::ZERO);
        }
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        self.closing.requested(&self.core)
    }

    fn update(&mut self, app: &mut AppControl<'_>) {
        if self.closing.finished(&self.core) {
            // 最后的结果先收下,有的收到时才存盘
            self.receive();
            app.quit();
        }
        if app.windows().is_empty() {
            app.quit();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use cpui::{Context, Offscreen, Theme};
    use steam::gc::Game;
    use store::proxies::{Binding, Check, CheckStatus, Protocol, Proxy};

    use super::*;
    use crate::theme;

    const GC_X: f32 = 755.0;
    const SIZE: (f32, f32) = (1180.0, 760.0);
    /// 关闭提示里的「做完再关」
    const WAIT_BUTTON: (f32, f32) = (784.0, 454.0);

    /// 一个不显示的窗口,可以点和打字。
    struct Window {
        target: Offscreen,
        context: Context,
        app: ToolApp,
    }

    impl Window {
        fn new(app: ToolApp, theme: Theme) -> Self {
            Self::sized(app, theme, SIZE)
        }

        fn sized(app: ToolApp, mut theme: Theme, size: (f32, f32)) -> Self {
            // 不要动画,画出来就是最后的样子
            theme.motion = 0.0;
            let target = Offscreen::new(size.0, size.1, 1.0).unwrap();
            let mut window = Self { target, context: Context::new(theme), app };
            window.settle();
            window
        }

        /// 多画几帧,布局才稳定。
        fn settle(&mut self) {
            for _ in 0..4 {
                self.context.frame(&mut self.target, &mut self.app);
            }
        }

        fn open(&mut self, dialog: &'static str) {
            self.app.open_first = Some(dialog);
            self.settle();
        }

        fn click(&mut self, x: f32, y: f32) {
            self.context.input.pointer = Some((x, y));
            self.context.frame(&mut self.target, &mut self.app);
            (self.context.input.pressed, self.context.input.down) = (true, true);
            self.context.frame(&mut self.target, &mut self.app);
            (self.context.input.released, self.context.input.down) = (true, false);
            self.context.frame(&mut self.target, &mut self.app);
            self.settle();
        }

        fn type_text(&mut self, text: &str) {
            self.context.input.text = text.to_owned();
            self.settle();
        }

        fn press(&mut self, key: cpui::Key) {
            self.context.input.keys.push(key);
            self.settle();
        }

        /// 等后台做完,最多 20 秒。
        fn wait(&mut self, done: impl Fn(&ToolApp) -> bool) {
            for _ in 0..2000 {
                self.settle();
                if done(&self.app) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            panic!("等太久了");
        }

        /// 设了 STEAM_TOOLS_SHOTS 就把画面存成 BMP。
        fn shot(&self, name: &str) -> Vec<u32> {
            let shot = self.target.snapshot();
            if let Some(dir) = std::env::var_os("STEAM_TOOLS_SHOTS") {
                save_bmp(&Path::new(&dir).join(format!("{name}.bmp")), shot.width, shot.height, &shot.pixels);
            }
            shot.pixels.to_vec()
        }
    }

    fn save_bmp(path: &Path, width: u32, height: u32, pixels: &[u32]) {
        let mut out = b"BM".to_vec();
        for value in [54 + pixels.len() as u32 * 4, 0, 54, 40, width, height.wrapping_neg(), 1 | (32 << 16)] {
            out.extend_from_slice(&value.to_le_bytes());
        }
        out.extend_from_slice(&[0; 24]);
        out.extend(pixels.iter().flat_map(|pixel| pixel.to_le_bytes()));
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn every_page_renders_differently() {
        let mut window = Window::new(ToolApp::new(Store::in_memory()), theme::themes().0);
        let mut seen = Vec::new();
        for entry in &PAGES {
            window.app.page = entry.page;
            window.settle();
            let pixels = window.shot(&format!("{:?}", entry.page));
            assert!(!seen.contains(&pixels), "{} 和前面的页面画面一样", entry.label);
            seen.push(pixels);
        }
    }

    /// 编的账号和代理。
    fn sample() -> ToolApp {
        let store = Store::in_memory().unwrap();
        let secret = "ZmFrZSBzaGFyZWQgc2VjcmV0IDE=";
        let accounts: Vec<store::NewAccount> = (1..=14)
            .map(|i| store::NewAccount {
                name: format!("demo_user{i:02}"),
                password: "fake".into(),
                shared_secret: if i % 4 == 0 { String::new() } else { secret.into() },
            })
            .collect();
        store.import_accounts(&accounts, "test").unwrap();
        let mafile =
            serde_json::json!({"account_name": "demo_user01", "shared_secret": secret, "identity_secret": secret});
        store.import_mafile("demo_user01", &mafile).unwrap();
        store.update_wallet("demo_user01", true, Some(12.5), Some(1)).unwrap();
        store.update_wallet("demo_user02", true, Some(1888.0), Some(23)).unwrap();
        let group = store.create_group("主号").unwrap();
        store.assign_group(&["demo_user01".into(), "demo_user02".into()], &group.id).unwrap();
        let mut config = store.proxies().unwrap();
        config.save_group("", "美国", "blue").unwrap();
        let (us, now) = (config.groups[0].id.clone(), chrono::Utc::now().timestamp_millis());
        for i in 1..=3 {
            let proxy = Proxy {
                host: format!("203.0.113.1{i}0"),
                port: 8080,
                protocol: if i == 2 { Protocol::Socks5 } else { Protocol::Http },
                group_ids: if i == 1 { vec![us.clone()] } else { Vec::new() },
                ..Proxy::default()
            };
            config.save_proxy(proxy).unwrap();
        }
        let check = |status, error: &str| Check {
            status,
            latency_ms: 183,
            ip: if error.is_empty() { "203.0.113.7".into() } else { String::new() },
            country: "US".into(),
            ips: vec![],
            samples: 1,
            error: error.into(),
            checked_at: now,
        };
        config.proxies[0].check = Some(check(CheckStatus::Healthy, ""));
        config.proxies[1].check = Some(check(CheckStatus::Unreachable, "超时"));
        let id = config.proxies[2].id.clone();
        config.bind(&["demo_user03".into()], Some(&Binding::Bind { proxy_ids: vec![id], group_ids: vec![] }));
        store.set_proxies(&config).unwrap();
        let mut app = ToolApp::new(Ok(store));
        for (key, status) in [
            ("demo_user01", Status::Online),
            ("demo_user02", Status::Connecting),
            ("demo_user03", Status::NeedCode),
            ("demo_user04", Status::Failed("账号或密码不对".into())),
            ("demo_user05", Status::Reconnecting),
        ] {
            app.handle(Event::Status(key.into(), status));
        }
        for (key, gc) in [("demo_user06", Gc::On(Game::Cs2)), ("demo_user07", Gc::Connecting(Game::Tf2))] {
            app.handle(Event::Status(key.into(), Status::Online));
            app.handle(Event::Gc(key.into(), gc));
        }
        app
    }

    #[test]
    fn deleting_every_proxy_does_not_quietly_go_direct() {
        let mut window = Window::new(sample(), theme::themes().0);
        let mut config = window.app.core.store().proxies().unwrap();
        config.remove_proxies(&config.proxies.iter().map(|proxy| proxy.id.clone()).collect());
        window.app.core.store().set_proxies(&config).unwrap();
        window.app.data = window.app.core.snapshot().unwrap();
        window.shot("accounts-no-pool");
        window.app.page = Page::Proxies;
        window.settle();
        let closed = window.shot("proxies-all-removed");
        window.open("go-direct");
        assert!(closed != window.shot("dialog-go-direct"));
    }

    /// 删代理和代理组之前列出受影响的账号,确认了才删;删完指定过的账号拒绝登录。
    #[test]
    fn removing_proxies_lists_the_accounts_first() {
        let mut window = Window::new(sample(), theme::themes().0);
        let group = window.app.data.groups[0].id.clone();
        let mut config = window.app.core.store().proxies().unwrap();
        config.link_account_group(&group, vec![config.groups[0].id.clone()]);
        window.app.core.store().set_proxies(&config).unwrap();
        window.app.data = window.app.core.snapshot().unwrap();
        window.app.page = Page::Proxies;
        window.settle();
        window.click(1131.0, 364.0);
        window.shot("proxy-removing");
        assert!(window.app.proxies.impact().contains("demo_user03"));
        let refused = |window: &Window, name: &str, group: &str| {
            let config = window.app.core.store().proxies().unwrap();
            config.candidates(name, group) == store::proxies::Candidates::Gone
        };
        assert!(!refused(&window, "demo_user03", ""), "还没确认");
        window.click(752.0, 422.0);
        assert!(refused(&window, "demo_user03", ""));

        window.open("proxy-groups");
        window.click(800.0, 376.0);
        window.shot("proxy-group-removing");
        let impact = window.app.proxies.impact();
        assert!(impact.contains("demo_user01、demo_user02") && !impact.contains("demo_user03"), "{impact}");
        assert!(!refused(&window, "demo_user01", &group), "还没确认");
        window.click(752.0, 432.0);
        assert!(refused(&window, "demo_user01", &group));

        let app = std::mem::replace(&mut window.app, ToolApp::new(Store::in_memory()));
        let mut window = Window::sized(app, theme::themes().0, (1600.0, 760.0));
        window.app.page = Page::Accounts;
        window.settle();
        window.shot("accounts-gone");
        window.click(329.0, 84.0);
        window.shot("groups-gone");
        window.click(260.0, 263.0);
        window.shot("group-gone");
    }

    #[test]
    fn accounts_and_proxies_show_data() {
        let mut window = Window::new(sample(), theme::themes().0);
        let accounts = window.shot("accounts-data");
        window.app.page = Page::Proxies;
        window.settle();
        assert!(accounts != window.shot("proxies-data"));
    }

    /// 代理列表:行数少就多高,多了滚动;点一行选中,行里的按钮、开关只做自己的事。
    #[test]
    fn proxy_rows_can_be_picked_and_switched() {
        let (light, dark) = theme::themes();
        let sizes = [
            ("light", light, SIZE),
            ("dark", dark, SIZE),
            ("small", light, (860.0, 560.0)),
            ("wide", light, (1600.0, 760.0)),
        ];
        for (name, theme, size) in sizes {
            let mut window = Window::sized(sample(), theme, size);
            window.app.page = Page::Proxies;
            let mut config = window.app.core.store().proxies().unwrap();
            config.proxies[1].notes = "机房乙，月底到期，记得续费".into();
            config.proxies[2].enabled = false;
            for i in 0..if name == "light" { 0 } else { 30 } {
                let host = format!("a-long-host-name-{i}.proxy.example.com");
                config.save_proxy(Proxy { host, port: 10_000 + i, ..Proxy::default() }).unwrap();
            }
            window.app.core.store().set_proxies(&config).unwrap();
            window.app.data = window.app.core.snapshot().unwrap();
            window.settle();
            let list = window.shot(&format!("proxies-{name}"));
            if name != "light" {
                continue;
            }
            window.click(600.0, 269.0);
            assert!(list != window.shot("proxies-picked"));
            assert_eq!(window.app.proxies.picked(), 1);
            window.click(1019.0, 317.0);
            assert_eq!(window.app.data.proxies.proxies.iter().filter(|proxy| proxy.enabled).count(), 1);
        }
    }

    /// 点 GC 列会弹出菜单,连着的也能点。
    #[test]
    fn gc_column_opens_its_menu() {
        for (name, y) in [("off", 386.0), ("on", 586.0), ("connecting", 626.0)] {
            let mut window = Window::new(sample(), theme::themes().0);
            let before = window.shot("gc-column");
            window.click(GC_X, y);
            assert!(before != window.shot(&format!("gc-menu-{name}")));
            assert!(window.app.accounts.picked().is_empty(), "点按钮不该选中这一行");
        }
    }

    #[test]
    fn gc_is_forgotten_when_the_account_goes_offline() {
        let mut app = sample();
        app.handle(Event::Status("demo_user06".into(), Status::Reconnecting));
        app.handle(Event::Status("demo_user06".into(), Status::Online));
        assert!(!app.gcs.contains_key("demo_user06"));
    }

    #[test]
    fn unreadable_data_is_explained() {
        let light = theme::themes().0;
        let empty = Window::new(ToolApp::new(Store::in_memory()), light).shot("accounts-empty");
        let broken = ToolApp::new(Err(store::Error::Missing("C:/x/secrets/master.key".into())));
        assert!(empty != Window::new(broken, light).shot("accounts-broken"));
    }

    #[test]
    fn sidebar_folds_and_stays_folded() {
        let mut window = Window::new(sample(), theme::themes().0);
        window.shot("sidebar-open");
        window.click(186.0, 32.0);
        assert!(window.app.folded);
        window.shot("sidebar-folded");
        assert_eq!(window.app.core.store().setting(FOLDED_KEY).unwrap(), Some(true), "下次打开还是收起的");
        // 只剩图标也能换页
        let before = window.app.page;
        window.click(24.0, 128.0);
        assert!(window.app.page != before);
        // 鼠标停在图标上显示页面名
        window.context.input.pointer = Some((24.0, 236.0));
        window.settle();
        let plain = window.shot("sidebar-hover");
        std::thread::sleep(Duration::from_millis(900));
        window.settle();
        assert!(plain != window.shot("sidebar-tooltip"));
        window.click(24.0, 68.0);
        assert!(!window.app.folded);
    }

    #[test]
    fn sidebar_glides_and_then_rests() {
        let mut window = Window::new(sample(), theme::themes().0);
        // 点在文字上也能换页
        window.click(60.0, 132.0);
        assert!(window.app.page == Page::Library);
        window.app.page = Page::Settings;
        window.context = Context::new(theme::themes().0);
        window.settle();
        for folded in [true, false] {
            window.app.folded = folded;
            let mut seen = Vec::new();
            let start = std::time::Instant::now();
            let mut out = window.context.frame(&mut window.target, &mut window.app);
            while out.repaint && start.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(16));
                out = window.context.frame(&mut window.target, &mut window.app);
                let pixels = window.shot(&format!("glide-{folded}-{:02}", seen.len()));
                if seen.last() != Some(&pixels) {
                    seen.push(pixels);
                }
            }
            assert!(!out.repaint, "到位后不该一直重画");
            assert!(seen.len() >= 3, "中间要有过渡,只看到 {} 帧", seen.len());
        }
    }

    #[test]
    fn every_dialog_opens() {
        const DIALOGS: [(Page, &str); 11] = [
            (Page::Accounts, "import"),
            (Page::Accounts, "import-csv"),
            (Page::Accounts, "export-accounts"),
            (Page::Accounts, "new-group"),
            (Page::Accounts, "remove-group"),
            (Page::Accounts, "confirmations"),
            (Page::Accounts, "account-proxy"),
            (Page::Accounts, "remove-accounts"),
            (Page::Proxies, "proxy"),
            (Page::Proxies, "proxy-import"),
            (Page::Proxies, "proxy-groups"),
        ];
        for (page, dialog) in DIALOGS {
            let mut window = Window::new(sample(), theme::themes().0);
            window.app.page = page;
            window.settle();
            let corner = |pixels: &[u32]| pixels[5];
            let closed = corner(&window.shot("closed"));
            window.open(dialog);
            // 弹窗打开时整个窗口变暗
            assert!(closed != corner(&window.shot(&format!("dialog-{dialog}"))), "{dialog} 没打开");
        }
    }

    #[test]
    fn rows_and_their_buttons_can_be_clicked() {
        let mut window = Window::new(sample(), theme::themes().1);
        window.shot("accounts-dark");
        // 点行里的空白不算勾选
        window.click(460.0, 361.0);
        assert!(window.app.accounts.picked().is_empty());
        window.click(254.0, 361.0);
        window.click(254.0, 441.0);
        assert_eq!(window.app.accounts.picked(), ["demo_user01", "demo_user03"]);
        window.shot("accounts-picked");
        // 「导出选中的 2 个」
        window.click(690.0, 45.0);
        assert_eq!(window.app.accounts.exporting(), ["demo_user01", "demo_user03"]);
        window.shot("accounts-export");
        window.press(cpui::Key::Escape);
        // 第一行的“登出”
        window.click(1007.0, 361.0);
        assert_eq!(window.app.statuses["demo_user01"], Status::Offline);
        // 第二行的分组菜单
        let before = window.shot("accounts-picked");
        window.click(1031.0, 401.0);
        assert!(before != window.shot("accounts-menu"));
    }

    #[test]
    fn sequence_filters_and_columns_work() {
        let mut window = Window::new(sample(), theme::themes().0);
        // 按序号勾选 2–4
        window.click(328.0, 274.0);
        window.type_text("4");
        window.click(394.0, 274.0);
        window.type_text("2");
        window.click(465.0, 274.0);
        assert_eq!(window.app.accounts.picked(), ["demo_user02", "demo_user03", "demo_user04"]);

        let mut window = Window::new(sample(), theme::themes().0);
        let plain = window.shot("accounts-data");
        window.click(1114.0, 274.0);
        assert!(plain != window.shot("accounts-filter"));
        let mut window = Window::new(sample(), theme::themes().0);
        window.click(1144.0, 274.0);
        assert!(plain != window.shot("accounts-columns"));
        // 点分组标签按这个分组筛
        let mut window = Window::new(sample(), theme::themes().0);
        window.click(522.0, 361.0);
        assert!(plain != window.shot("accounts-filtered"));
    }

    #[test]
    fn names_and_tabs_lead_to_their_pages() {
        let mut window = Window::new(sample(), theme::themes().1);
        window.click(365.0, 361.0);
        let detail = window.shot("opened-account");
        // 面包屑回列表
        window.click(246.0, 35.0);
        assert!(detail != window.shot("opened-list"));
        window.click(329.0, 84.0);
        let groups = window.shot("opened-groups");
        window.click(260.0, 263.0);
        assert!(groups != window.shot("opened-group"));
    }

    #[test]
    fn accounts_can_be_typed_in() {
        let mut window = Window::new(ToolApp::new(Store::in_memory()), theme::themes().0);
        window.open("import");
        window.type_text("alice----pw1\nbob----pw2");
        window.shot("import-typed");
        // “导入”按钮
        window.click(798.0, 497.0);
        let names: Vec<&str> = window.app.data.rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(names, ["alice", "bob"]);
        window.shot("import-done");
    }

    #[test]
    fn account_details_and_groups_show() {
        let mut window = Window::new(sample(), theme::themes().0);
        window.app.accounts.open_account("demo_user01", false);
        window.settle();
        let overview = window.shot("account-detail");
        for (level, text) in [(Level::Info, "正在登录"), (Level::Success, "登录成功"), (Level::Error, "掉线了")]
        {
            window.app.write(level, format!("demo_user01：{text}"));
        }
        window.app.accounts.open_account("demo_user01", true);
        window.settle();
        assert!(overview != window.shot("account-log"));

        window.app.accounts.open_groups(None);
        window.settle();
        let list = window.shot("groups");
        let id = window.app.data.groups[0].id.clone();
        window.app.accounts.open_groups(Some(&id));
        window.settle();
        let editor = window.shot("group-edit");
        assert!(list != editor);
        window.open("add-accounts");
        assert!(editor != window.shot("group-add"));
    }

    /// 点一行的任何地方打开分组;行里的按钮只做自己的事。
    #[test]
    fn group_rows_open_and_their_buttons_do_not() {
        let (light, dark) = theme::themes();
        for (name, theme, size) in [
            ("light", light, SIZE),
            ("dark", dark, SIZE),
            ("small", light, (960.0, 640.0)),
            ("wide", light, (1600.0, 760.0)),
        ] {
            let mut app = sample();
            let store = app.core.store();
            for (at, group) in ["小号", "交易专用", "空的分组"].into_iter().enumerate() {
                let group = store.create_group(group).unwrap();
                let names: Vec<String> = (0..4 - at * 2).map(|i| format!("demo_user{:02}", 5 + at * 4 + i)).collect();
                store.assign_group(&names, &group.id).unwrap();
            }
            let mut config = store.proxies().unwrap();
            let (main, last) = (app.data.groups[0].id.clone(), store.groups().unwrap()[3].id.clone());
            config.link_account_group(&main, vec![config.groups[0].id.clone()]);
            config.save_group("", "名字特别长特别长的一个代理组用来看看", "blue").unwrap();
            config.link_account_group(&last, config.groups.iter().map(|group| group.id.clone()).collect());
            store.set_proxies(&config).unwrap();
            drop(store);
            app.data = app.core.snapshot().unwrap();
            let mut window = Window::sized(app, theme, size);
            window.click(329.0, 84.0);
            let list = window.shot(&format!("groups-{name}"));
            if size != SIZE {
                continue;
            }
            let names = |window: &Window| -> Vec<String> {
                window.app.data.groups.iter().map(|group| group.name.clone()).collect()
            };
            // 下移第一个:还在列表页,顺序变了
            window.click(1079.0, 271.0);
            assert_eq!(names(&window), ["小号", "主号", "交易专用", "空的分组"]);
            window.click(1055.0, 336.0);
            assert_eq!(names(&window)[0], "主号");
            window.click(700.0, 740.0);
            assert!(list == window.shot("groups-back"), "还在列表页");
            window.context.input.pointer = Some((600.0, 466.0));
            window.settle();
            assert!(list != window.shot(&format!("groups-hover-{name}")), "放上去有底色");
            // 删除先问,没有打开分组
            window.click(1127.0, 466.0);
            window.shot(&format!("groups-remove-{name}"));
            window.press(cpui::Key::Escape);
            window.click(700.0, 740.0);
            assert!(list == window.shot("groups-back"), "取消后还在列表页");
            assert_eq!(names(&window).len(), 4);
            // 点一行中间的空白打开
            window.click(600.0, 296.0);
            assert!(list != window.shot(&format!("groups-opened-{name}")));
        }
    }

    #[test]
    fn purchase_history_is_shown_as_it_arrives() {
        use steam::history::{Entry, Kind, Money};

        let mut window = Window::new(sample(), theme::themes().0);
        window.app.accounts.show_history("demo_user01");
        window.open("history");
        let entries = |page: usize| -> Vec<Entry> {
            let kinds = Kind::ALL.into_iter().enumerate();
            let entry = |(at, kind): (usize, Kind)| {
                let money = |amount: f64| {
                    Some(Money { text: format!("¥ {amount:.2}"), amount: Some(amount), currency: "CNY".into() })
                };
                Entry {
                    date: format!("2026-{:02}-{:02}", 12 - page, 20 - at),
                    date_text: String::new(),
                    items: vec!["Counter-Strike 2".into(), format!("物品 {at}")],
                    kind_text: kind.label().into(),
                    kind,
                    market_count: if kind == Kind::MarketBuy { 3 } else { 0 },
                    payment: vec!["Steam 钱包".into()],
                    refunded: at == 0,
                    total: money(12.5 * (at + 1) as f64),
                    wallet_change: money(if kind.is_spending() { -8.0 } else { 8.0 }),
                    wallet_balance: money(100.0),
                }
            };
            kinds.map(entry).collect()
        };
        window.app.handle(Event::HistoryPage("demo_user01".into(), entries(0)));
        window.settle();
        let first = window.shot("history-loading");
        window.app.handle(Event::HistoryPage("demo_user01".into(), entries(1)));
        window.app.handle(Event::HistoryDone("demo_user01".into(), Err("第 3 页消费记录：请求太频繁".into())));
        window.settle();
        assert!(first != window.shot("history-stopped"));
    }

    /// 「全选」的勾选框和下面第一行的勾选框左边对齐。
    #[test]
    fn select_all_lines_up_with_the_rows() {
        // 从 x 往右,第一个和底色不一样的点就是勾选框的左边
        let edge = |pixels: &[u32], x: usize, y: usize| {
            let line = &pixels[y * SIZE.0 as usize..][..SIZE.0 as usize];
            (x..x + 40).find(|&at| line[at] != line[x]).expect("没找到勾选框")
        };
        let aligned = |window: &Window, name: &str, x: usize, (all, row): (usize, usize)| {
            let pixels = window.shot(name);
            assert_eq!(edge(&pixels, x, all), edge(&pixels, x, row), "{name}");
        };
        let light = theme::themes().0;
        for (folded, left) in [(false, 233), (true, 73)] {
            let fold = |window: &mut Window| {
                if folded {
                    window.click(186.0, 32.0);
                }
            };
            let mut window = Window::new(sample(), light);
            fold(&mut window);
            aligned(&window, "align-accounts", left + 3, (274, 361));
            let id = window.app.data.groups[0].id.clone();
            window.app.accounts.open_groups(Some(&id));
            window.settle();
            aligned(&window, "align-group", left + 3, (256, 339));
            window.open("add-accounts");
            aligned(&window, "align-group-add", 515, (116, 200));

            let mut window = with_market(light, 2, SIZE);
            fold(&mut window);
            aligned(&window, "align-listings", left + 19, (228, 314));
        }
    }

    #[test]
    fn confirmations_and_bindings_show() {
        let mut window = Window::new(sample(), theme::themes().0);
        window.open("confirmations");
        let mut trade = steam::confirm::Confirmation::default();
        (trade.id, trade.kind, trade.created_at) = ("1".into(), 2, 1_700_000_000);
        trade.headline = "Trade with Alice".into();
        trade.summary = vec!["You will give up 3 items".into(), "You will receive nothing".into()];
        let mut listing = trade.clone();
        (listing.id, listing.kind, listing.headline) = ("2".into(), 3, "Sell - Fracture Case".into());
        window.app.handle(Event::Confirmations(String::new(), Ok(vec![trade, listing])));
        window.settle();
        window.shot("confirmations-list");
    }

    /// 一个在线账号,和一批编的物品。
    fn with_inventory(theme: Theme) -> Window {
        use std::sync::Arc;
        use steam::inventory::{About, Category, Item};

        let kinds = [
            ("AK-47 | 红线", "步枪", "保密", "久经沙场", Some(0.2134), Some(Category::Skin)),
            ("命悬一线武器箱", "武器箱", "普通级", "", None, Some(Category::Case)),
            ("运动手套（★）| 潘多拉之盒", "手套", "非凡", "略有磨损", Some(0.1123), Some(Category::Skin)),
            ("印花 | 冠军（全息）", "印花", "卓越", "", None, Some(Category::Sticker)),
            ("P250 | 沙丘", "手枪", "消费级", "战痕累累", Some(0.78), Some(Category::Skin)),
            ("2024 年服役勋章", "收藏品", "非凡", "", None, None),
        ];
        let now = chrono::Utc::now().timestamp();
        let items = (0..200_u64)
            .map(|i| {
                let (name, kind, rarity, exterior, wear, category) = kinds[i as usize % kinds.len()];
                let about = About {
                    name: name.into(),
                    market_name: format!("Item {} (Field-Tested)", i % 6),
                    kind: kind.into(),
                    category,
                    rarity: rarity.into(),
                    exterior: exterior.into(),
                    collection: "凤凰收藏品".into(),
                    icon: format!("icon-{}", i % 6),
                    tradable: i % 6 != 5,
                    marketable: i % 6 != 5,
                    ..About::default()
                };
                Item {
                    app: 730,
                    asset_id: 40_000_000_000 + i,
                    about: Arc::new(about),
                    amount: 1,
                    tradable_after: (i % 4 == 1).then_some(now + 86400 * (1 + i as i64 % 7)),
                    wear,
                    seed: wear.map(|_| 661),
                }
            })
            .collect();
        let pixels = [217_u8, 119, 6, 255].repeat(64 * 48);
        let icon = cpui::Bitmap::from_rgba(64, 48, pixels).unwrap();
        let mut app = sample();
        app.page = Page::Inventory;
        app.inventory.put("demo_user01", items, &icon);
        Window::new(app, theme)
    }

    #[test]
    fn inventory_shows_cards_lists_and_details() {
        let mut window = with_inventory(theme::themes().0);
        let cards = window.shot("inventory-cards");
        window.click(310.0, 330.0);
        assert_eq!(window.app.inventory.looking_at(), 1);
        window.shot("inventory-item");

        let mut window = with_inventory(theme::themes().1);
        window.shot("inventory-dark");
        window.app.inventory.set_view(true, true);
        window.settle();
        assert!(cards != window.shot("inventory-list"));
        window.click(500.0, 330.0);
        assert!(window.app.inventory.looking_at() > 1);
        window.shot("inventory-stack");
    }

    #[test]
    fn inventory_failure_is_explained() {
        let mut app = sample();
        app.page = Page::Inventory;
        let mut window = Window::new(app, theme::themes().0);
        window.settle();
        window.shot("inventory-unpicked");
        assert_eq!(window.app.inventory.reading(), ("", false), "没选账号不能自己去读");
        window.click(1000.0, 40.0);
        window.shot("inventory-picking");
        window.press(cpui::Key::Enter);
        // 后台可能已经回话了,只看选中了谁
        assert_eq!(window.app.inventory.reading().0, "demo_user01");
        window.shot("inventory-loading");
        // 测试里的账号没有真的登录,很快就会回来说不在线
        for _ in 0..100 {
            std::thread::sleep(Duration::from_millis(10));
            window.settle();
        }
        window.shot("inventory-failed");
        assert!(window.app.inventory.failed());
    }

    fn with_market(theme: Theme, tab: usize, size: (f32, f32)) -> Window {
        let mut app = sample();
        app.page = Page::Market;
        app.market.put_sample("demo_user01", tab);
        Window::sized(app, theme, size)
    }

    #[test]
    fn uu_page_shows_accounts_and_tokens() {
        let (light, dark) = theme::themes();
        let mut seen = Vec::new();
        for (theme, size, look) in [
            (light, SIZE, "light"),
            (dark, (1640.0, 900.0), "wide"),
            (light, (860.0, 560.0), "small"),
            (light, (1300.0, 820.0), "usual"),
        ] {
            let mut app = sample();
            app.page = Page::Uu;
            app.uu.put_sample();
            let mut window = Window::sized(app, theme, size);
            let pixels = window.shot(&format!("uu-{look}"));
            assert!(!seen.contains(&pixels));
            seen.push(pixels);
            if look == "light" {
                window.open("uu-token");
                assert!(!seen.contains(&window.shot("uu-token")));
            }
        }
    }

    /// 市场的几页不替用户选账号,也就不会一打开就去读。
    #[test]
    fn market_waits_for_a_choice() {
        for tab in 1..4 {
            let mut app = sample();
            app.page = Page::Market;
            app.market.open_tab(tab);
            let mut window = Window::new(app, theme::themes().0);
            window.settle();
            window.shot(&format!("market-unpicked-{tab}"));
            assert!(!window.app.market.reading(), "第 {tab} 页");
        }
    }

    #[test]
    fn log_in_button_goes_to_the_accounts() {
        let mut app = ToolApp::new(Store::in_memory());
        app.page = Page::Inventory;
        app.accounts.open_groups(None);
        let mut window = Window::sized(app, theme::themes().0, (1300.0, 820.0));
        window.click(754.0, 496.0);
        assert_eq!(window.app.page, Page::Accounts);
        let list = window.shot("went-to-accounts");
        window.app.accounts.home();
        window.settle();
        assert!(list == window.shot("went-to-accounts"), "要在账户列表,不是分组");
    }

    /// 重开软件后账号都是离线,也不会自己去登录;开着自动发货的要提醒。
    #[test]
    fn nothing_logs_in_by_itself() {
        let mut app = sample();
        let token = store::UuToken::new("t", "7", "卖家", "", None);
        app.core.store().save_uu_token(&token).unwrap();
        app.core.store().save_uu_binding(&store::UuBinding::new("demo_user08", &token)).unwrap();
        app.core.start_uu();
        app.core.set_uu_job("demo_user08", crate::core::uu::Job::Cs2, true).unwrap();
        app.statuses.clear();
        app.page = Page::Uu;
        let mut window = Window::new(app, theme::themes().0);
        for _ in 0..30 {
            std::thread::sleep(Duration::from_millis(10));
            window.settle();
        }
        assert!(window.app.statuses.values().all(|status| *status == Status::Offline));
        window.shot("uu-offline");
        window.click(1097.0, 90.0);
        window.wait(|app| app.statuses.get("demo_user08").is_some_and(|status| *status != Status::Offline));
    }

    #[test]
    fn uu_switches_and_removal_work() {
        let mut app = sample();
        let token = store::UuToken::new("t", "7", "卖家", "", None);
        app.core.store().save_uu_token(&token).unwrap();
        app.core.store().save_uu_binding(&store::UuBinding::new("demo_user08", &token)).unwrap();
        app.core.start_uu();
        app.page = Page::Uu;
        let mut window = Window::new(app, theme::themes().0);
        window.click(849.0, 130.0);
        assert!(window.app.core.store().uu_bindings().unwrap()[0].delivers(440));
        // 账号离线,多了一行提醒,下面的都往下挪了
        window.click(849.0, 184.0);
        assert!(!window.app.core.store().uu_bindings().unwrap()[0].delivers(440));
        window.shot("uu-before-remove");
        window.click(1132.0, 184.0);
        window.shot("uu-remove");
        assert_eq!(window.app.core.uu().accounts.len(), 1, "要先确认");
        window.press(cpui::Key::Escape);
        assert_eq!(window.app.core.uu().accounts.len(), 1);
    }

    #[test]
    fn market_tabs_show_data() {
        let (light, dark) = theme::themes();
        let mut seen = Vec::new();
        for (tab, name) in ["buy", "sell", "listings", "deals"].into_iter().enumerate() {
            for (theme, size, look) in
                [(light, SIZE, "light"), (dark, (1440.0, 1000.0), "wide"), (light, (1180.0, 2000.0), "tall")]
            {
                let mut window = with_market(theme, tab, size);
                window.settle();
                let pixels = window.shot(&format!("market-{name}-{look}"));
                assert!(!seen.contains(&pixels), "{name} {look}");
                seen.push(pixels);
            }
        }
    }

    #[test]
    fn market_products_can_be_searched() {
        let light = theme::themes().0;
        let mut window = with_market(light, 0, SIZE);
        window.click(1044.0, 224.0);
        window.click(500.0, 224.0);
        window.type_text("kilowatt");
        assert_eq!(window.app.market.product(), None);
        let before = window.shot("market-search-empty");
        for _ in 0..300 {
            std::thread::sleep(Duration::from_millis(10));
            window.settle();
        }
        assert!(before != window.shot("market-search"));
        window.press(cpui::Key::Enter);
        assert!(window.app.market.product().is_some_and(|name| name.contains("Kilowatt")));
    }

    /// 按下鼠标时输入框先失去焦点,下拉不能跟着关掉;点别处才关。
    #[test]
    fn market_products_can_be_clicked() {
        let search = |size, text: &str| {
            let mut window = with_market(theme::themes().0, 0, size);
            window.click(1044.0, 224.0);
            window.click(500.0, 224.0);
            window.type_text(text);
            window.wait(|app| app.market.listed().is_some_and(|count| count > 0));
            window.settle();
            window
        };
        let mut window = search(SIZE, "千瓦");
        window.shot("market-click-list");
        window.click(500.0, 264.0);
        window.shot("market-click-picked");
        assert_eq!(window.app.market.product(), Some("Kilowatt Case"));
        assert_eq!(window.app.market.listed(), None, "选好就收起");

        let mut window = search(SIZE, "红线");
        window.click(700.0, 354.0);
        assert!(window.app.market.product().is_some(), "后面的行也能点");

        let mut window = search(SIZE, "千瓦");
        window.click(700.0, 700.0);
        assert_eq!((window.app.market.product(), window.app.market.listed()), (None, None));
    }

    /// 挂单、上架、下架都要先确认;没登录查不到价格时要说出来,不能直接上架。
    #[test]
    fn market_actions_ask_first() {
        let light = theme::themes().0;
        let dimmed = |window: &Window, name: &str| window.shot(name)[5];
        let mut window = with_market(light, 0, (1180.0, 2000.0));
        let plain = dimmed(&window, "market-plain");
        window.click(1098.0, 1085.0);
        assert!(plain != dimmed(&window, "market-buy-confirm"));

        let mut window = with_market(light, 1, (1180.0, 2000.0));
        window.click(1085.0, 1029.0);
        window.wait(|app| app.market.selling().0 > 0);
        assert!(plain != dimmed(&window, "market-sell-changed"));
        assert_eq!(window.app.market.selling(), (2, false));

        let mut window = with_market(light, 2, SIZE);
        window.click(370.0, 220.0);
        assert!(plain != dimmed(&window, "market-remove-confirm"));
    }

    fn with_games(theme: Theme, size: (f32, f32)) -> Window {
        let mut app = sample();
        app.page = Page::BuyGame;
        app.buygame.put_sample(&["demo_user01", "demo_user06"]);
        Window::sized(app, theme, size)
    }

    #[test]
    fn buying_games_shows_the_form_and_results() {
        let (light, dark) = theme::themes();
        let mut empty = Window::new(ToolApp::new(Store::in_memory()), light);
        empty.app.page = Page::BuyGame;
        empty.settle();
        let mut seen = vec![empty.shot("buygame-empty")];
        for (theme, size, look) in [(light, (1300.0, 820.0), "wide"), (dark, (1180.0, 1400.0), "tall")] {
            let mut window = with_games(theme, size);
            seen.push(window.shot(&format!("buygame-form-{look}")));
            window.app.buygame.put_results();
            window.app.buygame.put_hold("demo_user03");
            window.settle();
            seen.push(window.shot(&format!("buygame-results-{look}")));
        }
        let count = seen.len();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), count);
    }

    /// 查好价只会弹确认框,按回车是取消;点了确认才开始买。付款没等到结果的要单独留着。
    #[test]
    fn games_are_bought_only_after_a_yes() {
        use crate::core::buygame::{GameEvent, Progress, State};

        let mut window = with_games(theme::themes().0, (1300.0, 820.0));
        let plain = window.shot("buygame-plain")[5];
        window.app.buygame.put_price(&["demo_user01", "demo_user06"], 1499);
        window.settle();
        assert!(plain != window.shot("buygame-confirm")[5]);
        window.press(cpui::Key::Enter);
        assert_eq!((window.app.buygame.state(), window.shot("buygame-cancelled")[5]), ((0, 0), plain));

        window.app.buygame.put_price(&["demo_user01"], 1499);
        window.settle();
        window.press(cpui::Key::Tab);
        window.press(cpui::Key::Enter);
        assert_eq!(window.app.buygame.state(), (1, 0));

        let unsure = Progress { total: Some(1499), transaction: "9001".into(), state: State::Unsure("超时".into()) };
        window.app.handle(Event::BuyGame(GameEvent::Progress("demo_user01".into(), unsure)));
        assert_eq!(window.app.buygame.state(), (1, 1));
        let checked = |result| Event::BuyGame(GameEvent::Checked("9001".into(), result));
        window.app.handle(checked(Err("没连上".into())));
        assert_eq!(window.app.buygame.state(), (1, 1), "没查成的还要留着");
        window.app.handle(checked(Ok(steam::checkout::Paid::Done)));
        assert_eq!(window.app.buygame.state(), (1, 0));
    }

    /// 上次关软件前没核实的付款,重开后还在,点了「我已核实」才没有。
    #[test]
    fn unsure_payments_survive_a_restart() {
        let mut app = sample();
        let (name, transaction) = ("demo_user03".to_owned(), "9002".to_owned());
        let payment =
            store::UnsurePayment { name, transaction, reason: "超时".into(), ..store::UnsurePayment::default() };
        app.core.store().save_unsure_payment(store::Paying::Game, payment).unwrap();
        let ToolApp { core, data, statuses, gcs, go, log, buygame, .. } = &mut app;
        buygame.restore(&mut Cx { core, data, statuses, gcs, go, log });
        app.page = Page::BuyGame;
        let mut window = Window::sized(app, theme::themes().0, (1300.0, 820.0));
        assert_eq!(window.app.buygame.state(), (0, 1));
        window.shot("buygame-restored");
        window.click(1225.0, 243.0);
        assert_eq!(window.app.buygame.state(), (0, 0));
        assert!(window.app.core.unsure_payments().unwrap().is_empty());
    }

    #[test]
    fn redeeming_codes_shows_the_form_and_results() {
        let (light, dark) = theme::themes();
        let mut empty = Window::new(ToolApp::new(Store::in_memory()), light);
        empty.app.page = Page::Wallet;
        empty.settle();
        let mut seen = vec![empty.shot("wallet-empty")];
        for (theme, size, look) in [(light, (1300.0, 900.0), "wide"), (dark, (1040.0, 1300.0), "tall")] {
            let mut app = sample();
            app.page = Page::Wallet;
            app.wallet.put_text("demo_user01\ndemo_user02----fake", "AAAAA-BBBBB-CCCCC\nDDDDD-EEEEE-FFFFF");
            let mut window = Window::sized(app, theme, size);
            seen.push(window.shot(&format!("wallet-form-{look}")));
            window.app.wallet.put_results();
            let unsure = crate::core::wallet::State::Unsure("超时".into());
            window.app.handle(Event::Wallet(crate::core::wallet::WalletEvent::Progress(2, unsure)));
            window.settle();
            seen.push(window.shot(&format!("wallet-results-{look}")));
        }
        let count = seen.len();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), count);
    }

    /// 对不上的一条都不兑;能对上的才开始,完整的充值码不进日志。
    #[test]
    fn codes_are_redeemed_only_when_every_line_matches() {
        let mut app = ToolApp::new(Store::in_memory());
        app.page = Page::Wallet;
        app.wallet.put_text("nobody\n\nnobody2", "AAAAA-BBBBB-CCCCC\nDDDDD-EEEEE-FFFFF");
        let mut window = Window::sized(app, theme::themes().0, (1300.0, 900.0));
        window.click(1230.0, 48.0);
        let (count, _, problem) = window.app.wallet.state();
        assert!(count == 0 && problem.contains("第 2 行") && problem.contains("第 3 行"), "{problem}");
        window.shot("wallet-problem");

        window.app.wallet.put_text("nobody\nnobody2", "AAAAA-BBBBB-CCCCC\nDDDDD-EEEEE-FFFFF");
        window.settle();
        window.click(1230.0, 48.0);
        assert_eq!(window.app.wallet.state(), (2, 0, ""));
        window.wait(|app| !app.wallet.is_running());
        window.shot("wallet-failed");
        let log: Vec<String> = window.app.log.about("nobody").map(|(line, _)| line.text.clone()).collect();
        assert!(log.iter().any(|text| text.contains("尾号 CCCC")), "{log:?}");
        assert!(!log.iter().any(|text| text.contains("AAAAA") || text.contains("DDDDD")));
    }

    /// 日志能拖着选中好几条复制,也能一次复制全部。
    #[test]
    fn log_can_be_copied() {
        let mut app = ToolApp::new(Store::in_memory());
        for (level, text) in [
            (Level::Info, "CS2 内购任务已创建：1 个账号，1 件商品"),
            (Level::Error, "demo_user01：CS2 内购失败：GC 不接受订单 result=2（country=MX currency=19 cost=1979）"),
            (Level::Error, "CS2 内购任务失败：成功 0，失败 1"),
        ] {
            app.log.push(level, text);
        }
        app.log.toggle();
        let mut window = Window::new(app, theme::themes().0);
        window.shot("log-open");
        let (left, top) = (SIZE.0 - 20.0 - 440.0, SIZE.1 - 20.0 - 44.0 - 12.0 - 520.0);
        // 从第一行中间拖到最后一行
        let mut frame = |at: (f32, f32), pressed: bool, down: bool, released: bool| {
            let input = &mut window.context.input;
            (input.pointer, input.pressed, input.down, input.released) = (Some(at), pressed, down, released);
            window.context.frame(&mut window.target, &mut window.app);
        };
        let (from, to) = ((left + 120.0, top + 66.0), (left + 420.0, top + 66.0 + 80.0));
        frame(from, false, false, false);
        frame(from, true, true, false);
        frame(to, false, true, false);
        frame(to, false, true, false);
        frame(to, false, false, true);
        window.context.input.keys.push(cpui::Key::Copy);
        let copied = window.context.frame(&mut window.target, &mut window.app).clipboard.unwrap_or_default();
        window.settle();
        window.shot("log-selected");
        assert!(copied.contains("result=2（country=MX currency=19 cost=1979）\n["), "{copied}");
        assert!(copied.ends_with("失败 1") && !copied.starts_with('['), "{copied}");

        // 「复制全部」
        let all = (left + 310.0, top + 24.0);
        let mut copied = None;
        for (pressed, down, released) in
            [(false, false, false), (true, true, false), (false, false, true), (false, false, false)]
        {
            let input = &mut window.context.input;
            (input.pointer, input.pressed, input.down, input.released) = (Some(all), pressed, down, released);
            copied = window.context.frame(&mut window.target, &mut window.app).clipboard.or(copied);
        }
        window.settle();
        window.shot("log-copied");
        let copied = copied.expect("没点到「复制全部」");
        assert_eq!(copied.lines().count(), 4, "{copied}");
        assert!(copied.starts_with('[') && copied.ends_with("失败 1"), "{copied}");
    }

    /// 上次关软件前没核实的充值码,重开后还在,点了「我已核实」才没有。
    #[test]
    fn unsure_codes_survive_a_restart() {
        let mut app = sample();
        let code = store::UnsureCode {
            name: "demo_user03".into(),
            code: "AAAAA-BBBBB-CCCCC".into(),
            reason: "超时".into(),
            at: 1_766_800_000,
        };
        app.core.store().save_unsure_code(code).unwrap();
        let ToolApp { core, data, statuses, gcs, go, log, wallet, .. } = &mut app;
        wallet.restore(&mut Cx { core, data, statuses, gcs, go, log });
        app.page = Page::Wallet;
        let mut window = Window::sized(app, theme::themes().0, (1300.0, 900.0));
        assert_eq!(window.app.wallet.state().1, 1);
        window.shot("wallet-restored");
        window.click(1225.0, 528.0);
        assert_eq!(window.app.wallet.state().1, 0);
        assert!(window.app.core.unsure_codes().unwrap().is_empty());
    }

    fn with_purchase(theme: Theme, size: (f32, f32)) -> Window {
        use crate::core::purchase::Catalog;
        use steam::shop::{items::Item, sheet::Prices};

        let item = |line: &str| {
            let cells: Vec<&str> = line.split('\t').collect();
            let price = |at: usize| cells[at].parse::<i64>().unwrap();
            let prices = [("USD", price(3)), ("CNY", price(4)), ("EUR", price(3) * 9 / 10), ("XYZ", 5)];
            Item {
                def_index: cells[0].parse().unwrap(),
                name: cells[1].into(),
                category: cells[2].into(),
                prices: Prices(prices.map(|(iso, price)| (iso.to_owned(), price)).into()),
            }
        };
        let items = include_str!("../../steam/data/test/cs2-catalog.tsv").lines().map(item).collect();
        let mut app = sample();
        app.page = Page::Purchase;
        app.handle(Event::Gc("demo_user01".into(), Gc::On(Game::Cs2)));
        app.purchase.put_sample(Catalog { items, fetched_at: 1_766_800_000 }, "demo_user01");
        Window::sized(app, theme, size)
    }

    #[test]
    fn purchase_shows_goods_carts_and_tasks() {
        let (light, dark) = theme::themes();
        let mut seen = vec![Window::new(sample(), light).shot("purchase-accounts")];
        for (theme, size, look) in
            [(light, SIZE, "narrow"), (dark, (1440.0, 900.0), "wide"), (light, (1300.0, 820.0), "light")]
        {
            let window = with_purchase(theme, size);
            assert!(window.app.purchase.in_cart() > 0);
            let pixels = window.shot(&format!("purchase-{look}"));
            assert!(!seen.contains(&pixels), "{look}");
            seen.push(pixels);
        }
        for (size, look) in [((1300.0, 820.0), ""), ((900.0, 700.0), "-narrow")] {
            let mut window = with_purchase(light, size);
            window.app.purchase.put_major_sample("demo_user01");
            window.open("major");
            window.shot(&format!("purchase-major{look}"));
        }
    }

    /// 再登录 40 个账号,名字和余额都是编的。
    fn crowd(app: &mut ToolApp) -> Vec<String> {
        let names: Vec<String> = (1..=40).map(|i| format!("crowd_{:02}", i)).collect();
        let accounts: Vec<store::NewAccount> = names
            .iter()
            .map(|name| store::NewAccount { name: name.clone(), password: "fake".into(), shared_secret: String::new() })
            .collect();
        let store = app.core.store();
        store.import_accounts(&accounts, "test").unwrap();
        for (at, name) in names.iter().enumerate() {
            let (balance, currency) = if at % 3 == 0 { (76.22, 3) } else { (162.96, 23) };
            store.update_wallet(name, true, Some(balance), Some(currency)).unwrap();
        }
        for (name, members) in [("小号", 0..15), ("欧区", 15..20), ("交易专用", 20..40), ("空的分组", 0..0)]
        {
            let group = store.create_group(name).unwrap();
            store.assign_group(&names[members], &group.id).unwrap();
        }
        drop(store);
        for name in &names {
            app.handle(Event::Status(name.clone(), Status::Online));
        }
        app.data = app.core.snapshot().unwrap();
        names
    }

    /// 选了几十个账号也只占一行。
    #[test]
    fn many_picked_accounts_take_one_line() {
        let light = theme::themes().0;
        let mut window = with_purchase(light, (1300.0, 820.0));
        let names = crowd(&mut window.app);
        window.app.purchase.pick(&names);
        window.settle();
        let closed = window.shot("crowd-purchase");
        window.click(1010.0, 134.0);
        window.shot("crowd-open");
        // 点名字、点勾选框都只算一次
        window.click(1000.0, 280.0);
        assert_eq!(window.app.purchase.chosen().last().map(String::as_str), Some("demo_user01"));
        assert_eq!(window.app.purchase.chosen().len(), 41);
        window.click(922.0, 280.0);
        assert_eq!(window.app.purchase.chosen(), names);
        // 搜出来再取消
        window.click(990.0, 243.0);
        window.type_text("crowd_40");
        window.click(1000.0, 280.0);
        assert_eq!(window.app.purchase.chosen(), &names[..39]);
        // 点分组整组补齐,再点整组取消
        window.click(902.0, 211.0);
        assert_eq!(window.app.purchase.chosen(), names);
        window.click(902.0, 211.0);
        assert_eq!(window.app.purchase.chosen(), &names[..20]);
        window.shot("crowd-group-off");
        window.click(902.0, 211.0);
        window.click(1000.0, 280.0);
        window.press(cpui::Key::Escape);
        window.shot("crowd-closed");
        assert_eq!(window.app.purchase.chosen().len(), 39);
        assert!(closed != window.shot("crowd-closed"));
        let mut window = with_games(light, (1300.0, 820.0));
        let names = crowd(&mut window.app);
        window.app.buygame.pick(&names);
        window.settle();
        window.shot("crowd-buygame");
        for (tab, name) in [(0, "crowd-buy"), (2, "crowd-listings")] {
            let mut window = with_market(light, tab, (1300.0, 820.0));
            let names = crowd(&mut window.app);
            window.app.market.pick(&names);
            window.settle();
            window.shot(name);
        }
        // 求购整组选:只选和第一个同币种的
        let mut window = with_market(light, 0, (1300.0, 820.0));
        crowd(&mut window.app);
        window.app.market.pick(&[]);
        window.settle();
        window.click(400.0, 180.0);
        window.shot("crowd-buy-groups");
        window.click(370.0, 228.0);
        window.shot("crowd-buy-group-on");
    }

    const ADD: (f32, f32) = (740.0, 192.0);
    const SUBMIT: (f32, f32) = (1226.0, 96.0);
    const CONFIRM: (f32, f32) = (798.0, 463.0);
    const PRICES: (f32, f32) = (662.0, 192.0);
    const ADD_STICKER: (f32, f32) = (687.0, 198.0);
    const REDEEM: (f32, f32) = (1238.0, 78.0);
    const REDEEM_CONFIRM: (f32, f32) = (798.0, 578.0);

    /// 花钱的都要先确认;确认前没有任务。测试里的账号没有真的登录,任务会说不在线。
    #[test]
    fn purchases_ask_first() {
        let light = theme::themes().0;
        let size = (1300.0, 820.0);
        let mut window = with_purchase(light, size);
        let plain = window.shot("purchase-plain")[5];
        let had = window.app.purchase.in_cart();
        window.click(ADD.0, ADD.1);
        assert_eq!(window.app.purchase.in_cart(), had + 1, "加入购物车");
        window.shot("purchase-added");
        window.click(SUBMIT.0, SUBMIT.1);
        assert!(window.app.purchase.asking() && plain != window.shot("purchase-confirm")[5]);
        assert_eq!(window.app.purchase.task_count(), 1, "只有原来那个编的任务");
        window.press(cpui::Key::Escape);
        assert_eq!((window.app.purchase.task_count(), window.app.purchase.in_cart()), (1, had + 1));

        window.click(SUBMIT.0, SUBMIT.1);
        window.click(CONFIRM.0, CONFIRM.1);
        assert_eq!((window.app.purchase.task_count(), window.app.purchase.in_cart()), (2, 0));
        window.wait(|app| app.purchase.newest_error().contains("不在线"));
        window.click(900.0, 290.0);
        window.shot("purchase-failed");

        let mut window = with_purchase(light, size);
        window.app.purchase.put_major_sample("demo_user01");
        window.open("major");
        window.click(898.0, 243.0);
        assert!(window.app.purchase.activating());
        window.shot("purchase-activate");
        window.press(cpui::Key::Escape);

        let mut window = with_purchase(light, size);
        window.click(PRICES.0, PRICES.1);
        window.shot("purchase-prices");
    }

    /// 贴纸先进购物车,确认了才换;没换成的留在购物车里。测试里的账号没有真的登录,换的结果是不在线。
    #[test]
    fn stickers_are_redeemed_from_a_cart() {
        let mut app = sample();
        app.page = Page::Purchase;
        let names = crowd(&mut app);
        for name in &names {
            app.handle(Event::Gc(name.clone(), Gc::On(Game::Cs2)));
        }
        app.purchase.put_major_sample(&names[0]);
        app.purchase.put_major_cart(&names[..4]);
        let mut window = Window::sized(app, theme::themes().0, (1300.0, 820.0));
        window.open("major");
        window.shot("major-cart");
        assert_eq!(window.app.purchase.major_units(), 16);
        window.click(ADD_STICKER.0, ADD_STICKER.1);
        assert_eq!(window.app.purchase.major_units(), 20, "每个选中的账号加一张");

        window.click(REDEEM.0, REDEEM.1);
        assert_eq!(window.app.purchase.redeeming(), Some(3), "代币不够的不换");
        window.shot("major-confirm");
        window.press(cpui::Key::Escape);
        assert!(window.app.purchase.swaps().is_none(), "取消了就不换");

        window.click(REDEEM.0, REDEEM.1);
        window.click(REDEEM_CONFIRM.0, REDEEM_CONFIRM.1);
        window.wait(|app| app.purchase.swaps().is_some_and(|task| !task.running));
        window.shot("major-results");
        let task = window.app.purchase.swaps().unwrap();
        assert!(task.accounts.len() == 3 && task.accounts.iter().all(|one| one.error.contains("不在线")));
        assert_eq!((window.app.purchase.major_units(), window.app.purchase.unsure_swaps()), (20, 0));
        let records = window.app.purchase.show_redemptions();
        assert!(records.len() == 6 && records.iter().all(|one| one.outcome == store::Outcome::Failed));
    }

    #[test]
    fn redemptions_survive_a_restart() {
        let mut window = with_purchase(theme::themes().0, (1300.0, 820.0));
        window.app.purchase.put_major_sample("demo_user01");
        let outcomes = [
            (store::Outcome::Failed, "价格变了（20 → 25 枚），没有兑换；请重新查价格"),
            (store::Outcome::Checked, "没等到完整结果（收到 0/1 张）"),
            (store::Outcome::Done, "换完剩 330 枚"),
        ];
        for (at, (outcome, note)) in (1..).zip(outcomes) {
            let record = store::RedemptionRecord {
                id: format!("major-{at}"),
                at: 1_790_000_000 + at * 60,
                name: "demo_user01".into(),
                sticker: 7,
                sticker_name: "印花 | 队伍 7（全息）| 2026年新加坡锦标赛".into(),
                quantity: 2,
                cost: 40,
                outcome,
                note: note.into(),
            };
            window.app.core.store().save_redemption(record).unwrap();
        }
        let ToolApp { core, data, statuses, gcs, go, log, purchase, .. } = &mut window.app;
        purchase.restore(&mut Cx { core, data, statuses, gcs, go, log });
        let records = window.app.purchase.show_redemptions();
        assert_eq!((records.len(), records[0].outcome), (3, store::Outcome::Done));
        window.open("major");
        window.shot("purchase-redemptions");
    }

    #[test]
    fn unsure_redemptions_survive_a_restart() {
        let mut window = with_purchase(theme::themes().0, (1300.0, 820.0));
        window.app.purchase.put_major_sample("demo_user01");
        let held = store::UnsurePayment {
            name: "demo_user01".into(),
            transaction: "major-1".into(),
            reason: "换 1 张「印花 | 队伍 7」，花 20 枚，没等到完整结果（等完时余额 350 枚，收到 0/1 张）".into(),
            before: Some(350),
            ..store::UnsurePayment::default()
        };
        window.app.core.store().save_unsure_payment(store::Paying::Tokens, held).unwrap();
        let ToolApp { core, data, statuses, gcs, go, log, purchase, .. } = &mut window.app;
        purchase.restore(&mut Cx { core, data, statuses, gcs, go, log });
        assert_eq!((window.app.purchase.unsure_swaps(), window.app.purchase.unsure_count()), (1, 0));
        window.open("major");
        window.shot("purchase-redeem-unsure");
    }

    #[test]
    fn unsure_orders_survive_a_restart() {
        let mut window = with_purchase(theme::themes().0, (1300.0, 820.0));
        let (name, transaction) = ("demo_user01".to_owned(), "CS2-1-1".to_owned());
        let order = store::UnsurePayment {
            name,
            transaction,
            reason: "CS2 20 件 ¥20.00，Steam 没说清扣没扣款：超时（结果码 16）".into(),
            currency: "CNY".into(),
            before: Some(5000),
            pushed: None,
        };
        window.app.core.store().save_unsure_payment(store::Paying::InGame, order).unwrap();
        let ToolApp { core, data, statuses, gcs, go, log, purchase, .. } = &mut window.app;
        purchase.restore(&mut Cx { core, data, statuses, gcs, go, log });
        window.settle();
        assert_eq!(window.app.purchase.unsure_count(), 1);
        let waiting = window.shot("purchase-unsure");
        window.app.core.store().update_wallet("demo_user01", true, Some(30.0), Some(23)).unwrap();
        window.app.core.pretend(Event::Changed);
        window.settle();
        assert!(waiting != window.shot("purchase-unsure-pushed"), "推来的余额要显示出来");
        window.click(SUBMIT.0, SUBMIT.1);
        window.click(CONFIRM.0, CONFIRM.1);
        assert_eq!(window.app.purchase.task_count(), 1, "没核实不能再买");
        assert!(window.app.purchase.in_cart() > 0, "购物车还在");
    }

    fn with_profile(theme: Theme, size: (f32, f32)) -> Window {
        let mut app = sample();
        let names = ["demo_user01", "demo_user02", "demo_user03", "demo_user04", "demo_user05", "demo_user06"];
        app.accounts.open_profile().put_sample(&names);
        Window::sized(app, theme, size)
    }

    fn put_old_profiles(window: &mut Window) {
        use crate::core::profile::Look;

        let page = window.app.accounts.open_profile();
        let gray = cpui::Bitmap::from_rgba(64, 64, [120_u8, 120, 120, 255].repeat(64 * 64)).unwrap();
        let look = |name: &str, summary: &str, blank| Look {
            name: name.into(),
            summary: summary.into(),
            country: "RU".into(),
            avatar: Some(gray.clone()),
            blank,
        };
        page.put_old("demo_user01", Ok(look("老名字", "以前的简介", false)));
        page.put_old("demo_user02", Ok(look("一个特别特别长的名字用来看看会不会挤坏", "", false)));
        page.put_old("demo_user03", Err("网页登录已失效，请重新登录这个账号".into()));
        page.put_old("demo_user04", Ok(look("", "", true)));
        window.settle();
    }

    #[test]
    fn profiles_are_filled_and_previewed() {
        let (light, dark) = theme::themes();
        for (theme, size, look) in [(light, (1300.0, 820.0), "light"), (dark, (860.0, 560.0), "small")] {
            let mut window = with_profile(theme, size);
            window.app.accounts.open_profile().use_all();
            window.settle();
            let library = window.shot(&format!("profile-library-{look}"));
            window.app.accounts.open_profile().fill_same();
            window.settle();
            assert!(library != window.shot(&format!("profile-same-{look}")));
            let mut window = with_profile(theme, size);
            window.app.accounts.open_profile().use_all();
            window.click(size.0 - 60.0, PREVIEW_Y);
            put_old_profiles(&mut window);
            window.shot(&format!("profile-preview-{look}"));
            let (run, names, _) = window.app.accounts.open_profile().plan();
            let names: Vec<&str> = names.iter().filter_map(Option::as_deref).collect();
            assert_eq!(
                (run, &names[..]),
                (0, &["夜航船", "Foxglove", "北纬三十度", "星河", "CloudNine", "夜航船"][..])
            );
        }
    }

    const PREVIEW_Y: f32 = 162.0;

    /// 要先确认才开始;测试里的账号没登录过,都会说明原因,能重试,单个也能调整。
    #[test]
    fn profiles_are_changed_only_after_a_yes() {
        use crate::core::profile::State;

        let size = (1300.0, 820.0);
        let mut window = with_profile(theme::themes().0, size);
        window.app.accounts.open_profile().use_all();
        window.app.accounts.open_profile().fill_same();
        window.settle();
        window.click(size.0 - 60.0, PREVIEW_Y);
        put_old_profiles(&mut window);
        let plain = window.shot("profile-ready")[5];
        // 第一行的「单独调整」
        window.click(1214.0, 259.0);
        assert!(plain != window.shot("profile-edit")[5]);
        window.press(cpui::Key::Escape);
        window.click(size.0 - 76.0, PREVIEW_Y);
        assert!(plain != window.shot("profile-confirm")[5]);
        window.press(cpui::Key::Escape);
        assert_eq!(window.app.accounts.open_profile().plan().0, 0, "没确认不能开始");
        // 线程数自己填,记在本机
        window.click(size.0 - 304.0, PREVIEW_Y);
        window.press(cpui::Key::Backspace);
        window.type_text("8");
        // 不按回车,直接点开始也算数
        window.click(size.0 - 76.0, PREVIEW_Y);
        assert_eq!(window.app.core.store().profile_threads().unwrap(), Some(8));
        window.shot("profile-confirm-threads");
        window.click(798.0, 463.0);
        window.shot("profile-running");
        let (run, names, states) = window.app.accounts.open_profile().plan();
        for at in 1..=2 {
            let state = State::Limited(format!("10:32:1{at}"));
            let event = crate::core::profile::ProfileEvent::Progress(run, format!("demo_user{at:02}"), state);
            window.app.handle(Event::Profile(event));
        }
        window.settle();
        window.shot("profile-limited");
        assert!(window.app.accounts.open_profile().running(), "等限流也算没改完");
        assert!(run > 0 && states.iter().all(|state| *state != State::Waiting));
        assert_eq!(names[0].as_deref(), Some("Lucky01"));
        for at in 1..=6 {
            let state = if at == 2 { State::Failed("网页登录已失效".into()) } else { State::Done };
            let event = crate::core::profile::ProfileEvent::Progress(run, format!("demo_user{at:02}"), state);
            window.app.handle(Event::Profile(event));
        }
        window.settle();
        window.shot("profile-finished");
        window.click(size.0 - 90.0, PREVIEW_Y);
        let (again, _, states) = window.app.accounts.open_profile().plan();
        assert_eq!(again, run, "重试沿用原来的编号");
        assert!(states[0] == State::Done && states[1] != State::Done);
        window.shot("profile-retry");
    }

    #[test]
    fn profile_button_and_library_dialog_open() {
        let mut window = Window::new(sample(), theme::themes().0);
        window.click(254.0, 386.0);
        window.shot("profile-button");
        let mut window = with_profile(theme::themes().0, (1300.0, 820.0));
        window.click(418.0, 254.0);
        window.type_text("新名字\n");
        window.shot("profile-names");
        let mut window = with_profile(theme::themes().0, (1300.0, 820.0));
        assert_eq!(window.app.accounts.open_profile().next(), [2, 0, 0, 0]);
        let backup = store::ProfileBackup { run: 1, name: Some("原名".into()), ..Default::default() };
        window.app.core.store().save_profile_backup("demo_user01", backup).unwrap();
        window.click(1105.0, PREVIEW_Y);
        let (run, names, _) = window.app.accounts.open_profile().plan();
        assert_eq!((run, &names[..]), (0, &[Some("原名".to_owned())][..]), "先预览,不直接还原");
        window.shot("profile-restore");
    }

    /// 侧边栏的资料库:四项都能看,删之前要确认,删完「设置个人资料」用的是新的。
    #[test]
    fn library_page_lists_and_removes() {
        let (light, dark) = theme::themes();
        for (theme, size, look) in [(light, (1300.0, 820.0), "light"), (dark, (860.0, 560.0), "small")] {
            let mut window = with_profile(theme, size);
            window.app.page = Page::Library;
            let mut seen = Vec::new();
            for (field, name) in ["names", "avatars", "summaries", "countries"].into_iter().enumerate() {
                window.app.accounts.open_profile().show_field(field);
                window.settle();
                seen.push(window.shot(&format!("library-{name}-{look}")));
            }
            seen.dedup();
            assert_eq!(seen.len(), 4);
        }
        let mut window = with_profile(theme::themes().0, (1300.0, 820.0));
        window.app.accounts.open_profile().use_all();
        window.settle();
        // 「设置个人资料」里点一张头像,也是从资料库拿掉
        window.click(269.0, 425.0);
        assert_eq!(window.app.accounts.open_profile().stock()[1], 3);
        window.app.core.make_avatars(2, Default::default());
        window.wait(|app| app.core.store().profile_library().unwrap().avatars.len() == 5);
        for path in &window.app.core.store().profile_library().unwrap().avatars[3..] {
            std::fs::remove_file(path).unwrap();
        }
        let mut window = with_profile(theme::themes().0, (1300.0, 820.0));
        window.app.page = Page::Library;
        window.settle();
        // 第一行的删除,要确认才删
        window.click(1251.0, 218.0);
        window.shot("library-remove");
        assert_eq!(window.app.accounts.open_profile().stock()[0], 5);
        window.press(cpui::Key::Escape);
        assert_eq!(window.app.accounts.open_profile().stock()[0], 5);
        window.click(1251.0, 218.0);
        window.click(811.0, 441.0);
        assert_eq!(window.app.accounts.open_profile().stock()[0], 4);
        assert_eq!(window.app.core.store().profile_library().unwrap().names.len(), 4, "存下来了");
        window.click(1220.0, 40.0);
        window.shot("library-make-names");
        // 默认 50 个
        window.click(858.0, 452.0);
        window.shot("library-made-names");
        assert_eq!(window.app.core.store().profile_library().unwrap().names.len(), 54);
        window.app.accounts.open_profile().show_field(1);
        window.settle();
        let plain = window.shot("library-picked");
        window.click(380.0, 200.0);
        // 右边的「删除所选」,只删选中的那张
        assert!(plain != window.shot("library-picked"));
        window.click(1220.0, 132.0);
        window.click(811.0, 441.0);
        assert_eq!(window.app.accounts.open_profile().stock()[1], 3);
        window.click(1220.0, 40.0);
        window.shot("library-make");
        window.press(cpui::Key::Escape);
        let made = crate::core::profile::ProfileEvent::Made(vec!["C:/头像/5.png".into()], Some("磁盘满了".into()));
        window.app.handle(Event::Profile(made));
        window.settle();
        window.shot("library-made");
        assert_eq!(window.app.core.store().profile_library().unwrap().avatars.len(), 4);
    }

    #[test]
    fn library_pictures_stay_sharp_on_a_200_percent_screen() {
        let folder = std::env::temp_dir().join(format!("steam-tools-sharp-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        // 72 个点宽的格子在 200% 的屏幕上是 144 个像素,一黑一白的竖线应该原样画出来
        let stripes = [[0, 0, 0, 255], [255; 4]].concat().repeat(144 * 72);
        let stripes = cpui::Bitmap::from_rgba(144, 144, stripes).unwrap();
        let mut avatars = vec![folder.join("stripes.png")];
        let png = cpui::ClipboardImage::from_bitmap(&stripes).unwrap().png().to_vec();
        std::fs::write(&avatars[0], png).unwrap();
        for _ in 0..7 {
            avatars.push(crate::core::art::make(&folder, 184, Default::default()).unwrap());
        }
        let mut app = sample();
        let library = store::ProfileLibrary { avatars, ..Default::default() };
        app.core.store().set_profile_library(&library).unwrap();
        app.page = Page::Library;
        app.accounts.open_profile().show_field(1);
        let mut window = Window::new(app, theme::themes().0);
        window.target = Offscreen::new(SIZE.0, SIZE.1, 2.0).unwrap();
        let black =
            |window: &Window| window.target.snapshot().pixels.iter().filter(|pixel| **pixel & 0xff_ffff == 0).count();
        for _ in 0..200 {
            window.settle();
            if black(&window) >= 72 * 144 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        window.shot("library-sharp");
        assert!(black(&window) >= 72 * 144, "竖线糊了:{}", black(&window));
        let thumbs = |window: &mut Window| window.app.accounts.open_profile().thumbs();
        assert_eq!(thumbs(&mut window), 8);
        // 离开页面就放掉,回来再读
        window.app.page = Page::Settings;
        window.settle();
        assert_eq!(thumbs(&mut window), 0);
        window.app.page = Page::Library;
        for _ in 0..200 {
            window.settle();
            if black(&window) >= 72 * 144 {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(black(&window) >= 72 * 144, "回来没有重新读");
    }

    /// 查到新版本后左下角有按钮;点了更新才下载,有活在做时下载好了也不重启。
    #[test]
    fn updates_ask_first_and_wait_for_work() {
        use crate::core::update::{Found, UpdateEvent};

        let send = |window: &mut Window, event| {
            window.app.handle(Event::Update(event));
            window.settle();
        };
        for (theme, look) in [(theme::themes().0, "light"), (theme::themes().1, "dark")] {
            let mut window = Window::new(sample(), theme);
            window.app.page = Page::Settings;
            window.settle();
            let plain = window.shot(&format!("update-settings-{look}"));
            let found = Found::sample("- 加了自动更新\n- 修好高分屏上头像小图发糊");
            send(&mut window, UpdateEvent::Checked(Ok(Some(found))));
            assert!(plain != window.shot(&format!("update-found-{look}")));
            window.open("update");
            window.shot(&format!("update-dialog-{look}"));
            window.app.updates.pretend_downloading();
            send(&mut window, UpdateEvent::Progress(9 << 20));
            window.shot(&format!("update-downloading-{look}"));
            let busy = window.app.core.pretend_working("买游戏");
            send(&mut window, UpdateEvent::Downloaded(Ok(())));
            window.shot(&format!("update-waiting-{look}"));
            assert!(window.app.updates.is_ready(), "有活在做,等着");
            drop(busy);
            window.settle();
            assert!(window.app.updates.is_ready(), "做完了也要用户自己点重启");
            window.shot(&format!("update-ready-{look}"));
            // 测试里没有真的下载文件:换不上去要说出来,还能接着用
            window.app.updates.pretend_downloading();
            send(&mut window, UpdateEvent::Downloaded(Ok(())));
            assert!(!window.app.updates.is_ready());
            window.shot(&format!("update-failed-{look}"));
            assert!(window.app.core.close_work() && window.app.core.working().is_empty());
        }
        let mut window = Window::new(sample(), theme::themes().0);
        window.app.page = Page::Settings;
        send(&mut window, UpdateEvent::Checked(Err("超时".into())));
        window.shot("update-unreachable");
        send(&mut window, UpdateEvent::Checked(Ok(None)));
        window.shot("update-latest");
    }

    /// 有任务没做完时关窗口先问:做完再关、仍然关闭、取消。
    #[test]
    fn closing_waits_for_work() {
        let ask = |window: &mut Window| {
            let agreed = window.app.close_requested(cpui::Window::MAIN);
            window.settle();
            agreed
        };
        for (theme, look) in [(theme::themes().0, "light"), (theme::themes().1, "dark")] {
            let mut window = Window::new(sample(), theme);
            // 弹窗打开时整个窗口变暗
            let plain = window.shot("close-none")[5];
            let busy = window.app.core.pretend_working("买游戏");
            let other = window.app.core.pretend_working("CS2上架");
            assert!(!ask(&mut window));
            assert!(plain != window.shot(&format!("close-asking-{look}"))[5]);
            window.press(cpui::Key::Escape);
            assert!(plain == window.shot("close-cancelled")[5], "按 Esc 是取消");
            assert!(window.app.core.pretend_working("上架").is_some(), "取消后照常开始新的");

            assert!(!ask(&mut window));
            window.click(WAIT_BUTTON.0, WAIT_BUTTON.1);
            window.shot(&format!("close-waiting-{look}"));
            assert!(window.app.core.pretend_working("上架").is_none(), "不再开始新的");
            assert!(!window.app.closing.finished(&window.app.core));
            window.press(cpui::Key::Escape);
            assert!(plain != window.shot("close-still-waiting")[5], "等的时候不会误取消");
            drop((busy, other));
            assert!(window.app.closing.finished(&window.app.core));
        }
        let mut window = Window::new(sample(), theme::themes().0);
        assert!(ask(&mut window), "没有任务就直接关");
    }

    #[test]
    fn closing_says_that_delivery_stops() {
        let mut app = sample();
        let token = store::UuToken::new("t", "7", "卖家", "", None);
        app.core.store().save_uu_token(&token).unwrap();
        app.core.store().save_uu_binding(&store::UuBinding::new("demo_user08", &token)).unwrap();
        app.core.start_uu();
        app.core.set_uu_job("demo_user08", crate::core::uu::Job::Tf2, true).unwrap();
        let mut window = Window::new(app, theme::themes().0);
        assert!(window.app.core.delivering());
        let plain = window.shot("close-none");
        assert!(!window.app.close_requested(cpui::Window::MAIN));
        window.settle();
        assert!(plain != window.shot("close-delivering"));
        let busy = window.app.core.pretend_working("买游戏");
        window.settle();
        window.shot("close-delivering-busy");
        drop(busy);
    }

    #[test]
    fn log_opens_over_the_page() {
        let mut app = ToolApp::new(Store::in_memory());
        app.page = Page::Settings;
        app.probing = true;
        app.handle(Event::ProbeFinished(Err("连接 Steam 超时".to_owned())));
        assert!(!app.probing);
        app.write(
            Level::Warn,
            "这是一条比较长的警告，用来看看在面板里换行之后的样子是不是还能读，一行放不下就折到下一行",
        );
        let mut window = Window::new(app, theme::themes().1);
        let closed = window.shot("settings-dark");
        window.click(SIZE.0 - 42.0, SIZE.1 - 42.0);
        assert!(closed != window.shot("log-dark"));
    }

    /// 量一量常做的事要多久,数据是假的。`cargo test --release speed -- --ignored --nocapture`。
    #[test]
    #[ignore = "量耗时,不判断对错"]
    fn speed() {
        use std::time::Instant;
        const ACCOUNTS: usize = 500;
        fn time<T>(what: &str, times: u32, mut run: impl FnMut() -> T) {
            let started = Instant::now();
            for _ in 0..times {
                std::hint::black_box(run());
            }
            println!("{what}: {:.3} 毫秒", started.elapsed().as_secs_f64() * 1000.0 / f64::from(times));
        }
        let home = std::env::temp_dir().join(format!("steam-tools-speed-{}", std::process::id()));
        let store = Store::open(&home).unwrap();
        let text: String = (0..ACCOUNTS).map(|at| format!("user{at:04}----密码{at}\n")).collect();
        let items = store::parse_accounts_text(&text).unwrap();
        time("导入 500 个账号", 1, || store.import_accounts(&items, "test").unwrap());
        let mafile = |at: usize| {
            serde_json::json!({
                "account_name": format!("user{at:04}"), "shared_secret": "AAAAAAAAAAAAAAAAAAAAAAAAAAA=",
                "identity_secret": "AAAAAAAAAAAAAAAAAAAAAAAAAAA=", "device_id": "android:0000", "uri": "x".repeat(700),
                "Session": {"SteamID": 76_561_190_000_000_000_u64 + at as u64, "RefreshToken": "t".repeat(500)},
            })
        };
        time("导入 500 个 maFile", 1, || {
            (0..ACCOUNTS).for_each(|at| store.import_mafile(&format!("user{at:04}"), &mafile(at)).unwrap());
        });
        time("导入 100 个新账号的 maFile", 1, || {
            (0..100).for_each(|at| store.import_mafile(&format!("fresh{at}"), &mafile(at)).unwrap());
        });
        let fresh: Vec<String> = (0..100).map(|at| format!("fresh{at}")).collect();
        store.remove_accounts(&fresh).unwrap();
        let mut config = store.proxies().unwrap();
        let lines: String = (0..500).map(|at| format!("10.0.{}.{}:8000:user:word{at}\n", at / 250, at % 250)).collect();
        time("导入 500 个代理", 1, || config.import(&lines, &Proxy::default()).unwrap());
        let names: Vec<String> = (0..ACCOUNTS).map(|at| format!("user{at:04}")).collect();
        let ids: Vec<String> = config.proxies.iter().map(|one| one.id.clone()).collect();
        time("把代理分给 500 个账号", 1, || config.distribute(&names, &ids).unwrap());
        store.set_proxies(&config).unwrap();
        drop(store);

        time("打开数据", 5, || Store::open(&home).unwrap());
        let mut app = ToolApp::new(Store::open(&home));
        time("读整份名单", 20, || app.core.snapshot().unwrap());
        time("看一个账号的详情", 20, || app.core.detail("user0250").unwrap());
        app.core.speed(&names, |what, times, run| time(what, times, run));
        for name in &names {
            app.statuses.insert(name.clone(), Status::Online);
        }
        let mut window = Window::new(app, Theme::light());
        time("画一遍账户页", 50, || window.context.frame(&mut window.target, &mut window.app));
        window.app.accounts.pick_all(&names);
        time("画一遍账户页,全选", 50, || window.context.frame(&mut window.target, &mut window.app));
        window.app.accounts.pick_all(&[]);
        let events = |window: &mut Window, make: &dyn Fn(&str) -> Event| {
            names.iter().for_each(|name| window.app.core.pretend(make(name)));
            window.context.frame(&mut window.target, &mut window.app);
        };
        time("500 个账号同时有变化", 1, || events(&mut window, &|_| Event::Changed));
        time("500 个代理检测完", 1, || events(&mut window, &|name| Event::Checked(name.to_owned())));
        drop(window);
        std::fs::remove_dir_all(&home).unwrap();
    }
}
