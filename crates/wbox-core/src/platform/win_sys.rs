//! 系统级平台封装（P0-5）：特权 / 关机 / 回收站 / COM / CPU 内存采样 / 注册表 / ADL / 外部进程。
//! idle_shutdown、shutdown_bin、desktop_hud 只调用本模块，不直接引用 windows crate。

use std::os::windows::process::CommandExt;
use std::path::Path;

/// 原子写文件（经核心共享 win_util；插件只经平台门面调用，不直接依赖核心内部工具模块）。
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    crate::win_util::atomic_write_bytes(path, data)
}

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DETACHED_PROCESS: u32 = 0x0000_0008;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

// ---------------- 特权与关机 ----------------

/// 启用当前进程令牌中的指定特权（如 SeShutdownPrivilege）。
pub fn enable_privilege(name: &str) -> Result<(), String> {
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID,
    };
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    let name_w = wide(name);
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES,
            &mut token,
        )
        .map_err(|e| format!("OpenProcessToken: {}", e))?;
        let mut luid = LUID::default();
        if let Err(e) = LookupPrivilegeValueW(
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::from_raw(name_w.as_ptr()),
            &mut luid,
        ) {
            let _ = CloseHandle(token);
            return Err(format!("LookupPrivilegeValue: {}", e));
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let r = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        let last_err = GetLastError();
        let _ = CloseHandle(token);
        r.map_err(|e| format!("AdjustTokenPrivileges: {}", e))?;
        if last_err == ERROR_NOT_ALL_ASSIGNED {
            return Err("ERROR_NOT_ALL_ASSIGNED（令牌未持有该权限）".into());
        }
        Ok(())
    }
}

/// 发起系统关机倒计时（不强制关闭应用、不重启）。
pub fn initiate_shutdown(message: &str, timeout_secs: u32) -> Result<(), String> {
    use windows::Win32::System::Shutdown::{InitiateSystemShutdownExW, SHUTDOWN_REASON};
    let msg: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        InitiateSystemShutdownExW(
            windows::core::PCWSTR::null(),
            windows::core::PCWSTR::from_raw(msg.as_ptr()),
            timeout_secs,
            false,
            false,
            SHUTDOWN_REASON(0),
        )
        .map_err(|e| e.to_string())
    }
}

/// 撤销已排队的系统关机。
pub fn abort_shutdown() -> Result<(), String> {
    unsafe { windows::Win32::System::Shutdown::AbortSystemShutdownW(windows::core::PCWSTR::null()) }
        .map_err(|e| e.to_string())
}

/// 设置进程在关机序列中的优先级。
pub fn set_process_shutdown_parameters(level: u32) {
    use windows::Win32::System::Threading::SetProcessShutdownParameters;
    unsafe {
        let _ = SetProcessShutdownParameters(level, 0);
    }
}

/// 挂起关机并显示阻止理由（等待窗口期间）。
pub fn shutdown_block_reason_create(hwnd: isize, reason: &str) -> bool {
    use windows::Win32::System::Shutdown::ShutdownBlockReasonCreate;
    let h = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
    let w = wide(reason);
    unsafe {
        ShutdownBlockReasonCreate(h, windows::core::PCWSTR::from_raw(w.as_ptr())).is_ok()
    }
}

/// 解除关机阻止理由。
pub fn shutdown_block_reason_destroy(hwnd: isize) {
    use windows::Win32::System::Shutdown::ShutdownBlockReasonDestroy;
    let h = windows::Win32::Foundation::HWND(hwnd as *mut std::ffi::c_void);
    unsafe {
        let _ = ShutdownBlockReasonDestroy(h);
    }
}

// ---------------- COM ----------------

pub struct ComStaGuard(bool);

impl Drop for ComStaGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

/// 初始化当前线程 COM STA，返回 RAII 守卫（退出作用域自动 CoUninitialize）。
pub fn init_com_sta() -> ComStaGuard {
    let ok = unsafe {
        windows::Win32::System::Com::CoInitializeEx(
            None,
            windows::Win32::System::Com::COINIT_APARTMENTTHREADED,
        )
        .is_ok()
    };
    ComStaGuard(ok)
}

// ---------------- 回收站 ----------------

pub fn query_recycle_bin() -> Option<(i64, i64)> {
    use windows::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};
    unsafe {
        let mut info = SHQUERYRBINFO::default();
        info.cbSize = std::mem::size_of::<SHQUERYRBINFO>() as u32;
        SHQueryRecycleBinW(windows::core::PCWSTR::null(), &mut info).ok()?;
        Some((info.i64NumItems, info.i64Size))
    }
}

/// 空回收站；NOCONFIRMATION|NOPROGRESSUI|NOSOUND。成功返回 0，失败返回 HRESULT 原始码。
pub fn empty_recycle_bin() -> u32 {
    use windows::Win32::UI::Shell::{SHEmptyRecycleBinW, SHERB_NOCONFIRMATION, SHERB_NOPROGRESSUI, SHERB_NOSOUND};
    let flags = SHERB_NOCONFIRMATION | SHERB_NOPROGRESSUI | SHERB_NOSOUND;
    unsafe {
        match SHEmptyRecycleBinW(None, windows::core::PCWSTR::null(), flags) {
            Ok(()) => 0,
            Err(e) => e.code().0 as u32,
        }
    }
}

// ---------------- 时间 / 输入空闲 / 进程时间 ----------------

pub fn local_hm() -> (u32, u32) {
    let st = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    (st.wHour as u32, st.wMinute as u32)
}

pub fn tick_count() -> u32 {
    unsafe { windows::Win32::System::SystemInformation::GetTickCount() }
}

pub fn last_input_tick() -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    unsafe {
        let mut li = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        if GetLastInputInfo(&mut li).as_bool() {
            Some(li.dwTime)
        } else {
            None
        }
    }
}

pub fn idle_secs_from_ticks(now_ms: u32, last_ms: u32) -> u64 {
    now_ms.wrapping_sub(last_ms) as u64 / 1000
}

/// 键鼠空闲秒数；读不到返回 None（调用方保守按忙处理）。
pub fn input_idle_secs() -> Option<u64> {
    last_input_tick().map(|last| idle_secs_from_ticks(tick_count(), last))
}

/// 进程内核+用户时间（100ns 单位）。
pub fn process_times(pid: u32) -> Option<(u64, u64)> {
    use windows::Win32::Foundation::{CloseHandle, FILETIME};
    use windows::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut c = FILETIME::default();
        let mut e = FILETIME::default();
        let mut k = FILETIME::default();
        let mut u = FILETIME::default();
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return None;
        }
        let conv = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
        Some((conv(k), conv(u)))
    }
}

// ---------------- CPU / 内存 / 频率采样 ----------------

pub fn screen_cpu(prev_idle: &mut (u64, u64, u64)) -> f64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::GetSystemTimes;
    unsafe {
        let conv = |ft: FILETIME| -> u64 {
            ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64
        };
        let mut i = FILETIME::default();
        let mut k = FILETIME::default();
        let mut u = FILETIME::default();
        if GetSystemTimes(Some(&mut i), Some(&mut k), Some(&mut u)).is_err() {
            return 0.0;
        }
        let (i2, k2, u2) = (conv(i), conv(k), conv(u));
        let (i1, k1, u1) = *prev_idle;
        *prev_idle = (i2, k2, u2);
        let dt = (k2.saturating_sub(k1)) as f64 + (u2.saturating_sub(u1)) as f64;
        let di = (i2.saturating_sub(i1)) as f64;
        if dt <= 0.0 {
            return 0.0;
        }
        ((dt - di) / dt * 100.0).clamp(0.0, 100.0)
    }
}

pub fn ram_usage() -> (f64, Option<u64>, Option<u64>) {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    unsafe {
        let mut ms = MEMORYSTATUSEX::default();
        ms.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
        if GlobalMemoryStatusEx(&mut ms).is_err() {
            return (0.0, None, None);
        }
        let total = ms.ullTotalPhys as u64;
        let used = total.saturating_sub(ms.ullAvailPhys as u64);
        (
            (ms.dwMemoryLoad as f64).clamp(0.0, 100.0),
            Some(used),
            Some(total),
        )
    }
}

/// 标称 CPU 频率（注册表 HARDWARE\...\0 的 ~MHz）。
pub fn nominal_cpu_mhz() -> Option<f64> {
    use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD};
    unsafe {
        let sub_w = wide(r"HARDWARE\DESCRIPTION\System\CentralProcessor\0");
        let key_w = wide("~MHz");
        let mut val: u32 = 0;
        let mut size = std::mem::size_of::<u32>() as u32;
        let rc = RegGetValueW(
            HKEY_LOCAL_MACHINE,
            windows::core::PCWSTR::from_raw(sub_w.as_ptr()),
            windows::core::PCWSTR::from_raw(key_w.as_ptr()),
            RRF_RT_REG_DWORD,
            None,
            Some(&mut val as *mut u32 as *mut std::ffi::c_void),
            Some(&mut size),
        );
        if rc.is_ok() && val > 0 {
            Some(val as f64)
        } else {
            None
        }
    }
}

// ---------------- N 卡频率（nvidia-smi） ----------------

pub fn nvidia_clock_mhz() -> Option<f64> {
    static NVIDIA_SMI_STATE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    if NVIDIA_SMI_STATE.load(std::sync::atomic::Ordering::Relaxed) == 2 {
        return None;
    }
    let out = match std::process::Command::new("nvidia-smi")
        .args(["--query-gpu=clocks.sm", "--format=csv,noheader,nounits"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
    {
        Ok(o) => {
            NVIDIA_SMI_STATE.store(1, std::sync::atomic::Ordering::Relaxed);
            o
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            NVIDIA_SMI_STATE.store(2, std::sync::atomic::Ordering::Relaxed);
            return None;
        }
        Err(_) => return None,
    };
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines().next().and_then(|l| l.trim().parse::<f64>().ok())
}

// ---------------- AMD ADL 时钟 ----------------

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct AdlSensor {
    supported: i32,
    value: i32,
}

const ADL_PMLOG_MAX_SENSORS: usize = 256;
const PMLOG_CLK_GFXCLK: usize = 1;

#[repr(C)]
struct AdlPmLog {
    size: i32,
    sensors: [AdlSensor; ADL_PMLOG_MAX_SENSORS],
}

type AdlAlloc = unsafe extern "C" fn(i32) -> *mut std::ffi::c_void;
type FnAdlCreate = unsafe extern "C" fn(AdlAlloc, i32, *mut *mut std::ffi::c_void) -> i32;
type FnAdlDestroy = unsafe extern "C" fn(*mut std::ffi::c_void) -> i32;
type FnAdlNum = unsafe extern "C" fn(*mut std::ffi::c_void, *mut i32) -> i32;
type FnAdlActive = unsafe extern "C" fn(*mut std::ffi::c_void, i32, *mut i32) -> i32;
type FnAdlPm = unsafe extern "C" fn(*mut std::ffi::c_void, i32, *mut AdlPmLog) -> i32;
type MallocFn = unsafe extern "C" fn(usize) -> *mut std::ffi::c_void;

static MSVCRT_MALLOC: std::sync::OnceLock<MallocFn> = std::sync::OnceLock::new();

unsafe extern "C" fn adl_alloc(size: i32) -> *mut std::ffi::c_void {
    match MSVCRT_MALLOC.get() {
        Some(f) => f(size.max(1) as usize),
        None => std::ptr::null_mut(),
    }
}

pub struct AdlClock {
    lib: windows::Win32::Foundation::HMODULE,
    ctx: *mut std::ffi::c_void,
    destroy: Option<FnAdlDestroy>,
    idx: i32,
    pm: FnAdlPm,
}
unsafe impl Send for AdlClock {}

impl Drop for AdlClock {
    fn drop(&mut self) {
        unsafe {
            if let Some(d) = self.destroy {
                let ctx = self.ctx;
                if !ctx.is_null() {
                    self.ctx = std::ptr::null_mut();
                    let _ = d(ctx);
                }
            }
            if !self.lib.is_invalid() {
                let _ = windows::Win32::Foundation::FreeLibrary(self.lib);
            }
        }
    }
}

impl AdlClock {
    /// 懒打开 ADL 驱动并选第一个活动适配器；不可用返回 None。
    pub fn open() -> Option<AdlClock> {
        unsafe { Self::open_inner() }
    }

    unsafe fn open_inner() -> Option<AdlClock> {
        use windows::Win32::Foundation::FreeLibrary;
        use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
        let adl_w = wide("atiadlxx.dll");
        let crt_w = wide("msvcrt.dll");
        let lib = LoadLibraryW(windows::core::PCWSTR::from_raw(adl_w.as_ptr())).ok()?;
        if MSVCRT_MALLOC.get().is_none() {
            if let Ok(m) = LoadLibraryW(windows::core::PCWSTR::from_raw(crt_w.as_ptr())) {
                let p = GetProcAddress(m, windows::core::s!("malloc"));
                if let Some(f) = p {
                    let f: MallocFn = std::mem::transmute(f);
                    let _ = MSVCRT_MALLOC.set(f);
                }
            }
        }
        let create_p = GetProcAddress(lib, windows::core::s!("ADL2_Main_Control_Create"));
        if create_p.is_none() {
            let _ = FreeLibrary(lib);
            return None;
        }
        let destroy: Option<FnAdlDestroy> =
            GetProcAddress(lib, windows::core::s!("ADL2_Main_Control_Destroy"))
                .map(|p| std::mem::transmute(p));
        let create: FnAdlCreate = std::mem::transmute(create_p);
        let mut ctx: *mut std::ffi::c_void = std::ptr::null_mut();
        let rc = create(adl_alloc, 1, &mut ctx);
        if rc != 0 || ctx.is_null() {
            let _ = FreeLibrary(lib);
            return None;
        }
        let cleanup = |c: *mut std::ffi::c_void| {
            if let Some(d) = destroy {
                if !c.is_null() {
                    let _ = d(c);
                }
            }
            let _ = FreeLibrary(lib);
        };
        let num_p = GetProcAddress(lib, windows::core::s!("ADL2_Adapter_NumberOfAdapters_Get"));
        let act_p = GetProcAddress(lib, windows::core::s!("ADL2_Adapter_Active_Get"));
        let pm_p = GetProcAddress(lib, windows::core::s!("ADL2_New_QueryPMLogData_Get"));
        if num_p.is_none() || act_p.is_none() || pm_p.is_none() {
            cleanup(ctx);
            return None;
        }
        let num_fn: FnAdlNum = std::mem::transmute(num_p);
        let act_fn: FnAdlActive = std::mem::transmute(act_p);
        let mut num = 0i32;
        if num_fn(ctx, &mut num) != 0 || num <= 0 {
            cleanup(ctx);
            return None;
        }
        let mut idx = -1i32;
        for i in 0..num.min(16) {
            let mut active = 0i32;
            if act_fn(ctx, i, &mut active) == 0 && active != 0 {
                idx = i;
                break;
            }
        }
        if idx < 0 {
            cleanup(ctx);
            return None;
        }
        let pm: FnAdlPm = std::mem::transmute(pm_p);
        Some(AdlClock {
            lib,
            ctx,
            destroy,
            idx,
            pm,
        })
    }

    /// 当前 GFXCLK（MHz）。
    pub fn mhz(&self) -> Option<f64> {
        unsafe {
            let mut buf = AdlPmLog {
                size: std::mem::size_of::<AdlPmLog>() as i32,
                sensors: [AdlSensor::default(); ADL_PMLOG_MAX_SENSORS],
            };
            if (self.pm)(self.ctx, self.idx, &mut buf) == 0 {
                let s = buf.sensors[PMLOG_CLK_GFXCLK];
                if s.supported != 0 && s.value > 0 && s.value < 10000 {
                    return Some(s.value as f64);
                }
            }
            None
        }
    }
}

// ---------------- 外部进程（CREATE_NO_WINDOW） ----------------

/// 以 CREATE_NO_WINDOW 启动控制台程序并返回输出（避免 GUI/守护闪黑框）。
pub fn run_hidden_command(
    program: &str,
    args: &[std::ffi::OsString],
) -> std::io::Result<std::process::Output> {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).creation_flags(CREATE_NO_WINDOW);
    cmd.output()
}

/// 构造带 CREATE_NO_WINDOW 的命令（插件用于捕获输出，不直接依赖 std::os::windows）。
pub fn command_hidden(program: &str, args: &[String]) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args).creation_flags(CREATE_NO_WINDOW);
    cmd
}

/// 构造带 CREATE_NO_WINDOW | DETACHED_PROCESS 的后台命令。
pub fn command_hidden_detached(program: &str, args: &[String]) -> std::process::Command {
    let mut cmd = std::process::Command::new(program);
    cmd.args(args)
        .creation_flags(CREATE_NO_WINDOW | DETACHED_PROCESS);
    cmd
}

pub fn open_in_notepad(path: &Path) -> Result<(), String> {
    std::process::Command::new("notepad")
        .arg(path)
        .spawn()
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// 读取本机“应用和功能”卸载项的 DisplayName 列表（只读；idle_shutdown 扫描已安装 Agent 用）。
pub fn uninstall_display_names() -> Vec<String> {
    use windows::core::{w, PCWSTR};
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegEnumKeyW, RegGetValueW, RegOpenKeyExW, HKEY, HKEY_CURRENT_USER,
        HKEY_LOCAL_MACHINE, KEY_READ, RRF_RT_REG_SZ,
    };

    let mut names = Vec::new();
    let targets: [(HKEY, PCWSTR); 3] = [
        (
            HKEY_CURRENT_USER,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall"),
        ),
        (
            HKEY_LOCAL_MACHINE,
            w!("Software\\Microsoft\\Windows\\CurrentVersion\\Uninstall"),
        ),
        (
            HKEY_LOCAL_MACHINE,
            w!("Software\\WOW6432Node\\Microsoft\\Windows\\CurrentVersion\\Uninstall"),
        ),
    ];

    unsafe {
        for (root, sub) in targets {
            let mut hkey = HKEY::default();
            if RegOpenKeyExW(root, sub, Some(0), KEY_READ, &mut hkey) != ERROR_SUCCESS {
                continue;
            }
            let mut idx = 0u32;
            loop {
                let mut key_buf = [0u16; 256];
                let rc = RegEnumKeyW(hkey, idx, Some(&mut key_buf));
                if rc != ERROR_SUCCESS {
                    break;
                }
                idx += 1;
                let mut val_buf = [0u16; 256];
                let mut bytes = (val_buf.len() * 2) as u32;
                let vrc = RegGetValueW(
                    hkey,
                    PCWSTR::from_raw(key_buf.as_ptr()),
                    w!("DisplayName"),
                    RRF_RT_REG_SZ,
                    None,
                    Some(val_buf.as_mut_ptr() as *mut core::ffi::c_void),
                    Some(&mut bytes),
                );
                if vrc == ERROR_SUCCESS && bytes >= 2 {
                    let chars = (bytes as usize / 2).saturating_sub(1);
                    let s = String::from_utf16_lossy(&val_buf[..chars]);
                    if !s.trim().is_empty() {
                        names.push(s);
                    }
                }
            }
            let _ = RegCloseKey(hkey);
        }
    }
    names
}

/// 当前用户 SID 字符串（如 S-1-5-21-...）；回收站 `$Recycle.Bin\<SID>` 定位用。
pub fn current_user_sid_string() -> Option<String> {
    use std::ffi::c_void;
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::Security::{
        GetSidIdentifierAuthority, GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
        IsValidSid, TokenUser, PSID, TOKEN_QUERY, TOKEN_USER,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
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

fn extended_path(p: &Path) -> std::path::PathBuf {
    let raw = p.as_os_str().to_string_lossy();
    if raw.starts_with(r"\\?\") {
        return p.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix(r"\\") {
        return std::path::PathBuf::from(format!(r"\\?\UNC\{}", rest));
    }
    let bytes = raw.as_bytes();
    if bytes.len() >= 2 && bytes[1] == b':' {
        return std::path::PathBuf::from(format!(r"\\?\{}", raw));
    }
    p.to_path_buf()
}

/// 列出各固定盘 `$Recycle.Bin\<SID>`（跳过重解析点目录）。
pub fn fixed_recycle_dirs_for_sid(sid: &str) -> Vec<std::path::PathBuf> {
    use std::os::windows::fs::MetadataExt;
    use windows::Win32::Storage::FileSystem::{
        GetDriveTypeW, GetLogicalDriveStringsW, FILE_ATTRIBUTE_REPARSE_POINT,
    };
    const DRIVE_FIXED: u32 = 3;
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
        let dtype = unsafe { GetDriveTypeW(windows::core::PCWSTR::from_raw(root_w.as_ptr())) };
        if dtype != DRIVE_FIXED {
            continue;
        }
        let root = String::from_utf16_lossy(slice);
        let candidate = Path::new(&root).join("$Recycle.Bin").join(sid);
        if let Ok(meta) = std::fs::symlink_metadata(&candidate) {
            if meta.is_dir()
                && (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
            {
                dirs.push(candidate);
            }
        }
    }
    dirs
}

/// 删除单文件/空目录；只读属性时先清属性再重试一次。
pub fn remove_path_retry(path: &Path, is_dir: bool) -> std::io::Result<()> {
    use windows::Win32::Storage::FileSystem::{
        SetFileAttributesW, FILE_ATTRIBUTE_NORMAL,
    };
    let ext = extended_path(path);
    let run = |p: &Path| {
        if is_dir {
            std::fs::remove_dir(p)
        } else {
            std::fs::remove_file(p)
        }
    };
    match run(&ext) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => {
            let ext_w = wide(&ext.to_string_lossy());
            unsafe {
                let _ = SetFileAttributesW(
                    windows::core::PCWSTR::from_raw(ext_w.as_ptr()),
                    FILE_ATTRIBUTE_NORMAL,
                );
            }
            run(&ext)
        }
        Err(e) => Err(e),
    }
}

/// 读取符号链接元数据的 Windows 文件属性位。
pub fn symlink_file_attributes(path: &Path) -> Option<u32> {
    use std::os::windows::fs::MetadataExt;
    let ext = extended_path(path);
    std::fs::symlink_metadata(ext).ok().map(|m| m.file_attributes())
}

/// 设置文件为普通属性（用于清理只读测试文件）。
pub fn set_file_attributes_normal(path: &Path) {
    use windows::Win32::Storage::FileSystem::{
        SetFileAttributesW, FILE_ATTRIBUTE_NORMAL,
    };
    let ext = extended_path(path);
    let w = wide(&ext.to_string_lossy());
    unsafe {
        let _ = SetFileAttributesW(windows::core::PCWSTR::from_raw(w.as_ptr()), FILE_ATTRIBUTE_NORMAL);
    }
}

/// 设置文件只读属性（回收站直删测试用）。
pub fn set_file_readonly(path: &Path, readonly: bool) {
    use windows::Win32::Storage::FileSystem::{
        SetFileAttributesW, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_READONLY,
    };
    let ext = extended_path(path);
    let w = wide(&ext.to_string_lossy());
    let attr = if readonly {
        FILE_ATTRIBUTE_READONLY
    } else {
        FILE_ATTRIBUTE_NORMAL
    };
    unsafe {
        let _ = SetFileAttributesW(windows::core::PCWSTR::from_raw(w.as_ptr()), attr);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adl_destroy_passes_handle_by_value() {
        use std::sync::atomic::AtomicUsize;
        static GOT_ARG: AtomicUsize = AtomicUsize::new(0);
        static CALL_COUNT: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn mock_destroy(ctx: *mut std::ffi::c_void) -> i32 {
            CALL_COUNT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            GOT_ARG.store(ctx as usize, std::sync::atomic::Ordering::SeqCst);
            0
        }
        unsafe extern "C" fn mock_pm(_: *mut std::ffi::c_void, _: i32, _: *mut AdlPmLog) -> i32 {
            -1
        }
        let fake_ctx = 0x1234_5678usize as *mut std::ffi::c_void;
        let clk = AdlClock {
            lib: windows::Win32::Foundation::HMODULE(core::ptr::null_mut()),
            ctx: fake_ctx,
            destroy: Some(mock_destroy),
            idx: 0,
            pm: mock_pm,
        };
        drop(clk);
        assert_eq!(CALL_COUNT.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(GOT_ARG.load(std::sync::atomic::Ordering::SeqCst), fake_ctx as usize);

        let null_clk = AdlClock {
            lib: windows::Win32::Foundation::HMODULE(core::ptr::null_mut()),
            ctx: core::ptr::null_mut(),
            destroy: Some(mock_destroy),
            idx: 0,
            pm: mock_pm,
        };
        drop(null_clk);
        assert_eq!(CALL_COUNT.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn adl_open_and_drop_twice_no_crash() {
        for round in 0..2 {
            if let Some(clk) = AdlClock::open() {
                let _ = clk.mhz();
                drop(clk);
                eprintln!("adl_open_and_drop_twice_no_crash round={} ok", round);
            }
        }
    }
}
