//! 连接 Steam CM 服务器。目录服务连不上时(国内常见)改用内置的几台。

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use steam_vent::connection::UnAuthenticatedConnection;
use steam_vent::{ConnectionError, ServerDiscoveryError, ServerList};
use tokio::sync::Mutex;
use tokio::time::{Instant, sleep, timeout};

use crate::transport::{ConnectError, Link, Proxy, connect};

const DISCOVER_TIMEOUT: Duration = Duration::from_secs(8);
const LOGON_TIMEOUT: Duration = Duration::from_secs(45);
/// 备用服务器,2026-12-28 从 Steam 自己的列表里挑的,每个机房一台。
/// Node 版用的 cm0.steampowered.com 证书已经对不上了。
const FALLBACK_WS: [&str; 5] = [
    "cmp1-tyo3.steamserver.net:443",
    "cmp1-lax1.steamserver.net:443",
    "cmp1-sgp1.steamserver.net:443",
    "cmp1-fra1.steamserver.net:443",
    "cmp1-iad1.steamserver.net:443",
];

#[derive(Debug, thiserror::Error)]
pub enum CmError {
    #[error("服务器列表无效：{0}")]
    ServerList(#[from] ServerDiscoveryError),
    #[error("连接 Steam 失败：{0}")]
    Connection(#[from] ConnectionError),
    #[error("{0}")]
    Connect(#[from] ConnectError),
    #[error("连接 Steam 超时")]
    Timeout,
}

/// 匿名连接检测的结果。
#[derive(Debug, Clone)]
pub struct Probe {
    /// 目录服务连不上,用的是备用服务器
    pub used_fallback: bool,
    /// Steam 看到的国家/地区代码
    pub country: String,
    pub elapsed: Duration,
}

fn fallback_list() -> Result<ServerList, CmError> {
    // 只走 WebSocket;ServerList 要求 TCP 列表不为空,这个地址不会被用到
    let unused_tcp = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    Ok(ServerList::new(vec![unused_tcp], FALLBACK_WS.map(str::to_owned).to_vec())?)
}

/// 取服务器列表;第二个值表示是否用了备用服务器。
pub async fn server_list() -> Result<(ServerList, bool), CmError> {
    match timeout(DISCOVER_TIMEOUT, ServerList::discover()).await {
        Ok(Ok(list)) => Ok((list, false)),
        _ => Ok((fallback_list()?, true)),
    }
}

/// 用匿名身份登录一次,检查本机能不能连上 Steam。不涉及任何账号。
pub async fn probe_anonymous() -> Result<Probe, CmError> {
    let started = Instant::now();
    let (servers, used_fallback) = server_list().await?;
    let login = async {
        let (connection, link) = connect_any(&addresses(&servers, used_fallback), None).await?;
        Ok::<_, CmError>((connection.anonymous().await?, link))
    };
    let (connection, _link) = timeout(LOGON_TIMEOUT, login).await.map_err(|_| CmError::Timeout)??;
    Ok(Probe { used_fallback, country: connection.ip_country_code().unwrap_or_default(), elapsed: started.elapsed() })
}

/// 查到的列表用多久
const LIST_TTL: Duration = Duration::from_secs(3600);
/// 没查到就在后台重查,间隔翻倍
const RETRY_FIRST: Duration = Duration::from_secs(5);
const RETRY_MAX: Duration = Duration::from_secs(300);

/// 记住的服务器列表。
struct Cached {
    list: ServerList,
    is_fallback: bool,
    refresh_at: Instant,
    /// 后台正在重查
    refreshing: bool,
}

impl Cached {
    fn found(list: ServerList) -> Self {
        Self { list, is_fallback: false, refresh_at: Instant::now() + LIST_TTL, refreshing: false }
    }
}

type Cache = Mutex<Option<Cached>>;

/// 取要连的 CM 服务器(`host:port`),按顺序试,每次从下一台开始。用备用服务器时给全部,平时只给一台。
///
/// 只有第一次会等目录服务,最多 8 秒,同时来的都等这一次,不要算进登录时限。
pub async fn pick_servers() -> Result<Vec<String>, CmError> {
    static CACHE: Cache = Mutex::const_new(None);
    pick_from(&CACHE, ServerList::discover).await
}

/// 先用手上的列表(旧的或备用的),重查放在后台。
async fn pick_from<F>(
    cache: &'static Cache,
    discover: impl Fn() -> F + Send + Sync + 'static,
) -> Result<Vec<String>, CmError>
where
    F: Future<Output = Result<ServerList, ServerDiscoveryError>> + Send + 'static,
{
    let mut slot = cache.lock().await;
    let cached = match &mut *slot {
        Some(cached) => {
            if !cached.refreshing && Instant::now() >= cached.refresh_at {
                cached.refreshing = true;
                tokio::spawn(refresh(cache, discover, Duration::ZERO));
            }
            cached
        }
        None => match timeout(DISCOVER_TIMEOUT, discover()).await {
            Ok(Ok(list)) => slot.insert(Cached::found(list)),
            _ => {
                let list = fallback_list()?;
                tokio::spawn(refresh(cache, discover, RETRY_FIRST));
                slot.insert(Cached { list, is_fallback: true, refresh_at: Instant::now(), refreshing: true })
            }
        },
    };
    Ok(addresses(&cached.list, cached.is_fallback))
}

/// 一直查到有结果为止,查到了换上新列表。
async fn refresh<F>(cache: &'static Cache, discover: impl Fn() -> F, mut wait: Duration)
where
    F: Future<Output = Result<ServerList, ServerDiscoveryError>>,
{
    loop {
        sleep(wait).await;
        if let Ok(Ok(list)) = timeout(DISCOVER_TIMEOUT, discover()).await {
            *cache.lock().await = Some(Cached::found(list));
            return;
        }
        wait = (wait * 2).clamp(RETRY_FIRST, RETRY_MAX);
    }
}

fn addresses(list: &ServerList, is_fallback: bool) -> Vec<String> {
    if !is_fallback {
        return vec![address_of(list)];
    }
    let all = FALLBACK_WS.map(|_| address_of(list)).to_vec();
    // 正好转了一圈,多走一步,下次才从下一台开始
    list.pick_ws();
    all
}

/// 按顺序连,连不上就试下一台。代理的问题换服务器没用,直接返回。
pub(crate) async fn connect_any(
    servers: &[String],
    proxy: Option<&Proxy>,
) -> Result<(UnAuthenticatedConnection, Link), ConnectError> {
    let mut last = ConnectError::Timeout;
    for server in servers {
        match connect(server, proxy).await {
            Err(error @ ConnectError::Steam(_)) => last = error,
            Err(error @ ConnectError::Timeout) if proxy.is_none() => last = error,
            other => return other,
        }
    }
    Err(last)
}

fn address_of(list: &ServerList) -> String {
    let url = list.pick_ws();
    url.trim_start_matches("wss://").trim_end_matches("/cmsocket/").to_owned()
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    use super::*;

    fn one(address: &str) -> ServerList {
        ServerList::new(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))], vec![address.to_owned()]).unwrap()
    }

    fn cache() -> &'static Cache {
        Box::leak(Box::default())
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_directory_holds_the_batch_up_once() {
        let (cache, asked, started) = (cache(), Arc::new(AtomicU32::new(0)), Instant::now());
        // 前两次没回应,第三次才有结果
        let pick = async |delay| {
            sleep(delay).await;
            let asked = Arc::clone(&asked);
            let discover = move || {
                let nth = asked.fetch_add(1, Relaxed);
                async move {
                    if nth < 2 {
                        sleep(DISCOVER_TIMEOUT * 9).await;
                    }
                    Ok(one("found:443"))
                }
            };
            pick_from(cache, discover).await.unwrap()
        };
        let batch = (0..10).map(|index| pick(Duration::from_millis(500) * index));
        let picked = futures_util::future::join_all(batch).await;
        assert_eq!((asked.load(Relaxed), started.elapsed().as_secs()), (1, 8));
        for (index, servers) in picked.iter().enumerate() {
            // 每个账号从不同的一台开始,五台都在
            assert_eq!(servers[0], FALLBACK_WS[index % FALLBACK_WS.len()]);
            assert!(FALLBACK_WS.iter().all(|address| servers.iter().any(|server| server == address)));
        }

        // 5 秒后重查又等了 8 秒,再过 10 秒查到;期间来的不用等
        let before = Instant::now();
        assert_eq!(pick(Duration::from_secs(10)).await.len(), FALLBACK_WS.len());
        assert_eq!(before.elapsed().as_secs(), 10);
        assert_eq!(pick(Duration::from_secs(14)).await, ["found:443"]);
        assert_eq!(asked.load(Relaxed), 3);
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_list_is_kept_until_a_new_one_is_found() {
        let cache = cache();
        let found = |address: &'static str| move || async move { Ok(one(address)) };
        assert_eq!(pick_from(cache, found("old:443")).await.unwrap(), ["old:443"]);
        sleep(LIST_TTL).await;
        let up = Arc::new(AtomicU32::new(0));
        let flaky = Arc::clone(&up);
        let discover = move || {
            let up = flaky.load(Relaxed) > 0;
            async move { if up { Ok(one("new:443")) } else { Err(ServerDiscoveryError::NoServers) } }
        };
        assert_eq!(pick_from(cache, discover).await.unwrap(), ["old:443"]);
        sleep(Duration::from_secs(20)).await;
        assert_eq!(pick_from(cache, found("unused:443")).await.unwrap(), ["old:443"]);
        up.store(1, Relaxed);
        sleep(Duration::from_secs(20)).await;
        assert_eq!(pick_from(cache, found("unused:443")).await.unwrap(), ["new:443"]);
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        /// 目录服务不管前几次回不回,同一批里谁都最多等 8 秒,而且都拿得到服务器(add022d 之前每个账号各等一次)。
        #[test]
        fn nobody_waits_longer_than_one_lookup(silent in 0..6_u32, delays in proptest::collection::vec(0..120_u64, 1..12)) {
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
            let waits = runtime.block_on(async {
                let (cache, asked) = (cache(), Arc::new(AtomicU32::new(0)));
                let pick = async |delay| {
                    sleep(Duration::from_secs(delay)).await;
                    let (asked, started) = (Arc::clone(&asked), Instant::now());
                    let discover = move || {
                        let nth = asked.fetch_add(1, Relaxed);
                        async move {
                            if nth < silent {
                                sleep(DISCOVER_TIMEOUT * 9).await;
                            }
                            Ok(one("found:443"))
                        }
                    };
                    assert!(!pick_from(cache, discover).await.unwrap().is_empty());
                    started.elapsed()
                };
                futures_util::future::join_all(delays.iter().map(|delay| pick(*delay))).await
            });
            proptest::prop_assert!(waits.iter().all(|wait| *wait <= DISCOVER_TIMEOUT + Duration::from_millis(5)), "{waits:?}");
        }
    }
}
