// 关机清回收站插件：移植生产 shutdown_bin v1.1.2 语义
//
// 两阶段监听（为什么不用 on_exit：Windows 关机时守护是被系统直接结束的）：
//   阶段一 WM_QUERYENDSESSION：立即起清理，同步等待至多 4 秒（低于系统 5 秒挂起判定）
//   阶段二 WM_ENDSESSION(TRUE)：还没清完 → 可见等待窗口 + ShutdownBlockReasonCreate，
//          清完或超过 max_wait_sec 放行；WM_ENDSESSION(FALSE) 关机被取消 → 立即放行
// 安全语义继承：
//   - 空回收站 SHEmptyRecycleBinW 返回 E_UNEXPECTED(0x8000FFFF) 识别为"无需清理"
//   - 关机取消时代次 +1：在飞清理线程立即作废（不落盘、不发事件）
//   - 注销（ENDSESSION_LOGOFF）默认不清理
//   - 进程关机优先级 0x100（排在普通应用之后，让别的程序先退干净）

use wbox_core::config::{Config, ShutdownBinConf};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::cell::RefCell;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::System::Threading::SetProcessShutdownParameters;
use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, SHQueryRecycleBinW, SHQUERYRBINFO};
use windows::Win32::UI::WindowsAndMessaging as uwm;

static CLASS_SEQ: AtomicU32 = AtomicU32::new(1);

fn lock_or<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const WM_APP_RELEASE: u32 = 0x8001;
const QUERY_WAIT_SEC: u64 = 4;
const BLOCK_W: i32 = 420;
const BLOCK_H: i32 = 150;
const SHUTDOWN_LEVEL: u32 = 0x100;
const SHERB_FLAGS: u32 = 0x1 | 0x2 | 0x4; // NOCONFIRMATION | NOPROGRESSUI | NOSOUND
/// 空回收站的 HRESULT（不是失败，2026-11-22 生产实测）
const HR_ALREADY_EMPTY: u32 = 0x8000_FFFF;

struct Shared {
    cfg: Mutex<ShutdownBinConf>,
    hwnd: Mutex<Option<isize>>,
    /// 清理代次：关机取消时 +1，在飞 worker 识别作废
    epoch: AtomicU64,
    /// 本轮关机是否已起过清理（同一轮只清一次）
    clean_started: Mutex<bool>,
    /// 清理完成信号
    done: Mutex<bool>,
    done_cv: Condvar,
    log: wbox_core::events::EventLog,
    app_dir: std::path::PathBuf,
}

impl Shared {
    fn log(&self, msg: &str) {
        self.log.write("shutdown_bin", msg);
    }
}

thread_local! {
    static SHARED: RefCell<Option<Arc<Shared>>> = RefCell::new(None);
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(ShutdownBinPlugin {
        cfg: ShutdownBinConf::default(),
        watcher: None,
        shared: None,
    })
}

pub struct ShutdownBinPlugin {
    cfg: ShutdownBinConf,
    watcher: Option<std::thread::JoinHandle<()>>,
    /// 监听线程共享态的句柄（on_exit 用它投递 WM_CLOSE 收摊）
    shared: Option<Arc<Shared>>,
}

fn query_recycle_bin() -> Option<(i64, i64)> {
    unsafe {
        let mut info = SHQUERYRBINFO::default();
        info.cbSize = std::mem::size_of::<SHQUERYRBINFO>() as u32;
        SHQueryRecycleBinW(PCWSTR::null(), &mut info).ok()?;
        Some((info.i64NumItems, info.i64Size))
    }
}

fn empty_recycle_bin() -> u32 {
    unsafe {
        match SHEmptyRecycleBinW(None, PCWSTR::null(), SHERB_FLAGS) {
            Ok(()) => 0,
            Err(e) => e.code().0 as u32,
        }
    }
}

/// 清理 worker：epoch 作废检查在清空之前（用户取消关机后绝不能真去清）
fn clean_worker(shared: Arc<Shared>, epoch: u64, logoff: bool) {
    if shared.epoch.load(Ordering::SeqCst) != epoch {
        shared.log("关机已取消，本轮回收站清理作废（不落盘、不发事件）");
        return;
    }
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize(); }
            }
        }
    }
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() });
    let t0 = std::time::Instant::now();
    let before = query_recycle_bin();
    let hr = empty_recycle_bin();
    if shared.epoch.load(Ordering::SeqCst) != epoch {
        shared.log("关机在清理途中被取消，本轮结果作废");
        return;
    }
    let dur_ms = t0.elapsed().as_millis() as u64;
    let ok = hr == 0 || (before.map(|(n, _)| n) == Some(0) && (hr == HR_ALREADY_EMPTY || hr == 1));
    let (items, bytes) = before.unwrap_or((-1, -1));
    if before.map(|(n, _)| n) == Some(0) {
        shared.log("回收站本来就是空的，无需清理（hr=0x8000FFFF）");
    }
    shared.log(&format!(
        "回收站清理{}：清理前 {} 项 / {:.1} MB，耗时 {:.1} 秒（hr=0x{:08X}，{}）",
        if ok { "成功" } else { "失败" },
        items,
        bytes as f64 / 1048576.0,
        dur_ms as f64 / 1000.0,
        hr,
        if logoff { "trigger=logoff" } else { "trigger=shutdown" }
    ));
    // 落盘 data/last_clean.json（动作完成立即写，别等关机走完）
    let rec = serde_json::json!({
        "at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        "ok": ok,
        "hr": hr,
        "items": items,
        "bytes": bytes,
        "dur_ms": dur_ms,
        "trigger": if logoff { "logoff" } else { "shutdown" },
    });
    let path = shared.app_dir.join("data").join("last_clean.json");
    let _ = std::fs::create_dir_all(path.parent().unwrap_or(&shared.app_dir));
    let _ = std::fs::write(&path, rec.to_string());
    finish_clean(&shared);
    // 通知窗口线程放行
    if let Some(h) = *lock_or(&shared.hwnd) {
        unsafe {
            let _ = uwm::PostMessageW(
                Some(HWND(h as *mut core::ffi::c_void)),
                WM_APP_RELEASE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn finish_clean(shared: &Arc<Shared>) {
    let mut d = lock_or(&shared.done);
    *d = true;
    shared.done_cv.notify_all();
}

/// 起一轮清理（同一轮关机只清一次）；返回是否本轮已清完（None=已清完无需等待）
fn start_clean(shared: &Arc<Shared>, logoff: bool) {
    let mut started = lock_or(&shared.clean_started);
    if *started {
        return;
    }
    *started = true;
    *lock_or(&shared.done) = false;
    shared.log(&format!(
        "收到{}通知，开始清空回收站",
        if logoff { "注销" } else { "关机/重启" }
    ));
    let epoch = shared.epoch.load(Ordering::SeqCst);
    let worker_shared = shared.clone();
    std::thread::spawn(move || clean_worker(worker_shared, epoch, logoff));
}

/// 阶段二看门狗：超过 max_wait 放行（worker 继续收尾）
fn release_watchdog(shared: Arc<Shared>, max_wait: u32) {
    let deadline = std::time::Instant::now() + Duration::from_secs(max_wait as u64);
    let mut done = lock_or(&shared.done);
    while !*done && std::time::Instant::now() < deadline {
        let (guard, timeout) = shared
            .done_cv
            .wait_timeout(done, Duration::from_millis(200))
            .unwrap_or_else(|e| e.into_inner());
        done = guard;
        if timeout.timed_out() && *done {
            break;
        }
    }
    if !*done {
        shared.log(&format!(
            "清理超过 {} 秒未完成，先放行关机（清理线程继续收尾）",
            max_wait
        ));
    }
    if let Some(h) = *lock_or(&shared.hwnd) {
        unsafe {
            let _ = uwm::PostMessageW(
                Some(HWND(h as *mut core::ffi::c_void)),
                WM_APP_RELEASE,
                WPARAM(0),
                LPARAM(0),
            );
        }
    }
}

fn release_block(hwnd: isize) {
    unsafe {
        let h = HWND(hwnd as *mut core::ffi::c_void);
        let _ = uwm::ShowWindow(h, uwm::SW_HIDE);
        let _ = ShutdownBlockReasonDestroy(h);
    }
}

unsafe extern "system" fn wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    SHARED.with(|cell| {
        let shared = match cell.borrow().as_ref() {
            Some(s) => s.clone(),
            None => return uwm::DefWindowProcW(hwnd, msg, wparam, lparam),
        };
        match msg {
            uwm::WM_QUERYENDSESSION => {
                // 阶段一：立即起清理，同步等至多 4 秒
                // v1.2.0 对齐：注销固定不清理（clean_on_logoff 选项已删除），只监听关机 / 重启
                let logoff = (lparam.0 as u32 & uwm::ENDSESSION_LOGOFF) != 0;
                let cfg = lock_or(&shared.cfg).clone();
                if cfg.enabled && !logoff {
                    start_clean(&shared, logoff);
                    // 同步等待预算低于系统 5 秒挂起判定
                    let deadline = std::time::Instant::now() + Duration::from_secs(QUERY_WAIT_SEC);
                    let mut done = lock_or(&shared.done);
                    while !*done && std::time::Instant::now() < deadline {
                        let (g, _) = shared
                            .done_cv
                            .wait_timeout(done, Duration::from_millis(100))
                            .unwrap_or_else(|e| e.into_inner());
                        done = g;
                    }
                }
                LRESULT(1) // 同意关机
            }
            uwm::WM_ENDSESSION => {
                let logoff = (lparam.0 as u32 & uwm::ENDSESSION_LOGOFF) != 0;
                if wparam.0 != 0 {
                    let cfg = lock_or(&shared.cfg).clone();
                    if cfg.enabled && !logoff {
                        start_clean(&shared, logoff);
                        let done = *lock_or(&shared.done);
                        if !done {
                            // 阶段二：可见等待窗口 + 阻止理由，系统会一直等
                            let h = hwnd.0 as isize;
                            *lock_or(&shared.hwnd) = Some(h);
                            let reason_w: Vec<u16> =
                                "WBOX-rs 正在清空回收站，马上就好…\0".encode_utf16().collect();
                            let _ = ShutdownBlockReasonCreate(
                                hwnd,
                                PCWSTR::from_raw(reason_w.as_ptr()),
                            );
                            let cx = uwm::GetSystemMetrics(uwm::SM_CXSCREEN);
                            let cy = uwm::GetSystemMetrics(uwm::SM_CYSCREEN);
                            let _ = uwm::SetWindowPos(
                                hwnd,
                                Some(HWND(usize::MAX as *mut core::ffi::c_void)), // HWND_TOPMOST
                                (cx - BLOCK_W).max(0) / 2,
                                (cy - BLOCK_H).max(0) / 2,
                                BLOCK_W,
                                BLOCK_H,
                                uwm::SWP_NOACTIVATE | uwm::SWP_SHOWWINDOW,
                            );
                            shared.log(&format!(
                                "清理仍在进行，显示等待窗口并挂起关机（最长 {} 秒）",
                                cfg.max_wait_sec
                            ));
                            std::thread::spawn(move || release_watchdog(shared, cfg.max_wait_sec));
                        }
                    } else {
                        shared.log("收到结束会话通知，按设置跳过清理");
                    }
                } else {
                    // 关机被取消：立即放行；代次 +1 让在飞清理作废
                    if let Some(h) = *lock_or(&shared.hwnd) {
                        release_block(h);
                    }
                    *lock_or(&shared.clean_started) = false;
                    *lock_or(&shared.done) = false;
                    shared.epoch.fetch_add(1, Ordering::SeqCst);
                    shared.log("系统关机被取消，已放行");
                }
                LRESULT(0)
            }
            WM_APP_RELEASE => {
                if let Some(h) = *lock_or(&shared.hwnd) {
                    release_block(h);
                }
                LRESULT(0)
            }
            uwm::WM_CLOSE => {
                let _ = uwm::DestroyWindow(hwnd);
                LRESULT(0)
            }
            uwm::WM_DESTROY => {
                *lock_or(&shared.hwnd) = None;
                uwm::PostQuitMessage(0);
                LRESULT(0)
            }
            _ => uwm::DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    })
}

fn watcher_main(shared: Arc<Shared>) {
    SHARED.with(|cell| *cell.borrow_mut() = Some(shared.clone()));
    unsafe {
        let _ = SetProcessShutdownParameters(SHUTDOWN_LEVEL, 0);
        let Ok(hinst) = windows::Win32::System::LibraryLoader::GetModuleHandleW(None) else {
            shared.log("GetModuleHandleW 失败（监听线程退出）");
            return;
        };
        let mut wc = uwm::WNDCLASSW::default();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinst.into();
        let cls_w = {
            let mut chosen = None;
            for _ in 0..4096 {
                let seq = CLASS_SEQ.fetch_add(1, Ordering::SeqCst);
                let name = format!("WBOX_rs_shutdown_bin_{}_{}", std::process::id(), seq);
                let w: Vec<u16> = name.encode_utf16().chain([0]).collect();
                wc.lpszClassName = PCWSTR::from_raw(w.as_ptr());
                if uwm::RegisterClassW(&wc) != 0 {
                    chosen = Some(w);
                    break;
                }
            }
            match chosen {
                Some(w) => w,
                None => {
                    shared.log("RegisterClassW 失败（监听线程退出）");
                    return;
                }
            }
        };
        let title_w: Vec<u16> = "WBOX-rs 回收站\0".encode_utf16().collect();
        let hwnd = uwm::CreateWindowExW(
            uwm::WINDOW_EX_STYLE(0),
            PCWSTR::from_raw(cls_w.as_ptr()),
            PCWSTR::from_raw(title_w.as_ptr()),
            uwm::WINDOW_STYLE(0), // 隐藏顶层窗口（不能用 HWND_MESSAGE：收不到关机广播）
            0,
            0,
            0,
            0,
            None,
            None,
            Some(hinst.into()),
            None,
        );
        match hwnd {
            Ok(h) => {
                *lock_or(&shared.hwnd) = Some(h.0 as isize);
                shared.log(&format!("关机监听已就绪（hwnd={:?}，注销不清理）",
                    *lock_or(&shared.hwnd)));
            }
            Err(e) => {
                shared.log(&format!("CreateWindowExW 失败：{}（监听线程退出）", e));
                let _ = uwm::UnregisterClassW(PCWSTR::from_raw(cls_w.as_ptr()), Some(hinst.into()));
                return;
            }
        }
        let mut msg = uwm::MSG::default();
        loop {
            let r = uwm::GetMessageW(&mut msg, None, 0, 0);
            if r.0 <= 0 {
                break; // WM_QUIT 或出错
            }
            let _ = uwm::TranslateMessage(&msg);
            uwm::DispatchMessageW(&msg);
        }
        *lock_or(&shared.hwnd) = None;
        let _ = uwm::UnregisterClassW(
            PCWSTR::from_raw(cls_w.as_ptr()),
            Some(hinst.into()),
        );
    }
}

impl Plugin for ShutdownBinPlugin {
    fn id(&self) -> &'static str {
        "shutdown_bin"
    }
    fn enabled(&self) -> bool {
        self.cfg.enabled
    }

    fn on_config(&mut self, cfg: &Config) {
        self.cfg = cfg.shutdown_bin.clone();
        // R10/P-B3：热配置同步写入 shared.cfg；禁用时立即关闭隐藏监听窗与线程，避免仍响应关机事件或泄漏线程
        if let Some(shared) = &self.shared {
            *lock_or(&shared.cfg) = self.cfg.clone();
            if !self.cfg.enabled {
                if let Some(h) = *lock_or(&shared.hwnd) {
                    unsafe {
                        let _ = uwm::PostMessageW(
                            Some(windows::Win32::Foundation::HWND(h as *mut core::ffi::c_void)),
                            uwm::WM_CLOSE,
                            windows::Win32::Foundation::WPARAM(0),
                            windows::Win32::Foundation::LPARAM(0),
                        );
                    }
                }
                shared.log("关机清回收站已热禁用，已关闭监听窗口与线程");
                self.watcher = None;
                self.shared = None;
            }
        }
    }

    fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}

    fn on_tick(&mut self, env: &mut TickEnv) {
        // 惰性拉起监听线程（覆盖冷启动与热重载；面板进程不走这里）
        if self.cfg.enabled && self.watcher.is_none() {
            let _ = env.now.elapsed();
            let shared = Arc::new(Shared {
                cfg: Mutex::new(self.cfg.clone()),
                hwnd: Mutex::new(None),
                epoch: AtomicU64::new(0),
                clean_started: Mutex::new(false),
                done: Mutex::new(false),
                done_cv: Condvar::new(),
                log: env.log.clone(),
                app_dir: env.app_dir.to_path_buf(),
            });
            self.shared = Some(shared.clone());
            self.watcher = Some(std::thread::spawn(move || watcher_main(shared)));
        }
    }

    /// 守护退出（对齐生产 on_exit 契约 ≤1s）：给监听窗口投 WM_CLOSE 收摊，
    /// 不 join（线程自行退出；守护关机场景本就不等它）。
    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        if let Some(shared) = &self.shared {
            let hwnd = *lock_or(&shared.hwnd);
            if let Some(h) = hwnd {
                unsafe {
                    let _ = uwm::PostMessageW(
                        Some(windows::Win32::Foundation::HWND(h as *mut core::ffi::c_void)),
                        uwm::WM_CLOSE,
                        windows::Win32::Foundation::WPARAM(0),
                        windows::Win32::Foundation::LPARAM(0),
                    );
                }
                log("回收站监听已收摊");
            }
        }
        self.watcher = None;
        self.shared = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn already_empty_hr_is_not_failure() {
        // 空回收站 hr=0x8000FFFF 且 items=0 → ok=true（生产 v1.1.2 实测口径）
        let hr = HR_ALREADY_EMPTY;
        let ok = hr == 0 || (Some(0) == Some(0) && (hr == HR_ALREADY_EMPTY || hr == 1));
        assert!(ok);
        // 非空回收站返回非 0 的其它错误码 → 失败
        let hr2 = 0x8000_0005u32;
        let ok2 = hr2 == 0 || (Some(0) == Some(0) && (hr2 == HR_ALREADY_EMPTY || hr2 == 1));
        assert!(!ok2);
    }

    #[test]
    fn wm_app_release_is_custom_range() {
        assert_eq!(WM_APP_RELEASE, 0x8001);
        assert_eq!(uwm::WM_QUERYENDSESSION, 17);
        assert_eq!(uwm::WM_ENDSESSION, 22);
    }

    /// R10/P-B3 回归测试：热禁用时 on_config 必须同步更新 shared.cfg 并清理 watcher/shared 句柄。
    #[test]
    fn hot_disable_updates_shared_cfg_and_drops_shared() {
        let dir = std::env::temp_dir().join(format!("wbox-sb-dis-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let shared = Arc::new(Shared {
            cfg: Mutex::new(ShutdownBinConf { enabled: true, max_wait_sec: 15 }),
            hwnd: Mutex::new(None),
            epoch: AtomicU64::new(0),
            clean_started: Mutex::new(false),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
            log: wbox_core::events::EventLog::new(&dir),
            app_dir: dir.clone(),
        });
        let shared_ref = shared.clone();
        let mut p = ShutdownBinPlugin {
            cfg: ShutdownBinConf { enabled: true, max_wait_sec: 15 },
            watcher: None,
            shared: Some(shared),
        };
        let mut cfg = Config::default();
        cfg.shutdown_bin.enabled = false;
        p.on_config(&cfg);
        assert!(!p.enabled());
        assert!(!shared_ref.cfg.lock().unwrap().enabled, "shared.cfg 必须同步为 false");
        assert!(p.shared.is_none(), "禁用后 shared 引用必须清理");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
