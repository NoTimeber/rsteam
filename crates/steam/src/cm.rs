//! 连接 Steam CM 服务器。目录服务连不上时退回 cm0(国内常见),和 Node 版的 cm-fallback.ts 一致。

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use steam_vent::{ConnectionError, ServerDiscoveryError, ServerList};
use tokio::sync::Mutex;
use tokio::time::{Instant, timeout};

use crate::transport::{ConnectError, connect};

const DISCOVER_TIMEOUT: Duration = Duration::from_secs(8);
const LOGON_TIMEOUT: Duration = Duration::from_secs(20);
const FALLBACK_WS: &str = "cm0.steampowered.com:443";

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
    Ok(ServerList::new(vec![unused_tcp], vec![FALLBACK_WS.to_owned()])?)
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
        let (connection, link) = connect(&address_of(&servers), None).await?;
        Ok::<_, CmError>((connection.anonymous().await?, link))
    };
    let (connection, _link) = timeout(LOGON_TIMEOUT, login).await.map_err(|_| CmError::Timeout)??;
    Ok(Probe { used_fallback, country: connection.ip_country_code().unwrap_or_default(), elapsed: started.elapsed() })
}

/// 查到的列表用多久
const LIST_TTL: Duration = Duration::from_secs(3600);
/// 没查到时隔多久再查。这期间不重查,免得一批账号挨个排队等超时
const RETRY_GAP: Duration = Duration::from_secs(300);

/// 记住的服务器列表,到 `refresh_at` 再重新查。
struct Cached {
    list: ServerList,
    refresh_at: Instant,
}

/// 取一台 CM 服务器(`host:port`),每次换一台。
///
/// 目录服务没回应时最多等 8 秒,同时来的都等这一次,不要算进登录时限。
pub async fn pick_server() -> Result<String, CmError> {
    static CACHE: Mutex<Option<Cached>> = Mutex::const_new(None);
    pick_from(&CACHE, ServerList::discover).await
}

/// 没查到就接着用上次的列表,从没查到过才用备用服务器。
async fn pick_from(
    cache: &Mutex<Option<Cached>>,
    discover: impl AsyncFnOnce() -> Result<ServerList, ServerDiscoveryError>,
) -> Result<String, CmError> {
    let mut cache = cache.lock().await;
    if let Some(cached) = &*cache
        && Instant::now() < cached.refresh_at
    {
        return Ok(address_of(&cached.list));
    }
    let (list, keep) = match timeout(DISCOVER_TIMEOUT, discover()).await {
        Ok(Ok(list)) => (list, LIST_TTL),
        _ => match cache.take() {
            Some(old) => (old.list, RETRY_GAP),
            None => (fallback_list()?, RETRY_GAP),
        },
    };
    let address = address_of(&list);
    *cache = Some(Cached { list, refresh_at: Instant::now() + keep });
    Ok(address)
}

fn address_of(list: &ServerList) -> String {
    let url = list.pick_ws();
    url.trim_start_matches("wss://").trim_end_matches("/cmsocket/").to_owned()
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::pending;

    use super::*;

    const FALLBACK: &str = "cm0.steampowered.com:443";

    fn one(address: &str) -> ServerList {
        ServerList::new(vec![SocketAddr::from((Ipv4Addr::LOCALHOST, 0))], vec![address.to_owned()]).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_directory_is_asked_once_for_the_whole_batch() {
        let (cache, asked, started) = (Mutex::new(None), Cell::new(0), Instant::now());
        let pick = |delay| {
            let (cache, asked) = (&cache, &asked);
            async move {
                tokio::time::sleep(delay).await;
                pick_from(cache, async || {
                    asked.set(asked.get() + 1);
                    pending().await
                })
                .await
                .unwrap()
            }
        };
        let picked =
            futures_util::future::join_all((0..10).map(|index| pick(Duration::from_millis(500) * index))).await;
        assert!(picked.iter().all(|address| address == FALLBACK));
        assert_eq!((asked.get(), started.elapsed().as_secs()), (1, 8));

        // 5 分钟后才再查一次
        pick(RETRY_GAP - Duration::from_secs(1)).await;
        assert_eq!(asked.get(), 1);
        pick(Duration::from_secs(1)).await;
        assert_eq!(asked.get(), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_list_is_better_than_the_fallback() {
        let cache = Mutex::new(None);
        let found = pick_from(&cache, async || Ok(one("old:443"))).await.unwrap();
        assert_eq!(found, "old:443");
        tokio::time::sleep(LIST_TTL).await;
        let failed = pick_from(&cache, async || Err(ServerDiscoveryError::NoServers)).await.unwrap();
        assert_eq!(failed, "old:443");
        // 没到重查的时候不查,到了查得到就换新的
        let early = pick_from(&cache, async || Ok(one("new:443"))).await.unwrap();
        assert_eq!(early, "old:443");
        tokio::time::sleep(RETRY_GAP).await;
        let fresh = pick_from(&cache, async || Ok(one("new:443"))).await.unwrap();
        assert_eq!(fresh, "new:443");
    }
}
