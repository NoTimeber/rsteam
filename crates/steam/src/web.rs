//! 普通网页请求:客户端、Steam 时间、代理出口 IP 检测。

use std::time::{Duration, Instant};

use reqwest::header::{HeaderMap, SET_COOKIE};
use reqwest::redirect::Policy;
use reqwest::{Client, ClientBuilder, StatusCode};
use serde::Deserialize;
use serde_json::Value;

use crate::totp;
use crate::transport::{Proxy, REACH_TIMEOUT, Scheme};

/// Steam 对老版本 Chrome 的 UA 直接回 429,要用够新的
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/150.0.0.0 Safari/537.36";
const TIMEOUT: Duration = Duration::from_secs(30);
const CHECK_TIMEOUT: Duration = Duration::from_secs(15);
const IP_URLS: [&str; 2] = ["https://ipinfo.io/json", "https://api.ipify.org?format=json"];
const TIME_URL: &str = "https://api.steampowered.com/ITwoFactorService/QueryTime/v1/";

const COMMUNITY_URL: &str = "https://steamcommunity.com/robots.txt";

/// 自己攒的 cookie:商店会在跳转时补发,后面的请求要带上。
#[derive(Default)]
pub(crate) struct Cookies(Vec<(String, String)>);

impl Cookies {
    pub fn new(header: &str) -> Self {
        let mut cookies = Self::default();
        header.split(';').for_each(|pair| cookies.put(pair));
        cookies
    }

    pub fn put(&mut self, pair: &str) {
        let Some((name, value)) = pair.split_once('=') else { return };
        let (name, value) = (name.trim(), value.trim().to_owned());
        match self.0.iter_mut().find(|(known, _)| known == name) {
            Some((_, old)) => *old = value,
            None => self.0.push((name.to_owned(), value)),
        }
    }

    /// 收下回复里补发的。
    pub fn learn(&mut self, headers: &HeaderMap) {
        for cookie in headers.get_all(SET_COOKIE).iter().filter_map(|cookie| cookie.to_str().ok()) {
            self.put(cookie.split(';').next().unwrap_or_default());
        }
    }

    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().find(|(known, _)| known == name).map(|(_, value)| value.as_str())
    }

    pub fn header(&self) -> String {
        self.0.iter().map(|(name, value)| format!("{name}={value}")).collect::<Vec<_>>().join("; ")
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// cookie 请求头里的一个值;没有为空。
pub(crate) fn cookie<'c>(header: &'c str, name: &str) -> &'c str {
    let found = header.split(';').find_map(|pair| pair.trim().strip_prefix(name)?.strip_prefix('='));
    found.unwrap_or_default()
}

/// Steam 的编号、文字有时是数字有时是字符串;都不是为空。
pub(crate) fn text(value: &Value) -> String {
    match value {
        Value::String(text) => text.trim().to_owned(),
        Value::Number(number) => number.to_string(),
        _ => String::new(),
    }
}

/// 一个网页客户端;不自动跟着跳转(被带去登录页要能看出来)。
pub fn client(proxy: Option<&Proxy>) -> reqwest::Result<Client> {
    let builder = Client::builder()
        .user_agent(USER_AGENT)
        .redirect(Policy::none())
        .timeout(TIMEOUT)
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(60));
    build(builder, proxy)
}

/// 下载大文件用的客户端:跟着跳转,只要还在传就不算超时。没给代理时跟随系统代理。
pub fn file_client(proxy: Option<&Proxy>) -> reqwest::Result<Client> {
    let builder = Client::builder()
        .user_agent("steam-tools")
        .redirect(Policy::limited(5))
        .connect_timeout(CHECK_TIMEOUT)
        .read_timeout(TIMEOUT);
    build(builder, proxy)
}

fn build(builder: ClientBuilder, proxy: Option<&Proxy>) -> reqwest::Result<Client> {
    match proxy {
        Some(proxy) => {
            let scheme = match proxy.scheme {
                Scheme::Http => "http",
                Scheme::Https => "https",
                // 带 h 的才是域名交给代理解析
                Scheme::Socks5 => "socks5h",
            };
            let mut target = reqwest::Proxy::all(format!("{scheme}://{}:{}", proxy.host, proxy.port))?;
            if !proxy.username.is_empty() {
                target = target.basic_auth(&proxy.username, &proxy.password);
            }
            builder.proxy(target).build()
        }
        None => builder.build(),
    }
}

/// 下载公开图片用的客户端:不走代理,CDN 换域名时跟着跳转。
pub fn picture_client() -> reqwest::Result<Client> {
    Client::builder().user_agent(USER_AGENT).redirect(Policy::limited(3)).timeout(TIMEOUT).build()
}

/// 查 Steam 时间并记下和本机的差;失败就继续按本机时间。返回差了几秒。
pub async fn sync_time() -> Option<i64> {
    #[derive(Deserialize)]
    struct Reply {
        response: Time,
    }
    #[derive(Deserialize)]
    struct Time {
        server_time: serde_json::Value,
    }
    let sent = Instant::now();
    let request = client(None).ok()?.post(TIME_URL).header("Content-Length", "0").timeout(CHECK_TIMEOUT);
    let reply: Reply = request.send().await.ok()?.error_for_status().ok()?.json().await.ok()?;
    let server = match reply.response.server_time {
        serde_json::Value::String(text) => text.parse().ok()?,
        other => other.as_i64()?,
    };
    totp::set_offset(0);
    let offset = server + sent.elapsed().as_secs() as i64 / 2 - totp::now();
    totp::set_offset(offset);
    Some(offset)
}

/// 经这个代理能不能打开 Steam 网页;回什么状态码都算能,407 是代理自己回的。
pub async fn reaches(proxy: &Proxy) -> bool {
    let Ok(client) = client(Some(proxy)) else { return false };
    let reply = client.head(COMMUNITY_URL).timeout(REACH_TIMEOUT).send().await;
    reply.is_ok_and(|reply| reply.status() != StatusCode::PROXY_AUTHENTICATION_REQUIRED)
}

/// 代理检测的结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExitCheck {
    pub latency: Duration,
    pub ip: String,
    pub country: String,
    pub ips: Vec<String>,
    pub samples: u32,
}

/// 经代理查出口 IP。`proxies` 是要采样的地址(静态一个,轮换几个),第一个不通就算不通。
pub async fn check_proxy(proxies: &[Proxy]) -> Result<ExitCheck, String> {
    let mut check = ExitCheck::default();
    for (index, proxy) in proxies.iter().enumerate() {
        let started = Instant::now();
        match exit_ip(proxy).await {
            Ok((ip, country)) => {
                check.samples += 1;
                if index == 0 {
                    check.latency = started.elapsed();
                    check.ip.clone_from(&ip);
                    check.country = country;
                }
                if !ip.is_empty() && !check.ips.contains(&ip) {
                    check.ips.push(ip);
                }
            }
            Err(error) if index == 0 => return Err(error),
            Err(_) => {}
        }
    }
    Ok(check)
}

async fn exit_ip(proxy: &Proxy) -> Result<(String, String), String> {
    #[derive(Deserialize)]
    struct Reply {
        #[serde(default)]
        ip: String,
        #[serde(default)]
        country: String,
    }
    let client = client(Some(proxy)).map_err(|error| explain(&error))?;
    let mut last = String::new();
    for url in IP_URLS {
        let reply = client.get(url).timeout(CHECK_TIMEOUT).send().await.map_err(|error| explain(&error))?;
        match reply.status() {
            StatusCode::PROXY_AUTHENTICATION_REQUIRED => return Err("代理账号或密码不对".to_owned()),
            status if !status.is_success() => last = format!("查出口 IP 的网站回了 HTTP {status}"),
            _ => {
                let reply: Reply = reply.json().await.map_err(|error| explain(&error))?;
                return Ok((reply.ip.chars().take(64).collect(), reply.country.chars().take(8).collect()));
            }
        }
    }
    Err(last)
}

/// 网络错误的原因。不带地址:地址里可能有参数和签名。
pub fn explain(error: &reqwest::Error) -> String {
    if error.is_timeout() {
        return "超时".to_owned();
    }
    let mut source: &dyn std::error::Error = error;
    while let Some(next) = source.source() {
        source = next;
    }
    let text = source.to_string();
    if text.contains("407") || text.contains("proxy authentication") {
        "代理账号或密码不对".to_owned()
    } else if let Some(reason) = text.strip_prefix("SOCKS error: ") {
        explain_socks(reason)
    } else if std::ptr::eq(source, error as &dyn std::error::Error) {
        "请求失败".to_owned()
    } else {
        text
    }
}

/// SOCKS5 代理的错误,库里只给英文。
fn explain_socks(reason: &str) -> String {
    match reason {
        "credentials not accepted" => "代理账号或密码不对".to_owned(),
        "server does not support user/pass authentication" | "server implements authentication incorrectly" => {
            "代理不接受这种登录方式，检查一下账号密码是漏填还是多填了".to_owned()
        }
        "failed to create underlying connection" => "连不上代理".to_owned(),
        "io error during SOCKS handshake" => "代理中途断开了，账号密码不对或不是 SOCKS5 代理时会这样".to_owned(),
        "failed parsing server response" => "对方不是 SOCKS5 代理".to_owned(),
        other => format!("代理连不上目标网站：{other}"),
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    /// 假 SOCKS5 代理:收账号密码和目标,`login` 是登录的回复;返回收到的账号、密码、目标。
    async fn socks_proxy(login: u8) -> (Proxy, tokio::task::JoinHandle<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = tokio::spawn(async move {
            async fn text(socket: &mut tokio::net::TcpStream) -> String {
                let mut bytes = vec![0; usize::from(socket.read_u8().await.unwrap())];
                socket.read_exact(&mut bytes).await.unwrap();
                String::from_utf8(bytes).unwrap()
            }
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut hello = [0; 3];
            socket.read_exact(&mut hello).await.unwrap();
            assert_eq!(hello, [5, 1, 2]);
            socket.write_all(&[5, 2]).await.unwrap();
            assert_eq!(socket.read_u8().await.unwrap(), 1);
            let mut seen = vec![text(&mut socket).await, text(&mut socket).await];
            socket.write_all(&[1, login]).await.unwrap();
            if login != 0 {
                return seen;
            }
            let mut head = [0; 4];
            socket.read_exact(&mut head).await.unwrap();
            assert_eq!(head, [5, 1, 0, 3], "目标要是域名,不能是本机查出来的 IP");
            let host = text(&mut socket).await;
            seen.push(format!("{host}:{}", socket.read_u16().await.unwrap()));
            socket.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok").await.unwrap();
            seen
        });
        let proxy = Proxy {
            scheme: Scheme::Socks5,
            host: "127.0.0.1".into(),
            port,
            username: "me-1@x".into(),
            password: "p:w%/#密".into(),
        };
        (proxy, seen)
    }

    #[tokio::test]
    async fn web_requests_go_through_socks5() {
        let (proxy, seen) = socks_proxy(0).await;
        let reply = client(Some(&proxy)).unwrap().get("http://nowhere.invalid/x").send().await.unwrap();
        assert_eq!(reply.text().await.unwrap(), "ok");
        assert_eq!(seen.await.unwrap(), ["me-1@x", "p:w%/#密", "nowhere.invalid:80"]);
    }

    #[tokio::test]
    async fn socks5_errors_are_explained() {
        let (proxy, _seen) = socks_proxy(1).await;
        let send = async |proxy: &Proxy| {
            let error = client(Some(proxy)).unwrap().get("http://nowhere.invalid/").send().await.unwrap_err();
            explain(&error)
        };
        assert_eq!(send(&proxy).await, "代理账号或密码不对");
        assert_eq!(send(&Proxy { port: 1, ..proxy }).await, "连不上代理");
    }
}
