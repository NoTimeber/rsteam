//! 每个登录中的账号一个任务:登录、守着连接、掉线重连、定时换网页 cookie。

use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, PoisonError, Weak};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{DateTime, Local, TimeZone};
use serde::Deserialize;
use steam::cs2::{Change, Extras};
use steam::gc::Game;
use steam::session::{Credentials, Event as Remote, FailKind, Failure, Online, Wire, log_in};
use steam::totp;
use store::{Session, account_key};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::sync::{Mutex, Notify, oneshot};
use tokio::time::{Instant, sleep, sleep_until};
use tokio_util::sync::CancellationToken;

use super::inventory::Ask;
use super::pool::Need;
use super::retry::{Next, Retry, spoken};
use super::{Event, Facts, Gc, Shared, Status, pool};
use crate::log::Level;
use crate::money;

const WEB_REFRESH: Duration = Duration::from_secs(12 * 3600);
const WEB_RETRY: Duration = Duration::from_secs(60);
const BUSY: &str = "这个账号正在另一个游戏里内购，等它结束再试";

/// 一个账号的登录任务。
pub struct Live {
    cancel: CancellationToken,
    refresh: Arc<Notify>,
    orders: UnboundedSender<Order>,
    ready: Arc<AtomicBool>,
}

impl Live {
    pub fn orders(&self) -> UnboundedSender<Order> {
        self.orders.clone()
    }
}

/// `delay` 之后开始登录;已经在登录或在线就什么都不做。
pub fn start(shared: &Arc<Shared>, name: &str, code: String, delay: Duration) {
    let key = account_key(name);
    let (orders, ordered) = unbounded_channel();
    let live = Live { cancel: CancellationToken::new(), refresh: Arc::default(), orders, ready: Arc::default() };
    let task = Task {
        shared: Arc::clone(shared),
        name: name.to_owned(),
        key: key.clone(),
        cancel: live.cancel.clone(),
        refresh: Arc::clone(&live.refresh),
        orders: Mutex::new(ordered),
        ready: Arc::clone(&live.ready),
    };
    {
        let mut all = shared.live.lock().unwrap_or_else(PoisonError::into_inner);
        if all.contains_key(&key) {
            return;
        }
        all.insert(key, live);
    }
    tokio::spawn(task.run(code, delay));
}

/// 手动登出:不再自动重连。
pub fn stop(shared: &Shared, name: &str) {
    let key = account_key(name);
    let live = shared.live.lock().unwrap_or_else(PoisonError::into_inner).remove(&key);
    if let Some(live) = live {
        live.cancel.cancel();
    }
    shared.send(Event::Status(key, Status::Offline));
}

/// 让在线的账号马上换一次网页 cookie;不在线返回 false。
pub fn refresh_web(shared: &Shared, name: &str) -> bool {
    let all = shared.live.lock().unwrap_or_else(PoisonError::into_inner);
    all.get(&account_key(name)).is_some_and(|live| {
        live.refresh.notify_one();
        true
    })
}

/// 登录任务还在不在。
pub fn is_live(shared: &Shared, name: &str) -> bool {
    shared.live.lock().unwrap_or_else(PoisonError::into_inner).contains_key(&account_key(name))
}

/// 现在连着 Steam,网页 cookie 也换过了。
pub fn is_ready(shared: &Shared, name: &str) -> bool {
    let all = shared.live.lock().unwrap_or_else(PoisonError::into_inner);
    all.get(&account_key(name)).is_some_and(|live| live.ready.load(Relaxed))
}

/// 测试用:假装这个账号有登录任务,返回的开关管它连没连上。
#[cfg(test)]
pub fn pretend(shared: &Shared, name: &str) -> Arc<AtomicBool> {
    let (orders, _) = unbounded_channel();
    let live = Live { cancel: CancellationToken::new(), refresh: Arc::default(), orders, ready: Arc::default() };
    let ready = Arc::clone(&live.ready);
    shared.live.lock().unwrap().insert(account_key(name), live);
    ready
}

/// 不在线返回 false。
pub fn connect_gc(shared: &Shared, name: &str, game: Option<Game>) -> bool {
    let all = shared.live.lock().unwrap_or_else(PoisonError::into_inner);
    all.get(&account_key(name)).is_some_and(|live| live.orders.send(Order::Connect(game)).is_ok())
}

/// 登录令牌里写的内容。
#[derive(Default, Deserialize)]
#[serde(default)]
struct Claims {
    iss: String,
    aud: Vec<String>,
    exp: i64,
}

impl Claims {
    fn of(token: &str) -> Option<Self> {
        let json = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
        serde_json::from_slice(&json).ok()
    }
}

/// 令牌什么时候过期。
pub fn expiry(token: &str) -> Option<DateTime<Local>> {
    let claims = Claims::of(token).filter(|claims| claims.exp > 0)?;
    Local.timestamp_opt(claims.exp, 0).single()
}

/// 令牌能不能拿来登录客户端(maFile 里的可能只能给手机 App 用)。
fn usable_token(token: &str) -> bool {
    Claims::of(token).is_some_and(|claims| {
        claims.iss == "steam" && claims.aud.iter().any(|aud| aud == "client") && claims.exp > totp::now()
    })
}

impl Shared {
    /// 登录一次:先用保存的令牌,失效了再用密码。`typed` 是另外填的密码,填了就只用它,账号也可以不在名单里。
    /// 代理限制了登录速度、要排队时调一次 `queued`。
    pub(super) async fn sign_on(
        &self,
        name: &str,
        code: String,
        typed: &str,
        queued: impl FnOnce(),
    ) -> Result<Online, Failure> {
        let refuse = |text: String| Failure { kind: FailKind::Account, text };
        let no_proxy = |text: String| Failure { kind: FailKind::NoProxy, text };
        let proxy = self.proxy_for(name).map_err(no_proxy)?;
        if let Some((proxy, _)) = &proxy {
            let limit = || {
                let config = self.store().proxies().ok();
                config.and_then(|config| Some(config.find(&proxy.id)?.logins_per_minute)).unwrap_or(0)
            };
            self.pool.login_turn(&proxy.id, limit, queued).await;
        }
        let proxy = proxy.map(|(proxy, slot)| pool::endpoint(&proxy, slot.index));

        let (password, shared_secret, token) = {
            let store = self.store();
            let broken = |error: store::Error| refuse(error.to_string());
            let account =
                store.accounts().map_err(broken)?.into_iter().find(|account| account.key() == account_key(name));
            let account = match account {
                None if typed.is_empty() => return Err(refuse("账号不在名单里".to_owned())),
                account => account.unwrap_or_default(),
            };
            let secrets = store.mafile_secrets(name).map_err(broken)?.unwrap_or_default();
            let saved = store.session(name).map_err(broken)?.unwrap_or_default().refresh_token;
            let token = [saved, secrets.refresh_token].into_iter().find(|token| usable_token(token));
            let secret = if secrets.shared_secret.is_empty() { account.shared_secret } else { secrets.shared_secret };
            if typed.is_empty() { (account.password, secret, token) } else { (typed.to_owned(), secret, None) }
        };
        if let Some(token) = token.filter(|_| code.is_empty()) {
            match log_in(name, Credentials::Token(token), proxy.as_ref()).await {
                Err(failure) if failure.kind == FailKind::TokenRejected && !password.is_empty() => {
                    self.log(Level::Info, format!("{name}：登录令牌已失效，改用密码登录"));
                }
                other => return other,
            }
        }
        if password.is_empty() {
            return Err(refuse("没有密码，也没有能用的登录令牌".to_owned()));
        }
        let given = !code.is_empty();
        let code = if given { code } else { totp::auth_code(&shared_secret, totp::now()).unwrap_or_default() };
        let generated = !given && !code.is_empty();
        let credentials = |code| Credentials::Password { password: password.clone(), code };
        match log_in(name, credentials(code), proxy.as_ref()).await {
            Err(failure) if failure.kind == FailKind::WrongCode && generated => {
                // 刚好换码,或这个码刚用过:等下一个再试一次
                let left = totp::PERIOD - totp::now() % totp::PERIOD + 1;
                sleep(Duration::from_secs(left as u64)).await;
                let next = totp::auth_code(&shared_secret, totp::now()).unwrap_or_default();
                log_in(name, credentials(next), proxy.as_ref()).await
            }
            other => other,
        }
    }
}

enum End {
    /// 用户登出
    Stopped,
    /// 不该再重连
    Fatal(Failure),
    /// 掉线
    Lost(Failure),
}

struct Task {
    shared: Arc<Shared>,
    name: String,
    key: String,
    cancel: CancellationToken,
    refresh: Arc<Notify>,
    orders: Mutex<UnboundedReceiver<Order>>,
    ready: Arc<AtomicBool>,
}

/// 要在线的账号做的事。
pub enum Order {
    /// 连上 CS2 GC,把物品的磨损和冷却给我
    Extras(Ask),
    /// 进这个游戏、连它的 GC;`None` 是退出
    Connect(Option<Game>),
    /// 连上这个游戏的 GC 之后把线路给我
    Enter(Game, oneshot::Sender<Admission>),
}

/// 拿着它的时候账号不会换游戏;丢掉就放开。
#[derive(Clone)]
pub struct Lease(#[expect(dead_code, reason = "只看还有没有人拿着")] Arc<()>);

pub type Admission = Result<(Wire, Lease), String>;

/// 一次在线期间和 GC 的往来。
#[derive(Default)]
struct Coordinator {
    state: Gc,
    /// 连上 CS2 之后是全部物品的磨损和冷却,跟着 GC 的消息更新
    extras: Option<Arc<Extras>>,
    waiting: Vec<Ask>,
    /// 等着进游戏拿线路的
    entering: Vec<(Game, oneshot::Sender<Admission>)>,
    /// 拿着线路的人,和他们在用的游戏
    lease: Option<(Game, Weak<()>)>,
}

impl Coordinator {
    /// 有人在用或等着用的游戏:这时不能换。
    fn held(&mut self) -> Option<Game> {
        self.entering.retain(|(_, sender)| !sender.is_closed());
        let entering = self.entering.first().map(|(game, _)| *game);
        entering.or_else(|| self.lease.as_ref().filter(|(_, lease)| lease.strong_count() > 0).map(|(game, _)| *game))
    }

    /// GC 连上了的话,该把线路交给谁。
    fn admit(&mut self) -> Vec<(oneshot::Sender<Admission>, Lease)> {
        let Gc::On(game) = self.state else { return Vec::new() };
        if self.entering.is_empty() {
            return Vec::new();
        }
        let lease = self.lease.as_ref().filter(|(held, _)| *held == game).and_then(|(_, lease)| lease.upgrade());
        let lease = lease.unwrap_or_default();
        self.lease = Some((game, Arc::downgrade(&lease)));
        self.entering.drain(..).map(|(_, sender)| (sender, Lease(Arc::clone(&lease)))).collect()
    }

    /// 返回要进的游戏(里层 `None` 是退出游戏);外层 `None` 是不用动。
    fn order(&mut self, order: Order) -> Option<Option<Game>> {
        let held = self.held();
        let game = match order {
            Order::Enter(_, sender) if sender.is_closed() => return None,
            Order::Enter(game, sender) => {
                if held.is_some_and(|held| held != game) {
                    let _ = sender.send(Err(BUSY.to_owned()));
                    return None;
                }
                self.entering.push((game, sender));
                if self.state == Gc::On(game) || self.state == Gc::Connecting(game) {
                    return None;
                }
                Some(game)
            }
            Order::Extras(ask) if held == Some(Game::Tf2) => {
                let _ = ask.send(Err(BUSY.to_owned()));
                return None;
            }
            // 正在连 CS2,不能重新进
            Order::Extras(ask) if held.is_some() && self.extras.is_none() => {
                self.waiting.push(ask);
                return None;
            }
            Order::Connect(_) if held.is_some() => return None,
            Order::Extras(ask) => {
                if let Some(extras) = &self.extras {
                    // 等的人已经走了就算了
                    let _ = ask.send(Ok(Arc::clone(extras)));
                    return None;
                }
                // 前面的人都等到超时了,说明上次没连上,重新进一次
                self.waiting.retain(|ask| !ask.is_closed());
                self.waiting.push(ask);
                if self.waiting.len() > 1 {
                    return None;
                }
                Some(Game::Cs2)
            }
            Order::Connect(Some(game)) if self.state == Gc::On(game) => return None,
            Order::Connect(None) if self.state == Gc::Off => return None,
            Order::Connect(game) => game,
        };
        if game != Some(Game::Cs2) {
            self.answer(&Err("GC 连接已断开或换到了别的游戏".to_owned()));
        }
        self.extras = None;
        self.state = game.map_or(Gc::Off, Gc::Connecting);
        Some(game)
    }

    fn answer(&mut self, answer: &Result<Arc<Extras>, String>) {
        for ask in self.waiting.drain(..) {
            let _ = ask.send(answer.clone());
        }
    }

    fn change(&mut self, change: Change) {
        match change {
            Change::Connected(extras) => {
                let extras = Arc::new(extras);
                self.answer(&Ok(Arc::clone(&extras)));
                self.extras = Some(extras);
                self.state = Gc::On(Game::Cs2);
            }
            Change::Refused(reason) => {
                self.answer(&Err(reason.clone()));
                for (_, sender) in self.entering.drain(..) {
                    let _ = sender.send(Err(format!("CS2 GC 不让连：{reason}")));
                }
                self.extras = None;
                self.state = Gc::Off;
            }
            Change::Lost => {
                self.extras = None;
                self.state = Gc::Connecting(Game::Cs2);
            }
            Change::Put(id, extra) => {
                if let Some(extras) = &mut self.extras {
                    Arc::make_mut(extras).insert(id, extra);
                }
            }
            Change::Removed(id) => {
                if let Some(extras) = &mut self.extras {
                    Arc::make_mut(extras).remove(&id);
                }
            }
        }
    }
}

impl Task {
    fn log(&self, level: Level, text: impl std::fmt::Display) {
        self.shared.log(level, format!("{}：{text}", self.name));
    }

    /// 已经登出的任务不能再改状态。
    fn status(&self, status: Status) {
        if !self.cancel.is_cancelled() {
            self.shared.send(Event::Status(self.key.clone(), status));
        }
    }

    fn gc(&self, gc: Gc) {
        if !self.cancel.is_cancelled() {
            self.shared.send(Event::Gc(self.key.clone(), gc));
        }
    }

    async fn run(self, code: String, delay: Duration) {
        let cancel = self.cancel.clone();
        let last = tokio::select! {
            // 在线时由 hold 自己处理登出(要给 Steam 发登出消息),这里管的是登录途中和等重连时
            () = async { cancel.cancelled().await; sleep(Duration::from_secs(5)).await } => None,
            last = async {
                if !delay.is_zero() {
                    self.status(Status::Queued);
                    self.unless_stopped(sleep(delay)).await?;
                }
                self.keep_online(code).await
            } => last,
        };
        if self.cancel.is_cancelled() {
            return;
        }
        self.shared.live.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key);
        if let Some(status) = last {
            self.status(status);
        }
    }

    /// 返回最后停在什么状态。
    async fn keep_online(&self, mut code: String) -> Option<Status> {
        let mut retry = Retry::new(&self.shared.comeback);
        loop {
            retry.begin();
            self.status(if retry.reconnecting() { Status::Reconnecting } else { Status::Connecting });
            let result = tokio::select! {
                () = self.cancel.cancelled() => return None,
                result = self.attempt(std::mem::take(&mut code)) => result,
            };
            let failure = match result {
                Ok(online) => {
                    retry.connected();
                    self.shared.comeback.announce();
                    let end = self.hold(online).await;
                    self.ready.store(false, Relaxed);
                    match end {
                        End::Stopped => return None,
                        End::Fatal(failure) => failure,
                        End::Lost(failure) => {
                            self.status(Status::Reconnecting);
                            let pause = retry.lost(failure.kind);
                            self.log(Level::Warn, format!("{failure}，{} 后自动重连", spoken(pause)));
                            self.unless_stopped(retry.wait(pause)).await?;
                            continue;
                        }
                    }
                }
                Err(failure) => failure,
            };
            if failure.kind == FailKind::NeedCode {
                self.log(Level::Warn, "登录需要验证码");
                return Some(Status::NeedCode);
            }
            // 代理坏了就换一个,马上再试
            let replaced = failure.kind == FailKind::Network
                && self.unless_stopped(self.shared.replace_proxy(&self.name, Need::Login)).await?;
            let Next::Wait(pause) = retry.failed(failure.kind, replaced) else {
                self.log(Level::Error, &failure);
                return Some(Status::Failed(failure.text));
            };
            if !retry.reconnecting() {
                self.log(Level::Warn, format!("{failure}，{} 后重试", spoken(pause)));
            } else {
                self.status(Status::Reconnecting);
                if retry.tell(failure.kind) {
                    let plan = match failure.kind {
                        FailKind::RateLimited => format!("每 {}再试一次", spoken(pause)),
                        _ => "会一直自动重试，连上之前不再重复提示".to_owned(),
                    };
                    self.log(Level::Warn, format!("{failure}，{plan}"));
                }
            }
            self.unless_stopped(retry.wait(pause)).await?;
        }
    }

    /// 等它做完;期间登出返回 None。
    async fn unless_stopped<T>(&self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            () = self.cancel.cancelled() => None,
            done = work => Some(done),
        }
    }

    async fn attempt(&self, code: String) -> Result<Online, Failure> {
        self.shared.sign_on(&self.name, code, "", || self.status(Status::Queued)).await
    }

    async fn hold(&self, mut online: Online) -> End {
        let mut token = online.refresh_token();
        let steam_id = online.steam_id();
        self.learn(|facts| facts.public_ip = online.public_ip());
        self.save(|session| {
            session.steam_id.clone_from(&steam_id);
            session.refresh_token.clone_from(&token);
        });
        // 分开写:放在 if let 里会一直占着数据库
        let saved = self.shared.store().update_profile(&self.name, &steam_id, "");
        if let Err(error) = saved {
            self.log(Level::Error, error);
        }
        self.log(Level::Success, "登录成功");
        self.status(Status::Online);
        self.shared.send(Event::Changed);

        self.shared.purchase.forget_tokens(&self.key);
        let mut gc = Coordinator::default();
        let mut orders = self.orders.lock().await;
        let mut web_at = Instant::now();
        let mut web_failures = 0;
        loop {
            for (sender, lease) in gc.admit() {
                let _ = sender.send(Ok((online.wire(), lease)));
            }
            tokio::select! {
                () = self.cancel.cancelled() => {
                    online.log_off().await;
                    return End::Stopped;
                }
                Some(order) = orders.recv() => {
                    if let Order::Connect(game) = &order {
                        if gc.held().is_some() {
                            self.log(Level::Warn, "正在内购，等它结束才能换游戏或断开 GC");
                            continue;
                        }
                        self.log(Level::Info, match game {
                            Some(game) => format!("正在连接 {} GC", game.label()),
                            None => "已断开 GC".to_owned(),
                        });
                    }
                    if let Some(game) = gc.order(order) {
                        self.gc(gc.state);
                        if let Err(failure) = online.play(game).await {
                            return End::Lost(failure);
                        }
                    }
                }
                event = online.next_event() => match event {
                    Remote::Cs2(change) => {
                        match &change {
                            Change::Connected(_) => self.log(Level::Success, "已连上 CS2 GC"),
                            Change::Refused(reason) => self.log(Level::Error, format!("CS2 GC 不让连：{reason}")),
                            Change::Lost => self.log(Level::Warn, "CS2 GC 断了，正在重连"),
                            Change::Put(..) | Change::Removed(_) => {}
                        }
                        let before = gc.state;
                        gc.change(change);
                        if gc.state != before {
                            self.gc(gc.state);
                        }
                    }
                    Remote::Tf2(connected) => {
                        gc.state = if connected { Gc::On(Game::Tf2) } else { Gc::Connecting(Game::Tf2) };
                        self.gc(gc.state);
                        if connected {
                            self.log(Level::Success, "已连上 TF2 GC");
                        } else {
                            self.log(Level::Warn, "TF2 GC 断了，正在重连");
                        }
                    }
                    Remote::Tokens(tokens) => self.shared.learn_tokens(&self.key, tokens),
                    Remote::Profile { persona, country } => {
                        self.learn(|facts| facts.login_country = country);
                        self.save(|session| session.persona_name = persona);
                    }
                    Remote::Wallet { has_wallet, balance, currency } => {
                        let balance = has_wallet.then_some(balance);
                        let currency = Some(currency).filter(|id| *id > 0);
                        let country = currency.map_or("", money::country);
                        let saved = {
                            let store = self.shared.store();
                            store
                                .update_wallet(&self.name, has_wallet, balance, currency)
                                .and_then(|()| store.guess_country(&self.name, country))
                        };
                        if let Err(error) = saved {
                            self.log(Level::Error, error);
                        }
                        self.shared.send(Event::Changed);
                    }
                    Remote::LoggedOff(failure) if failure.kind == FailKind::Account => return End::Fatal(failure),
                    Remote::LoggedOff(failure) => return End::Lost(failure),
                    Remote::Closed => {
                        let text = "和 Steam 的连接断了".to_owned();
                        return End::Lost(Failure { kind: FailKind::Network, text });
                    }
                },
                () = sleep_until(web_at) => {
                    web_at = self.renew_web(&mut online, &mut token, &mut web_failures).await;
                    self.ready.store(true, Relaxed);
                }
                () = self.refresh.notified() => {
                    web_at = self.renew_web(&mut online, &mut token, &mut web_failures).await;
                }
            }
        }
    }

    /// 换网页 cookie,返回下次什么时候换。
    async fn renew_web(&self, online: &mut Online, token: &mut String, failures: &mut u32) -> Instant {
        match online.web_login(token).await {
            Ok(login) => {
                *failures = 0;
                if let Some(fresh) = login.refresh_token {
                    *token = fresh;
                }
                self.save(|session| {
                    session.refresh_token.clone_from(token);
                    session.cookie_header = login.cookie_header;
                });
                let now = Local::now();
                let first = self.learn(|facts| facts.web.replace((now, now + WEB_REFRESH)).is_none());
                if first {
                    // 不耽误登录,查不到也没关系
                    tokio::spawn(super::history::learn_country(Arc::clone(&self.shared), self.name.clone()));
                }
                Instant::now() + WEB_REFRESH
            }
            Err(failure) => {
                *failures += 1;
                if *failures == 1 {
                    self.log(Level::Warn, format!("网页登录没成功（手机确认要用）：{failure}"));
                }
                Instant::now() + (WEB_RETRY * *failures).min(Duration::from_secs(1800))
            }
        }
    }

    /// 记下只在这次运行里有用的事,并让详情页更新。
    fn learn<T>(&self, change: impl FnOnce(&mut Facts) -> T) -> T {
        let value = change(self.shared.facts().entry(self.key.clone()).or_default());
        self.shared.send(Event::Session);
        value
    }

    fn save(&self, change: impl FnOnce(&mut Session)) {
        let store = self.shared.store();
        let result = store.session(&self.name).and_then(|session| {
            let mut session = session.unwrap_or_default();
            session.account_name.clone_from(&self.name);
            change(&mut session);
            store.put_session(&session)
        });
        if let Err(error) = result {
            self.log(Level::Error, format!("登录状态没存上：{error}"));
        }
        self.shared.send(Event::Session);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn everyone_waiting_for_the_gc_gets_an_answer() {
        use tokio::sync::oneshot::channel;

        let mut gc = Coordinator::default();
        let ((first, one), (second, two)) = (channel(), channel());
        assert_eq!(gc.order(Order::Extras(first)), Some(Some(Game::Cs2)), "第一个来问的要进游戏");
        assert_eq!(gc.order(Order::Extras(second)), None);
        gc.change(Change::Refused("维护".into()));
        assert_eq!(one.blocking_recv().unwrap(), Err("维护".to_owned()));
        assert!(two.blocking_recv().unwrap().is_err());
        assert_eq!(gc.state, Gc::Off);

        let (gone, _) = channel();
        assert!(gc.order(Order::Extras(gone)).is_some());
        let (third, three) = channel();
        assert!(gc.order(Order::Extras(third)).is_some(), "前一个没等到就走了,要重新进");
        gc.change(Change::Connected(Extras::new()));
        assert!(three.blocking_recv().unwrap().unwrap().is_empty());

        gc.change(Change::Put(5, steam::cs2::Extra { seed: Some(1), ..Default::default() }));
        let (fourth, four) = channel();
        assert_eq!(gc.order(Order::Extras(fourth)), None);
        assert_eq!(four.blocking_recv().unwrap().unwrap()[&5].seed, Some(1));
    }

    #[test]
    fn switching_games_drops_the_old_connection() {
        let mut gc = Coordinator::default();
        assert_eq!(gc.order(Order::Connect(None)), None);
        assert_eq!(gc.order(Order::Connect(Some(Game::Cs2))), Some(Some(Game::Cs2)));
        gc.change(Change::Connected(Extras::new()));
        assert_eq!(gc.order(Order::Connect(Some(Game::Cs2))), None, "已经连着");
        assert_eq!(gc.order(Order::Connect(Some(Game::Tf2))), Some(Some(Game::Tf2)));
        assert_eq!((gc.state, gc.extras.is_none()), (Gc::Connecting(Game::Tf2), true));

        let (ask, answer) = tokio::sync::oneshot::channel();
        assert_eq!(gc.order(Order::Extras(ask)), Some(Some(Game::Cs2)), "看库存要换回 CS2");
        assert_eq!(gc.order(Order::Connect(None)), Some(None));
        assert!(answer.blocking_recv().unwrap().is_err());
        assert_eq!(gc.state, Gc::Off);
    }

    /// 内购用着的时候,别的事不能让账号换游戏。
    #[test]
    fn games_do_not_change_while_someone_is_buying() {
        use tokio::sync::oneshot::channel;

        let mut gc = Coordinator::default();
        let ((one, _first), (two, second)) = (channel(), channel());
        assert_eq!(gc.order(Order::Enter(Game::Tf2, one)), Some(Some(Game::Tf2)));
        assert!(gc.admit().is_empty(), "还没连上");
        assert_eq!(gc.order(Order::Enter(Game::Cs2, two)), None);
        assert!(second.blocking_recv().unwrap().is_err());
        assert_eq!(gc.order(Order::Connect(Some(Game::Cs2))), None);
        gc.state = Gc::On(Game::Tf2);
        let admitted = gc.admit();
        assert_eq!((admitted.len(), gc.admit().len()), (1, 0));
        let lease = admitted[0].1.clone();
        drop(admitted);

        let (ask, answer) = channel();
        assert_eq!(gc.order(Order::Extras(ask)), None);
        assert!(answer.blocking_recv().unwrap().is_err());
        assert_eq!(gc.order(Order::Connect(None)), None);
        assert_eq!(gc.state, Gc::On(Game::Tf2));
        drop(lease);
        assert_eq!(gc.order(Order::Connect(Some(Game::Cs2))), Some(Some(Game::Cs2)), "用完就能换");

        // 等不及走了的不算
        let (gone, left) = channel();
        drop(left);
        assert_eq!(gc.order(Order::Enter(Game::Tf2, gone)), None);
        let (three, _third) = channel();
        assert_eq!(gc.order(Order::Enter(Game::Cs2, three)), None, "已经在连了");
        let (ask, answer) = channel();
        assert_eq!(gc.order(Order::Extras(ask)), None, "不能重新进游戏");
        gc.change(Change::Connected(Extras::new()));
        assert!(answer.blocking_recv().unwrap().is_ok());
        assert_eq!(gc.admit().len(), 1);
    }

    #[test]
    fn only_client_tokens_are_used() {
        let token = |json: &str| format!("x.{}.y", URL_SAFE_NO_PAD.encode(json));
        let later = totp::now() + 100;
        assert!(usable_token(&token(&format!(r#"{{"iss":"steam","aud":["client","web"],"exp":{later}}}"#))));
        assert!(!usable_token(&token(&format!(r#"{{"iss":"steam","aud":["mobile"],"exp":{later}}}"#))));
        assert!(!usable_token(&token(r#"{"iss":"steam","aud":["client"],"exp":1}"#)));
        assert!(!usable_token(""));
    }

    proptest::proptest! {
        /// 有人在内购时,随便来什么请求都不会让账号换游戏;等的人走了以后才能换。
        #[test]
        fn a_lease_pins_the_game(steps in proptest::collection::vec((0..3_u8, 0..3_u8), 0..25), tf2: bool) {
            use tokio::sync::oneshot::channel;

            let mut gc = Coordinator::default();
            let mine = if tf2 { Game::Tf2 } else { Game::Cs2 };
            let game = |at| [None, Some(Game::Cs2), Some(Game::Tf2)][usize::from(at)];
            let (enter, _waiting) = channel();
            gc.order(Order::Enter(mine, enter));
            if tf2 { gc.state = Gc::On(mine) } else { gc.change(Change::Connected(Extras::new())) }
            let lease = gc.admit().remove(0).1;
            let (mut entered, mut asked) = (Vec::new(), Vec::new());
            for (what, at) in steps {
                let moved = match what {
                    0 => gc.order(Order::Connect(game(at))),
                    1 => {
                        let (ask, answer) = channel();
                        asked.push(answer);
                        gc.order(Order::Extras(ask))
                    }
                    _ => {
                        let (enter, admission) = channel();
                        entered.push(admission);
                        gc.order(Order::Enter(game(at).unwrap_or(mine), enter))
                    }
                };
                proptest::prop_assert_eq!(moved, None);
                proptest::prop_assert_eq!(gc.state, Gc::On(mine));
            }
            proptest::prop_assert!(asked.iter_mut().all(|one| one.try_recv().is_ok()), "来问的都要有答复");
            drop((lease, gc.admit(), entered));
            proptest::prop_assert_eq!(gc.order(Order::Connect(None)), Some(None));
        }
    }
}
