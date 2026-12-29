//! 侧边栏的页面表,顺序和分栏照网页版;终端机开箱还没做,先不列。

use cpui::IconName;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    Accounts,
    Library,
    Proxies,
    Inventory,
    Purchase,
    BuyGame,
    Market,
    Uu,
    Wallet,
    Settings,
}

pub struct Entry {
    pub page: Page,
    pub label: &'static str,
    pub group: &'static str,
    pub icon: IconName,
}

const fn entry(page: Page, label: &'static str, group: &'static str, icon: IconName) -> Entry {
    Entry { page, label, group, icon }
}

pub const PAGES: [Entry; 10] = [
    entry(Page::Accounts, "账户管理", "账户", IconName::Users),
    entry(Page::Library, "资料库", "账户", IconName::Bookmark),
    entry(Page::Proxies, "代理管理", "账户", IconName::Globe),
    entry(Page::Inventory, "库存管理", "账户", IconName::Package),
    entry(Page::Purchase, "内购任务", "交易", IconName::ShoppingCart),
    entry(Page::BuyGame, "买游戏", "交易", IconName::Tag),
    entry(Page::Market, "市场", "交易", IconName::Layers),
    entry(Page::Uu, "UU发货", "交易", IconName::Truck),
    entry(Page::Wallet, "充值码兑换", "工具", IconName::CreditCard),
    entry(Page::Settings, "运行设置", "系统", IconName::Settings),
];

pub fn find(page: Page) -> &'static Entry {
    PAGES.iter().find(|entry| entry.page == page).expect("每个页面都在表里")
}
