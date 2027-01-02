//! 代理池配置:代理、代理组、账号绑定、账户分组关联的代理组。整份加密存在 settings 表,
//! JSON 结构和 Node 版相同(version 2)。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::groups::{clean_name, new_id};
use crate::{Error, Result, Store, account_key};

const SETTING: &str = "proxy.config";
const PURPOSE: &str = "proxy.config";
const VERSION: u32 = 2;
/// 用户名、主机里编号的位置
const INDEX: &str = "{n}";
const MAX_PROXIES: usize = 5000;
const MAX_POOL: u32 = 100_000;
const MAX_LOGINS: u32 = 10_000;
const NOTES_MAX: usize = 500;
/// SOCKS5 用一个字节表示长度
const SOCKS_MAX: usize = 255;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Http,
    Https,
    Socks5,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Socks5 => "socks5",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// 一个固定出口 IP
    #[default]
    Static,
    /// 一个入口,提供商换出口 IP
    Rotating,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CheckStatus {
    /// 旧版的 blocked 是连得上但 Steam 页面打不开,现在只看连通
    #[serde(alias = "blocked")]
    Healthy,
    Unreachable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Check {
    pub status: CheckStatus,
    #[serde(default)]
    pub latency_ms: u64,
    #[serde(default)]
    pub ip: String,
    #[serde(default)]
    pub country: String,
    #[serde(default)]
    pub ips: Vec<String>,
    #[serde(default)]
    pub samples: u32,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub checked_at: i64,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Proxy {
    pub id: String,
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    #[serde(rename = "type")]
    pub kind: Kind,
    pub username: String,
    pub password: String,
    /// 轮换代理有几个 IP,每个账号固定用一个;0 为每个新连接都换
    pub pool_size: u32,
    /// 每分钟最多开始几次登录,0 不限
    pub logins_per_minute: u32,
    pub enabled: bool,
    pub notes: String,
    pub group_ids: Vec<String>,
    pub created_at: i64,
    pub check: Option<Check>,
}

impl Default for Proxy {
    fn default() -> Self {
        Self {
            id: String::new(),
            protocol: Protocol::Http,
            host: String::new(),
            port: 0,
            kind: Kind::Static,
            username: String::new(),
            password: String::new(),
            pool_size: 0,
            logins_per_minute: 0,
            enabled: true,
            notes: String::new(),
            group_ids: Vec::new(),
            created_at: 0,
            check: None,
        }
    }
}

/// 填好编号、可以直接连的代理地址。
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    pub protocol: Protocol,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

impl Proxy {
    /// webshare 的「用户名-rotate」换成「用户名-编号」就是固定的一个 IP。
    fn username_template(&self) -> String {
        let has_index = self.username.contains(INDEX) || self.host.contains(INDEX);
        let cut = self.username.len().saturating_sub("-rotate".len());
        let rotate = self.username.get(cut..).is_some_and(|tail| tail.eq_ignore_ascii_case("-rotate"));
        if self.kind == Kind::Rotating && self.pool_size > 0 && !has_index && rotate {
            format!("{}-{INDEX}", &self.username[..cut])
        } else {
            self.username.clone()
        }
    }

    /// 按账号固定 IP:轮换、填了 IP 数量、知道编号写在哪。
    pub fn is_sticky(&self) -> bool {
        self.kind == Kind::Rotating
            && self.pool_size > 0
            && (self.host.contains(INDEX) || self.username_template().contains(INDEX))
    }

    pub fn endpoint(&self, index: u32) -> Endpoint {
        let fill = |text: &str| {
            if self.is_sticky() { text.replace(INDEX, &index.max(1).to_string()) } else { text.to_owned() }
        };
        Endpoint {
            protocol: self.protocol,
            host: fill(&self.host),
            port: self.port,
            username: fill(&self.username_template()),
            password: self.password.clone(),
        }
    }

    pub fn address(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }

    fn same_endpoint(&self, other: &Self) -> bool {
        self.protocol == other.protocol
            && self.host.eq_ignore_ascii_case(&other.host)
            && self.port == other.port
            && self.username == other.username
    }

    fn same_connection(&self, other: &Self) -> bool {
        self.same_endpoint(other)
            && self.password == other.password
            && self.kind == other.kind
            && self.pool_size == other.pool_size
    }

    /// 检查并整理填的内容。
    fn checked(mut self) -> Result<Self> {
        self.host = self.host.trim().to_owned();
        self.username = self.username.trim().to_owned();
        self.notes = self.notes.trim().chars().take(NOTES_MAX).collect();
        if self.host.is_empty() {
            return Err(Error::invalid("请填写主机"));
        }
        let bracketed = self.host.starts_with('[') && self.host.ends_with(']');
        if !bracketed && self.host.contains(|ch: char| matches!(ch, ':' | '/' | '@') || ch.is_whitespace()) {
            return Err(Error::invalid("主机只填域名或 IP，协议、端口、账号密码分开填"));
        }
        if self.port == 0 {
            return Err(Error::invalid("端口要是 1 到 65535 的整数"));
        }
        if self.protocol == Protocol::Socks5 && self.username.len().max(self.password.len()) > SOCKS_MAX {
            return Err(Error::invalid(format!("SOCKS5 的用户名和密码最长 {SOCKS_MAX} 字节")));
        }
        if self.protocol == Protocol::Socks5 && self.username.is_empty() && !self.password.is_empty() {
            return Err(Error::invalid("填了密码也要填用户名"));
        }
        if self.kind == Kind::Static {
            self.pool_size = 0;
        }
        if self.pool_size > MAX_POOL {
            return Err(Error::invalid(format!("IP 数量最多 {MAX_POOL}")));
        }
        if self.logins_per_minute > MAX_LOGINS {
            return Err(Error::invalid(format!("每分钟登录次数最多 {MAX_LOGINS}")));
        }
        if self.kind == Kind::Static && (self.host.contains(INDEX) || self.username.contains(INDEX)) {
            return Err(Error::invalid("带 {n} 的地址类型要选“轮换”，并填 IP 数量"));
        }
        if self.kind == Kind::Rotating
            && self.pool_size == 0
            && (self.host.contains(INDEX) || self.username.contains(INDEX))
        {
            return Err(Error::invalid("带 {n} 的地址要填 IP 数量"));
        }
        Ok(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyGroup {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub color: String,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum Binding {
    Direct,
    #[serde(rename_all = "camelCase")]
    Bind {
        #[serde(default)]
        proxy_ids: Vec<String>,
        #[serde(default)]
        group_ids: Vec<String>,
    },
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    version: u32,
    /// 添加过代理:之后代理池空了就拒绝,不直连
    used: bool,
    pub proxies: Vec<Proxy>,
    pub groups: Vec<ProxyGroup>,
    /// 账号键 → 绑定;没有的用代理池。指定的都删了时留着原来的 id,表示要拒绝,见 [`keep_known`]
    pub accounts: BTreeMap<String, Binding>,
    /// 账户分组 id → 关联的代理组;都删了时同样留着
    pub account_groups: BTreeMap<String, Vec<String>>,
}

/// 账号能用哪些代理。
#[derive(PartialEq, Eq)]
pub enum Candidates<'a> {
    Direct,
    /// 绑定的代理全停用了:拒绝,不退回直连
    Refused(usize),
    /// 指定过代理,但都删了,或指定的代理组里没有代理:拒绝,不改用代理池
    Gone,
    /// 添加过代理,但代理池里没有能用的:也拒绝
    PoolEmpty,
    Proxies(Vec<&'a Proxy>),
}

/// 去掉已经不存在的 id;`all` 里一个都不剩时原样留着,免得像从没指定过一样改用代理池。
fn keep_known(all: &mut [(&mut Vec<String>, &HashSet<String>)]) {
    if all.iter().any(|(ids, known)| ids.iter().any(|id| known.contains(id))) {
        for (ids, known) in all {
            ids.retain(|id| known.contains(id));
        }
    }
}

impl Config {
    /// 去掉指向不存在的代理 / 代理组的引用;指定的全没了的留着。
    fn tidy(&mut self) {
        self.version = VERSION;
        self.proxies.retain(|proxy| !proxy.id.is_empty() && !proxy.host.is_empty());
        self.used |= !self.proxies.is_empty();
        let groups: HashSet<String> = self.groups.iter().map(|group| group.id.clone()).collect();
        let proxies: HashSet<String> = self.proxies.iter().map(|proxy| proxy.id.clone()).collect();
        for proxy in &mut self.proxies {
            proxy.group_ids.retain(|id| groups.contains(id));
        }
        self.accounts.retain(|_, binding| match binding {
            Binding::Direct => true,
            Binding::Bind { proxy_ids, group_ids } => {
                keep_known(&mut [(&mut *proxy_ids, &proxies), (&mut *group_ids, &groups)]);
                !proxy_ids.is_empty() || !group_ids.is_empty()
            }
        });
        self.account_groups.retain(|_, linked| {
            keep_known(&mut [(&mut *linked, &groups)]);
            !linked.is_empty()
        });
    }

    pub fn find(&self, id: &str) -> Option<&Proxy> {
        self.proxies.iter().find(|proxy| proxy.id == id)
    }

    /// 被账号单独绑定的代理,不进公共池。
    pub fn pinned(&self) -> HashSet<&str> {
        self.accounts
            .values()
            .filter_map(|binding| match binding {
                Binding::Bind { proxy_ids, .. } => Some(proxy_ids),
                Binding::Direct => None,
            })
            .flatten()
            .map(String::as_str)
            .collect()
    }

    /// 给账号或它所在的账户分组指定的代理,包括停用的;没指定过为 `None`。
    pub fn chosen(&self, account: &str, account_group: &str) -> Option<Vec<&Proxy>> {
        let (proxy_ids, group_ids): (&[String], &[String]) = match self.accounts.get(&account_key(account)) {
            Some(Binding::Direct) => return None,
            Some(Binding::Bind { proxy_ids, group_ids }) => (proxy_ids, group_ids),
            None => (&[], &[]),
        };
        let linked = self.account_groups.get(account_group).map_or(&[][..], Vec::as_slice);
        if proxy_ids.is_empty() && group_ids.is_empty() && linked.is_empty() {
            return None;
        }
        let chosen = self
            .proxies
            .iter()
            .filter(|proxy| {
                proxy_ids.contains(&proxy.id)
                    || proxy.group_ids.iter().any(|id| group_ids.contains(id) || linked.contains(id))
            })
            .collect();
        Some(chosen)
    }

    /// `account_group`:账号所在的账户分组,没有为空。
    pub fn candidates(&self, account: &str, account_group: &str) -> Candidates<'_> {
        if self.accounts.get(&account_key(account)) == Some(&Binding::Direct) {
            return Candidates::Direct;
        }
        if let Some(bound) = self.chosen(account, account_group) {
            if bound.is_empty() {
                return Candidates::Gone;
            }
            let total = bound.len();
            let enabled: Vec<&Proxy> = bound.into_iter().filter(|proxy| proxy.enabled).collect();
            return if enabled.is_empty() { Candidates::Refused(total) } else { Candidates::Proxies(enabled) };
        }
        let pool = self.pool();
        match (pool.is_empty(), self.used) {
            (false, _) => Candidates::Proxies(pool),
            (true, true) => Candidates::PoolEmpty,
            (true, false) => Candidates::Direct,
        }
    }

    /// 启用着、没被账号单独绑定的代理。
    pub fn pool(&self) -> Vec<&Proxy> {
        let pinned = self.pinned();
        self.proxies.iter().filter(|proxy| proxy.enabled && !pinned.contains(proxy.id.as_str())).collect()
    }

    /// 添加过代理。
    pub fn used(&self) -> bool {
        self.used
    }

    /// 代理都删了以后,改回像从没添加过代理那样直连。
    pub fn go_direct(&mut self) {
        self.used = !self.proxies.is_empty();
    }

    /// 新建(id 为空)或修改代理。连接方式变了就清掉检测结果。
    pub fn save_proxy(&mut self, proxy: Proxy) -> Result<()> {
        let mut proxy = proxy.checked()?;
        if self.proxies.iter().any(|other| other.id != proxy.id && other.same_endpoint(&proxy)) {
            return Err(Error::invalid("已经有同样的代理了"));
        }
        if let Some(old) = self.proxies.iter_mut().find(|other| other.id == proxy.id) {
            if !old.same_connection(&proxy) {
                proxy.check = None;
            }
            *old = proxy;
        } else {
            if self.proxies.len() >= MAX_PROXIES {
                return Err(Error::invalid(format!("最多 {MAX_PROXIES} 个代理")));
            }
            proxy.id = new_id()?;
            self.used = true;
            proxy.created_at = chrono::Utc::now().timestamp_millis();
            self.proxies.push(proxy);
        }
        Ok(())
    }

    pub fn remove_proxies(&mut self, ids: &BTreeSet<String>) {
        self.proxies.retain(|proxy| !ids.contains(&proxy.id));
        self.tidy();
    }

    /// 按列表导入;`template` 给出类型、分组等共同的设置。
    pub fn import(&mut self, text: &str, template: &Proxy) -> Result<Imported> {
        let mut result = Imported::default();
        for (index, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let proxy = parse_line(line, template);
            if let Ok(proxy) = &proxy
                && self.proxies.iter().any(|other| other.same_endpoint(proxy))
            {
                result.duplicates += 1;
                continue;
            }
            match proxy.and_then(|proxy| self.save_proxy(proxy)) {
                Ok(()) => result.added += 1,
                Err(error) => result.errors.push((index + 1, error.to_string())),
            }
        }
        Ok(result)
    }

    pub fn save_group(&mut self, id: &str, name: &str, color: &str) -> Result<()> {
        let name = clean_name(name)?;
        let lower = name.to_lowercase();
        if self.groups.iter().any(|group| group.id != id && group.name.to_lowercase() == lower) {
            return Err(Error::invalid(format!("已经有叫“{name}”的代理组了")));
        }
        match self.groups.iter_mut().find(|group| group.id == id) {
            Some(group) => (group.name, group.color) = (name, color.to_owned()),
            None => self.groups.push(ProxyGroup {
                id: new_id()?,
                name,
                color: color.to_owned(),
                created_at: chrono::Utc::now().timestamp_millis(),
            }),
        }
        Ok(())
    }

    pub fn remove_group(&mut self, id: &str) {
        self.groups.retain(|group| group.id != id);
        self.tidy();
    }

    /// `None` 为改回用代理池。
    pub fn bind(&mut self, names: &[String], binding: Option<&Binding>) {
        for name in names {
            match binding {
                Some(binding) => self.accounts.insert(account_key(name), binding.clone()),
                None => self.accounts.remove(&account_key(name)),
            };
        }
        self.tidy();
    }

    /// 把代理平均分给这些账号,每个账号绑一个;已经绑了别的账号的代理后分。
    pub fn distribute(&mut self, names: &[String], proxy_ids: &[String]) -> Result<()> {
        let keys: Vec<String> = names.iter().map(|name| account_key(name)).collect();
        let mut load: HashMap<&str, usize> = proxy_ids.iter().map(|id| (id.as_str(), 0)).collect();
        for (key, binding) in &self.accounts {
            if let Binding::Bind { proxy_ids, .. } = binding
                && !keys.contains(key)
            {
                for id in proxy_ids {
                    if let Some(count) = load.get_mut(id.as_str()) {
                        *count += 1;
                    }
                }
            }
        }
        let mut picks = Vec::new();
        for key in keys {
            let id =
                proxy_ids.iter().min_by_key(|id| load[id.as_str()]).ok_or_else(|| Error::invalid("选至少一个代理"))?;
            *load.get_mut(id.as_str()).expect("上面建的表") += 1;
            picks.push((key, Binding::Bind { proxy_ids: vec![id.clone()], group_ids: Vec::new() }));
        }
        self.accounts.extend(picks);
        self.tidy();
        Ok(())
    }

    pub fn link_account_group(&mut self, account_group: &str, group_ids: Vec<String>) {
        self.account_groups.insert(account_group.to_owned(), group_ids);
        self.tidy();
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub added: usize,
    pub duplicates: usize,
    /// (行号, 原因);不带那一行的内容,里面可能有密码
    pub errors: Vec<(usize, String)>,
}

fn host_port(text: &str) -> Option<(&str, u16)> {
    let (host, port) = text.split_once(':')?;
    let valid = !host.is_empty() && !host.contains(|ch: char| ch == '@' || ch.is_whitespace());
    if valid && port.bytes().all(|byte| byte.is_ascii_digit()) { Some((host, port.parse().ok()?)) } else { None }
}

fn looks_like_host(host: &str) -> bool {
    host.contains('.') || host.eq_ignore_ascii_case("localhost")
}

fn parse_line(line: &str, template: &Proxy) -> Result<Proxy> {
    let mut proxy = template.clone();
    let mut text = line;
    if let Some((scheme, rest)) = line.split_once("://") {
        proxy.protocol = match scheme.to_lowercase().as_str() {
            "http" => Protocol::Http,
            "https" => Protocol::Https,
            "socks" | "socks5" | "socks5h" => Protocol::Socks5,
            _ => return Err(Error::invalid("协议只支持 http、https 和 socks5")),
        };
        text = rest.trim_end_matches('/');
    }
    let ((host, port), credentials) = if let Some((left, right)) = text.rsplit_once('@') {
        match (host_port(left), host_port(right)) {
            // 标准写法 user:pass@host:port 优先
            (left_host, Some(found)) if looks_like_host(found.0) || left_host.is_none() => (found, left),
            (Some(found), _) => (found, right),
            _ => return Err(Error::invalid("认不出主机和端口")),
        }
    } else if let Some(found) = host_port(text) {
        (found, "")
    } else {
        let mut parts = text.splitn(3, ':');
        let found = match (parts.next(), parts.next()) {
            (Some(host), Some(port)) if !host.is_empty() => port.parse().ok().map(|port| (host, port)),
            _ => None,
        };
        match (found, parts.next()) {
            (Some(found), Some(credentials)) if credentials.contains(':') => (found, credentials),
            _ => return Err(Error::invalid("格式不对，应该像 host:port 或 host:port:user:pass")),
        }
    };
    let (username, password) = credentials.split_once(':').unwrap_or((credentials, ""));
    proxy.host = host.to_owned();
    proxy.port = port;
    proxy.username = username.to_owned();
    proxy.password = password.to_owned();
    proxy.checked()
}

impl Store {
    pub fn proxies(&self) -> Result<Config> {
        self.shared_proxies().map(Arc::unwrap_or_clone)
    }

    /// 同 [`Self::proxies`],只看不改时用。存的没变就用上次解开的。
    pub fn shared_proxies(&self) -> Result<Arc<Config>> {
        let Some(sealed) = self.setting::<String>(SETTING)?.filter(|sealed| !sealed.is_empty()) else {
            return Ok(Arc::default());
        };
        if let Some((known, config)) = &*self.opened_proxies.borrow()
            && *known == sealed
        {
            return Ok(Arc::clone(config));
        }
        let value: serde_json::Value = serde_json::from_str(&self.vault.decrypt(&sealed, PURPOSE)?)?;
        if value.get("version").and_then(serde_json::Value::as_u64) != Some(u64::from(VERSION)) {
            return Err(Error::invalid("代理配置是很旧的格式，请先用新一点的网页版打开一次"));
        }
        let mut config: Config = serde_json::from_value(value)?;
        config.tidy();
        let config = Arc::new(config);
        *self.opened_proxies.borrow_mut() = Some((sealed, Arc::clone(&config)));
        Ok(config)
    }

    pub fn set_proxies(&self, config: &Config) -> Result<()> {
        let mut config = config.clone();
        config.tidy();
        let sealed = self.vault.encrypt(&serde_json::to_string(&config)?, PURPOSE)?;
        self.set_setting(SETTING, &sealed)?;
        *self.opened_proxies.borrow_mut() = Some((sealed, Arc::new(config)));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(lines: &str) -> Config {
        let mut config = Config::default();
        assert_eq!(config.import(lines, &Proxy::default()).unwrap().errors, []);
        config
    }

    #[test]
    fn import_accepts_every_common_format() {
        let config = with(
            "1.1.1.1:80\n1.1.1.2:81:u:p:w\nhttps://u:p@a.com:82/\nb.com:83@u:p\n# 注释\n\nuser:8080@c.com:84\nsocks5://u:p@a.com:82\nSOCKS5h://d.com:85:u:p",
        );
        let list: Vec<_> = config
            .proxies
            .iter()
            .map(|p| (p.protocol.name(), p.address(), p.username.as_str(), p.password.as_str()))
            .collect();
        assert_eq!(
            list,
            [
                ("http", "1.1.1.1:80".into(), "", ""),
                ("http", "1.1.1.2:81".into(), "u", "p:w"),
                ("https", "a.com:82".into(), "u", "p"),
                ("http", "b.com:83".into(), "u", "p"),
                ("http", "c.com:84".into(), "user", "8080"),
                ("socks5", "a.com:82".into(), "u", "p"),
                ("socks5", "d.com:85".into(), "u", "p"),
            ]
        );
        let mut config = config;
        let again = config.import("1.1.1.1:80\nsocks4://a.com:1\nsecret\n1.1.1.1:99999", &Proxy::default()).unwrap();
        assert_eq!((again.added, again.duplicates), (0, 1));
        assert_eq!(again.errors.iter().map(|e| e.0).collect::<Vec<_>>(), [2, 3, 4]);
        assert!(!format!("{again:?}").contains("secret"));
    }

    #[test]
    fn import_uses_the_default_protocol_for_bare_lines() {
        let mut config = Config::default();
        let template = Proxy { protocol: Protocol::Socks5, ..Proxy::default() };
        config.import("a.com:1:u:p\nhttp://b.com:2", &template).unwrap();
        let protocols: Vec<_> = config.proxies.iter().map(|proxy| proxy.protocol).collect();
        assert_eq!(protocols, [Protocol::Socks5, Protocol::Http]);
    }

    #[test]
    fn webshare_rotate_becomes_sticky_index() {
        let mut proxy = Proxy { kind: Kind::Rotating, username: "me-rotate".into(), ..Proxy::default() };
        assert!(!proxy.is_sticky());
        assert_eq!(proxy.endpoint(3).username, "me-rotate");
        proxy.pool_size = 10;
        assert!(proxy.is_sticky());
        assert_eq!(proxy.endpoint(3).username, "me-3");
    }

    #[test]
    fn bound_accounts_never_fall_back_to_direct() {
        let mut config = with("a.com:1\nb.com:2");
        let first = config.proxies[0].id.clone();
        let bind = Binding::Bind { proxy_ids: vec![first.clone()], group_ids: vec![] };
        config.bind(&["Alice".into()], Some(&bind));
        let ids = |found: Candidates<'_>| match found {
            Candidates::Proxies(list) => list.iter().map(|p| p.host.clone()).collect::<Vec<_>>(),
            _ => vec![],
        };
        assert_eq!(ids(config.candidates("alice", "")), ["a.com"]);
        assert_eq!(ids(config.candidates("bob", "")), ["b.com"], "绑给账号的代理不进公共池");
        config.proxies[0].enabled = false;
        assert!(config.candidates("alice", "") == Candidates::Refused(1));
        config.remove_proxies(&BTreeSet::from([first]));
        assert!(config.candidates("alice", "") == Candidates::Gone, "绑定的删光了不改用代理池");
        assert_eq!(ids(config.candidates("bob", "")), ["b.com"]);
        config.proxies[0].enabled = false;
        assert!(config.candidates("bob", "") == Candidates::PoolEmpty);
        config.go_direct();
        assert!(config.candidates("bob", "") == Candidates::PoolEmpty, "还有代理时不能改回直连");
        let rest = config.proxies[0].id.clone();
        config.remove_proxies(&BTreeSet::from([rest]));
        let store = Store::in_memory().unwrap();
        store.set_proxies(&config).unwrap();
        let mut config = store.proxies().unwrap();
        assert!(config.candidates("bob", "") == Candidates::PoolEmpty, "删光了也不直连,重启后也一样");
        assert!(config.candidates("alice", "") == Candidates::Gone);
        config.bind(&["alice".into()], Some(&Binding::Direct));
        assert!(config.candidates("alice", "") == Candidates::Direct);
        config.go_direct();
        assert!(config.candidates("bob", "") == Candidates::Direct);
        assert!(Config::default().candidates("bob", "") == Candidates::Direct, "从没添加过代理");
    }

    /// 指定的代理组空了、删了都拒绝,账户分组关联的也一样;重新选了才恢复。
    #[test]
    fn a_deleted_choice_is_refused_until_chosen_again() {
        let mut config = with("a.com:1\nb.com:2\nc.com:3");
        for name in ["美国", "日本"] {
            config.save_group("", name, "blue").unwrap();
        }
        let (us, jp) = (config.groups[0].id.clone(), config.groups[1].id.clone());
        config.proxies[0].group_ids = vec![us.clone()];
        config.proxies[1].group_ids = vec![jp.clone()];
        let groups = |ids: &[&String]| Binding::Bind {
            proxy_ids: vec![],
            group_ids: ids.iter().map(ToString::to_string).collect(),
        };
        config.bind(&["one".into()], Some(&groups(&[&us])));
        config.bind(&["both".into()], Some(&groups(&[&us, &jp])));
        config.link_account_group("g", vec![us.clone()]);

        let first = config.proxies[0].id.clone();
        let mut emptied = config.clone();
        emptied.remove_proxies(&BTreeSet::from([first]));
        let mut removed = config;
        removed.remove_group(&us);
        for config in [emptied, removed] {
            let store = Store::in_memory().unwrap();
            store.set_proxies(&config).unwrap();
            let mut config = store.proxies().unwrap();
            assert!(config.candidates("one", "") == Candidates::Gone);
            assert!(config.candidates("member", "g") == Candidates::Gone);
            assert!(matches!(config.candidates("both", ""), Candidates::Proxies(list) if list[0].host == "b.com"));
            assert!(matches!(config.candidates("other", ""), Candidates::Proxies(_)), "没指定过的照旧用代理池");
            config.bind(&["member".into()], Some(&Binding::Direct));
            assert!(config.candidates("member", "g") == Candidates::Direct);
            config.bind(&["one".into()], None);
            config.link_account_group("g", vec![jp.clone()]);
            assert!(matches!(config.candidates("one", ""), Candidates::Proxies(_)));
            assert!(matches!(config.candidates("x", "g"), Candidates::Proxies(list) if list[0].host == "b.com"));
            config.link_account_group("g", vec![]);
            assert!(config.chosen("x", "g").is_none(), "取消关联就用代理池");
        }
    }

    #[test]
    fn distribute_spreads_evenly() {
        let mut config = with("a.com:1\nb.com:2");
        let ids: Vec<String> = config.proxies.iter().map(|p| p.id.clone()).collect();
        let names: Vec<String> = ["a", "b", "c", "d"].map(String::from).into();
        config.distribute(&names, &ids).unwrap();
        for id in &ids {
            let count = config
                .accounts
                .values()
                .filter(|b| matches!(b, Binding::Bind { proxy_ids, .. } if proxy_ids.contains(id)))
                .count();
            assert_eq!(count, 2);
        }
    }

    #[test]
    fn config_survives_storage() {
        let store = Store::in_memory().unwrap();
        let mut config = with("socks5://a.com:1:u:p");
        config.save_group("", "美国", "blue").unwrap();
        config.proxies[0].group_ids = vec![config.groups[0].id.clone(), "gone".into()];
        config.link_account_group("g", vec![config.groups[0].id.clone()]);
        store.set_proxies(&config).unwrap();
        let back = store.proxies().unwrap();
        assert_eq!(back.proxies[0].group_ids.len(), 1);
        assert_eq!(back.proxies[0].protocol, Protocol::Socks5);
        assert!(matches!(back.candidates("x", "g"), Candidates::Proxies(list) if list.len() == 1));
    }

    use proptest::prelude::*;

    /// 随机的一步操作:(做什么, 代理, 代理组, 账号)
    type Step = (u8, usize, usize, usize);

    fn walk(config: &mut Config, (what, proxy, group, account): Step) {
        let names = ["alice", "bob", "carol"];
        let name = vec![names[account].to_owned()];
        let proxy_id = config.proxies.get(proxy).map(|one| one.id.clone());
        let group_id = config.groups.get(group).map(|one| one.id.clone());
        let bind = |proxy: Option<String>, group: Option<String>| Binding::Bind {
            proxy_ids: proxy.into_iter().collect(),
            group_ids: group.into_iter().collect(),
        };
        match what {
            0 | 1 => {
                let line = format!("10.0.0.{proxy}:80");
                let template = Proxy { group_ids: group_id.into_iter().collect(), ..Proxy::default() };
                config.import(&line, &template).unwrap();
            }
            2 => config.remove_proxies(&proxy_id.into_iter().collect()),
            3 => drop(config.save_group("", &format!("组{group}"), "")),
            4 => config.remove_group(&group_id.unwrap_or_default()),
            5 => config.bind(&name, Some(&bind(proxy_id, None))),
            6 => config.bind(&name, Some(&bind(None, group_id))),
            7 => config.bind(&name, Some(&Binding::Direct)),
            8 => config.bind(&name, None),
            9 => config.link_account_group("g", group_id.into_iter().collect()),
            10 => {
                if let Some(one) = config.proxies.get_mut(proxy) {
                    one.enabled = !one.enabled;
                }
            }
            _ => drop(config.distribute(&name, &proxy_id.into_iter().collect::<Vec<_>>())),
        }
    }

    proptest! {
        /// 加过代理以后,除非用户自己选了直连,哪个账号都不会直连;
        /// 指定过代理的账号,代理删光了也不会改用别的(40e170f、3f58e63)。
        #[test]
        fn nobody_goes_direct_by_accident(
            steps in prop::collection::vec((0..12_u8, 0..4_usize, 0..3_usize, 0..3_usize), 0..40),
        ) {
            let mut config = Config::default();
            let mut used = false;
            for step in steps {
                walk(&mut config, step);
                used |= !config.proxies.is_empty();
                prop_assert_eq!(config.used(), used);
                for (name, group) in [("alice", ""), ("bob", "g"), ("carol", "")] {
                    let binding = config.accounts.get(name);
                    let linked = config.account_groups.contains_key(group);
                    match config.candidates(name, group) {
                        Candidates::Direct => prop_assert!(!used || binding == Some(&Binding::Direct)),
                        Candidates::Proxies(list) => {
                            prop_assert!(!list.is_empty() && list.iter().all(|one| one.enabled));
                            prop_assert!(binding != Some(&Binding::Direct));
                            if let Some(Binding::Bind { proxy_ids, group_ids }) = binding {
                                let allowed = |one: &&Proxy| {
                                    proxy_ids.contains(&one.id)
                                        || one.group_ids.iter().any(|id| {
                                            group_ids.contains(id)
                                                || config.account_groups.get(group).is_some_and(|all| all.contains(id))
                                        })
                                };
                                prop_assert!(list.iter().all(allowed), "用了没指定的代理");
                            } else if !linked {
                                // 别的账号单独绑的代理不在公共池里
                                let pinned = config.pinned();
                                prop_assert!(list.iter().all(|one| !pinned.contains(one.id.as_str())));
                            }
                        }
                        Candidates::PoolEmpty => prop_assert!(used && binding.is_none() && !linked),
                        Candidates::Gone | Candidates::Refused(_) => prop_assert!(binding.is_some() || linked),
                    }
                }
            }
        }

        /// 平均分:每个代理分到的账号数最多差一个。
        #[test]
        fn sharing_out_is_even(accounts in 1..40_usize, count in 1..12_usize) {
            let lines: Vec<String> = (0..count).map(|at| format!("10.0.0.{at}:80")).collect();
            let mut config = with(&lines.join("\n"));
            let ids: Vec<String> = config.proxies.iter().map(|one| one.id.clone()).collect();
            let names: Vec<String> = (0..accounts).map(|at| format!("user{at}")).collect();
            config.distribute(&names, &ids).unwrap();
            let load = |id: &String| {
                let bound = config.accounts.values();
                bound.filter(|one| matches!(one, Binding::Bind { proxy_ids, .. } if proxy_ids.contains(id))).count()
            };
            let loads: Vec<usize> = ids.iter().map(load).collect();
            prop_assert_eq!(loads.iter().sum::<usize>(), accounts);
            prop_assert!(loads.iter().max().unwrap() - loads.iter().min().unwrap() <= 1);
        }

        /// 存了再读,一模一样。
        #[test]
        fn a_line_keeps_its_parts(host in "[a-z]{1,8}\\.com", port in 1..=u16::MAX, user in "[a-z0-9-]{1,8}", word in "[a-zA-Z0-9]{1,8}") {
            for line in [format!("{host}:{port}:{user}:{word}"), format!("http://{user}:{word}@{host}:{port}")] {
                let one = with(&line).proxies.remove(0);
                prop_assert_eq!((&one.host, one.port, &one.username, &one.password), (&host, port, &user, &word));
            }
        }
    }

    /// 记住的代理配置不会过时:别处改了、读不出来了都看得到。
    #[test]
    fn opened_proxies_are_never_stale() {
        let store = Store::in_memory().unwrap();
        store.set_proxies(&with("1.1.1.1:80")).unwrap();
        let first = store.shared_proxies().unwrap();
        assert!(Arc::ptr_eq(&first, &store.shared_proxies().unwrap()), "没变就不用再解一次");
        store.set_proxies(&with("2.2.2.2:80")).unwrap();
        assert_eq!(store.shared_proxies().unwrap().proxies[0].host, "2.2.2.2");
        // 刚存时记住的,和重新解开的是一回事
        let text = |config: &Config| serde_json::to_string(config).unwrap();
        let mut config = with("3.3.3.3:80\n4.4.4.4:80");
        let id = config.proxies[0].id.clone();
        config.distribute(&["a".to_owned(), "b".to_owned()], &[id, "没有".to_owned()]).unwrap();
        store.set_proxies(&config).unwrap();
        let kept = text(&store.shared_proxies().unwrap());
        *store.opened_proxies.borrow_mut() = None;
        assert_eq!(kept, text(&store.shared_proxies().unwrap()));
        store.set_setting(SETTING, &"v1.坏的").unwrap();
        assert!(store.shared_proxies().is_err() && store.proxies().is_err());
        store.set_setting(SETTING, &"").unwrap();
        assert!(store.shared_proxies().unwrap().proxies.is_empty());
    }
}
