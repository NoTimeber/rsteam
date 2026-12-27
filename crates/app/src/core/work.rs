//! 不能中途打断的活(付款、发货、上架这类)。换新版要重启,得等它们都做完。

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{Core, Shared};

#[derive(Default)]
struct State {
    /// 正在做的活 → 有几件
    running: BTreeMap<&'static str, usize>,
    /// 马上要重启,不再开始新的
    closed: bool,
}

#[derive(Default)]
pub struct Work(Mutex<State>);

/// 一件正在做的活,丢掉就是做完了。
pub struct Busy {
    work: Arc<Work>,
    label: &'static str,
}

impl Work {
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// 要重启了就是 `None`,这时不能开始。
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
        state.closed = state.running.is_empty();
        state.closed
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
    }
}

impl Shared {
    pub(super) fn begin(&self, label: &'static str) -> Option<Busy> {
        self.work.begin(label)
    }
}

impl Core {
    /// 同 `spawn`,做完之前不会为了更新重启。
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

    /// 准备重启:有活在做就是 false。关上后要么重启,要么 [`Core::reopen_work`]。
    pub fn close_work(&self) -> bool {
        self.shared.work.close()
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
        assert!(work.begin("买游戏").is_some());
    }
}
