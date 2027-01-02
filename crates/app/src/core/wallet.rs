//! 批量兑换钱包充值码。在线的账号直接用它的网页登录;不在线的临时登录一次,兑完就登出,不改账号的在线状态。
//! 每个码只提交一次,提交前先记下来,没等到结果的留着等用户核实。

use std::time::Duration;

use steam::checkout::Checkout;
use steam::redeem::Redeemed;
use steam::session::{FailKind, Failure, Online};
use store::{UnsureCode, account_key, code_key};
use tokio::time::{sleep, timeout};

use super::pool::Need;
use super::{Core, Event, Shared, online};
use crate::log::Level;

/// 账号正在登录或重连时等它多久
const READY_TRIES: u32 = 45;
const READY_GAP: Duration = Duration::from_secs(1);
const WEB_LOGIN_TIMEOUT: Duration = Duration::from_secs(30);
const HELD: &str = "这个码上次提交后没等到结果，先核实，没有再提交";

/// 要兑换的一条。
#[derive(Clone)]
pub struct Job {
    /// 结果表里第几行
    pub at: usize,
    pub name: String,
    /// 没填就用保存的登录
    pub password: String,
    pub code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum State {
    Queued,
    /// 正在做什么
    Running(&'static str),
    /// 兑换后的余额,Steam 没给为空
    Done(String),
    /// 没兑换成
    Failed(String),
    /// 提交了,没等到结果
    Unsure(String),
}

pub enum WalletEvent {
    /// 结果表第几行、到哪一步了
    Progress(usize, State),
}

/// 一个账号和它要兑的码。
struct Batch {
    name: String,
    password: String,
    jobs: Vec<Job>,
}

/// 同一个账号的归到一起:只登录一次,码一个个兑。
fn batches(jobs: Vec<Job>) -> Vec<Batch> {
    let mut batches: Vec<Batch> = Vec::new();
    for job in jobs {
        let key = account_key(&job.name);
        match batches.iter_mut().find(|batch| account_key(&batch.name) == key) {
            Some(batch) => {
                if batch.password.is_empty() {
                    batch.password.clone_from(&job.password);
                }
                batch.jobs.push(job);
            }
            None => batches.push(Batch { name: job.name.clone(), password: job.password.clone(), jobs: vec![job] }),
        }
    }
    batches
}

fn explain(failure: Failure) -> String {
    match failure.kind {
        FailKind::NeedCode => "登录需要验证码：手机令牌要先导入 maFile，邮箱验证码要先在账户页登录".to_owned(),
        _ => format!("登录没成功：{failure}"),
    }
}

impl Core {
    /// 兑换这些码,同时最多 `threads` 个账号。真的会用掉充值码。
    pub fn redeem_codes(&mut self, jobs: Vec<Job>, threads: usize) {
        self.for_each_work("充值码兑换", batches(jobs), threads, async |shared, batch: Batch| {
            shared.redeem(batch).await;
        });
    }

    /// 提交了、还没核实结果的。
    pub fn unsure_codes(&self) -> Result<Vec<UnsureCode>, String> {
        self.store().unsure_codes().map_err(|error| error.to_string())
    }

    /// 用户说这个码已经核实过了。
    pub fn forget_code(&self, code: &str) -> Result<(), String> {
        self.store().remove_unsure_code(code).map_err(|error| error.to_string())
    }
}

impl Shared {
    fn redeeming(&self, at: usize, state: State) {
        self.send(Event::Wallet(WalletEvent::Progress(at, state)));
    }

    async fn redeem(&self, batch: Batch) {
        let Batch { name, password, jobs } = batch;
        let step = |text| jobs.iter().for_each(|job| self.redeeming(job.at, State::Running(text)));
        let (checkout, session) = match self.redeem_login(&name, &password, &step).await {
            Ok(ready) => ready,
            Err(reason) => {
                jobs.iter().for_each(|job| self.redeeming(job.at, State::Failed(reason.clone())));
                return;
            }
        };
        self.redeem_each(&name, &jobs, &checkout).await;
        if let Some(session) = session {
            session.log_off().await;
        }
    }

    /// 能用来兑换的网页登录;临时登录的连接也一起返回,用完要登出。
    async fn redeem_login(
        &self,
        name: &str,
        password: &str,
        step: &(impl Fn(&'static str) + Sync),
    ) -> Result<(Checkout, Option<Online>), String> {
        // 软件里已经登录的不能再登一次,会把原来的顶下线
        if online::is_live(self, name) {
            step("等账号连上 Steam");
            for _ in 0..READY_TRIES {
                if online::is_ready(self, name) {
                    step("正在取网页登录");
                    return Ok((self.sign_in(name).await?.0, None));
                }
                if !online::is_live(self, name) {
                    break;
                }
                sleep(READY_GAP).await;
            }
            return Err("账号正在登录或重连，一直没连上，等它在线后再试".to_owned());
        }
        step("正在登录");
        let mut session = self.redeem_sign_on(name, password, step).await.map_err(explain)?;
        match self.temporary_checkout(name, &mut session).await {
            Ok(checkout) => Ok((checkout, Some(session))),
            Err(reason) => {
                session.log_off().await;
                Err(reason)
            }
        }
    }

    /// 临时登录;代理坏了换一个再试一次。
    async fn redeem_sign_on(
        &self,
        name: &str,
        password: &str,
        step: &(impl Fn(&'static str) + Sync),
    ) -> Result<Online, Failure> {
        let queued = || step("代理限制了登录速度，排队中");
        match self.sign_on(name, String::new(), password, queued).await {
            Err(failure) if failure.kind == FailKind::Network && self.replace_proxy(name, Need::Login).await => {
                self.sign_on(name, String::new(), password, queued).await
            }
            result => result,
        }
    }

    async fn temporary_checkout(&self, name: &str, session: &mut Online) -> Result<Checkout, String> {
        let token = session.refresh_token();
        let login = timeout(WEB_LOGIN_TIMEOUT, session.web_login(&token)).await;
        let login =
            login.map_err(|_| "网页登录超时".to_owned())?.map_err(|error| format!("网页登录没成功：{error}"))?;
        if let Some(fresh) = login.refresh_token {
            self.keep_token(name, &session.steam_id(), fresh);
        }
        let proxy = self.web_proxy(name).await?;
        let checkout = Checkout::new(proxy.as_ref(), &login.cookie_header)?;
        Ok(checkout.sign_in(async |_| None).await?.0)
    }

    /// Steam 换了新的登录令牌,旧的可能就不能用了:名单里的账号要存下来。
    fn keep_token(&self, name: &str, steam_id: &str, token: String) {
        let store = self.store();
        let key = account_key(name);
        let save = || {
            if !store.accounts()?.iter().any(|account| account.key() == key) {
                return Ok(());
            }
            let mut session = store.session(name)?.unwrap_or_default();
            name.clone_into(&mut session.account_name);
            steam_id.clone_into(&mut session.steam_id);
            session.refresh_token = token;
            store.put_session(&session)
        };
        let saved: store::Result<()> = save();
        if let Err(error) = saved {
            self.log(Level::Warn, format!("{name}：新的登录令牌没存上：{error}"));
        }
    }

    /// 一个个兑;被限流了,这个账号后面的就不提交了。
    async fn redeem_each(&self, name: &str, jobs: &[Job], checkout: &Checkout) {
        let mut limited = false;
        for job in jobs {
            if limited {
                self.redeeming(job.at, State::Failed("这个账号刚被 Steam 限流，没有提交".to_owned()));
                continue;
            }
            self.redeeming(job.at, State::Running("正在兑换"));
            let result = self.redeem_once(name, &job.code, checkout.redeem(&job.code)).await;
            limited = matches!(result, Redeemed::Limited(_));
            self.redeeming(
                job.at,
                match result {
                    Redeemed::Done { balance } => State::Done(balance),
                    Redeemed::Failed(reason) | Redeemed::Limited(reason) => State::Failed(reason),
                    Redeemed::Unsure(reason) => State::Unsure(reason),
                },
            );
        }
    }

    /// 先记成待核实再提交,有明确结果才划掉。上次没核实的码不再提交。
    async fn redeem_once(&self, name: &str, code: &str, submit: impl Future<Output = Redeemed>) -> Redeemed {
        let unsure = |reason: &str| UnsureCode {
            name: name.to_owned(),
            code: code.to_owned(),
            reason: reason.to_owned(),
            at: chrono::Utc::now().timestamp(),
        };
        {
            // 查和记之间不放开锁,同一个码不会从两处一起提交
            let store = self.store();
            match store.unsure_codes() {
                Ok(known) if known.iter().any(|one| code_key(&one.code) == code_key(code)) => {
                    return Redeemed::Failed(HELD.to_owned());
                }
                Ok(_) => {}
                Err(error) => return Redeemed::Failed(format!("读不出待核实的充值码，没有提交：{error}")),
            }
            if let Err(error) = store.save_unsure_code(unsure("兑换时软件关了")) {
                return Redeemed::Failed(format!("存不下兑换记录，没有提交：{error}"));
            }
        }
        let result = submit.await;
        let saved = match &result {
            // 存不上也不要紧,前面那条还在
            Redeemed::Unsure(reason) => self.store().save_unsure_code(unsure(reason)),
            _ => self.store().remove_unsure_code(code),
        };
        if let Err(error) = saved {
            self.log(Level::Warn, format!("{name}：待核实的充值码记录没更新：{error}"));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use store::Store;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn job(at: usize, name: &str, password: &str, code: &str) -> Job {
        Job { at, name: name.into(), password: password.into(), code: code.into() }
    }

    fn states(core: &Core) -> Vec<(usize, State)> {
        let events = core.drain().into_iter();
        events
            .filter_map(|event| match event {
                Event::Wallet(WalletEvent::Progress(at, state)) => Some((at, state)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn one_login_for_each_account() {
        let jobs = vec![job(0, "a", "", "1"), job(1, "b", "x", "2"), job(2, "A", "pw", "3")];
        let batches = batches(jobs);
        let seen: Vec<_> = batches
            .iter()
            .map(|one| (one.name.as_str(), one.password.as_str(), one.jobs.iter().map(|job| job.at).collect()))
            .collect();
        assert_eq!(seen, [("a", "pw", vec![0, 2]), ("b", "x", vec![1])]);
    }

    /// 本机假商店:按收到的先后回话,空的是直接断开。返回收到的码。
    async fn store_with(replies: &'static [&'static str]) -> (Checkout, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut checkout = Checkout::new(None, "sessionid=sid").unwrap();
        checkout.set_store(&format!("http://{}", listener.local_addr().unwrap()));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = Arc::clone(&seen);
        tokio::spawn(async move {
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                while !request.ends_with("&sessionid=sid") {
                    let mut chunk = [0; 4096];
                    let count = stream.read(&mut chunk).await.unwrap();
                    request.push_str(std::str::from_utf8(&chunk[..count]).unwrap());
                }
                let code = request.split("wallet_code=").nth(1).unwrap().split('&').next().unwrap();
                log.lock().unwrap().push(code.to_owned());
                if !reply.is_empty() {
                    let head =
                        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", reply.len());
                    stream.write_all(format!("{head}{reply}").as_bytes()).await.unwrap();
                }
            }
        });
        (checkout, seen)
    }

    #[tokio::test]
    async fn every_code_is_sent_once_and_lost_answers_are_kept() {
        let core = Core::new(Store::in_memory().unwrap());
        let (checkout, seen) = store_with(&[
            r#"{"success":1,"formattednewwalletbalance":"$15.00"}"#,
            "",
            r#"{"success":2,"detail":14}"#,
            r#"{"success":2,"detail":53}"#,
        ])
        .await;
        let codes = ["GOOD", "LOST", "l-o-s-t", "BAD", "LIMIT", "LATER"];
        let jobs: Vec<Job> = codes.iter().enumerate().map(|(at, code)| job(at, "Fake", "", code)).collect();
        core.shared.redeem_each("Fake", &jobs, &checkout).await;

        assert_eq!(*seen.lock().unwrap(), ["GOOD", "LOST", "BAD", "LIMIT"], "没核实的和限流之后的都不提交");
        let last: Vec<State> =
            states(&core).into_iter().map(|(_, state)| state).filter(|one| !matches!(one, State::Running(_))).collect();
        assert_eq!(last[0], State::Done("$15.00".into()));
        assert!(matches!(&last[1], State::Unsure(_)));
        assert_eq!(last[2], State::Failed(HELD.into()));
        assert!(matches!(&last[3], State::Failed(reason) if reason.contains("无效")));
        assert!(matches!(&last[4], State::Failed(reason) if reason.contains("限流")));
        assert!(matches!(&last[5], State::Failed(reason) if reason.contains("没有提交")));

        let known = core.unsure_codes().unwrap();
        assert_eq!((known.len(), known[0].name.as_str(), known[0].code.as_str()), (1, "Fake", "LOST"));
        core.forget_code("LOST").unwrap();
        assert!(core.unsure_codes().unwrap().is_empty());
    }

    #[tokio::test]
    async fn codes_are_written_down_before_they_are_sent() {
        let core = Core::new(Store::in_memory().unwrap());
        let shared = &core.shared;
        let result = shared
            .redeem_once("Fake", "AAAAA", async {
                assert_eq!(shared.store().unsure_codes().unwrap()[0].code, "AAAAA");
                Redeemed::Done { balance: String::new() }
            })
            .await;
        assert_eq!(result, Redeemed::Done { balance: String::new() });
        assert!(core.unsure_codes().unwrap().is_empty());
        // 记不下来就不提交
        core.store().set_setting("desktop.wallet.unsure", &"坏的").unwrap();
        let result = shared.redeem_once("Fake", "BBBBB", async { panic!("不该提交") }).await;
        assert!(matches!(result, Redeemed::Failed(reason) if reason.contains("没有提交")));
    }

    fn finish(core: &Core, count: usize) -> Vec<(usize, State)> {
        let (started, mut seen) = (Instant::now(), Vec::new());
        while started.elapsed() < Duration::from_secs(20) {
            seen.extend(states(core).into_iter().filter(|(_, state)| !matches!(state, State::Running(_))));
            if seen.len() >= count {
                return seen;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("没等到结果");
    }

    /// 登录不了的账号,它的码一个都没提交,也不会留下待核实的记录。
    #[test]
    fn accounts_that_cannot_log_in_submit_nothing() {
        let mut core = Core::new(Store::in_memory().unwrap());
        core.redeem_codes(vec![job(3, "nobody", "", "A"), job(5, "nobody", "", "B")], 3);
        let mut seen = finish(&core, 2);
        seen.sort_by_key(|(at, _)| *at);
        assert_eq!((seen[0].0, seen[1].0), (3, 5));
        assert!(seen.iter().all(|(_, state)| matches!(state, State::Failed(why) if why.contains("不在名单里"))));
        assert!(core.unsure_codes().unwrap().is_empty());
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(64))]

        /// 同一个码,不管写法、不管从几处一起来,没核实之前只提交一次。
        #[test]
        fn a_code_is_submitted_once(writes in proptest::collection::vec(0..4_usize, 1..8), lost: bool) {
            const WRITTEN: [&str; 4] = ["AAAAA-BBBBB", "aaaaabbbbb", "AAAAA BBBBB", "aAaAa-bbbbb"];
            let core = Core::new(Store::in_memory().unwrap());
            let sent = std::cell::Cell::new(0);
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().start_paused(true).build().unwrap();
            runtime.block_on(async {
                let once = |at: usize| core.shared.redeem_once("Fake", WRITTEN[at], async {
                    sent.set(sent.get() + 1);
                    sleep(Duration::from_secs(1)).await;
                    if lost { Redeemed::Unsure("超时".into()) } else { Redeemed::Done { balance: String::new() } }
                });
                futures_join(writes.iter().map(|at| once(*at)).collect()).await;
            });
            proptest::prop_assert_eq!(sent.get(), 1);
            proptest::prop_assert_eq!(core.unsure_codes().unwrap().len(), usize::from(lost));
        }
    }

    /// 在同一个线程里交替做完所有的。
    async fn futures_join<F: Future>(all: Vec<F>) {
        let mut all: Vec<_> = all.into_iter().map(|one| Some(Box::pin(one))).collect();
        std::future::poll_fn(|cx| {
            for slot in &mut all {
                if slot.as_mut().is_some_and(|one| one.as_mut().poll(cx).is_ready()) {
                    *slot = None;
                }
            }
            if all.iter().all(Option::is_none) { std::task::Poll::Ready(()) } else { std::task::Poll::Pending }
        })
        .await;
    }
}
