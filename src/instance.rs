//! The file lock elects the only writer. A message-only window lets a second
//! launch reach that writer even before its main window exists or while hidden.
use std::{
    cell::{Cell, OnceCell},
    fs::{self, File, TryLockError},
    io,
    path::Path,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, WPARAM},
        UI::{
            Shell::{DefSubclassProc, SetWindowSubclass},
            WindowsAndMessaging::{
                AllowSetForegroundWindow, CreateWindowExW, DestroyWindow, FindWindowExW,
                GetWindowThreadProcessId, HWND_MESSAGE, PostMessageW, WM_APP,
            },
        },
    },
    core::{HSTRING, w},
};

pub(crate) struct Instance {
    window: HWND,
    _lock: File,
}

// One event loop per process. A launch during UAC or renderer setup is consumed
// on the first frame; later launches must also wake a sleeping tray window.
thread_local! {
    static CONTEXT: OnceCell<egui::Context> = const { OnceCell::new() };
    static OPEN_SYNC: Cell<Option<bool>> = const { Cell::new(None) };
}

unsafe extern "system" fn receive(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _: usize,
    _: usize,
) -> LRESULT {
    if msg == WM_APP {
        OPEN_SYNC.set(Some(wparam.0 != 0));
        CONTEXT.with(|slot| {
            if let Some(ctx) = slot.get() {
                ctx.request_repaint();
            }
        });
        return LRESULT(0);
    }
    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

pub(crate) fn take_request(ctx: &egui::Context) -> Option<bool> {
    CONTEXT.with(|slot| {
        slot.get_or_init(|| ctx.clone());
    });
    OPEN_SYNC.take()
}

impl Instance {
    /// None means the existing instance handled this launch.
    pub(crate) fn acquire(base: &Path, background: bool, sync: bool) -> io::Result<Option<Self>> {
        fs::create_dir_all(base)?;
        let file = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(base.join("workspace.lock"))?;
        let key = blake3::hash(base.as_os_str().as_encoded_bytes());
        let name = HSTRING::from(format!("NkgFolder-{key}"));
        let start = Instant::now();
        loop {
            match file.try_lock() {
                Ok(()) => break,
                Err(TryLockError::Error(e)) => return Err(e),
                Err(TryLockError::WouldBlock) if background => return Ok(None),
                Err(TryLockError::WouldBlock) => {}
            }
            unsafe {
                if let Ok(hwnd) = FindWindowExW(Some(HWND_MESSAGE), None, w!("STATIC"), &name) {
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    let _ = AllowSetForegroundWindow(pid);
                    if PostMessageW(Some(hwnd), WM_APP, WPARAM(sync as usize), LPARAM(0)).is_ok() {
                        return Ok(None);
                    }
                }
            }
            // The owner may be publishing its window or releasing the lock.
            if start.elapsed() >= Duration::from_secs(1) {
                return Err(io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "未能唤醒已有窗口，请从托盘打开或退出旧版 NKG Virtual Folder 后重试。",
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        let window = unsafe {
            CreateWindowExW(
                Default::default(),
                w!("STATIC"),
                &name,
                Default::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )?
        };
        let owner = Self {
            window,
            _lock: file,
        };
        unsafe { SetWindowSubclass(window, Some(receive), 1, 0).ok()? };
        Ok(Some(owner))
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.window) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{DispatchMessageW, MSG, PM_REMOVE, PeekMessageW};

    #[test]
    fn relaunch_routes_by_profile_and_releases_writer_on_exit() {
        let root = tempfile::tempdir().unwrap();
        let a = root.path().join("a");
        let b = root.path().join("b");
        let owner = Instance::acquire(&a, true, false).unwrap().unwrap();
        let other = Instance::acquire(&b, false, false).unwrap().unwrap();
        let ctx = egui::Context::default();
        let pending = |instance: &Instance| unsafe {
            let mut msg = MSG::default();
            if PeekMessageW(&mut msg, Some(instance.window), WM_APP, WM_APP, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            take_request(&ctx)
        };
        assert!(Instance::acquire(&a, true, false).unwrap().is_none());
        assert_eq!(pending(&owner), None);
        for sync in [false, true] {
            assert!(Instance::acquire(&a, false, sync).unwrap().is_none());
            assert_eq!(pending(&other), None);
            assert_eq!(pending(&owner), Some(sync));
        }
        drop(owner);
        let next = Instance::acquire(&a, false, false).unwrap().unwrap();
        assert_eq!(pending(&next), None);
    }
}
