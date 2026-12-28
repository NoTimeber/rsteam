//! 到 CM 服务器的 WebSocket,可以经 HTTP 或 SOCKS5 代理。一个任务负责收发、定时 ping 和发现断线
//! (steam-vent 自己不告诉调用方连接断了)。

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::{Bytes, BytesMut};
use futures_util::{SinkExt, StreamExt, sink, stream};
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use steam_vent::NetworkError;
use steam_vent::connection::UnAuthenticatedConnection;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, interval, timeout};
use tokio_rustls::TlsConnector;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{Connector, WebSocketStream, client_async_tls_with_config};
use tokio_util::sync::{CancellationToken, DropGuard};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// 试代理通不通时最多等多久
pub(crate) const REACH_TIMEOUT: Duration = Duration::from_secs(10);
const PING_EVERY: Duration = Duration::from_secs(30);
/// 这么久什么都没收到(连 pong 都没有)就当断了
const SILENCE_LIMIT: Duration = Duration::from_secs(80);
const REPLY_MAX: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scheme {
    Http,
    /// 连代理本身也用 TLS
    Https,
    /// 域名交给代理解析,本机不查 DNS
    Socks5,
}

/// 一个代理。
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Proxy {
    pub scheme: Scheme,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ConnectError {
    #[error("连不上代理：{0}")]
    Proxy(String),
    #[error("代理账号或密码不对")]
    ProxyAuth,
    #[error("连不上 Steam：{0}")]
    Steam(String),
    #[error("连接超时")]
    Timeout,
}

pub trait Socket: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Socket for T {}

/// 连接的状态:`closed` 在断线时触发;这个值丢掉时连接关闭。
pub struct Link {
    pub closed: CancellationToken,
    _stop: DropGuard,
}

fn tls_config() -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("aws-lc-rs 支持默认的 TLS 版本");
    Arc::new(config.with_root_certificates(roots).with_no_client_auth())
}

/// 经代理的隧道(HTTP CONNECT 或 SOCKS5)连到 `target`(host:port)。
async fn tunnel(proxy: &Proxy, target: &str, tls: &Arc<ClientConfig>) -> Result<Box<dyn Socket>, ConnectError> {
    let failed = |error: std::io::Error| ConnectError::Proxy(error.to_string());
    let host = proxy.host.trim_matches(['[', ']']);
    let tcp = TcpStream::connect((host, proxy.port)).await.map_err(failed)?;
    let mut socket: Box<dyn Socket> = if proxy.scheme == Scheme::Https {
        let name = ServerName::try_from(host.to_owned()).map_err(|error| ConnectError::Proxy(error.to_string()))?;
        Box::new(TlsConnector::from(Arc::clone(tls)).connect(name, tcp).await.map_err(failed)?)
    } else {
        Box::new(tcp)
    };
    if proxy.scheme == Scheme::Socks5 {
        socks5(&mut socket, proxy, target).await?;
        return Ok(socket);
    }
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if !proxy.username.is_empty() {
        let login = STANDARD.encode(format!("{}:{}", proxy.username, proxy.password));
        request.push_str(&format!("Proxy-Authorization: Basic {login}\r\n"));
    }
    request.push_str("\r\n");
    socket.write_all(request.as_bytes()).await.map_err(failed)?;
    socket.flush().await.map_err(failed)?;

    // 一次读一个字节:头后面紧跟的是隧道里的数据,不能多读
    let mut reply = Vec::new();
    while !reply.ends_with(b"\r\n\r\n") {
        if reply.len() > REPLY_MAX {
            return Err(ConnectError::Proxy("代理的回复太长".to_owned()));
        }
        reply.push(socket.read_u8().await.map_err(failed)?);
    }
    let reply = String::from_utf8_lossy(&reply);
    match reply.split_whitespace().nth(1) {
        Some("200") => Ok(socket),
        Some("407") => Err(ConnectError::ProxyAuth),
        other => Err(ConnectError::Proxy(format!("代理回了 HTTP {}", other.unwrap_or("?")))),
    }
}

/// SOCKS5 握手(RFC 1928,账号密码是 RFC 1929)。每次只读协议规定的字节数,后面是隧道里的数据。
async fn socks5(socket: &mut (impl Socket + ?Sized), proxy: &Proxy, target: &str) -> Result<(), ConnectError> {
    const VERSION: u8 = 5;
    const NO_LOGIN: u8 = 0;
    const PASSWORD: u8 = 2;
    let failed = |error: std::io::Error| ConnectError::Proxy(error.to_string());
    let refused = |text: &str| ConnectError::Proxy(text.to_owned());
    // 长度用一个字节表示
    let sized = |out: &mut Vec<u8>, text: &str| -> Result<(), ConnectError> {
        out.push(u8::try_from(text.len()).map_err(|_| refused("SOCKS5 的账号、密码、域名最长 255 字节"))?);
        out.extend_from_slice(text.as_bytes());
        Ok(())
    };

    let method = if proxy.username.is_empty() { NO_LOGIN } else { PASSWORD };
    socket.write_all(&[VERSION, 1, method]).await.map_err(failed)?;
    socket.flush().await.map_err(failed)?;
    let mut reply = [0; 2];
    socket.read_exact(&mut reply).await.map_err(failed)?;
    if reply[0] != VERSION {
        return Err(refused("对方不是 SOCKS5 代理"));
    }
    if reply[1] != method {
        return Err(refused(if method == NO_LOGIN {
            "代理要账号密码"
        } else {
            "代理不接受账号密码登录"
        }));
    }
    if method == PASSWORD {
        let mut login = vec![1];
        sized(&mut login, &proxy.username)?;
        sized(&mut login, &proxy.password)?;
        socket.write_all(&login).await.map_err(failed)?;
        socket.flush().await.map_err(failed)?;
        socket.read_exact(&mut reply).await.map_err(failed)?;
        if reply[1] != 0 {
            return Err(ConnectError::ProxyAuth);
        }
    }

    let (host, port) = target.rsplit_once(':').ok_or_else(|| refused("目标地址没有端口"))?;
    let port: u16 = port.parse().map_err(|_| refused("目标地址的端口不对"))?;
    let host = host.trim_matches(['[', ']']);
    let mut request = vec![VERSION, 1, 0];
    match host.parse() {
        Ok(IpAddr::V4(ip)) => {
            request.push(1);
            request.extend(ip.octets());
        }
        Ok(IpAddr::V6(ip)) => {
            request.push(4);
            request.extend(ip.octets());
        }
        Err(_) => {
            request.push(3);
            sized(&mut request, host)?;
        }
    }
    request.extend(port.to_be_bytes());
    socket.write_all(&request).await.map_err(failed)?;
    socket.flush().await.map_err(failed)?;
    socket.read_exact(&mut reply).await.map_err(failed)?;
    if reply[1] != 0 {
        return Err(refused(match reply[1] {
            2 => "代理的规则不允许连 Steam",
            3 => "代理那边网络不通",
            4 => "代理找不到 Steam 服务器",
            5 => "Steam 服务器拒绝了代理的连接",
            6 => "代理连 Steam 超时",
            _ => "代理连不上 Steam",
        }));
    }
    // 剩下的是保留字节和代理自己的地址,用不上,但要读完
    socket.read_exact(&mut reply).await.map_err(failed)?;
    let length = match reply[1] {
        1 => 4,
        4 => 16,
        3 => usize::from(socket.read_u8().await.map_err(failed)?),
        _ => return Err(refused("看不懂代理的回复")),
    };
    let mut rest = vec![0; length + 2];
    socket.read_exact(&mut rest).await.map_err(failed)?;
    Ok(())
}

async fn open(server: &str, proxy: Option<&Proxy>) -> Result<WebSocketStream<impl Socket + use<>>, ConnectError> {
    let tls = tls_config();
    let failed = |error: &dyn std::fmt::Display| ConnectError::Steam(error.to_string());
    let target = if server.contains(':') { server.to_owned() } else { format!("{server}:443") };
    let socket: Box<dyn Socket> = match proxy {
        Some(proxy) => tunnel(proxy, &target, &tls).await?,
        None => Box::new(TcpStream::connect(&target).await.map_err(|error| failed(&error))?),
    };
    let url = format!("wss://{target}/cmsocket/");
    let (socket, _) = client_async_tls_with_config(url, socket, None, Some(Connector::Rustls(tls)))
        .await
        .map_err(|error| failed(&error))?;
    Ok(socket)
}

/// 经这个代理能不能连上这台 CM 服务器;只握手,不登录。
pub async fn reaches(server: &str, proxy: &Proxy) -> bool {
    matches!(timeout(REACH_TIMEOUT, open(server, Some(proxy))).await, Ok(Ok(_)))
}

/// 连到一台 CM 服务器(`host:port`)。
pub async fn connect(server: &str, proxy: Option<&Proxy>) -> Result<(UnAuthenticatedConnection, Link), ConnectError> {
    let socket = timeout(CONNECT_TIMEOUT, open(server, proxy)).await.map_err(|_| ConnectError::Timeout)??;
    let (outgoing, out_queue) = mpsc::channel::<BytesMut>(32);
    let (in_queue, incoming) = mpsc::channel::<Result<BytesMut, NetworkError>>(32);
    let (closed, stop) = (CancellationToken::new(), CancellationToken::new());
    tokio::spawn(pump(socket, out_queue, in_queue, closed.clone(), stop.clone()));

    let sender = Box::pin(sink::unfold(outgoing, |queue, mut message: BytesMut| async move {
        fix_header(&mut message);
        queue.send(message).await.map_err(|_| NetworkError::EOF)?;
        Ok::<_, NetworkError>(queue)
    }));
    let receiver = Box::pin(stream::unfold(incoming, |mut queue| async move { Some((queue.recv().await?, queue)) }));
    let connection = UnAuthenticatedConnection::from_sender_receiver(sender, receiver)
        .await
        .map_err(|error| ConnectError::Steam(error.to_string()))?;
    Ok((connection, Link { closed, _stop: stop.drop_guard() }))
}

/// 非 protobuf 消息的头长 36 字节,steam-vent 写成了 32。
pub(crate) fn fix_header(message: &mut [u8]) {
    const PROTOBUF: u8 = 0x80;
    const LENGTH: u8 = 36;
    if message.len() >= usize::from(LENGTH) && message[3] & PROTOBUF == 0 {
        message[4] = LENGTH;
    }
}

async fn pump<S: Socket>(
    mut socket: WebSocketStream<S>,
    mut outgoing: mpsc::Receiver<BytesMut>,
    incoming: mpsc::Sender<Result<BytesMut, NetworkError>>,
    closed: CancellationToken,
    stop: CancellationToken,
) {
    let mut ping = interval(PING_EVERY);
    let mut heard = Instant::now();
    loop {
        let sent = tokio::select! {
            () = stop.cancelled() => {
                // 登出之类已经排上队的消息先发完
                while let Ok(message) = outgoing.try_recv() {
                    if socket.send(Message::Binary(message.freeze())).await.is_err() {
                        break;
                    }
                }
                break;
            }
            Some(message) = outgoing.recv() => socket.send(Message::Binary(message.freeze())).await,
            _ = ping.tick() => {
                if heard.elapsed() > SILENCE_LIMIT {
                    break;
                }
                socket.send(Message::Ping(Bytes::new())).await
            }
            received = socket.next() => match received {
                Some(Ok(message)) => {
                    heard = Instant::now();
                    if let Message::Binary(data) = message
                        && incoming.send(Ok(BytesMut::from(data))).await.is_err()
                    {
                        break;
                    }
                    Ok(())
                }
                Some(Err(_)) | None => break,
            },
        };
        if sent.is_err() {
            break;
        }
    }
    closed.cancel();
    let _ = timeout(Duration::from_secs(2), socket.close(None)).await;
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    async fn fake_proxy(reply: &'static str) -> (Proxy, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(socket.read_u8().await.unwrap());
            }
            socket.write_all(reply.as_bytes()).await.unwrap();
            String::from_utf8(request).unwrap()
        });
        (local(Scheme::Http, port), seen)
    }

    fn local(scheme: Scheme, port: u16) -> Proxy {
        Proxy { scheme, host: "127.0.0.1".into(), port, username: "user".into(), password: "p:w".into() }
    }

    /// 假 SOCKS5 代理:按顺序收到 `(期望的字节, 回复)`。
    async fn fake_socks(steps: Vec<(Vec<u8>, Vec<u8>)>) -> (u16, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let done = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            for (wanted, reply) in steps {
                let mut got = vec![0; wanted.len()];
                socket.read_exact(&mut got).await.unwrap();
                assert_eq!(got, wanted);
                socket.write_all(&reply).await.unwrap();
            }
        });
        (port, done)
    }

    fn connect_to_cm() -> Vec<u8> {
        [&[5, 1, 0, 3, 10][..], b"cm.example", &443_u16.to_be_bytes()].concat()
    }

    #[tokio::test]
    async fn socks5_logs_in_and_lets_the_proxy_resolve_names() {
        let ok = [&[5, 0, 0, 1, 1, 2, 3, 4, 0, 80][..], b"hello"].concat();
        let login = b"\x01\x04user\x03p:w".to_vec();
        let steps = vec![(vec![5, 1, 2], vec![5, 2]), (login, vec![1, 0]), (connect_to_cm(), ok)];
        let (port, done) = fake_socks(steps).await;
        let mut socket = tunnel(&local(Scheme::Socks5, port), "cm.example:443", &tls_config()).await.ok().unwrap();
        let mut rest = [0; 5];
        socket.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"hello");
        done.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_works_without_login_and_skips_a_domain_reply() {
        let ok = [&[5, 0, 0, 3, 2][..], b"ab", &[0, 80], b"hi"].concat();
        let (port, done) = fake_socks(vec![(vec![5, 1, 0], vec![5, 0]), (connect_to_cm(), ok)]).await;
        let proxy = Proxy { username: String::new(), password: String::new(), ..local(Scheme::Socks5, port) };
        let mut socket = tunnel(&proxy, "cm.example:443", &tls_config()).await.ok().unwrap();
        let mut rest = [0; 2];
        socket.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"hi");
        done.await.unwrap();
    }

    #[tokio::test]
    async fn socks5_failures_say_why() {
        let login = || b"\x01\x04user\x03p:w".to_vec();
        let hello = || (vec![5, 1, 2], vec![5, 2]);
        let cases = [
            (vec![hello(), (login(), vec![1, 1])], "代理账号或密码不对"),
            (vec![(vec![5, 1, 2], vec![5, 0xFF])], "连不上代理：代理不接受账号密码登录"),
            (vec![(vec![5, 1, 2], b"HTTP/1.1 400".to_vec())], "连不上代理：对方不是 SOCKS5 代理"),
            (
                vec![hello(), (login(), vec![1, 0]), (connect_to_cm(), vec![5, 2])],
                "连不上代理：代理的规则不允许连 Steam",
            ),
        ];
        for (steps, wanted) in cases {
            let (port, _done) = fake_socks(steps).await;
            let error = connect("cm.example:443", Some(&local(Scheme::Socks5, port))).await.err().unwrap();
            assert_eq!(error.to_string(), wanted);
        }
    }

    /// 非 protobuf 的消息头:号码、头长、版本、两个 job、金丝雀、steamid、会话号,后面是正文。
    #[test]
    fn plain_messages_have_the_right_header() {
        use steam_vent::{NetMessageHeader, RawNetMessage};
        use steam_vent_proto::steammessages_clientserver_login::CMsgClientLogOff;

        let header = NetMessageHeader { session_id: 7, ..NetMessageHeader::default() };
        let plain = crate::session::Authorize { trans_id: 0x0102_0304_0506_0708 };
        let mut frame = RawNetMessage::from_message(header.clone(), plain).unwrap().into_bytes();
        fix_header(&mut frame);
        let mut wanted = 5505_u32.to_le_bytes().to_vec();
        wanted.extend([36, 2, 0]);
        wanted.extend([0xFF; 16]);
        wanted.push(239);
        wanted.extend([0; 8]);
        wanted.extend(7_i32.to_le_bytes());
        wanted.extend([8, 7, 6, 5, 4, 3, 2, 1, 1, 0, 0, 0]);
        assert_eq!(frame.as_ref(), wanted);

        let frame = RawNetMessage::from_message(header, CMsgClientLogOff::new()).unwrap().into_bytes();
        let mut fixed = frame.clone();
        fix_header(&mut fixed);
        assert_eq!(fixed, frame, "protobuf 的不能动");
    }

    #[tokio::test]
    async fn tunnel_sends_credentials_and_keeps_following_bytes() {
        let (proxy, seen) = fake_proxy("HTTP/1.1 200 OK\r\nVia: x\r\n\r\nhello").await;
        let mut socket = tunnel(&proxy, "cm.example:443", &tls_config()).await.ok().unwrap();
        let mut rest = [0; 5];
        socket.read_exact(&mut rest).await.unwrap();
        assert_eq!(&rest, b"hello");
        let request = seen.await.unwrap();
        assert!(request.starts_with("CONNECT cm.example:443 HTTP/1.1\r\n"));
        assert!(request.contains(&format!("Proxy-Authorization: Basic {}\r\n", STANDARD.encode("user:p:w"))));
    }

    #[tokio::test]
    async fn bad_proxy_password_is_reported() {
        let (proxy, _seen) = fake_proxy("HTTP/1.1 407 Auth\r\n\r\n").await;
        assert!(matches!(connect("cm.example:443", Some(&proxy)).await, Err(ConnectError::ProxyAuth)));
    }
}
