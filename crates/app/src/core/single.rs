//! 同一个数据文件夹只能开一个:再打开时把已经开着的窗口切到前面。

use std::fs::File;
use std::path::Path;

/// 占着数据文件夹,丢掉(或进程没了)就放开。
pub struct Claim {
    _file: Option<File>,
}

/// 占不上是 `None`,这时已经切到开着的那个,自己应该退出。
/// 前一个正在退出(比如更新后重启)时等它退完再占。
#[cfg(windows)]
pub fn claim(home: &Path, title: &str) -> Option<Claim> {
    windows::claim(&home.join("data"), windows::WAIT, |pid| windows::show(pid, title), || windows::explain(title))
}

#[cfg(not(windows))]
pub fn claim(_home: &Path, _title: &str) -> Option<Claim> {
    Some(Claim { _file: None })
}

#[cfg(windows)]
mod windows {
    use std::fs::{self, File, OpenOptions};
    use std::io::{self, Write};
    use std::os::windows::fs::OpenOptionsExt;
    use std::path::Path;
    use std::ptr;
    use std::thread::sleep;
    use std::time::{Duration, Instant};

    use windows_sys::Win32::Foundation::{ERROR_SHARING_VIOLATION, HWND, LPARAM};
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetLastActivePopup, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MessageBoxW, SW_RESTORE, SetForegroundWindow, ShowWindowAsync,
    };
    use windows_sys::core::BOOL;

    use super::Claim;

    const FILE: &str = "steam-tools.lock";
    /// 别人能读里面的进程号,但不能再打开来写
    const SHARE_READ: u32 = 1;
    /// 前一个还在启动或退出时最多等多久
    pub const WAIT: Duration = Duration::from_secs(15);
    const GAP: Duration = Duration::from_millis(50);

    /// `show` 把这个进程的窗口切到前面,还没有窗口就是 false;一直等不到就 `explain`。
    pub fn claim(data: &Path, wait: Duration, show: impl Fn(u32) -> bool, explain: impl Fn()) -> Option<Claim> {
        let started = Instant::now();
        let path = data.join(FILE);
        loop {
            match open(&path) {
                Ok(file) => return Some(Claim { _file: Some(file) }),
                Err(error) if error.raw_os_error() == Some(ERROR_SHARING_VIOLATION as i32) => {}
                // 文件夹写不了之类:照常启动,打开数据库时会说明原因
                Err(_) => return Some(Claim { _file: None }),
            }
            let pid = fs::read_to_string(&path).ok().and_then(|text| text.trim().parse().ok());
            if pid.is_some_and(&show) {
                return None;
            }
            if started.elapsed() >= wait {
                explain();
                return None;
            }
            sleep(GAP);
        }
    }

    fn open(path: &Path) -> io::Result<File> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let mut file = OpenOptions::new().write(true).create(true).truncate(false).share_mode(SHARE_READ).open(path)?;
        file.set_len(0)?;
        write!(file, "{}", std::process::id())?;
        Ok(file)
    }

    struct Search {
        pid: u32,
        title: Vec<u16>,
        found: HWND,
    }

    unsafe extern "system" fn visit(window: HWND, search: LPARAM) -> BOOL {
        // SAFETY: `search` 是 `show` 传进来的本地结构的指针,EnumWindows 返回之前一直有效
        let search = unsafe { &mut *(search as *mut Search) };
        let (mut pid, mut text) = (0, [0; 64]);
        // SAFETY: 指针都指向有效的本地变量,长度是数组的大小
        let length = unsafe {
            GetWindowThreadProcessId(window, &mut pid);
            if pid != search.pid || IsWindowVisible(window) == 0 {
                return 1;
            }
            GetWindowTextW(window, text.as_mut_ptr(), text.len() as i32)
        };
        if text[..length as usize] != search.title {
            return 1;
        }
        search.found = window;
        0
    }

    pub fn show(pid: u32, title: &str) -> bool {
        let mut search = Search { pid, title: title.encode_utf16().collect(), found: ptr::null_mut() };
        // SAFETY: 回调只在这次调用里用 `search`;窗口句柄失效时这些函数只会返回失败
        unsafe {
            EnumWindows(Some(visit), &raw mut search as LPARAM);
            if search.found.is_null() {
                return false;
            }
            if IsIconic(search.found) != 0 {
                ShowWindowAsync(search.found, SW_RESTORE);
            }
            // 开着选文件之类的窗口时要切到那个
            SetForegroundWindow(GetLastActivePopup(search.found));
        }
        true
    }

    pub fn explain(title: &str) {
        let wide = |text: &str| -> Vec<u16> { text.encode_utf16().chain([0]).collect() };
        let text =
            wide("软件已经开着，或者还没完全退出，但没找到它的窗口。\n过一会再打开；还不行就在任务管理器里结束它。");
        // SAFETY: 两个指针都指向以 0 结尾的字符串,调用期间有效
        unsafe {
            let flags = MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND;
            MessageBoxW(ptr::null_mut(), text.as_ptr(), wide(title).as_ptr(), flags);
        }
    }

    #[cfg(test)]
    mod tests {
        use std::cell::Cell;
        use std::path::PathBuf;

        use super::*;

        fn folder(name: &str) -> PathBuf {
            std::env::temp_dir().join(format!("steam-tools-single-{name}-{}", std::process::id()))
        }

        #[test]
        fn a_second_one_switches_to_the_first() {
            let (one, other) = (folder("one"), folder("other"));
            let never = |_| -> bool { panic!("没人占着") };
            let first = claim(&one, WAIT, never, || panic!()).unwrap();
            let shown = Cell::new(0);
            let show = |pid| {
                shown.set(pid);
                true
            };
            assert!(claim(&one, WAIT, show, || panic!()).is_none());
            assert_eq!(shown.get(), std::process::id());
            // 换一种写法也是同一个文件夹
            let again = one.join("..").join(one.file_name().unwrap());
            assert!(claim(&again, WAIT, |_| true, || panic!()).is_none());
            // 别的文件夹不受影响
            assert!(claim(&other, WAIT, never, || panic!()).is_some());
            drop(first);
            assert!(claim(&one, WAIT, never, || panic!()).is_some(), "关了就能再开");
            fs::remove_dir_all(one).unwrap();
            fs::remove_dir_all(other).unwrap();
        }

        #[test]
        fn waits_for_one_that_is_leaving() {
            let data = folder("leaving");
            let first = claim(&data, WAIT, |_| false, || panic!()).unwrap();
            let explained = Cell::new(false);
            assert!(claim(&data, GAP, |_| false, || explained.set(true)).is_none());
            assert!(explained.get(), "一直不退就要说明");
            let leaving = std::thread::spawn(move || {
                sleep(Duration::from_millis(300));
                drop(first);
            });
            assert!(claim(&data, WAIT, |_| false, || panic!()).is_some());
            leaving.join().unwrap();
            fs::remove_dir_all(data).unwrap();
        }
    }
}
