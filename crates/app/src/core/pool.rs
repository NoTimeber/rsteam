//! 给账号挑代理,和按代理限制登录速度。分配只记在内存里,重启后重新分。

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use steam::transport::{self, Scheme};
use store::account_key;
use store::proxies::{Candidates, CheckStatus, Config, Protocol, Proxy};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep};

const WINDOW: Duration = Duration::from_secs(60);
/// 排队时最多隔这么久重看一次限制(设置可能改了)
const RECHECK: Duration = Duration::from_secs(5);

/// 账号用着的代理和编号;不按账号固定 IP 的编号为 0。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Slot {
    pub proxy_id: String,
    pub index: u32,
}

/// 要代理能做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Need {
    /// 连 CM 服务器登录
    Login,
    /// 打开 Steam 网页
    Web,
}

/// 网页通的结果管这么久,免得每次操作都要先试
const WEB_FRESH: Duration = Duration::from_secs(30);
const FRESH: Duration = Duration::from_secs(10);
/// 换掉的代理这么久之内不再分给别的账号
const BAD_FOR: Duration = Duration::from_secs(600);
/// 换的时候最多试几个,每次同时试几个
const TRIES: usize = 8;
const TRIES_AT_ONCE: usize = 4;

/// 什么时候开始试的、通不通。
type Tested = Arc<tokio::sync::Mutex<Option<(Instant, bool)>>>;

/// 最近试过的代理。同一个代理同时只试一次,一起用它的账号共用结果。
#[derive(Default)]
struct Health {
    tested: Mutex<HashMap<(transport::Proxy, Need), Tested>>,
}

impl Health {
    /// `since` 之后试过就用那次的结果。
    async fn works<F: Future<Output = bool>>(
        &self,
        proxy: transport::Proxy,
        need: Need,
        since: Option<Instant>,
        test: impl Fn(transport::Proxy, Need) -> F,
    ) -> bool {
        let tested = {
            let mut all = self.tested.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(all.entry((proxy.clone(), need)).or_default())
        };
        let mut last = tested.lock().await;
        if let Some((at, works)) = *last {
            let fresh = if works && need == Need::Web { WEB_FRESH } else { FRESH };
            if since.map_or(at.elapsed() < fresh, |since| at >= since) {
                return works;
            }
        }
        let at = Instant::now();
        let works = test(proxy, need).await;
        *last = Some((at, works));
        works
    }
}

type Window = Arc<tokio::sync::Mutex<VecDeque<Instant>>>;

#[derive(Default)]
pub struct Pool {
    slots: Mutex<HashMap<String, Slot>>,
    windows: Mutex<HashMap<String, Window>>,
    health: Arc<Health>,
    /// 不通、已经换掉的,和换掉的时间
    bad: Mutex<HashMap<transport::Proxy, Instant>>,
}

pub fn endpoint(proxy: &Proxy, index: u32) -> transport::Proxy {
    let endpoint = proxy.endpoint(index);
    transport::Proxy {
        scheme: match endpoint.protocol {
            Protocol::Http => Scheme::Http,
            Protocol::Https => Scheme::Https,
            Protocol::Socks5 => Scheme::Socks5,
        },
        host: endpoint.host,
        port: endpoint.port,
        username: endpoint.username,
        password: endpoint.password,
    }
}

pub fn random(below: usize) -> usize {
    let mut bytes = [0; 8];
    // 只用来分散负载,失败时总挑第一个也行
    let _ = getrandom::fill(&mut bytes);
    (u64::from_le_bytes(bytes) % below.max(1) as u64) as usize
}

fn still_valid(slot: &Slot, usable: &[&Proxy]) -> bool {
    usable.iter().any(|proxy| {
        proxy.id == slot.proxy_id
            && if proxy.is_sticky() { (1..=proxy.pool_size).contains(&slot.index) } else { slot.index == 0 }
    })
}

/// 健康或没测过的优先,`avoid` 的(代理和编号)没别的可选才用;按「账号数 / IP 数」挑最空的,固定 IP 的再挑用的人最少的编号。
fn pick(others: &[&Slot], usable: &[&Proxy], avoid: impl Fn(&Proxy, u32) -> bool) -> Slot {
    let healthy = |proxy: &&&Proxy| {
        proxy.check.as_ref().is_none_or(|check| check.status == CheckStatus::Healthy)
            && (proxy.is_sticky() || !avoid(proxy, 0))
    };
    let good: Vec<&Proxy> = usable.iter().filter(healthy).copied().collect();
    let candidates = if good.is_empty() { usable } else { &good };
    let load = |proxy: &Proxy| {
        let used = others.iter().filter(|slot| slot.proxy_id == proxy.id).count();
        used as f64 / if proxy.is_sticky() { f64::from(proxy.pool_size) } else { 1.0 }
    };
    let least = candidates.iter().map(|proxy| load(proxy)).fold(f64::INFINITY, f64::min);
    let lightest: Vec<&Proxy> = candidates.iter().copied().filter(|proxy| load(proxy) <= least).collect();
    let proxy = lightest[random(lightest.len())];
    let index = if proxy.is_sticky() {
        let mut users: HashMap<u32, usize> = HashMap::new();
        for slot in others.iter().filter(|slot| slot.proxy_id == proxy.id) {
            *users.entry(slot.index).or_default() += 1;
        }
        let start = random(proxy.pool_size as usize) as u32;
        (0..proxy.pool_size)
            .map(|step| (start + step) % proxy.pool_size + 1)
            .min_by_key(|index| (avoid(proxy, *index), users.get(index).copied().unwrap_or(0)))
            .unwrap_or(1)
    } else {
        0
    };
    Slot { proxy_id: proxy.id.clone(), index }
}

impl Pool {
    /// 这个账号用哪个代理;None 为直连。指定的代理全停用或删光、或添加过代理但代理池空了时报错,不退回直连。
    pub fn resolve(&self, config: &Config, account: &str, group: &str) -> Result<Option<(Proxy, Slot)>, String> {
        let usable = match config.candidates(account, group) {
            Candidates::Direct => return Ok(None),
            Candidates::Refused(count) => {
                return Err(format!("绑定的 {count} 个代理都已停用，请到代理管理启用，或改这个账号的代理设置"));
            }
            Candidates::Gone => {
                return Err("指定的代理已删除，或代理组里没有代理了，不会改用别的代理。请到账户管理重新选代理，\
                            或改成自动、直连"
                    .to_owned());
            }
            Candidates::PoolEmpty => {
                return Err("代理池里没有能用的代理，为免暴露真实 IP 不直连。请到代理管理添加或启用代理，\
                            或把这个账号的代理设置改成直连"
                    .to_owned());
            }
            Candidates::Proxies(usable) => usable,
        };
        let key = account_key(account);
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let slot = match slots.get(&key) {
            Some(slot) if still_valid(slot, &usable) => slot.clone(),
            _ => {
                let others: Vec<&Slot> = slots.iter().filter(|(other, _)| **other != key).map(|(_, s)| s).collect();
                let slot = pick(&others, &usable, |proxy, index| self.is_bad(proxy, index));
                slots.insert(key, slot.clone());
                slot
            }
        };
        let proxy = usable.into_iter().find(|proxy| proxy.id == slot.proxy_id).expect("从可用的里挑的");
        Ok(Some((proxy.clone(), slot)))
    }

    fn is_bad(&self, proxy: &Proxy, index: u32) -> bool {
        let bad = self.bad.lock().unwrap_or_else(PoisonError::into_inner);
        bad.get(&endpoint(proxy, index)).is_some_and(|at| at.elapsed() < BAD_FOR)
    }

    /// 可以换过去的,按先后顺序。固定 IP 的先换同一个代理的另一个 IP。
    fn spares(&self, key: &str, current: &Slot, usable: &[&Proxy]) -> Vec<(Proxy, Slot)> {
        let slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        let others: Vec<&Slot> = slots.iter().filter(|(other, _)| *other != key).map(|(_, slot)| slot).collect();
        let avoid = |proxy: &Proxy, index: u32| {
            (proxy.id == current.proxy_id && index == current.index) || self.is_bad(proxy, index)
        };
        let (same, mut rest): (Vec<&Proxy>, Vec<&Proxy>) =
            usable.iter().copied().partition(|proxy| proxy.id == current.proxy_id);
        let mut spares = Vec::new();
        if let [proxy] = same[..]
            && proxy.is_sticky()
        {
            let slot = pick(&others, &same, avoid);
            if slot != *current {
                spares.push((proxy.clone(), slot));
            }
        }
        while spares.len() < TRIES && !rest.is_empty() {
            let slot = pick(&others, &rest, avoid);
            let at = rest.iter().position(|proxy| proxy.id == slot.proxy_id).expect("从这里挑的");
            spares.push((rest.swap_remove(at).clone(), slot));
        }
        spares
    }

    /// 账号用着的代理连不上 Steam、而它能用的另一个代理连得上时换过去,返回原来的和新的。
    /// 都连不上多半是 Steam 或本机网络的问题,不换。要先 [`Self::resolve`] 过。
    pub async fn replace<F: Future<Output = bool> + Send + 'static>(
        &self,
        config: &Config,
        account: &str,
        group: &str,
        need: Need,
        test: impl Fn(transport::Proxy, Need) -> F + Clone + Send + Sync + 'static,
    ) -> Option<(Proxy, Proxy)> {
        let Candidates::Proxies(usable) = config.candidates(account, group) else { return None };
        let key = account_key(account);
        let current = self.slot(&key)?;
        let old = usable.iter().find(|proxy| proxy.id == current.proxy_id).copied()?;
        let spares = self.spares(&key, &current, &usable);
        let old_end = endpoint(old, current.index);
        if spares.is_empty() || self.health.works(old_end.clone(), need, None, &test).await {
            return None;
        }
        // 同时再试一次原来的:刚才可能只是网络断了一下
        let again = {
            let (health, test, proxy, since) =
                (Arc::clone(&self.health), test.clone(), old_end.clone(), Some(Instant::now()));
            async move { health.works(proxy, need, since, test).await }
        };
        let search = async {
            for batch in spares.chunks(TRIES_AT_ONCE) {
                let mut tests = JoinSet::new();
                for (proxy, slot) in batch.iter().cloned() {
                    let (health, test) = (Arc::clone(&self.health), test.clone());
                    tests.spawn(async move {
                        let end = endpoint(&proxy, slot.index);
                        let works = health.works(end.clone(), Need::Login, None, &test).await
                            && health.works(end, Need::Web, None, &test).await;
                        works.then_some((proxy, slot))
                    });
                }
                while let Some(result) = tests.join_next().await {
                    if let Ok(Some(found)) = result {
                        return Some(found);
                    }
                }
            }
            None
        };
        let (recovered, found) = tokio::join!(again, search);
        let (new, slot) = found.filter(|_| !recovered)?;
        self.bad.lock().unwrap_or_else(PoisonError::into_inner).insert(old_end, Instant::now());
        let mut slots = self.slots.lock().unwrap_or_else(PoisonError::into_inner);
        // 试的时候这个账号可能已经在别处换过了
        if slots.get(&key) != Some(&current) {
            return None;
        }
        slots.insert(key, slot);
        Some((old.clone(), new))
    }

    pub fn slot(&self, key: &str) -> Option<Slot> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner).get(key).cloned()
    }

    pub fn slots(&self) -> HashMap<String, Slot> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// 等到这个代理能再开始一次登录。`limit` 现取现用,0 不限;要等时先调一次 `waiting`。
    pub async fn login_turn(&self, proxy_id: &str, limit: impl Fn() -> u32, waiting: impl FnOnce()) {
        let window = {
            let mut windows = self.windows.lock().unwrap_or_else(PoisonError::into_inner);
            Arc::clone(windows.entry(proxy_id.to_owned()).or_default())
        };
        let mut waiting = Some(waiting);
        // tokio 的锁按先来后到放行,拿着它等就是排队
        let mut starts = match window.try_lock() {
            Ok(starts) => starts,
            Err(_) => {
                waiting.take().expect("还没用过")();
                window.lock().await
            }
        };
        loop {
            let now = Instant::now();
            while starts.front().is_some_and(|at| *at + WINDOW <= now) {
                starts.pop_front();
            }
            let limit = limit() as usize;
            if limit == 0 || starts.len() < limit {
                starts.push_back(now);
                return;
            }
            if let Some(waiting) = waiting.take() {
                waiting();
            }
            let free = starts[starts.len() - limit] + WINDOW;
            sleep((free - now).min(RECHECK)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use store::proxies::{Binding, Kind};

    use super::*;

    fn config(count: usize) -> Config {
        let mut config = Config::default();
        for index in 0..count {
            let proxy = Proxy { host: format!("p{index}.com"), port: 80, ..Proxy::default() };
            config.save_proxy(proxy).unwrap();
        }
        config
    }

    #[test]
    fn accounts_spread_out_and_keep_their_proxy() {
        let config = config(3);
        let pool = Pool::default();
        let mut used = Vec::new();
        for name in ["a", "b", "c"] {
            let (proxy, slot) = pool.resolve(&config, name, "").unwrap().unwrap();
            assert_eq!(pool.resolve(&config, name, "").unwrap().unwrap().1, slot);
            assert!(!used.contains(&proxy.id));
            used.push(proxy.id);
        }
        assert!(pool.resolve(&Config::default(), "a", "").unwrap().is_none());
    }

    #[test]
    fn sticky_indexes_do_not_repeat_and_disabled_binding_refuses() {
        let mut config = Config::default();
        let sticky = Proxy {
            host: "p.com".into(),
            port: 80,
            username: "u-rotate".into(),
            kind: Kind::Rotating,
            pool_size: 4,
            ..Proxy::default()
        };
        config.save_proxy(sticky).unwrap();
        let pool = Pool::default();
        let mut seen: Vec<u32> =
            ["a", "b", "c", "d"].iter().map(|n| pool.resolve(&config, n, "").unwrap().unwrap().1.index).collect();
        seen.sort_unstable();
        assert_eq!(seen, [1, 2, 3, 4]);
        let id = config.proxies[0].id.clone();
        config.bind(&["a".into()], Some(&Binding::Bind { proxy_ids: vec![id], group_ids: vec![] }));
        config.proxies[0].enabled = false;
        assert!(pool.resolve(&config, "a", "").is_err());
        assert!(pool.resolve(&config, "b", "").err().unwrap().contains("不直连"));
    }

    /// 假的测试:主机在 `dead` 里的不通。
    fn dead(hosts: &[&str]) -> impl Fn(transport::Proxy, Need) -> std::future::Ready<bool> + Clone + use<> {
        let hosts: Vec<String> = hosts.iter().map(ToString::to_string).collect();
        move |proxy, _| std::future::ready(!hosts.contains(&proxy.host))
    }

    fn bind(config: &mut Config, account: &str, proxies: &[usize]) {
        let proxy_ids = proxies.iter().map(|index| config.proxies[*index].id.clone()).collect();
        config.bind(&[account.to_owned()], Some(&Binding::Bind { proxy_ids, group_ids: vec![] }));
    }

    #[tokio::test]
    async fn a_dead_proxy_is_replaced_within_the_binding() {
        let mut config = config(4);
        bind(&mut config, "a", &[0, 1]);
        let pool = Pool::default();
        let host = |pool: &Pool, name| pool.resolve(&config, name, "").unwrap().unwrap().0.host;
        let first = host(&pool, "a");
        let second = if first == "p0.com" { "p1.com" } else { "p0.com" };
        assert!(pool.replace(&config, "a", "", Need::Login, dead(&[])).await.is_none(), "代理没问题就不换");

        let pool = Pool { slots: Mutex::new(pool.slots()), ..Pool::default() };
        let (old, new) = pool.replace(&config, "a", "", Need::Login, dead(&[&first])).await.unwrap();
        assert_eq!((old.host.as_str(), new.host.as_str()), (first.as_str(), second));
        assert_eq!(host(&pool, "a"), second);
        // 绑定的都不通:不借用代理池的
        let pool = Pool { slots: Mutex::new(pool.slots()), ..Pool::default() };
        assert!(pool.replace(&config, "a", "", Need::Web, dead(&["p0.com", "p1.com"])).await.is_none());
        assert_eq!(host(&pool, "a"), second);
    }

    #[tokio::test]
    async fn nothing_changes_when_steam_itself_is_down() {
        let config = config(3);
        let pool = Pool::default();
        let before = pool.resolve(&config, "a", "").unwrap().unwrap().1;
        assert!(pool.replace(&config, "a", "", Need::Login, |_, _| std::future::ready(false)).await.is_none());
        assert_eq!(pool.slot("a"), Some(before));
        assert!(pool.bad.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_network_blip_does_not_change_the_proxy() {
        let config = config(2);
        let pool = Pool::default();
        let first = pool.resolve(&config, "a", "").unwrap().unwrap().0.host;
        let failed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let test = move |proxy: transport::Proxy, _| {
            let blip = proxy.host == first && !failed.swap(true, std::sync::atomic::Ordering::Relaxed);
            std::future::ready(!blip)
        };
        assert!(pool.replace(&config, "a", "", Need::Web, test).await.is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn replaced_proxies_are_avoided_for_a_while() {
        let config = config(2);
        let pool = Pool::default();
        let first = pool.resolve(&config, "a", "").unwrap().unwrap().0.host;
        pool.replace(&config, "a", "", Need::Login, dead(&[&first])).await.unwrap();
        // 另一个代理已经有人用,但还是不分坏的
        assert_ne!(pool.resolve(&config, "b", "").unwrap().unwrap().0.host, first);
        sleep(BAD_FOR).await;
        assert_eq!(pool.resolve(&config, "c", "").unwrap().unwrap().0.host, first);
    }

    #[tokio::test]
    async fn sticky_proxies_change_to_another_ip() {
        let mut config = Config::default();
        let sticky =
            Proxy { host: "p{n}.com".into(), port: 80, kind: Kind::Rotating, pool_size: 2, ..Proxy::default() };
        config.save_proxy(sticky).unwrap();
        let pool = Pool::default();
        let slot = pool.resolve(&config, "a", "").unwrap().unwrap().1;
        let gone = format!("p{}.com", slot.index);
        pool.replace(&config, "a", "", Need::Login, dead(&[&gone])).await.unwrap();
        assert_eq!(pool.slot("a").unwrap().index, 3 - slot.index);
    }

    #[tokio::test(start_paused = true)]
    async fn logins_wait_for_the_window() {
        let pool = Pool::default();
        let started = Instant::now();
        let mut queued = 0;
        for _ in 0..5 {
            pool.login_turn("p", || 2, || queued += 1).await;
        }
        assert_eq!(started.elapsed().as_secs(), 120);
        assert_eq!(queued, 2);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        /// 随便几个账号什么时候来登录:任何一分钟里,一个代理开始的登录都不超过限制(9b87fc9)。
        #[test]
        fn no_minute_has_too_many_logins(limit in 1..5_u32, arrivals in proptest::collection::vec(0..200_u64, 1..25)) {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
            let mut starts = runtime.block_on(async {
                let (pool, begin) = (Arc::new(Pool::default()), Instant::now());
                let login = |at: u64| {
                    let pool = Arc::clone(&pool);
                    async move {
                        sleep(Duration::from_secs(at)).await;
                        pool.login_turn("p", || limit, || {}).await;
                        begin.elapsed()
                    }
                };
                arrivals.iter().map(|at| login(*at)).collect::<JoinSet<_>>().join_all().await
            });
            starts.sort_unstable();
            for pair in starts.windows(limit as usize + 1) {
                proptest::prop_assert!(pair[limit as usize] - pair[0] >= WINDOW, "{starts:?}");
            }
        }

        /// 换代理只会换到这个账号本来就能用的,也不会换成停用的。
        #[test]
        fn replacing_stays_within_the_choice(count in 2..7_usize, mask in 1..64_u8, off in 0..64_u8) {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
            runtime.block_on(async {
                let mut config = config(count);
                let bound: Vec<usize> = (0..count).filter(|at| mask & (1 << at) != 0).collect();
                bind(&mut config, "a", &bound);
                for at in (0..count).filter(|at| off & (1 << at) != 0) {
                    config.proxies[at].enabled = false;
                }
                let pool = Pool::default();
                let Ok(Some((first, _))) = pool.resolve(&config, "a", "") else { return };
                let replaced = pool.replace(&config, "a", "", Need::Login, dead(&[&first.host])).await;
                let (now, _) = pool.resolve(&config, "a", "").unwrap().unwrap();
                let at = config.proxies.iter().position(|one| one.id == now.id).unwrap();
                assert!(now.enabled && (bound.is_empty() || bound.contains(&at)));
                assert_eq!(replaced.is_some(), now.host != first.host);
            });
        }
    }
}
