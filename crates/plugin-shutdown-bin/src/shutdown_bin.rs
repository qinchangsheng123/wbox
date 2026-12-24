// 关机清回收站插件 v1.1.5：原生并行限时直删 + 20s 安全封顶 + Junction 卸载修复 + 泵消息等待
//
// 为什么在 v1.1.3 基础上进一步改为直删引擎：
//   海量小文件（实测 29,209 项 / 6 GB）下，Shell COM `SHEmptyRecycleBinW` 单线程遍历元信息
//   耗时达 256.2s 且易报 `E_OUTOFMEMORY (0x8007000E)`，同时旧配置 `max_wait_sec=60` 逼近
//   Windows 约 60 秒交互关机中止线，触发 Event 1073 导致关机失败。
//   v1.1.4 改为：
//   1. 运行时总等待上限硬封顶为 `MAX_SAFE_WAIT_SEC = 20` 秒（远低于 Windows 中止阈值）。
//   2. 按当前用户 SID 扫描各固定盘 `$Recycle.Bin\<SID>`，最多 4 线程并行直删 `$R` 与配对 `$I`；
//      超时或关机被取消时立即停手并保留未删完 `$R` 对应的 `$I`，已删部分永久生效。
//   3. 全部删净且仍有时间预算时补一次 `SHEmptyRecycleBinW` 刷新桌面空图标；等待期泵消息保活。

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::ffi::c_void;
use std::io::ErrorKind;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use wbox_core::config::{Config, ShutdownBinConf};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use wbox_core::win_util::{atomic_write_bytes, wide};

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, COLORREF, HANDLE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, InvalidateRect, SetBkMode,
    SetTextColor, TextOutW, UpdateWindow, HBRUSH, PAINTSTRUCT, TRANSPARENT,
};
use windows::Win32::Security::{
    GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    IsValidSid, TokenUser, PSID, TOKEN_QUERY, TOKEN_USER,
};
use windows::Win32::Storage::FileSystem::{
    GetDriveTypeW, GetLogicalDriveStringsW, SetFileAttributesW, FILE_ATTRIBUTE_NORMAL,
};
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Shutdown::{ShutdownBlockReasonCreate, ShutdownBlockReasonDestroy};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcessToken, SetProcessShutdownParameters,
};
use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, SHQueryRecycleBinW, SHQUERYRBINFO};
use windows::Win32::UI::WindowsAndMessaging as uwm;

static CLASS_SEQ: AtomicU32 = AtomicU32::new(1);

fn lock_or<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

const QUERY_WAIT_SEC: u64 = 4;
const MAX_SAFE_WAIT_SEC: u32 = 20;
const BLOCK_W: i32 = 420;
const BLOCK_H: i32 = 120;
/// 最高用户级关机优先级（0x3FF），确保在 Explorer/Shell 退出前清空回收站。
const SHUTDOWN_LEVEL: u32 = 0x3FF;
const SHERB_FLAGS: u32 = 0x1 | 0x2 | 0x4; // NOCONFIRMATION | NOPROGRESSUI | NOSOUND
const HR_ALREADY_EMPTY: u32 = 0x8000_FFFF;
const DRIVE_FIXED: u32 = 3;
const FILE_ATTR_DIR: u32 = 0x0010;
const FILE_ATTR_REPARSE: u32 = 0x0400;
const WORKER_THREADS_MAX: usize = 4;

fn effective_wait_sec(configured: u32) -> u64 {
    configured.clamp(5, MAX_SAFE_WAIT_SEC) as u64
}

struct Shared {
    cfg: Mutex<ShutdownBinConf>,
    hwnd: Mutex<Option<isize>>,
    stopping: AtomicBool,
    cancel_clean: AtomicBool,
    watcher_alive: (Mutex<bool>, Condvar),
    epoch: AtomicU64,
    shutdown_deadline: Mutex<Option<Instant>>,
    clean_started: Mutex<bool>,
    done: Mutex<bool>,
    done_cv: Condvar,
    log: wbox_core::events::EventLog,
    app_dir: PathBuf,
}

impl Shared {
    fn log(&self, msg: &str) {
        self.log.write("shutdown_bin", msg);
    }

    fn wait_exit(&self, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        let mut alive = lock_or(&self.watcher_alive.0);
        while *alive {
            let now = Instant::now();
            if now >= deadline {
                return;
            }
            let (guard, res) = self
                .watcher_alive
                .1
                .wait_timeout(alive, deadline - now)
                .unwrap_or_else(|e| e.into_inner());
            alive = guard;
            if res.timed_out() && *alive {
                return;
            }
        }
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
    shared: Option<Arc<Shared>>,
}

fn classify_clean_ok(before_items: Option<i64>, hr: u32) -> bool {
    hr == 0 || (before_items == Some(0) && (hr == HR_ALREADY_EMPTY || hr == 1))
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

fn current_user_sid_string() -> Option<String> {
    struct HandleGuard(HANDLE);
    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    unsafe {
        let mut raw_token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw_token).ok()?;
        let _token = HandleGuard(raw_token);

        let mut needed: u32 = 0;
        let _ = GetTokenInformation(raw_token, TokenUser, None, 0, &mut needed);
        if needed < std::mem::size_of::<TOKEN_USER>() as u32 {
            return None;
        }
        let mut buf = vec![0u8; needed as usize];
        GetTokenInformation(
            raw_token,
            TokenUser,
            Some(buf.as_mut_ptr() as *mut c_void),
            needed,
            &mut needed,
        )
        .ok()?;
        let token_user = &*(buf.as_ptr() as *const TOKEN_USER);
        let psid: PSID = token_user.User.Sid;
        if psid.0.is_null() || !IsValidSid(psid).as_bool() {
            return None;
        }
        let auth_ptr = GetSidIdentifierAuthority(psid);
        let sub_cnt_ptr = GetSidSubAuthorityCount(psid);
        if auth_ptr.is_null() || sub_cnt_ptr.is_null() {
            return None;
        }
        let v = (*auth_ptr).Value;
        let auth_val = u64::from_be_bytes([0, 0, v[0], v[1], v[2], v[3], v[4], v[5]]);
        let sub_cnt = *sub_cnt_ptr as u32;
        let mut out = format!("S-1-{}", auth_val);
        for i in 0..sub_cnt {
            let sub_ptr = GetSidSubAuthority(psid, i);
            if sub_ptr.is_null() {
                return None;
            }
            out.push_str(&format!("-{}", *sub_ptr));
        }
        Some(out)
    }
}

fn list_fixed_recycle_dirs(sid: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let len = unsafe { GetLogicalDriveStringsW(None) };
    if len == 0 {
        return dirs;
    }
    let mut buf = vec![0u16; len as usize + 1];
    let got = unsafe { GetLogicalDriveStringsW(Some(&mut buf)) };
    if got == 0 {
        return dirs;
    }
    for slice in buf[..got as usize].split(|&c| c == 0) {
        if slice.is_empty() {
            continue;
        }
        let root_w: Vec<u16> = slice.iter().copied().chain([0]).collect();
        let dtype = unsafe { GetDriveTypeW(PCWSTR::from_raw(root_w.as_ptr())) };
        if dtype != DRIVE_FIXED {
            continue;
        }
        let root = String::from_utf16_lossy(slice);
        let candidate = Path::new(&root).join("$Recycle.Bin").join(sid);
        if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
            if meta.is_dir() && (meta.file_attributes() & FILE_ATTR_REPARSE) == 0 {
                dirs.push(candidate);
            }
        }
    }
    dirs
}

fn to_extended_path(p: &Path) -> PathBuf {
    let raw = p.as_os_str().to_string_lossy();
    if raw.starts_with(r"\\?\") {
        return p.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix(r"\\") {
        return PathBuf::from(format!(r"\\?\UNC\{}", rest));
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return PathBuf::from(format!(r"\\?\{}", raw));
    }
    p.to_path_buf()
}

fn remove_path_retry(path: &Path, is_dir: bool) -> std::io::Result<()> {
    let ext = to_extended_path(path);
    let run = |p: &Path| {
        if is_dir {
            std::fs::remove_dir(p)
        } else {
            std::fs::remove_file(p)
        }
    };
    match run(&ext) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            let ext_w = wide(&ext.to_string_lossy());
            unsafe {
                let _ = SetFileAttributesW(PCWSTR::from_raw(ext_w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
            }
            run(&ext)
        }
        Err(e) => Err(e),
    }
}

#[derive(Default, Debug, Clone, Copy)]
struct DirectCleanReport {
    total_units: usize,
    deleted_units: usize,
    deleted_files: u64,
    deleted_dirs: u64,
    failed_units: usize,
    remaining_units: usize,
    timed_out: bool,
    cancelled: bool,
}

fn collect_bin_units(bin_dir: &Path) -> Vec<(Option<PathBuf>, Option<PathBuf>)> {
    let mut map: BTreeMap<String, (Option<PathBuf>, Option<PathBuf>)> = BTreeMap::new();
    let Ok(entries) = std::fs::read_dir(to_extended_path(bin_dir)) else {
        return Vec::new();
    };
    for ent in entries.flatten() {
        let name = ent.file_name().to_string_lossy().into_owned();
        if name.len() < 3 {
            continue;
        }
        let b = name.as_bytes();
        if b[0] != b'$' {
            continue;
        }
        let kind = b[1].to_ascii_uppercase();
        if kind != b'R' && kind != b'I' {
            continue;
        }
        let key = name[2..].to_ascii_lowercase();
        let slot = map.entry(key).or_insert((None, None));
        if kind == b'R' {
            slot.0 = Some(ent.path());
        } else {
            slot.1 = Some(ent.path());
        }
    }
    map.into_values().collect()
}

fn budget_stop(deadline: Instant, cancel: &AtomicBool, timed_out: &mut bool, cancelled: &mut bool) -> bool {
    if cancel.load(Ordering::Relaxed) {
        *cancelled = true;
        return true;
    }
    if Instant::now() >= deadline {
        *timed_out = true;
        return true;
    }
    false
}

/// 删除单个 `$R` 文件或目录树（绝不穿透重解析点/符号链接）。
/// 返回 `Ok(true)` 表示目标已删净，`Ok(false)` 表示因时间预算/取消提前停止，`Err(())` 表示删除报错。
fn delete_tree_budgeted(
    root: &Path,
    deadline: Instant,
    cancel: &AtomicBool,
    files: &mut u64,
    dirs: &mut u64,
    timed_out: &mut bool,
    cancelled: &mut bool,
) -> Result<bool, ()> {
    if budget_stop(deadline, cancel, timed_out, cancelled) {
        return Ok(false);
    }
    let ext_root = to_extended_path(root);
    let meta = match std::fs::symlink_metadata(&ext_root) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(_) => return Err(()),
    };
    let attrs = meta.file_attributes();
    let is_attr_dir = (attrs & FILE_ATTR_DIR) != 0;
    if is_attr_dir && (attrs & FILE_ATTR_REPARSE) != 0 {
        return match remove_path_retry(root, true) {
            Ok(()) => {
                *dirs += 1;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
            Err(_) => Err(()),
        };
    }
    if !is_attr_dir {
        return match remove_path_retry(root, false) {
            Ok(()) => {
                *files += 1;
                Ok(true)
            }
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(true),
            Err(_) => Err(()),
        };
    }

    let mut stack: Vec<(PathBuf, bool)> = vec![(root.to_path_buf(), false)];
    let mut ops: u32 = 0;
    let mut had_err = false;
    while let Some((dir, visited)) = stack.pop() {
        ops = ops.wrapping_add(1);
        if (ops & 31) == 0 && budget_stop(deadline, cancel, timed_out, cancelled) {
            return Ok(false);
        }
        if visited {
            match remove_path_retry(&dir, true) {
                Ok(()) => *dirs += 1,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => had_err = true,
            }
            continue;
        }
        let ext_dir = to_extended_path(&dir);
        let rd = match std::fs::read_dir(&ext_dir) {
            Ok(r) => r,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(_) => {
                had_err = true;
                continue;
            }
        };
        stack.push((dir.clone(), true));
        for ent in rd {
            ops = ops.wrapping_add(1);
            if (ops & 31) == 0 && budget_stop(deadline, cancel, timed_out, cancelled) {
                return Ok(false);
            }
            let Ok(entry) = ent else {
                had_err = true;
                continue;
            };
            let child = entry.path();
            let child_ext = to_extended_path(&child);
            let Ok(cm) = std::fs::symlink_metadata(&child_ext) else {
                continue;
            };
            let cattrs = cm.file_attributes();
            let child_is_attr_dir = (cattrs & FILE_ATTR_DIR) != 0;
            if child_is_attr_dir && (cattrs & FILE_ATTR_REPARSE) == 0 {
                stack.push((child, false));
            } else if child_is_attr_dir {
                match remove_path_retry(&child, true) {
                    Ok(()) => *dirs += 1,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(_) => had_err = true,
                }
            } else {
                match remove_path_retry(&child, false) {
                    Ok(()) => *files += 1,
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(_) => had_err = true,
                }
            }
        }
    }
    if had_err {
        Err(())
    } else {
        Ok(true)
    }
}

fn clean_bin_dirs_budgeted(
    dirs: &[PathBuf],
    deadline: Instant,
    cancel: &AtomicBool,
) -> DirectCleanReport {
    let mut all_units = Vec::new();
    for d in dirs {
        all_units.extend(collect_bin_units(d));
    }
    let total_units = all_units.len();
    if total_units == 0 {
        return DirectCleanReport::default();
    }
    let queue = Mutex::new(VecDeque::from(all_units));
    let n_threads = total_units.min(WORKER_THREADS_MAX).max(1);
    let stats = Mutex::new(DirectCleanReport {
        total_units,
        ..Default::default()
    });

    std::thread::scope(|s| {
        for _ in 0..n_threads {
            s.spawn(|| {
                let mut local_units = 0usize;
                let mut local_files = 0u64;
                let mut local_dirs = 0u64;
                let mut local_failed = 0usize;
                let mut local_to = false;
                let mut local_cx = false;

                loop {
                    if budget_stop(deadline, cancel, &mut local_to, &mut local_cx) {
                        break;
                    }
                    let unit = { lock_or(&queue).pop_front() };
                    let Some((r_opt, i_opt)) = unit else {
                        break;
                    };
                    let mut unit_ok = true;
                    if let Some(r_path) = r_opt {
                        match delete_tree_budgeted(
                            &r_path,
                            deadline,
                            cancel,
                            &mut local_files,
                            &mut local_dirs,
                            &mut local_to,
                            &mut local_cx,
                        ) {
                            Ok(true) => {}
                            Ok(false) => {
                                // 未删净 $R，必须保留配对 $I，供下轮继续清理
                                break;
                            }
                            Err(()) => unit_ok = false,
                        }
                    }
                    if unit_ok {
                        if let Some(i_path) = i_opt {
                            match remove_path_retry(&i_path, false) {
                                Ok(()) => local_files += 1,
                                Err(e) if e.kind() == ErrorKind::NotFound => {}
                                Err(_) => unit_ok = false,
                            }
                        }
                    }
                    if unit_ok {
                        local_units += 1;
                    } else {
                        local_failed += 1;
                    }
                }

                let mut st = lock_or(&stats);
                st.deleted_units += local_units;
                st.deleted_files += local_files;
                st.deleted_dirs += local_dirs;
                st.failed_units += local_failed;
                st.timed_out |= local_to;
                st.cancelled |= local_cx;
            });
        }
    });

    let mut report = *lock_or(&stats);
    report.remaining_units = report
        .total_units
        .saturating_sub(report.deleted_units + report.failed_units);
    report
}

fn clean_worker(shared: Arc<Shared>, epoch: u64, logoff: bool) {
    if shared.epoch.load(Ordering::SeqCst) != epoch {
        shared.log("关机已取消，本轮回收站清理作废（不落盘、不发事件）");
        finish_clean(&shared);
        return;
    }
    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }
    let _com = ComGuard(unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok() });
    let t0 = Instant::now();
    let before = query_recycle_bin();

    let overall_dl = *lock_or(&shared.shutdown_deadline);
    let wait_sec = effective_wait_sec(lock_or(&shared.cfg).max_wait_sec);
    let clean_deadline = overall_dl
        .unwrap_or_else(|| t0 + Duration::from_secs(wait_sec))
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(|| t0 + Duration::from_secs(wait_sec.saturating_sub(1).max(1)));

    let mut hr = 0u32;
    let mut report = DirectCleanReport::default();
    let mut used_direct = false;

    if let Some(sid) = current_user_sid_string() {
        let dirs = list_fixed_recycle_dirs(&sid);
        if !dirs.is_empty() {
            used_direct = true;
            report = clean_bin_dirs_budgeted(&dirs, clean_deadline, &shared.cancel_clean);
            if report.remaining_units == 0
                && report.failed_units == 0
                && !report.timed_out
                && !report.cancelled
                && Instant::now() < clean_deadline
            {
                let refresh_hr = empty_recycle_bin();
                if refresh_hr != 0 && refresh_hr != HR_ALREADY_EMPTY && refresh_hr != 1 {
                    hr = refresh_hr;
                }
            }
        } else if before.map(|(n, _)| n).unwrap_or(0) > 0 {
            hr = empty_recycle_bin();
        }
    } else {
        hr = empty_recycle_bin();
    }

    if shared.epoch.load(Ordering::SeqCst) != epoch {
        shared.log("关机在清理途中被取消，本轮结果作废");
        finish_clean(&shared);
        return;
    }

    let dur_ms = t0.elapsed().as_millis() as u64;
    let before_items = before.map(|(n, _)| n);
    let ok = if used_direct {
        !report.timed_out && !report.cancelled && report.remaining_units == 0 && report.failed_units == 0
    } else {
        classify_clean_ok(before_items, hr)
    };
    let partial = used_direct && !ok && report.deleted_units > 0;
    let (items, bytes) = before.unwrap_or((-1, -1));

    if before_items == Some(0) && (!used_direct || report.total_units == 0) {
        shared.log(&format!("回收站本来就是空的，无需清理（hr=0x{:08X}）", hr));
    } else if used_direct && ok {
        shared.log(&format!(
            "回收站并行直删成功：清理前 {} 项 / {:.1} MB，实删 {} 单元（{} 文件 / {} 目录），耗时 {:.2} 秒（{}）",
            items,
            bytes as f64 / 1048576.0,
            report.deleted_units,
            report.deleted_files,
            report.deleted_dirs,
            dur_ms as f64 / 1000.0,
            if logoff { "trigger=logoff" } else { "trigger=shutdown" }
        ));
    } else if used_direct {
        shared.log(&format!(
            "回收站限时直删{}：本轮已删 {} 单元（{} 文件 / {} 目录），剩余 {} 单元 / 失败 {} 单元，耗时 {:.2} 秒（已安全放行关机）",
            if report.timed_out { "到达时间上限" } else { "未完全清空" },
            report.deleted_units,
            report.deleted_files,
            report.deleted_dirs,
            report.remaining_units,
            report.failed_units,
            dur_ms as f64 / 1000.0
        ));
    } else {
        shared.log(&format!(
            "回收站清理{}：清理前 {} 项 / {:.1} MB，耗时 {:.1} 秒（hr=0x{:08X}，{}）",
            if ok { "成功" } else { "失败" },
            items,
            bytes as f64 / 1048576.0,
            dur_ms as f64 / 1000.0,
            hr,
            if logoff { "trigger=logoff" } else { "trigger=shutdown" }
        ));
    }

    let rec = serde_json::json!({
        "at": std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64())
            .unwrap_or(0.0),
        "ok": ok,
        "partial": partial,
        "hr": hr,
        "items": items,
        "bytes": bytes,
        "dur_ms": dur_ms,
        "deleted_units": report.deleted_units,
        "deleted_files": report.deleted_files,
        "deleted_dirs": report.deleted_dirs,
        "remaining_units": report.remaining_units,
        "trigger": if logoff { "logoff" } else { "shutdown" },
    });
    let _ = atomic_write_bytes(
        &shared.app_dir.join("data").join("last_clean.json"),
        rec.to_string().as_bytes(),
    );
    finish_clean(&shared);
}

fn finish_clean(shared: &Arc<Shared>) {
    let mut d = lock_or(&shared.done);
    *d = true;
    shared.done_cv.notify_all();
}

fn start_clean(shared: &Arc<Shared>, logoff: bool) {
    let mut started = lock_or(&shared.clean_started);
    if *started {
        return;
    }
    *started = true;
    *lock_or(&shared.done) = false;
    shared.cancel_clean.store(false, Ordering::SeqCst);
    let wait_sec = effective_wait_sec(lock_or(&shared.cfg).max_wait_sec);
    {
        let mut dl = lock_or(&shared.shutdown_deadline);
        if dl.is_none() {
            *dl = Some(Instant::now() + Duration::from_secs(wait_sec));
        }
    }
    shared.log(&format!(
        "收到{}通知，开始并行清空回收站（安全总上限 {} 秒）",
        if logoff { "注销" } else { "关机/重启" },
        wait_sec
    ));
    let epoch = shared.epoch.load(Ordering::SeqCst);
    let worker_shared = shared.clone();
    std::thread::spawn(move || clean_worker(worker_shared, epoch, logoff));
}

fn pump_thread_messages() {
    unsafe {
        let mut msg = uwm::MSG::default();
        while uwm::PeekMessageW(&mut msg, None, 0, 0, uwm::PM_REMOVE).as_bool() {
            if msg.message == uwm::WM_QUIT {
                uwm::PostQuitMessage(msg.wParam.0 as i32);
                break;
            }
            if msg.message == uwm::WM_QUERYENDSESSION || msg.message == uwm::WM_ENDSESSION {
                continue;
            }
            let _ = uwm::TranslateMessage(&msg);
            uwm::DispatchMessageW(&msg);
        }
    }
}

fn wait_with_pump(shared: &Arc<Shared>, epoch_now: u64, deadline: Instant) -> bool {
    let mut done = lock_or(&shared.done);
    while !*done
        && !shared.stopping.load(Ordering::SeqCst)
        && shared.epoch.load(Ordering::SeqCst) == epoch_now
    {
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        drop(done);
        pump_thread_messages();
        done = lock_or(&shared.done);
        if *done
            || shared.stopping.load(Ordering::SeqCst)
            || shared.epoch.load(Ordering::SeqCst) != epoch_now
        {
            break;
        }
        let remain = deadline.saturating_duration_since(Instant::now());
        if remain.is_zero() {
            return false;
        }
        let (g, _) = shared
            .done_cv
            .wait_timeout(done, remain.min(Duration::from_millis(25)))
            .unwrap_or_else(|e| e.into_inner());
        done = g;
    }
    *done
}

fn release_block(hwnd: HWND) {
    unsafe {
        let _ = uwm::ShowWindow(hwnd, uwm::SW_HIDE);
        let _ = ShutdownBlockReasonDestroy(hwnd);
    }
}

fn paint_wait_window(hwnd: HWND) {
    unsafe {
        let mut ps = PAINTSTRUCT::default();
        let hdc = BeginPaint(hwnd, &mut ps);
        if !hdc.is_invalid() {
            let mut rc = RECT::default();
            let _ = uwm::GetClientRect(hwnd, &mut rc);
            let bg: HBRUSH = CreateSolidBrush(COLORREF(0x0024_201E));
            let _ = FillRect(hdc, &rc, bg);
            let _ = DeleteObject(bg.into());
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = SetTextColor(hdc, COLORREF(0x00F2_F2F2));
            let msg_w = wide("WBOX 正在清空回收站，请稍候…");
            let text_len = msg_w.len().saturating_sub(1);
            let _ = TextOutW(hdc, 28, (BLOCK_H / 2 - 12).max(16), &msg_w[..text_len]);
        }
        let _ = EndPaint(hwnd, &ps);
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
            uwm::WM_PAINT => {
                paint_wait_window(hwnd);
                LRESULT(0)
            }
            uwm::WM_QUERYENDSESSION => {
                let logoff = (lparam.0 as u32 & uwm::ENDSESSION_LOGOFF) != 0;
                let cfg = lock_or(&shared.cfg).clone();
                if cfg.enabled && !logoff {
                    if let Some((0, _)) = query_recycle_bin() {
                        *lock_or(&shared.clean_started) = true;
                        finish_clean(&shared);
                        shared.log("回收站已空，直接放行关机");
                        return LRESULT(1);
                    }
                    let reason_w = wide("WBOX-rs 正在清空回收站，马上就好…");
                    let _ = ShutdownBlockReasonCreate(hwnd, PCWSTR::from_raw(reason_w.as_ptr()));
                    start_clean(&shared, logoff);
                    let q_deadline = Instant::now() + Duration::from_secs(QUERY_WAIT_SEC);
                    let mut done = lock_or(&shared.done);
                    while !*done && Instant::now() < q_deadline {
                        let remain = q_deadline.saturating_duration_since(Instant::now());
                        let (g, _) = shared
                            .done_cv
                            .wait_timeout(done, remain.min(Duration::from_millis(50)))
                            .unwrap_or_else(|e| e.into_inner());
                        done = g;
                    }
                    if *done {
                        let _ = ShutdownBlockReasonDestroy(hwnd);
                    }
                }
                LRESULT(1)
            }
            uwm::WM_ENDSESSION => {
                let logoff = (lparam.0 as u32 & uwm::ENDSESSION_LOGOFF) != 0;
                if wparam.0 != 0 {
                    let cfg = lock_or(&shared.cfg).clone();
                    if cfg.enabled && !logoff {
                        if !*lock_or(&shared.done) {
                            start_clean(&shared, logoff);
                        }
                        if !*lock_or(&shared.done) {
                            let reason_w = wide("WBOX-rs 正在清空回收站，马上就好…");
                            let _ = ShutdownBlockReasonCreate(
                                hwnd,
                                PCWSTR::from_raw(reason_w.as_ptr()),
                            );
                            let cx = uwm::GetSystemMetrics(uwm::SM_CXSCREEN);
                            let cy = uwm::GetSystemMetrics(uwm::SM_CYSCREEN);
                            let _ = uwm::SetWindowPos(
                                hwnd,
                                Some(HWND(usize::MAX as *mut c_void)),
                                (cx - BLOCK_W).max(0) / 2,
                                (cy - BLOCK_H).max(0) / 2,
                                BLOCK_W,
                                BLOCK_H,
                                uwm::SWP_NOACTIVATE | uwm::SWP_SHOWWINDOW,
                            );
                            let _ = InvalidateRect(Some(hwnd), None, false);
                            let _ = UpdateWindow(hwnd);
                            let wait_sec = effective_wait_sec(cfg.max_wait_sec);
                            let deadline = (*lock_or(&shared.shutdown_deadline))
                                .unwrap_or_else(|| Instant::now() + Duration::from_secs(wait_sec));
                            let remain_sec = deadline
                                .saturating_duration_since(Instant::now())
                                .as_secs();
                            shared.log(&format!(
                                "清理仍在进行，泵消息等待并挂起关机（剩余预算 {} 秒 / 上限 {} 秒）",
                                remain_sec, wait_sec
                            ));
                            let epoch_now = shared.epoch.load(Ordering::SeqCst);
                            if !wait_with_pump(&shared, epoch_now, deadline) {
                                shared.cancel_clean.store(true, Ordering::SeqCst);
                                shared.log(&format!(
                                    "清理超过安全上限 {} 秒，通知并发停手并收尾放行关机",
                                    wait_sec
                                ));
                                let _ = wait_with_pump(
                                    &shared,
                                    epoch_now,
                                    Instant::now() + Duration::from_millis(500),
                                );
                            }
                        }
                        release_block(hwnd);
                    } else {
                        shared.log("收到结束会话通知，按设置跳过清理");
                    }
                } else {
                    shared.cancel_clean.store(true, Ordering::SeqCst);
                    shared.epoch.fetch_add(1, Ordering::SeqCst);
                    release_block(hwnd);
                    *lock_or(&shared.clean_started) = false;
                    *lock_or(&shared.done) = false;
                    *lock_or(&shared.shutdown_deadline) = None;
                    shared.log("系统关机被取消，已停止清理并放行");
                }
                LRESULT(0)
            }
            uwm::WM_CLOSE => {
                release_block(hwnd);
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

struct WatcherExitGuard(Arc<Shared>);
impl Drop for WatcherExitGuard {
    fn drop(&mut self) {
        SHARED.with(|cell| *cell.borrow_mut() = None);
        {
            *lock_or(&self.0.watcher_alive.0) = false;
        }
        self.0.watcher_alive.1.notify_all();
    }
}

fn should_abort_startup(shared: &Shared) -> bool {
    shared.stopping.load(Ordering::SeqCst)
}

fn watcher_main(shared: Arc<Shared>) {
    let _exit_guard = WatcherExitGuard(shared.clone());
    if should_abort_startup(&shared) {
        return;
    }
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
                let w = wide(&name);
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
        let title_w = wide("WBOX-rs 回收站");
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
                if should_abort_startup(&shared) {
                    let _ = uwm::DestroyWindow(h);
                    let _ = uwm::UnregisterClassW(
                        PCWSTR::from_raw(cls_w.as_ptr()),
                        Some(hinst.into()),
                    );
                    return;
                }
                *lock_or(&shared.hwnd) = Some(h.0 as isize);
                shared.log(&format!(
                    "关机监听已就绪（hwnd={:?}，level=0x{:X}，安全上限={}s，注销不清理）",
                    *lock_or(&shared.hwnd),
                    SHUTDOWN_LEVEL,
                    effective_wait_sec(lock_or(&shared.cfg).max_wait_sec)
                ));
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
                break;
            }
            let _ = uwm::TranslateMessage(&msg);
            uwm::DispatchMessageW(&msg);
        }
        *lock_or(&shared.hwnd) = None;
        let _ = uwm::UnregisterClassW(PCWSTR::from_raw(cls_w.as_ptr()), Some(hinst.into()));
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
        if let Some(shared) = &self.shared {
            *lock_or(&shared.cfg) = self.cfg.clone();
            if !self.cfg.enabled {
                shared.stopping.store(true, Ordering::SeqCst);
                shared.cancel_clean.store(true, Ordering::SeqCst);
                if let Some(h) = lock_or(&shared.hwnd).take() {
                    unsafe {
                        let _ = uwm::PostMessageW(
                            Some(HWND(h as *mut c_void)),
                            uwm::WM_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
                shared.wait_exit(Duration::from_millis(500));
                shared.log("关机清回收站已热禁用，已关闭监听窗口与线程");
                self.watcher = None;
                self.shared = None;
            }
        }
    }

    fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}

    fn on_tick(&mut self, env: &mut TickEnv) {
        if self.cfg.enabled && self.watcher.is_none() {
            let _ = env.now.elapsed();
            let shared = Arc::new(Shared {
                cfg: Mutex::new(self.cfg.clone()),
                hwnd: Mutex::new(None),
                stopping: AtomicBool::new(false),
                cancel_clean: AtomicBool::new(false),
                watcher_alive: (Mutex::new(true), Condvar::new()),
                epoch: AtomicU64::new(0),
                shutdown_deadline: Mutex::new(None),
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

    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        if let Some(shared) = &self.shared {
            shared.stopping.store(true, Ordering::SeqCst);
            shared.cancel_clean.store(true, Ordering::SeqCst);
            let hwnd = lock_or(&shared.hwnd).take();
            if let Some(h) = hwnd {
                unsafe {
                    let _ = uwm::PostMessageW(
                        Some(HWND(h as *mut c_void)),
                        uwm::WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
                shared.wait_exit(Duration::from_millis(500));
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

    fn cleanup_temp_dir(dir: &Path) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                let w = wide(&p.to_string_lossy());
                unsafe {
                    let _ = SetFileAttributesW(PCWSTR::from_raw(w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
                }
                if p.is_dir() {
                    cleanup_temp_dir(&p);
                    let _ = std::fs::remove_dir(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
        let _ = std::fs::remove_dir(dir);
    }

    #[test]
    fn empty_hr_classification() {
        assert!(classify_clean_ok(Some(0), 0));
        assert!(classify_clean_ok(Some(0), HR_ALREADY_EMPTY));
        assert!(classify_clean_ok(Some(0), 1));
        assert!(!classify_clean_ok(Some(3), 0x8000_0005));
        assert!(!classify_clean_ok(None, HR_ALREADY_EMPTY));
    }

    #[test]
    fn effective_wait_clamps_legacy_60s_to_safe_ceiling() {
        assert_eq!(effective_wait_sec(60), 20);
        assert_eq!(effective_wait_sec(15), 15);
        assert_eq!(effective_wait_sec(1), 5);
    }

    #[test]
    fn current_user_sid_formats_valid_windows_sid() {
        let sid = current_user_sid_string().expect("Windows 进程必须能取到用户 SID");
        assert!(sid.starts_with("S-1-"), "unexpected sid: {}", sid);
        assert!(sid[4..].split('-').all(|seg| !seg.is_empty() && seg.chars().all(|c| c.is_ascii_digit())));
    }

    #[test]
    fn direct_clean_deletes_r_and_i_and_preserves_desktop_ini() {
        let dir = std::env::temp_dir().join(format!("wbox-sb-clean-{}", std::process::id()));
        cleanup_temp_dir(&dir);
        std::fs::create_dir_all(dir.join("$RDIR1").join("sub")).unwrap();
        std::fs::write(dir.join("desktop.ini"), b"[.ShellClassInfo]").unwrap();
        std::fs::write(dir.join("$RFILE1.txt"), b"data").unwrap();
        let ro_w = wide(&dir.join("$RFILE1.txt").to_string_lossy());
        unsafe {
            // FILE_ATTRIBUTE_READONLY = 1
            let _ = SetFileAttributesW(
                PCWSTR::from_raw(ro_w.as_ptr()),
                windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY,
            );
        }
        std::fs::write(dir.join("$IFILE1.txt"), b"meta").unwrap();
        std::fs::write(dir.join("$RDIR1").join("sub").join("a.bin"), b"123").unwrap();
        std::fs::write(dir.join("$IDIR1"), b"meta").unwrap();
        std::fs::write(dir.join("$IORPHAN"), b"orphan").unwrap();

        let cancel = AtomicBool::new(false);
        let r = clean_bin_dirs_budgeted(&[dir.clone()], Instant::now() + Duration::from_secs(10), &cancel);
        assert_eq!(r.total_units, 3);
        assert_eq!(r.deleted_units, 3);
        assert_eq!(r.remaining_units, 0);
        assert_eq!(r.failed_units, 0);
        assert!(!r.timed_out);
        assert!(dir.join("desktop.ini").exists(), "desktop.ini 不得删除");
        assert!(!dir.join("$RFILE1.txt").exists());
        assert!(!dir.join("$IFILE1.txt").exists());
        assert!(!dir.join("$RDIR1").exists());
        assert!(!dir.join("$IDIR1").exists());
        assert!(!dir.join("$IORPHAN").exists());
        cleanup_temp_dir(&dir);
    }

    #[test]
    fn direct_clean_stops_immediately_when_cancelled_and_keeps_i_pair() {
        let dir = std::env::temp_dir().join(format!("wbox-sb-cancel-{}", std::process::id()));
        cleanup_temp_dir(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("$R100.txt"), b"hello").unwrap();
        std::fs::write(dir.join("$I100.txt"), b"meta").unwrap();

        let cancel = AtomicBool::new(true);
        let r = clean_bin_dirs_budgeted(&[dir.clone()], Instant::now() + Duration::from_secs(10), &cancel);
        assert!(r.cancelled);
        assert_eq!(r.deleted_units, 0);
        assert_eq!(r.remaining_units, 1);
        assert!(dir.join("$R100.txt").exists());
        assert!(dir.join("$I100.txt").exists());
        cleanup_temp_dir(&dir);
    }

    #[test]
    fn stopping_flag_cancels_startup_race() {
        let dir = std::env::temp_dir().join(format!("wbox-sb-race-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let shared = Arc::new(Shared {
            cfg: Mutex::new(ShutdownBinConf { enabled: true, max_wait_sec: 15 }),
            hwnd: Mutex::new(None),
            stopping: AtomicBool::new(true),
            cancel_clean: AtomicBool::new(false),
            watcher_alive: (Mutex::new(true), Condvar::new()),
            epoch: AtomicU64::new(0),
            shutdown_deadline: Mutex::new(None),
            clean_started: Mutex::new(false),
            done: Mutex::new(false),
            done_cv: Condvar::new(),
            log: wbox_core::events::EventLog::new(&dir),
            app_dir: dir.clone(),
        });
        assert!(should_abort_startup(&shared));
        watcher_main(shared.clone());
        assert!(
            !*lock_or(&shared.watcher_alive.0),
            "stopping=true 时 watcher 必须立刻退出并通知"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_disable_updates_shared_cfg_and_drops_shared() {
        let dir = std::env::temp_dir().join(format!("wbox-sb-dis-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let shared = Arc::new(Shared {
            cfg: Mutex::new(ShutdownBinConf { enabled: true, max_wait_sec: 15 }),
            hwnd: Mutex::new(None),
            stopping: AtomicBool::new(false),
            cancel_clean: AtomicBool::new(false),
            watcher_alive: (Mutex::new(false), Condvar::new()),
            epoch: AtomicU64::new(0),
            shutdown_deadline: Mutex::new(None),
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
        assert!(
            !shared_ref.cfg.lock().unwrap().enabled,
            "shared.cfg 必须同步为 false"
        );
        assert!(shared_ref.stopping.load(Ordering::SeqCst));
        assert!(p.shared.is_none(), "禁用后 shared 引用必须清理");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_clean_unlinks_junction_without_touching_target() {
        let root = std::env::temp_dir().join(format!("wbox-sb-junc-{}", std::process::id()));
        let bin_dir = root.join("bin");
        let target_dir = root.join("target");
        let junc = bin_dir.join("$RJUNC1");
        let _ = std::fs::remove_dir(&junc);
        cleanup_temp_dir(&root);
        std::fs::create_dir_all(&bin_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        std::fs::write(target_dir.join("keep.txt"), b"safe").unwrap();
        let st = std::process::Command::new("cmd")
            .args([
                "/c",
                "mklink",
                "/J",
                &junc.to_string_lossy(),
                &target_dir.to_string_lossy(),
            ])
            .status()
            .expect("mklink /J 启动失败");
        assert!(st.success(), "mklink /J 失败");
        std::fs::write(bin_dir.join("$IJUNC1"), b"meta").unwrap();

        let cancel = AtomicBool::new(false);
        let r = clean_bin_dirs_budgeted(&[bin_dir.clone()], Instant::now() + Duration::from_secs(10), &cancel);
        assert_eq!(r.failed_units, 0);
        assert_eq!(r.deleted_units, 1);
        assert_eq!(r.remaining_units, 0);
        assert!(!junc.exists(), "Junction 本身应已卸载");
        assert!(!bin_dir.join("$IJUNC1").exists(), "配对 $I 应已删除");
        assert!(target_dir.join("keep.txt").exists(), "绝不得穿透删除 Junction 目标目录内容");

        let _ = std::fs::remove_dir(&junc);
        cleanup_temp_dir(&root);
    }
}
