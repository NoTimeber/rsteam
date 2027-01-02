//! 登录失败或掉线后什么时候再试。

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use steam::session::FailKind;
use tokio::sync::watch;
use tokio::time::{Instant, sleep, sleep_until};

/// 手动登录碰到网络问题时再试几次
const FIRST_RETRIES: u32 = 2;
const FIRST_DELAY: Duration = Duration::from_millis(1500);
/// 掉线后很快重连一次,再失败就越等越久
const RECONNECT_FIRST: Duration = Duration::from_secs(5);
const RECONNECT_BASE: Duration = Duration::from_secs(60);
const RECONNECT_MAX: Duration = Duration::from_secs(600);
/// 被 Steam 限制登录时
const LIMITED: Duration = Duration::from_secs(1800);
/// 别的账号连上了也至少等这么久,免得代理坏了的账号跟着别人一遍遍试
const EARLY_MIN: Duration = Duration::from_secs(30);
/// 自动重试的账号之间错开多久
const TURN_GAP: Duration = Duration::from_secs(3);

fn reconnect_delay(failures: u32) -> Duration {
    match failures {
        0 => RECONNECT_FIRST,
        _ => (RECONNECT_BASE * 2_u32.saturating_pow(failures - 1).min(64)).min(RECONNECT_MAX),
    }
}

/// 所有账号共用:谁连上了告诉大家,重试时排队。
pub struct Comeback {
    online: watch::Sender<u64>,
    next_turn: Mutex<Option<Instant>>,
}

impl Default for Comeback {
    fn default() -> Self {
        Self { online: watch::Sender::new(0), next_turn: Mutex::default() }
    }
}

impl Comeback {
    /// 有账号连上了,别的不用再干等。
    pub fn announce(&self) {
        self.online.send_modify(|count| *count += 1);
    }

    async fn turn(&self) {
        let at = {
            let mut next = self.next_turn.lock().unwrap_or_else(PoisonError::into_inner);
            let at = next.unwrap_or_else(Instant::now).max(Instant::now());
            *next = Some(at + TURN_GAP);
            at
        };
        sleep_until(at).await;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pause {
    time: Duration,
    /// 别的账号连上了就提前结束
    early: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    /// 停下来告诉用户
    Stop,
    Wait(Pause),
}

/// 一个账号的重试。
pub struct Retry<'c> {
    comeback: &'c Comeback,
    online: watch::Receiver<u64>,
    /// 登录成功过:断了就一直试到连上为止
    been_online: bool,
    failures: u32,
    /// 这次断开期间已经说过的原因
    told: Option<FailKind>,
}

impl<'c> Retry<'c> {
    pub fn new(comeback: &'c Comeback) -> Self {
        let online = comeback.online.subscribe();
        Self { comeback, online, been_online: false, failures: 0, told: None }
    }

    pub fn reconnecting(&self) -> bool {
        self.been_online
    }

    /// 马上要试一次;从这时起谁连上了都算。
    pub fn begin(&mut self) {
        self.online.borrow_and_update();
    }

    pub fn connected(&mut self) {
        (self.been_online, self.failures, self.told) = (true, 0, None);
    }

    /// 在线时断了。
    pub fn lost(&self, kind: FailKind) -> Pause {
        match kind {
            FailKind::RateLimited => Pause { time: LIMITED, early: false },
            _ => Pause { time: reconnect_delay(0), early: false },
        }
    }

    /// 登录没成。`replaced`:刚换了代理,值得马上再试。
    pub fn failed(&mut self, kind: FailKind, replaced: bool) -> Next {
        match kind {
            FailKind::RateLimited if self.been_online => Next::Wait(Pause { time: LIMITED, early: false }),
            FailKind::Network => {
                self.failures += 1;
                let quick = !self.been_online && self.failures <= FIRST_RETRIES;
                if quick || replaced {
                    return Next::Wait(Pause { time: FIRST_DELAY, early: false });
                }
                if !self.been_online {
                    return Next::Stop;
                }
                Next::Wait(Pause { time: reconnect_delay(self.failures), early: true })
            }
            _ => Next::Stop,
        }
    }

    /// 一直重试时要不要写日志:断开期间同样的原因只说一次。
    pub fn tell(&mut self, kind: FailKind) -> bool {
        self.told.replace(kind) != Some(kind)
    }

    pub async fn wait(&mut self, pause: Pause) {
        if pause.early {
            let until = Instant::now() + pause.time;
            sleep(pause.time.min(EARLY_MIN)).await;
            tokio::select! {
                () = sleep_until(until) => {}
                Ok(()) = self.online.changed() => {}
            }
        } else {
            sleep(pause.time).await;
        }
        if self.been_online {
            self.comeback.turn().await;
        }
    }
}

pub fn spoken(pause: Pause) -> String {
    match pause.time.as_secs() {
        seconds if seconds >= 60 => format!("{} 分钟", seconds / 60),
        seconds => format!("{} 秒", seconds.max(1)),
    }
}

#[cfg(test)]
mod tests {
    use tokio::task::JoinSet;

    use super::*;

    fn seconds(next: Next) -> u64 {
        let Next::Wait(pause) = next else { panic!("不该停") };
        pause.time.as_secs()
    }

    #[test]
    fn accounts_that_were_online_never_give_up() {
        let comeback = Comeback::default();
        let mut retry = Retry::new(&comeback);
        retry.connected();
        assert_eq!(retry.lost(FailKind::Network).time.as_secs(), 5);
        let delays: Vec<u64> = (0..7).map(|_| seconds(retry.failed(FailKind::Network, false))).collect();
        assert_eq!(delays, [60, 120, 240, 480, 600, 600, 600]);
        for _ in 0..1000 {
            assert_eq!(seconds(retry.failed(FailKind::Network, false)), 600);
        }
        retry.connected();
        assert_eq!(seconds(retry.failed(FailKind::Network, false)), 60, "连上过就从头算");
    }

    #[test]
    fn a_first_login_gives_up_soon() {
        let comeback = Comeback::default();
        let mut manual = Retry::new(&comeback);
        assert_eq!(seconds(manual.failed(FailKind::Network, false)), 1);
        assert_eq!(seconds(manual.failed(FailKind::Network, false)), 1);
        assert_eq!(manual.failed(FailKind::Network, false), Next::Stop);
        assert!(!manual.reconnecting());
        assert_eq!(Retry::new(&comeback).failed(FailKind::RateLimited, false), Next::Stop);
    }

    #[test]
    fn hopeless_ones_stop_at_once() {
        let comeback = Comeback::default();
        use FailKind::*;
        for kind in [NeedCode, WrongCode, WrongPassword, TokenRejected, Account, NoProxy] {
            let mut retry = Retry::new(&comeback);
            retry.connected();
            assert_eq!(retry.failed(kind, false), Next::Stop, "{kind:?}");
        }
    }

    #[test]
    fn the_same_reason_is_told_once_per_outage() {
        let comeback = Comeback::default();
        let mut retry = Retry::new(&comeback);
        let mut told = |kinds: &[FailKind]| kinds.iter().filter(|kind| retry.tell(**kind)).count();
        assert_eq!(told(&[FailKind::Network; 500]), 1);
        assert_eq!(told(&[FailKind::RateLimited, FailKind::RateLimited]), 1);
        retry.connected();
        assert!(retry.tell(FailKind::RateLimited));
    }

    /// 断网两小时,网络一恢复:先连上一个,其他的跟着,每个错开 3 秒;被限制的不提前。
    #[tokio::test(start_paused = true)]
    async fn one_account_coming_back_brings_the_others() {
        let comeback: &Comeback = Box::leak(Box::default());
        let started = Instant::now();
        let back_at = started + Duration::from_secs(7200);
        let account = move |index: u64| async move {
            let mut retry = Retry::new(comeback);
            retry.connected();
            // 掉线的时间略有先后
            sleep(Duration::from_secs(index * 20)).await;
            retry.wait(retry.lost(FailKind::Network)).await;
            loop {
                retry.begin();
                if Instant::now() >= back_at {
                    comeback.announce();
                    return Instant::now() - back_at;
                }
                let Next::Wait(pause) = retry.failed(FailKind::Network, false) else { panic!("不该停") };
                retry.wait(pause).await;
            }
        };
        let limited = async {
            sleep(Duration::from_secs(7100)).await;
            let mut retry = Retry::new(comeback);
            retry.connected();
            let Next::Wait(pause) = retry.failed(FailKind::RateLimited, false) else { panic!("不该停") };
            retry.wait(pause).await;
            started.elapsed().as_secs()
        };
        let (mut times, limited) = tokio::join!((0..10).map(account).collect::<JoinSet<_>>().join_all(), limited);
        times.sort();
        assert!(times.windows(2).all(|pair| pair[1] - pair[0] >= TURN_GAP), "{times:?}");
        assert!(times[9] - times[0] <= EARLY_MIN + TURN_GAP * 10, "{times:?}");
        assert!(limited >= 7100 + LIMITED.as_secs(), "{limited}");
    }

    proptest::proptest! {
        /// 连上过的账号碰到网络问题永远不放弃;等待时间越来越长,最多 10 分钟(1341b4e)。
        #[test]
        fn network_trouble_never_ends_a_session(failures in 1..300_usize, replaced: bool) {
            let comeback = Comeback::default();
            let mut retry = Retry::new(&comeback);
            retry.connected();
            let mut last = Duration::ZERO;
            for _ in 0..failures {
                let Next::Wait(pause) = retry.failed(FailKind::Network, replaced) else { panic!("不该停") };
                proptest::prop_assert!(pause.time >= last && pause.time <= RECONNECT_MAX);
                last = pause.time;
            }
        }
    }

    /// 等待时间对所有失败次数都在 5 秒到 10 分钟之间,而且只增不减:第 5 次起固定是 10 分钟,前面的逐个查。
    #[test]
    fn delays_are_bounded_for_every_count() {
        let mut last = Duration::ZERO;
        for failures in (0..100).chain([1 << 20, u32::MAX]) {
            let delay = reconnect_delay(failures);
            assert!(delay >= last && (RECONNECT_FIRST..=RECONNECT_MAX).contains(&delay), "{failures}");
            last = delay;
        }
    }
}
