//! 不能中途打断的活(付款、发货、上架这类)。关软件、换新版要重启,都得等它们做完。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use cpui::Waker;

use super::{Core, Shared};

#[derive(Default)]
struct State {
    /// 正在做的活 → 有几件
    running: BTreeMap<&'static str, usize>,
    /// 马上要关闭或重启,不再开始新的
    closed: bool,
}

#[derive(Default)]
pub struct Work {
    state: Mutex<State>,
    /// 都做完时叫醒界面:窗口最小化时不会自己重画
    waker: OnceLock<Waker>,
}

/// 一件正在做的活,丢掉就是做完了。
pub struct Busy {
    work: Arc<Work>,
    label: &'static str,
}

impl Work {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set_waker(&self, waker: &Waker) {
        self.waker.get_or_init(|| waker.clone());
    }

    /// 要关了就是 `None`,这时不能开始。
    fn begin(self: &Arc<Self>, label: &'static str) -> Option<Busy> {
        let mut state = self.state();
        if state.closed {
            return None;
        }
        *state.running.entry(label).or_default() += 1;
        Some(Busy { work: Arc::clone(self), label })
    }

    /// 没有活在做才关得上,关上后不再开始新的。
    fn close(&self) -> bool {
        let mut state = self.state();
        let idle = state.running.is_empty();
        state.closed |= idle;
        idle
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut state = self.work.state();
        if let Some(count) = state.running.get_mut(self.label) {
            *count -= 1;
            if *count == 0 {
                state.running.remove(self.label);
            }
        }
        let idle = state.running.is_empty();
        drop(state);
        if idle && let Some(waker) = self.work.waker.get() {
            waker.wake();
        }
    }
}

impl Shared {
    pub(super) fn begin(&self, label: &'static str) -> Option<Busy> {
        self.work.begin(label)
    }
}

impl Core {
    /// 同 `spawn`,做完之前关软件会先问,也不会为了更新重启。
    pub(super) fn spawn_work(&mut self, label: &'static str, work: impl Future<Output = ()> + Send + 'static) {
        if let Some(busy) = self.shared.begin(label) {
            self.spawn(async move {
                let _busy = busy;
                work.await;
            });
        }
    }

    /// 正在做的、不能打断的活。
    pub fn working(&self) -> Vec<&'static str> {
        self.shared.work.state().running.keys().copied().collect()
    }

    /// 准备关闭或重启:有活在做就是 false。关上后要么退出,要么 [`Core::reopen_work`]。
    pub fn close_work(&self) -> bool {
        self.shared.work.close()
    }

    /// 不再开始新的,手上的接着做完。
    pub fn drain_work(&self) {
        self.shared.work.state().closed = true;
    }

    #[cfg(test)]
    pub fn pretend_working(&self, label: &'static str) -> Option<Busy> {
        self.shared.begin(label)
    }

    pub fn reopen_work(&self) {
        self.shared.work.state().closed = false;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closes_only_when_nothing_runs() {
        let work = Arc::new(Work::default());
        let (one, two) = (work.begin("买游戏"), work.begin("买游戏"));
        assert!(!work.close());
        drop(one);
        assert!(!work.close(), "还有一件");
        drop(two);
        assert!(work.close());
        assert!(work.begin("买游戏").is_none(), "关上后不能开始新的");
        work.state().closed = false;
        let one = work.begin("买游戏");
        work.state().closed = true;
        assert!(!work.close(), "手上的还没做完");
        assert!(work.begin("上架").is_none(), "没关上也不能开始新的");
        drop(one);
        assert!(work.close());
    }

    proptest::proptest! {
        /// 随便怎么开始、做完、关、重开:有活在做就关不上,关上后不开始新的(1b7af41、4800075)。
        #[test]
        fn closing_waits_for_everything(steps in proptest::collection::vec(0..5_u8, 0..60)) {
            let work = Arc::new(Work::default());
            let (mut running, mut closed) = (Vec::new(), false);
            for step in steps {
                match step {
                    0 | 1 => {
                        let busy = work.begin(if step == 0 { "买游戏" } else { "上架" });
                        proptest::prop_assert_eq!(busy.is_some(), !closed);
                        running.extend(busy);
                    }
                    2 => drop(running.pop()),
                    3 => {
                        proptest::prop_assert_eq!(work.close(), running.is_empty());
                        closed |= running.is_empty();
                    }
                    _ => {
                        work.state().closed = false;
                        closed = false;
                    }
                }
            }
        }
    }
}
