//! 安装器 P0+P1：纯文件层 + 校验链（v0.9.10，INSTALLER-PLAN.md §7）。
//!
//! P0（v0.9.9）：
//! - 目录布局：`bin/v<版本>/`、`bin/current`（目录 junction 指针）、`data/`、`tasks/`、`state.json`
//! - 事务状态机：Stable→Preparing(验签)→Staging(mock 停守护)→Switching(切指针)
//!   →Verifying(mock 查活)→Committed；任一步失败 → Failed + 指针回滚
//! - 计划任务以 `TaskCtl` trait 抽象，只提供 `MockTask`；真实 COM/PowerShell
//!   实现属于 P2，本模块不触碰任何真实计划任务
//!
//! P1（v0.9.10）校验链，全部 fail-closed：
//! - `release.json` 清单：{version, pubkey_fingerprint, exe_sha256,
//!   plugins:[{id, file, sha256, signature}]}
//! - 顺序强制：sha256（exe + 每个 zip，对照清单）→ minisign（入口 DLL，
//!   且清单签名与包内签名交叉核对一致）→ 落盘（拷贝进版本目录）
//! - 公钥指纹绑定：清单 pubkey_fingerprint 必须等于 plugin_sign::pubkey_fingerprint()
//! - 清单缺失、zip 未列入清单、清单多余条目 → 一律拒绝，绝不退回
//!   「只验签名不看清单」
//!
//! P2（v0.9.11）计划任务集成（INSTALLER-PLAN.md §5）：
//! - `TaskState` + `query_task_state`：COM 只读查询任务状态/启用位
//! - `RealTask`：TaskCtl 真实实现——stop 写 stop.flag 并等守护优雅退出
//!   （守护退出时删 flag，main.rs 退出路径）；start 走 COM 且**禁用任务
//!   fail-closed 拒启**（红线：安装器不得擅自启用任务）；verify_running
//!   按 §6 顺序：任务 Running → 管道 ping ≤3s → 日志 n/n 且无拒载
//! - 本模块对真实任务**只读查询可用**，启停动作只提供实现，CLI 不暴露，
//!   真机接线属 P3
//!
//! 非目标（后续阶段）：故障注入（P3）、卸载器（P4）。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// P2-2：与 guardctl 共用同一套计划任务 COM/PowerShell 实现
#[path = "platform/task.rs"]
mod task_sched;

pub const STATE_FILE: &str = "state.json";
pub const CURRENT_LINK: &str = "current";
pub const MANIFEST_NAME: &str = "release.json";
const TMP_LINK: &str = ".current-new";
const OLD_LINK: &str = ".current-old";

/// 事务阶段（INSTALLER-PLAN.md §3 状态机）。
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// 无安装或升级后稳定态
    Stable,
    Preparing,
    Staging,
    Switching,
    Verifying,
    Committed,
    Failed,
}

/// state.json 持久结构（INSTALLER-PLAN.md §2）。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct AppState {
    pub version: String,
    pub stage: Stage,
    pub prev_version: String,
    pub installed_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

/// release.json 清单条目。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ReleaseEntry {
    pub id: String,
    /// zip 文件名（相对 plugins/）
    pub file: String,
    /// zip 文件原始字节的 sha256（hex 64）
    pub sha256: String,
    /// 包内 plugin.json 的 minisign 签名（生成器从包内提取；校验时交叉核对）
    pub signature: String,
}

/// release.json 清单（INSTALLER-PLAN.md §4）。
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ReleaseManifest {
    pub version: String,
    pub pubkey_fingerprint: String,
    pub exe_sha256: String,
    pub plugins: Vec<ReleaseEntry>,
}

/// 安装根布局。
pub struct Layout {
    pub root: PathBuf,
}

impl Layout {
    pub fn new(root: &Path) -> Self {
        Self { root: root.to_path_buf() }
    }
    pub fn bin_dir(&self) -> PathBuf {
        self.root.join("bin")
    }
    pub fn data_dir(&self) -> PathBuf {
        self.root.join("data")
    }
    pub fn tasks_dir(&self) -> PathBuf {
        self.root.join("tasks")
    }
    pub fn version_dir(&self, ver: &str) -> PathBuf {
        self.bin_dir().join(format!("v{}", ver))
    }
    pub fn current(&self) -> PathBuf {
        self.bin_dir().join(CURRENT_LINK)
    }
    pub fn exe_of(&self, ver: &str) -> PathBuf {
        self.version_dir(ver).join("wbox-rs.exe")
    }
    pub fn plugins_of(&self, ver: &str) -> PathBuf {
        self.version_dir(ver).join("plugins")
    }
    pub fn manifest_of(&self, ver: &str) -> PathBuf {
        self.version_dir(ver).join(MANIFEST_NAME)
    }
    pub fn state_path(&self) -> PathBuf {
        self.root.join(STATE_FILE)
    }
}

// ── 安装目录 NTFS ACL 边界 ────────────────────────────────────────────────
// 自定义盘安装时若继承宽松父目录 ACL，普通用户可替换 bin\wbox-rs.exe 提权。
// 安装/初始化目录后显式收紧：
// - `bin/` 及其全部内容：仅 SYSTEM/Administrators 完全控制，Users/Authenticated Users
//   只读执行（保护 DACL，不继承父目录 ACE，也不授予 Owner/Everyone 写权限）；
// - `data/` 与 `config.json`：SYSTEM/Administrators/当前用户读写（保留用户配置能力）。
const ACL_SYSTEM_SID: &str = "S-1-5-18";
const BIN_DIR_SDDL: &str =
    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FRFX;;;BU)(A;OICI;FRFX;;;AU)";
const BIN_FILE_SDDL: &str =
    "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;FRFX;;;BU)(A;;FRFX;;;AU)";

fn user_writable_sddl(dir: bool, user_sid: Option<&str>) -> String {
    let base = if dir {
        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"
    } else {
        "D:P(A;;FA;;;SY)(A;;FA;;;BA)"
    };
    match user_sid {
        Some(sid) if dir => format!("{}(A;OICI;FA;;;{})", base, sid),
        Some(sid) => format!("{}(A;;FA;;;{})", base, sid),
        None => base.to_string(),
    }
}

fn current_user_sid_string() -> Result<String, String> {
    use windows::core::PWSTR;
    use windows::Win32::Foundation::{CloseHandle, LocalFree, HANDLE, HLOCAL};
    use windows::Win32::Security::Authorization::ConvertSidToStringSidW;
    use windows::Win32::Security::{
        GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
            .map_err(|e| format!("OpenProcessToken: {}", e))?;
        let result = (|| -> Result<String, String> {
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenUser, None, 0, &mut needed);
            if needed == 0 {
                return Err("GetTokenInformation(TokenUser) 未返回所需长度".into());
            }
            let word_size = std::mem::size_of::<usize>();
            let mut buf = vec![0usize; (needed as usize + word_size - 1) / word_size];
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
            .map_err(|e| format!("GetTokenInformation(TokenUser): {}", e))?;
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut raw = PWSTR::null();
            ConvertSidToStringSidW(user.User.Sid, &mut raw)
                .map_err(|e| format!("ConvertSidToStringSidW: {}", e))?;
            let text = raw
                .to_string()
                .map_err(|e| format!("用户 SID 转字符串失败: {}", e));
            let _ = LocalFree(Some(HLOCAL(raw.0 as *mut core::ffi::c_void)));
            text
        })();
        let _ = CloseHandle(token);
        result
    }
}

/// 对单一路径应用受保护 DACL（D:P），不继承父目录 ACE。
fn apply_dacl_sddl(path: &Path, sddl_text: &str) -> Result<(), String> {
    use windows::core::{BOOL, PCWSTR};
    use windows::Win32::Foundation::{LocalFree, HLOCAL};
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW, SDDL_REVISION_1,
        SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        GetSecurityDescriptorDacl, ACL, DACL_SECURITY_INFORMATION,
        PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    };
    let w_sddl: Vec<u16> = sddl_text.encode_utf16().chain(std::iter::once(0)).collect();
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR::from_raw(w_sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| format!("ACL 安全描述符解析失败（{}）: {}", path.display(), e))?;
    let mut present = BOOL(0);
    let mut dacl: *mut ACL = std::ptr::null_mut();
    let mut defaulted = BOOL(0);
    let res = match unsafe {
        GetSecurityDescriptorDacl(sd, &mut present, &mut dacl, &mut defaulted)
    } {
        Ok(()) if present.as_bool() && !dacl.is_null() => {
            let w_path: Vec<u16> = path
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let rc = unsafe {
                SetNamedSecurityInfoW(
                    PCWSTR::from_raw(w_path.as_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl as *const ACL),
                    None,
                )
            };
            if rc.0 != 0 {
                Err(format!(
                    "设置 ACL 失败（{}）: Win32Error={}",
                    path.display(),
                    rc.0
                ))
            } else {
                Ok(())
            }
        }
        Ok(()) => Err(format!("ACL 安全描述符缺少 DACL（{}）", path.display())),
        Err(e) => Err(format!("读取 DACL 失败（{}）: {}", path.display(), e)),
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    res
}

fn apply_dacl_tree(dir: &Path, dir_sddl: &str, file_sddl: &str) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
    apply_dacl_sddl(dir, dir_sddl)?;
    let rd = fs::read_dir(dir).map_err(|e| format!("读目录 {} 失败: {}", dir.display(), e))?;
    for entry in rd {
        let entry = entry.map_err(|e| e.to_string())?;
        let p = entry.path();
        let md = fs::symlink_metadata(&p)
            .map_err(|e| format!("读取 {} 元数据失败: {}", p.display(), e))?;
        // 不跟随 junction/符号链接，避免把 ACL 应用到重解析点目标或形成递归环。
        if (md.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            continue;
        }
        if md.is_dir() {
            apply_dacl_tree(&p, dir_sddl, file_sddl)?;
        } else if md.is_file() {
            apply_dacl_sddl(&p, file_sddl)?;
        }
    }
    Ok(())
}

/// 安装/初始化目录后调用：收紧 `bin/` 并保留 `data/`、`config.json` 的当前用户读写（幂等）。
/// 安全失败即 fail-closed 返回 Err，绝不静默放过未收紧的安装目录。
pub fn apply_install_acl(l: &Layout) -> Result<(), String> {
    let bin = l.bin_dir();
    fs::create_dir_all(&bin).map_err(|e| format!("建目录 {} 失败: {}", bin.display(), e))?;
    apply_dacl_tree(&bin, BIN_DIR_SDDL, BIN_FILE_SDDL)?;
    let data = l.data_dir();
    fs::create_dir_all(&data).map_err(|e| format!("建目录 {} 失败: {}", data.display(), e))?;
    let sid = current_user_sid_string()?;
    let user = if sid == ACL_SYSTEM_SID { None } else { Some(sid.as_str()) };
    let data_dir_sddl = user_writable_sddl(true, user);
    let data_file_sddl = user_writable_sddl(false, user);
    apply_dacl_tree(&data, &data_dir_sddl, &data_file_sddl)?;
    let cfg = l.root.join("config.json");
    if cfg.is_file() {
        apply_dacl_sddl(&cfg, &data_file_sddl)?;
    }
    Ok(())
}

/// 计划任务抽象。P0/P1 只有 MockTask；P2 接 COM/PowerShell + stop.flag。
pub trait TaskCtl: Send {
    /// 优雅停守护（真实实现写 stop.flag 并等退出，超时 90s）
    fn stop(&self) -> Result<(), String>;
    /// 经计划任务拉起守护
    fn start(&self) -> Result<(), String>;
    /// VERIFYING 通过条件（§6：进程存活 + 插件 8/8 + 状态管道 ping）
    fn verify_running(&self) -> Result<(), String>;
    /// P4：注销计划任务（卸载收尾）。任务不存在视为已注销（幂等，不报错）。
    /// 默认 no-op；MockTask 记录调用，RealTask 走 COM DeleteTask。
    fn unregister(&self) -> Result<(), String> {
        Ok(())
    }
}

/// P0/P1 mock：只记录调用，不碰真实任务。
/// 同时服务于 `wbox_installer` 不带 `--real` 的干跑分支（该 bin 复用本模块，
/// 无法仅用测试条件编译限定），并作为单元测试的失败注入替身；调用方不得在
/// 需要真实任务启停的路径上传入它。
pub struct MockTask {
    pub calls: Mutex<Vec<String>>,
    /// 故意失败注入点："stop" | "start" | "verify"
    pub fail_at: Option<&'static str>,
}

impl MockTask {
    pub fn ok() -> Self {
        Self { calls: Mutex::new(Vec::new()), fail_at: None }
    }
    pub fn fail_at(point: &'static str) -> Self {
        Self { calls: Mutex::new(Vec::new()), fail_at: Some(point) }
    }
    fn record(&self, what: &str) {
        self.calls.lock().unwrap().push(what.to_string());
    }
}

impl TaskCtl for MockTask {
    fn stop(&self) -> Result<(), String> {
        self.record("stop");
        if self.fail_at == Some("stop") {
            return Err("mock: stop 故意失败".into());
        }
        Ok(())
    }
    fn start(&self) -> Result<(), String> {
        self.record("start");
        if self.fail_at == Some("start") {
            return Err("mock: start 故意失败".into());
        }
        Ok(())
    }
    fn verify_running(&self) -> Result<(), String> {
        self.record("verify");
        if self.fail_at == Some("verify") {
            return Err("mock: verify 故意失败".into());
        }
        Ok(())
    }
    fn unregister(&self) -> Result<(), String> {
        self.record("unregister");
        if self.fail_at == Some("unregister") {
            return Err("mock: unregister 故意失败".into());
        }
        Ok(())
    }
}

// ============ P2：计划任务集成（v0.9.11，INSTALLER-PLAN.md §5） ============

/// 计划任务状态（taskschd TASK_STATE 取值映射）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskState {
    Unknown,
    Disabled,
    Queued,
    Ready,
    Running,
}

impl TaskState {
    /// TASK_STATE: UNKNOWN=0 DISABLED=1 QUEUED=2 READY=3 RUNNING=4
    pub fn from_i32(v: i32) -> Self {
        match v {
            1 => TaskState::Disabled,
            2 => TaskState::Queued,
            3 => TaskState::Ready,
            4 => TaskState::Running,
            _ => TaskState::Unknown,
        }
    }
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskState::Unknown => "Unknown",
            TaskState::Disabled => "Disabled",
            TaskState::Queued => "Queued",
            TaskState::Ready => "Ready",
            TaskState::Running => "Running",
        }
    }
}

/// 只读 COM 查询：返回 (状态, 是否启用)。绝不修改任务（红线）。
pub fn query_task_state(name: &str) -> Result<(TaskState, bool), String> {
    match task_sched::query_task(name)? {
        Some(st) => Ok((TaskState::from_i32(st.state), st.enabled)),
        None => Err(format!(
            "HRESULT 0x{:08X} (任务 {} 不存在)",
            0x8007_0002u32, name
        )),
    }
}

/// COM 启动任务。**禁用任务 fail-closed 拒启**——安装器不得擅自启用任务
/// （§5 红线：生产 WBOX 任务 Disabled，安装器绝不能替用户启用）。
pub fn start_task_com(name: &str) -> Result<(), String> {
    task_sched::start_task(name, false).map(|_| ())
}

/// Setup 用：创建/更新登录触发的计划任务（Highest，IgnoreNew）。纯 COM，实现统一在平台层。
pub fn register_task_com(
    name: &str,
    exe: &str,
    args: &str,
    cwd: &str,
    description: &str,
) -> Result<(), String> {
    task_sched::register_logon_task(name, exe, args, cwd, description)
}

const UNINSTALL_SUBKEY: &str = "SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Uninstall\\WBOX-RS";

fn wide_reg(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 写入「设置 → 应用」卸载项（HKLM，管理员）。失败返回错误，由 Setup 决定提示。
pub fn write_uninstall_entry(
    root: &Path,
    version: &str,
    task: &str,
    no_task: bool,
) -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_WRITE,
        REG_DWORD, REG_OPTION_NON_VOLATILE, REG_SZ,
    };
    let sub = wide_reg(UNINSTALL_SUBKEY);
    let mut hkey = HKEY::default();
    let rc = unsafe {
        RegCreateKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR::from_raw(sub.as_ptr()),
            None,
            PCWSTR::null(),
            REG_OPTION_NON_VOLATILE,
            KEY_WRITE,
            None,
            &mut hkey,
            None,
        )
    };
    if rc.0 != 0 {
        return Err(format!("注册表卸载项创建失败：Win32 error {}", rc.0));
    }
    let installer = root.join("wbox_installer.exe");
    let uninstall = if no_task {
        format!("\"{}\" setup /uninstall /DIR=\"{}\" /NOTASK", installer.display(), root.display())
    } else {
        format!(
            "\"{}\" setup /uninstall /DIR=\"{}\" /TASK=\"{}\"",
            installer.display(),
            root.display(),
            task
        )
    };
    let sz_values = [
        ("DisplayName", "WBOX-RS".to_string()),
        ("DisplayVersion", version.to_string()),
        ("Publisher", "WBOX".to_string()),
        ("InstallLocation", root.to_string_lossy().to_string()),
        ("UninstallString", uninstall.clone()),
        ("QuietUninstallString", format!("{} /S", uninstall)),
    ];
    let mut res = Ok(());
    for (name, value) in sz_values {
        let n = wide_reg(name);
        let v = wide_reg(&value);
        let bytes = unsafe {
            std::slice::from_raw_parts(v.as_ptr() as *const u8, v.len() * 2)
        };
        let r = unsafe {
            RegSetValueExW(
                hkey,
                PCWSTR::from_raw(n.as_ptr()),
                None,
                REG_SZ,
                Some(bytes),
            )
        };
        if r.0 != 0 {
            res = Err(format!("写注册表值 {} 失败：Win32 error {}", name, r.0));
            break;
        }
    }
    if res.is_ok() {
        for name in ["NoModify", "NoRepair"] {
            let n = wide_reg(name);
            let dword = 1u32.to_le_bytes();
            let r = unsafe {
                RegSetValueExW(
                    hkey,
                    PCWSTR::from_raw(n.as_ptr()),
                    None,
                    REG_DWORD,
                    Some(&dword),
                )
            };
            if r.0 != 0 {
                res = Err(format!("写注册表 DWORD {} 失败：Win32 error {}", name, r.0));
                break;
            }
        }
    }
    unsafe {
        let _ = RegCloseKey(hkey);
    }
    res
}

/// 删除 Setup 写入的卸载项（不存在视为成功）。
pub fn remove_uninstall_entry() -> Result<(), String> {
    use windows::core::PCWSTR;
    use windows::Win32::System::Registry::{RegDeleteTreeW, HKEY_LOCAL_MACHINE};
    let sub = wide_reg(UNINSTALL_SUBKEY);
    let rc = unsafe { RegDeleteTreeW(HKEY_LOCAL_MACHINE, PCWSTR::from_raw(sub.as_ptr())) };
    if rc.0 == 0 || rc.0 == 2 {
        Ok(())
    } else {
        Err(format!("删除注册表卸载项失败：Win32 error {}", rc.0))
    }
}

/// P4：注销计划任务（COM DeleteTask）。任务不存在（0x80070002）视为
/// 已注销，幂等成功；其余 COM 错误如实上抛。仅卸载器收尾使用。
pub fn unregister_task_com(name: &str) -> Result<(), String> {
    task_sched::unregister_task(name)
}

/// 等守护优雅退出：写 stop.flag 后轮询，守护退出路径会删 flag（main.rs），
/// flag 消失即视为退出完成。超时返回 Err（调用方据此回滚事务）。
pub fn wait_for_exit(flag: &Path, timeout: Duration) -> Result<(), String> {
    let deadline = std::time::Instant::now() + timeout;
    while std::time::Instant::now() < deadline {
        if !flag.exists() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(format!(
        "等待守护退出超时（{}s），stop.flag 仍存在: {}",
        timeout.as_secs(),
        flag.display()
    ))
}

/// §6 日志检查：含 `zip 插件加载完成: n/n`，且无「签名校验失败」「拒载」。
/// 注意：检查的是整个日志文件（含历史轮转前的内容），真机接入（P3）时
/// 若历史日志含旧「拒载」字样，按日志代数收窄窗口——本版先保守 fail-closed。
pub fn check_plugin_log(log: &Path, expect: usize) -> Result<(), String> {
    let text = fs::read_to_string(log)
        .map_err(|e| format!("读日志失败（{}）: {}", log.display(), e))?;
    let slice = match text.rfind("\"kind\":\"start\"") {
        Some(pos) => &text[pos..],
        None => &text[..],
    };
    let want = format!("zip 插件加载完成: {}/{}", expect, expect);
    if !slice.contains(&want) {
        return Err(format!("日志未见「{}」", want));
    }
    for bad in ["签名校验失败", "拒载"] {
        if slice.contains(bad) {
            return Err(format!("日志出现「{}」，验证不通过", bad));
        }
    }
    Ok(())
}

/// 轻量管道客户端：打开命名管道 → 写 → 读回，3s deadline（复用
/// CLIENT_IO_TIMEOUT 语义；独立实现避免把 pipe.rs 拖进 wbox_installer bin）。
pub fn pipe_ping(pipe_name: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    let pipe = pipe_name.to_string();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let r = (|| -> Result<String, String> {
            let mut opened = None;
            for _ in 0..10 {
                match fs::OpenOptions::new().read(true).write(true).open(&pipe) {
                    Ok(f) => {
                        opened = Some(f);
                        break;
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
            let mut f = opened.ok_or_else(|| format!("管道打开失败: {}", pipe))?;
            f.write_all(b"ping").map_err(|e| format!("管道写入失败: {}", e))?;
            let mut buf = [0u8; 4096];
            let n = f.read(&mut buf).map_err(|e| format!("管道读取失败: {}", e))?;
            Ok(String::from_utf8_lossy(&buf[..n])
                .trim_end_matches('\0')
                .trim()
                .to_string())
        })();
        let _ = tx.send(r);
    });
    match rx.recv_timeout(Duration::from_secs(3)) {
        Ok(r) => r,
        Err(_) => Err(format!("管道 ping 超时(3s): {}", pipe_name)),
    }
}

/// 进程是否存活（pid 文件判据）：OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)
/// + GetExitCodeProcess，STILL_ACTIVE = 还在跑。注意该句柄无 SYNCHRONIZE 权，
/// 不能用 WaitForSingleObject（会 WAIT_FAILED 恒判死）。
pub fn process_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };
    const STILL_ACTIVE: u32 = 259;
    unsafe {
        match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => {
                let mut code: u32 = 0;
                let ok = GetExitCodeProcess(h, &mut code).is_ok() && code == STILL_ACTIVE;
                let _ = CloseHandle(h);
                ok
            }
            Err(_) => false,
        }
    }
}

/// TaskCtl 真实实现（P2/P3）。只做实现与只读查询；CLI 仅在显式 `--real`
/// 分支构造本类型（P3 接线），不带 --real 永远是 MockTask。
pub struct RealTask {
    /// 计划任务名（守护）
    pub task_name: String,
    /// 守护工作目录（Start In；stop.flag / guard.pid / 日志所在）
    pub run_dir: PathBuf,
    /// 状态管道名（ping 用；沙箱实例经 config.json pipe_name 隔离）
    pub pipe_name: String,
    /// 守护日志路径（guard_rs.log）
    pub log_path: PathBuf,
    /// 期望插件数（§6 日志 n/n）
    pub expect_plugins: usize,
    /// stop 等待超时（默认 90s，见 trait 注释）
    pub stop_timeout: Duration,
    /// verify 总窗口（默认 30s，容守护冷启动；单次 ping 仍 3s 内判活，§6）
    pub verify_timeout: Duration,
}

impl RealTask {
    pub fn new(
        task_name: &str,
        run_dir: &Path,
        pipe_name: &str,
        log_path: &Path,
        expect_plugins: usize,
    ) -> Self {
        Self {
            task_name: task_name.to_string(),
            run_dir: run_dir.to_path_buf(),
            pipe_name: pipe_name.to_string(),
            log_path: log_path.to_path_buf(),
            expect_plugins,
            stop_timeout: Duration::from_secs(90),
            verify_timeout: Duration::from_secs(30),
        }
    }

    /// 守护是否在跑：读 run_dir/guard.pid（cmd_run 写/删，v0.9.12），
    /// pid 存活才算在跑。崩溃残留的 pid 文件由 process_alive 兜底。
    fn daemon_alive(&self) -> bool {
        fs::read_to_string(self.run_dir.join("guard.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok())
            .map(process_alive)
            .unwrap_or(false)
    }
}

impl TaskCtl for RealTask {
    /// 优雅停：守护在跑才写 stop.flag 并等其退出（守护退出删 flag +
    /// guard.pid）。守护不在跑（pid 缺失/已死）直接 Ok——首装/已停状态
    /// 没有可停的东西，也不能留下残留 flag。
    fn stop(&self) -> Result<(), String> {
        if !self.daemon_alive() {
            return Ok(());
        }
        // 先记住 pid：守护退出路径会先清 stop.flag，进程可能还在收尾
        //（插件 on_exit / 日志关闭），此时立刻删 bin/ 会 access denied。
        let pid = fs::read_to_string(self.run_dir.join("guard.pid"))
            .ok()
            .and_then(|s| s.trim().parse::<u32>().ok());
        let flag = self.run_dir.join("stop.flag");
        fs::write(&flag, "stop")
            .map_err(|e| format!("写停止标记失败（{}）: {}", flag.display(), e))?;
        wait_for_exit(&flag, self.stop_timeout)?;
        if let Some(pid) = pid {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while process_alive(pid) && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(100));
            }
            if process_alive(pid) {
                return Err(format!("守护进程 {} 在 stop.flag 清除后仍未退出", pid));
            }
        }
        Ok(())
    }
    fn start(&self) -> Result<(), String> {
        start_task_com(&self.task_name)
    }
    /// P4：注销任务。不存在 = 已注销（unregister_task_com 内幂等）。
    fn unregister(&self) -> Result<(), String> {
        unregister_task_com(&self.task_name)
    }
    /// §6 验证链（顺序强制）：任务 Running（COM 只读）→ 管道 ping（单次
    /// ≤3s）→ 日志 n/n 且无拒载。整体在 verify_timeout 窗口内轮询（500ms
    /// 间隔），容守护冷启动；任一环节通过即通过，超时报最后一次错误。
    fn verify_running(&self) -> Result<(), String> {
        let deadline = std::time::Instant::now() + self.verify_timeout;
        let mut last;
        loop {
            match self.verify_once() {
                Ok(()) => return Ok(()),
                Err(e) => last = e,
            }
            if std::time::Instant::now() >= deadline {
                return Err(last);
            }
            std::thread::sleep(Duration::from_millis(500));
        }
    }
}

impl RealTask {
    fn verify_once(&self) -> Result<(), String> {        let (st, _en) = query_task_state(&self.task_name)
            .map_err(|e| format!("任务状态查询失败: {}", e))?;
        if st != TaskState::Running {
            return Err(format!("任务状态 {}，非 Running", st.as_str()));
        }
        let pong = pipe_ping(&self.pipe_name)?;
        if pong.is_empty() {
            return Err("管道 ping 无响应内容".into());
        }
        check_plugin_log(&self.log_path, self.expect_plugins)?;
        Ok(())
    }
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// 路径是否指向同一个已存在文件（Windows 自拷贝会报 os error 32）
fn same_file(a: &Path, b: &Path) -> bool {
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(ma), Ok(mb)) => ma.len() == mb.len()
            && a.file_name() == b.file_name()
            && match (a.canonicalize(), b.canonicalize()) {
                (Ok(ca), Ok(cb)) => ca == cb,
                _ => false,
            },
        _ => false,
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    let d = Sha256::digest(data);
    let mut s = String::with_capacity(64);
    for b in d {
        s.push_str(&format!("{:02x}", b));
    }
    s
}

fn sha256_file(p: &Path) -> Result<String, String> {
    let data = fs::read(p).map_err(|e| format!("读 {} 失败: {}", p.display(), e))?;
    Ok(sha256_hex(&data))
}

pub fn read_state(l: &Layout) -> Result<AppState, String> {
    let s = fs::read_to_string(l.state_path())
        .map_err(|e| format!("读 state.json 失败: {}", e))?;
    serde_json::from_str(&s).map_err(|e| format!("state.json 解析失败: {}", e))
}

/// 原子写：tmp + rename，避免半份 state.json。
pub fn write_state(l: &Layout, st: &AppState) -> Result<(), String> {
    let tmp = l.root.join("state.json.tmp");
    let s = serde_json::to_string_pretty(st).map_err(|e| e.to_string())?;
    fs::write(&tmp, s).map_err(|e| format!("写 state.json 失败: {}", e))?;
    fs::rename(&tmp, l.state_path()).map_err(|e| format!("提交 state.json 失败: {}", e))
}

/// 初始化目录骨架与 state.json；已初始化则幂等返回现有状态。
pub fn init(l: &Layout) -> Result<AppState, String> {
    for d in [l.bin_dir(), l.data_dir(), l.tasks_dir()] {
        fs::create_dir_all(&d).map_err(|e| format!("建目录 {} 失败: {}", d.display(), e))?;
    }
    if l.state_path().exists() {
        return read_state(l);
    }
    let st = AppState {
        version: "none".into(),
        stage: Stage::Stable,
        prev_version: String::new(),
        installed_at: now(),
        last_error: None,
    };
    write_state(l, &st)?;
    Ok(st)
}

/// 从内存 zip 字节读 plugin.json，返回 (id, entry, signature, 入口 DLL 字节)。
fn zip_plugin_info_bytes(zip_bytes: &[u8]) -> Result<(String, String, String, Vec<u8>), String> {
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|e| format!("zip 打不开: {}", e))?;
    let (id, entry, sig): (String, String, String) = {
        let mut man = z
            .by_name("plugin.json")
            .map_err(|_| "包内缺 plugin.json".to_string())?;
        let mut buf = Vec::new();
        man.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        let v: serde_json::Value =
            serde_json::from_slice(&buf).map_err(|e| format!("plugin.json 解析失败: {}", e))?;
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?").to_string();
        let entry = v
            .get("entry")
            .and_then(|x| x.as_str())
            .filter(|s| !s.is_empty())
            .ok_or("包内缺 entry")?
            .to_string();
        let sig = v
            .get("signature")
            .and_then(|x| x.as_str())
            .ok_or("包内 plugin.json 缺 signature 字段，拒装")?
            .to_string();
        (id, entry, sig)
    };
    let mut dll = Vec::new();
    {
        let mut e = z
            .by_name(&entry)
            .map_err(|_| format!("包内缺入口 DLL {}", entry))?;
        e.read_to_end(&mut dll).map_err(|e| e.to_string())?;
    }
    Ok((id, entry, sig, dll))
}

fn zip_plugin_info(path: &Path) -> Result<(String, String, String, Vec<u8>), String> {
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    zip_plugin_info_bytes(&bytes)
}

/// P1 生成器：从 exe + plugins/*.zip 组装 release bundle 到 out_dir：
/// 拷贝 wbox-rs.exe 与全部 zip，生成 release.json（含公钥指纹）。
/// 生成即验签：任何 zip 的签名无效则生成失败（坏包不进 bundle）。
pub fn gen_release(
    version: &str,
    exe_src: &Path,
    plugins_src: &Path,
    out_dir: &Path,
) -> Result<(PathBuf, usize), String> {
    if version.is_empty()
        || !version
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(format!("非法版本号 {:?}", version));
    }
    if !exe_src.is_file() {
        return Err(format!("exe 源不存在: {}", exe_src.display()));
    }
    let out_existed = out_dir.exists();
    fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let r = (|| -> Result<usize, String> {
        let exe_dst = out_dir.join("wbox-rs.exe");
        // 源与目标同一文件（bundle 就地生成清单）时跳过拷贝
        if !same_file(exe_src, &exe_dst) {
            fs::copy(exe_src, &exe_dst).map_err(|e| format!("拷贝 exe 失败: {}", e))?;
        }
        let pout = out_dir.join("plugins");
        fs::create_dir_all(&pout).map_err(|e| e.to_string())?;
        let mut names: Vec<PathBuf> = fs::read_dir(plugins_src)
            .map_err(|e| format!("读插件源 {} 失败: {}", plugins_src.display(), e))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| {
                p.extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x.eq_ignore_ascii_case("zip"))
                    .unwrap_or(false)
            })
            .collect();
        names.sort();
        if names.is_empty() {
            return Err(format!("插件源无 zip（{}）", plugins_src.display()));
        }
        let mut plugins = Vec::new();
        for src in &names {
            let fname = src
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let (id, _entry, sig, dll) = zip_plugin_info(src)?;
            crate::plugin_sign::verify_dll(&dll, &sig)
                .map_err(|e| format!("{}: {}", fname, e))?;
            let sha = sha256_file(src)?;
            let dst = pout.join(src.file_name().unwrap_or_default());
            if !same_file(src, &dst) {
                fs::copy(src, &dst).map_err(|e| format!("拷贝 {} 失败: {}", fname, e))?;
            }
            plugins.push(ReleaseEntry { id, file: fname, sha256: sha, signature: sig });
        }
        let man = ReleaseManifest {
            version: version.to_string(),
            pubkey_fingerprint: crate::plugin_sign::pubkey_fingerprint(),
            exe_sha256: sha256_file(&out_dir.join("wbox-rs.exe"))?,
            plugins,
        };
        let s = serde_json::to_string_pretty(&man).map_err(|e| e.to_string())?;
        fs::write(out_dir.join(MANIFEST_NAME), s)
            .map_err(|e| format!("写 release.json 失败: {}", e))?;
        Ok(man.plugins.len())
    })();
    match r {
        Ok(n) => Ok((out_dir.join(MANIFEST_NAME), n)),
        Err(e) => {
            if !out_existed {
                let _ = fs::remove_dir_all(out_dir);
            }
            Err(e)
        }
    }
}

/// P1 校验链（fail-closed，INSTALLER-PLAN.md §4）。
/// bundle 目录须含 wbox-rs.exe + release.json + plugins/*.zip。
/// 顺序：清单存在 → 公钥指纹 → exe sha256 → zip 集合与清单一致 →
/// 逐 zip sha256 → 清单签名与包内签名交叉核对 → minisign 验 DLL。
/// 返回 (清单, 通过的插件数)。任何缺失/不符一律 Err，绝不降级。
pub fn verify_bundle(bundle: &Path) -> Result<(ReleaseManifest, usize), String> {
    verify_bundle_inner(bundle, false)
}

fn verify_bundle_inner(bundle: &Path, allow_extras: bool) -> Result<(ReleaseManifest, usize), String> {
    // 1) 清单存在（缺失即 fail-closed）
    let man_path = bundle.join(MANIFEST_NAME);
    let raw = fs::read_to_string(&man_path)
        .map_err(|_| format!("缺 release.json，fail-closed 拒绝（{}）", man_path.display()))?;
    let man: ReleaseManifest =
        serde_json::from_str(&raw).map_err(|e| format!("release.json 解析失败: {}", e))?;
    // 2) 公钥指纹绑定
    let fp = crate::plugin_sign::pubkey_fingerprint();
    if man.pubkey_fingerprint != fp {
        return Err(format!(
            "公钥指纹不符：清单 {} != 内置 {}（拒收，公钥变更须走版本发布）",
            man.pubkey_fingerprint, fp
        ));
    }
    // 3) exe sha256
    let exe = bundle.join("wbox-rs.exe");
    if !exe.is_file() {
        return Err("bundle 缺 wbox-rs.exe".into());
    }
    let exe_sha = sha256_file(&exe)?;
    if exe_sha != man.exe_sha256 {
        return Err(format!("exe sha256 不符: 实际 {} != 清单 {}", exe_sha, man.exe_sha256));
    }
    // 4) zip 集合与清单一致（bundle 严格 bidirectional fail-closed；已装目录允许用户自装额外插件）
    let pdir = bundle.join("plugins");
    let mut files: Vec<String> = fs::read_dir(&pdir)
        .map_err(|e| format!("读 {} 失败: {}", pdir.display(), e))?
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| n.to_lowercase().ends_with(".zip"))
        .collect();
    files.sort();
    if files.is_empty() {
        return Err(format!("bundle 无插件包（{}）", pdir.display()));
    }
    let mut listed: Vec<&ReleaseEntry> = man.plugins.iter().collect();
    listed.sort_by(|a, b| a.file.cmp(&b.file));
    {
        let listed_files: Vec<&str> = listed.iter().map(|e| e.file.as_str()).collect();
        for e in &listed {
            if !files.contains(&e.file) {
                return Err(format!("清单条目 {} 无对应文件，fail-closed 拒绝", e.file));
            }
        }
        if !allow_extras {
            for f in &files {
                if !listed_files.contains(&f.as_str()) {
                    return Err(format!("清单不含插件 {}，fail-closed 拒绝", f));
                }
            }
        }
    }
    // 5) 逐 zip（单次读取）：sha256 → 签名交叉核对 → minisign
    for e in &listed {
        let zp = pdir.join(&e.file);
        let bytes = fs::read(&zp).map_err(|err| format!("读 {} 失败: {}", zp.display(), err))?;
        let sha = sha256_hex(&bytes);
        if sha != e.sha256 {
            return Err(format!("{} sha256 不符: 实际 {} != 清单 {}", e.file, sha, e.sha256));
        }
        let (_id, _entry, sig_in_zip, dll) = zip_plugin_info_bytes(&bytes)?;
        if sig_in_zip != e.signature {
            return Err(format!(
                "{} 签名与清单不一致（包内清单可能被调包），fail-closed 拒绝",
                e.file
            ));
        }
        crate::plugin_sign::verify_dll(&dll, &sig_in_zip)
            .map_err(|err| format!("{}: {}", e.file, err))?;
    }
    let n = listed.len();
    Ok((man, n))
}

/// 红线实现：版本目录必须整包通过 P1 校验链（release.json + sha256 + minisign）。
/// current 只允许在 verify_version 通过后创建/切换。
pub fn verify_version(l: &Layout, ver: &str) -> Result<usize, String> {
    if !l.version_dir(ver).is_dir() {
        return Err(format!("版本 {} 目录不存在", ver));
    }
    let (_, n) = verify_bundle(&l.version_dir(ver))
        .map_err(|e| format!("版本 {} 验签失败: {}", ver, e))?;
    Ok(n)
}

/// 已安装版本校验（允许额外用户自装 zip 存在于 plugins/，仍对清单内官方包全量验签）。
pub fn verify_installed_version(l: &Layout, ver: &str) -> Result<usize, String> {
    if !l.version_dir(ver).is_dir() {
        return Err(format!("版本 {} 目录不存在", ver));
    }
    let (_, n) = verify_bundle_inner(&l.version_dir(ver), true)
        .map_err(|e| format!("版本 {} 验签失败: {}", ver, e))?;
    Ok(n)
}

/// 拷贝 bundle（已通过 verify_bundle）到 bin/v<ver>/；随后对版本目录复验。
/// 顺序强制：sha256 → minisign 全链先过，然后才落盘。
/// 版本目录在 switch 之前是惰性的，不影响 current 与 state.version。
pub fn add_version(l: &Layout, ver: &str, bundle: &Path) -> Result<(PathBuf, usize), String> {
    if ver.is_empty()
        || !ver
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_')
    {
        return Err(format!("非法版本号 {:?}", ver));
    }
    let vdir = l.version_dir(ver);
    if vdir.exists() {
        return Err(format!("版本 {} 已存在（{}）", ver, vdir.display()));
    }
    let (_, n) = verify_bundle(bundle)?;
    let r = (|| -> Result<usize, String> {
        fs::create_dir_all(l.plugins_of(ver)).map_err(|e| e.to_string())?;
        fs::copy(bundle.join("wbox-rs.exe"), l.exe_of(ver))
            .map_err(|e| format!("拷贝 exe 失败: {}", e))?;
        fs::copy(bundle.join(MANIFEST_NAME), l.manifest_of(ver))
            .map_err(|e| format!("拷贝 release.json 失败: {}", e))?;
        let mut names: Vec<PathBuf> = fs::read_dir(bundle.join("plugins"))
            .map_err(|e| e.to_string())?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().map(|x| x == "zip").unwrap_or(false))
            .collect();
        names.sort();
        for src in &names {
            let name = src.file_name().unwrap_or_default().to_os_string();
            fs::copy(src, l.plugins_of(ver).join(&name))
                .map_err(|e| format!("拷贝 {} 失败: {}", name.to_string_lossy(), e))?;
        }
        // 落盘后对版本目录复验（bundle 与 vdir 内容应逐字节一致）
        let n2 = verify_version(l, ver)?;
        if n2 != n {
            return Err(format!("复验插件数不一致 {} != {}", n2, n));
        }
        Ok(n2)
    })();
    match r {
        Ok(n2) => Ok((vdir, n2)),
        Err(e) => {
            let _ = fs::remove_dir_all(&vdir);
            Err(e)
        }
    }
}

/// 创建目录 junction（不需要管理员权限）。
fn create_junction(link: &Path, target: &Path) -> Result<(), String> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    if !target.is_dir() {
        return Err(format!("junction 目标不存在: {}", target.display()));
    }
    // cmd/mklink 不接受正斜杠（/xxx 会被当开关），统一反斜杠化，并拒绝 cmd 元字符
    let norm = |p: &Path| -> Result<String, String> {
        let s = p.display().to_string().replace('/', "\\");
        if s.chars().any(|c| matches!(c, '&' | '|' | '<' | '>' | '^' | '%' | ';' | '"')) {
            return Err(format!("路径含 cmd 危险元字符: {}", s));
        }
        Ok(s)
    };
    let link_s = norm(link)?;
    let target_s = norm(target)?;
    let out = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link_s)
        .arg(&target_s)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("mklink 启动失败: {}", e))?;
    if !out.status.success() {
        return Err(format!(
            "mklink /J {} -> {} 失败: {}{}",
            link.display(),
            target.display(),
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(())
}

/// 切换 `bin/current` -> `bin/v<ver>`：
/// 1) 建 .current-new junction；2) 现 current 改名 .current-old；
/// 3) .current-new 改名 current；4) 删 .current-old（只删链接不动版本目录）。
/// 任一步失败回滚到改前的 current。
fn swap_junction(l: &Layout, ver: &str) -> Result<(), String> {
    let bin = l.bin_dir();
    let tmp = bin.join(TMP_LINK);
    let old = bin.join(OLD_LINK);
    let cur = l.current();
    if fs::symlink_metadata(&tmp).is_ok() {
        fs::remove_dir(&tmp).map_err(|e| format!("清残留 {} 失败: {}", tmp.display(), e))?;
    }
    if fs::symlink_metadata(&old).is_ok() {
        fs::remove_dir(&old).map_err(|e| format!("清残留 {} 失败: {}", old.display(), e))?;
    }
    create_junction(&tmp, &l.version_dir(ver))?;
    let had_cur = fs::symlink_metadata(&cur).is_ok();
    if had_cur {
        if let Err(e) = fs::rename(&cur, &old) {
            let _ = fs::remove_dir(&tmp);
            return Err(format!("备份现指针失败: {}", e));
        }
    }
    if let Err(e) = fs::rename(&tmp, &cur) {
        if had_cur {
            let _ = fs::rename(&old, &cur);
        }
        let _ = fs::remove_dir(&tmp);
        return Err(format!("提交新指针失败: {}", e));
    }
    if had_cur {
        fs::remove_dir(&old).map_err(|e| format!("清理备份指针失败: {}", e))?;
    }
    Ok(())
}

/// 失败路径：把指针切回 prev（prev 曾通过验签并作为 current 运行；
/// 回滚前仍复验一次，复验失败说明版本目录被动过，如实报错不静默）。
fn restore_prev(l: &Layout, prev: &str) -> Result<(), String> {
    if prev.is_empty() || prev == "none" {
        if fs::symlink_metadata(l.current()).is_ok() {
            fs::remove_dir(l.current()).map_err(|e| format!("清理悬空 current 失败: {}", e))?;
        }
        return Ok(()); // 首装失败：清理新指针，无旧指针可回
    }
    if !l.version_dir(prev).is_dir() {
        return Err(format!("回滚源 v{} 不存在", prev));
    }
    verify_installed_version(l, prev)?;
    swap_junction(l, prev)
}

fn fail(l: &Layout, st: &mut AppState, msg: String) -> String {
    st.stage = Stage::Failed;
    st.last_error = Some(msg.clone());
    write_state_note(l, st, "failed");
    msg
}

/// best-effort 状态写盘并记录失败（状态文件写失败不应静默丢失诊断信息）。
fn write_state_note(l: &Layout, st: &AppState, stage: &str) {
    if let Err(e) = write_state(l, st) {
        eprintln!(
            "[installer] 写状态失败（{}，{}）: {}",
            stage,
            l.state_path().display(),
            e
        );
    }
}

/// 升级事务（§3）。P0/P1 的 stop/start/verify 全部由 TaskCtl 提供（当前 mock）。
/// 幂等：同版本且已 Committed 且指针存在 → 直接返回现状。
pub fn switch_current(l: &Layout, ver: &str, task: &dyn TaskCtl) -> Result<AppState, String> {
    let mut st = read_state(l)?;
    if st.stage == Stage::Committed
        && st.version == ver
        && fs::symlink_metadata(&l.current()).is_ok()
    {
        return Ok(st);
    }
    let prev = st.version.clone();
    // Preparing：目标版本过 P1 校验链（红线：未验签版本不得指向 current）
    st.stage = Stage::Preparing;
    write_state_note(l, &st, "preparing");
    verify_installed_version(l, ver).map_err(|e| fail(l, &mut st, format!("验签失败: {}", e)))?;
    // Staging：停守护
    st.stage = Stage::Staging;
    write_state_note(l, &st, "staging");
    if let Err(e) = task.stop() {
        return Err(fail(l, &mut st, format!("stop 守护失败: {}", e)));
    }
    // Switching：切指针（失败时尝试回滚旧指针）
    st.stage = Stage::Switching;
    write_state_note(l, &st, "switching");
    if let Err(e) = swap_junction(l, ver) {
        let mut msg = format!("指针切换失败: {}", e);
        if let Err(re) = restore_prev(l, &prev) {
            msg.push_str(&format!("；回滚失败: {}", re));
        }
        return Err(fail(l, &mut st, msg));
    }
    // Verifying：拉起 + 查活（失败时先停新守护，再恢复旧指针并拉起旧版本）
    st.stage = Stage::Verifying;
    write_state_note(l, &st, "verifying");
    let rollback_after_start = |msg: &mut String| -> bool {
        let stop_ok = match task.stop() {
            Ok(()) => true,
            Err(se) => {
                msg.push_str(&format!("；回滚停新守护失败: {}", se));
                false
            }
        };
        if let Err(re) = restore_prev(l, &prev) {
            msg.push_str(&format!("；回滚失败: {}", re));
            return false;
        }
        if prev.is_empty() || prev == "none" || prev == ver || !stop_ok {
            return false;
        }
        match task.start() {
            Ok(()) => true,
            Err(se) => {
                msg.push_str(&format!("；旧版重启失败: {}", se));
                false
            }
        }
    };
    if let Err(e) = task.start() {
        let mut msg = format!("start 失败: {}", e);
        let rolled_back = rollback_after_start(&mut msg);
        if rolled_back {
            // 旧版本已重新接管并启动成功：状态恢复为 Committed，失败原因保留在 last_error。
            st.stage = Stage::Committed;
            st.last_error = Some(msg.clone());
            write_state_note(l, &st, "rolled_back");
            return Err(msg);
        }
        return Err(fail(l, &mut st, msg));
    }
    if let Err(e) = task.verify_running() {
        let mut msg = format!("verify 失败: {}", e);
        let rolled_back = rollback_after_start(&mut msg);
        if rolled_back {
            st.stage = Stage::Committed;
            st.last_error = Some(msg.clone());
            write_state_note(l, &st, "rolled_back");
            return Err(msg);
        }
        return Err(fail(l, &mut st, msg));
    }
    // Committed
    let is_real_transition = !prev.is_empty() && prev != "none" && prev != ver;
    st.prev_version = prev;
    st.version = ver.to_string();
    st.stage = Stage::Committed;
    st.installed_at = now();
    st.last_error = None;
    write_state(l, &st).map_err(|e| format!("提交 committed 状态失败: {}", e))?;
    // P2/C37：仅在真实跨版本切换提交后按白名单回收更早的历史 bin\v*（固定保留 current + prev 共 2 代）
    if is_real_transition {
        let _ = prune_old_versions(l, &st);
    }
    // P1/C36：同步清理安装根 assets\ 下已废弃的 4 份内嵌雅黑字体（不动图标及其他文件）
    prune_legacy_fonts(l);
    Ok(st)
}

/// P2/C37：按白名单清理 `bin\v*` 历史版本，默认仅保留 `current + prev` 共 2 代。
/// 防误删哨兵：若 `st.version` 为空/`none` 或对应目录不存在、或版本目录总数 ≤ 2，绝不删除任何目录；
/// 绝不删除 `current` 指针或其他重解析点（junction/symlink）。返回已删除的目录名列表。
pub fn prune_old_versions(l: &Layout, st: &AppState) -> Vec<String> {
    use std::os::windows::fs::MetadataExt;
    const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

    if st.stage != Stage::Committed || st.version.is_empty() || st.version == "none" {
        return Vec::new();
    }
    if !l.version_dir(&st.version).is_dir() {
        return Vec::new();
    }
    let mut keep = std::collections::HashSet::new();
    keep.insert(format!("v{}", st.version));
    if !st.prev_version.is_empty() && st.prev_version != "none" {
        keep.insert(format!("v{}", st.prev_version));
    }
    let rd = match fs::read_dir(l.bin_dir()) {
        Ok(r) => r,
        Err(_) => return Vec::new(),
    };
    let mut all_ver_dirs: Vec<(String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with('v') {
            continue;
        }
        let path = entry.path();
        let meta = match fs::symlink_metadata(&path) {
            Ok(m) => m,
            Err(_) => continue,
        };
        if !meta.is_dir() || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
            continue;
        }
        all_ver_dirs.push((name, path));
    }
    if all_ver_dirs.len() <= 2 {
        return Vec::new();
    }
    let mut removed = Vec::new();
    for (name, path) in all_ver_dirs {
        if keep.contains(&name) {
            continue;
        }
        if fs::remove_dir_all(&path).is_ok() {
            removed.push(name);
        }
    }
    removed.sort();
    removed
}

/// P1/C36：清理安装根 assets\ 下历史遗留的 4 份内嵌字体（仅删精确白名单，不动 .ico）。
fn prune_legacy_fonts(l: &Layout) {
    let assets = l.root.join("assets");
    for name in ["msyh.ttf", "msyhbd.ttf", "msyh.sub.ttf", "msyhbd.sub.ttf"] {
        let p = assets.join(name);
        if p.is_file() {
            let _ = fs::remove_file(&p);
        }
    }
}

/// 回滚到 prev_version（同样走校验链 + 事务，mock 任务）。
pub fn rollback(l: &Layout, task: &dyn TaskCtl) -> Result<AppState, String> {
    let st = read_state(l)?;
    if st.prev_version.is_empty() || st.prev_version == "none" {
        return Err("无 prev_version 可回滚".into());
    }
    switch_current(l, &st.prev_version, task)
}

// ── P4：卸载（§14）────────────────────────────────────────────
// 固定顺序：优雅停 → 删 bin/ → data/ 策略 → 注销任务。
// 红线：绝不硬杀进程（超时只报错回滚）；优雅停失败时 bin/current 原样
// 保留（回滚源）；默认保留用户数据；--purge 必须显式二次确认；幂等。

/// --purge 的二次确认令牌：CLI 必须显式传同名参数才允许删 data/。
pub const PURGE_CONFIRM_TOKEN: &str = "WBOX-P4-PURGE-CONFIRM";

/// 卸载选项。
#[derive(Debug, Clone)]
pub struct UninstallOpts {
    /// 守护工作目录（guard.pid / stop.flag 所在；= RealTask.run_dir）
    pub run_dir: PathBuf,
    /// 删除 data/（默认 false：保留用户数据）
    pub purge: bool,
    /// purge 二次确认串，必须等于 PURGE_CONFIRM_TOKEN
    pub purge_confirm: String,
}

impl Default for UninstallOpts {
    fn default() -> Self {
        Self { run_dir: PathBuf::from("."), purge: false, purge_confirm: String::new() }
    }
}

/// 用户数据清单（默认保留的路径，存在才列出）：根下 config.json +
/// data/ 全部内容（plugins_state.json、ace_*.json、skins/、用户自装
/// 插件 zip 等）。
fn data_inventory(l: &Layout) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let cfg = l.root.join("config.json");
    if cfg.exists() {
        out.push(cfg);
    }
    if let Ok(rd) = fs::read_dir(l.data_dir()) {
        let mut items: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
        items.sort();
        out.extend(items);
    }
    out
}

/// P4 卸载。返回人类可读摘要。
///
/// 失败语义：任何一步失败 → state 记 Failed 并保留现场。
/// 「删 bin/ 之前的全部步骤失败」保证 bin/current 原样不动（回滚源）；
/// 删 bin/ 是破坏性步骤本身，其后失败（如注销任务失败）如实报错，
/// data/ 与任务保留，可手动收尾。
pub fn uninstall(l: &Layout, task: &dyn TaskCtl, opts: &UninstallOpts) -> Result<String, String> {
    // 0. purge 二次确认前置：任何破坏性动作之前就拒绝（不许默认开启）
    if opts.purge && opts.purge_confirm != PURGE_CONFIRM_TOKEN {
        return Err(format!(
            "--purge 需要二次确认参数（值必须为 {}），拒绝执行",
            PURGE_CONFIRM_TOKEN
        ));
    }
    let st_saved = read_state(l).ok();
    let had_state = st_saved.is_some();
    // 幂等：state 与 bin/ 都已清空 → 已卸载，直接成功返回
    if st_saved.is_none() && fs::symlink_metadata(l.bin_dir()).is_err() {
        return Ok("已卸载（幂等重跑）：无 state、无 bin/，无事可做".into());
    }
    let mut st = st_saved.unwrap_or(AppState {
        version: "none".into(),
        stage: Stage::Stable,
        prev_version: "none".into(),
        installed_at: now(),
        last_error: None,
    });

    // 1. 优雅停：即使 state.json 丢失，只要 bin/ 仍在也要停守护（RealTask 按 guard.pid 判活）
    if had_state || fs::symlink_metadata(l.bin_dir()).is_ok() {
        st.stage = Stage::Staging;
        write_state_note(l, &st, "uninstall_staging");
        if let Err(e) = task.stop() {
            return Err(fail(
                l,
                &mut st,
                format!("优雅停失败（超时只报错不硬杀，bin/current 保留）: {}", e),
            ));
        }
    }
    // 清理守护残留标记（守护正常退出会自删；崩溃残留在此兜底）
    let _ = fs::remove_file(opts.run_dir.join("guard.pid"));
    let _ = fs::remove_file(opts.run_dir.join("stop.flag"));

    // 2. 删 bin/（先 current junction 后版本目录；不存在则跳过——幂等）
    st.stage = Stage::Switching;
    write_state_note(l, &st, "uninstall_switching");
    if fs::symlink_metadata(l.bin_dir()).is_ok() {
        if fs::symlink_metadata(l.current()).is_ok() {
            fs::remove_dir(l.current())
                .map_err(|e| fail(l, &mut st, format!("删 current 指针失败（bin/ 保留）: {}", e)))?;
        }
        fs::remove_dir_all(l.bin_dir())
            .map_err(|e| fail(l, &mut st, format!("删 bin/ 失败: {}", e)))?;
    }

    // 3. data/ 策略：默认保留；--purge 已在第 0 步过二次确认
    let inv = data_inventory(l);
    if opts.purge && l.data_dir().exists() {
        st.stage = Stage::Staging;
        write_state_note(l, &st, "uninstall_purge");
        fs::remove_dir_all(l.data_dir())
            .map_err(|e| fail(l, &mut st, format!("purge data/ 失败: {}", e)))?;
    }

    // 4. 注销任务（幂等：任务不存在 = 已注销，不报错）
    st.stage = Stage::Verifying;
    write_state_note(l, &st, "uninstall_verifying");
    if let Err(e) = task.unregister() {
        return Err(fail(
            l,
            &mut st,
            format!("注销任务失败（bin/ 已删、data/ 未动，任务保留可手动处理）: {}", e),
        ));
    }

    // 成功：清 state.json（root 其余文件——config.json、日志等——保留）
    let _ = fs::remove_file(l.state_path());
    if opts.purge {
        Ok("卸载完成（--purge）：bin/ 已删、data/ 已删、任务已注销".into())
    } else {
        Ok(format!("卸载完成：bin/ 已删、任务已注销；用户数据保留 {} 项", inv.len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    fn tdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .join("wbox-installer-tests")
            .join(format!("{}-{}", std::process::id(), name));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let f = fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opt: zip::write::SimpleFileOptions = Default::default();
        for (name, data) in entries {
            z.start_file(*name, opt).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }

    fn manifest_with_signature(sig: &str) -> Vec<u8> {
        format!(
            "{{\"id\":\"demo\",\"version\":\"1.0.0\",\"entry\":\"fake.dll\",\"signature\":\"{}\"}}",
            sig.replace('\n', "\\n")
        )
        .into_bytes()
    }

    /// 组装一个合法 bundle：exe 占位 + 1 个验签通过的 zip + release.json
    fn make_bundle(root: &Path, name: &str, exe_bytes: &[u8]) -> PathBuf {
        let b = root.join(format!("bundle-{}", name));
        fs::create_dir_all(b.join("plugins")).unwrap();
        fs::write(b.join("wbox-rs.exe"), exe_bytes).unwrap();
        let z = b.join("plugins").join("demo-1.0.0.zip");
        make_zip(
            &z,
            &[
                ("fake.dll", crate::plugin_sign::UNIT_PAYLOAD),
                ("plugin.json", &manifest_with_signature(crate::plugin_sign::UNIT_SIG)),
            ],
        );
        // 用生成器产出 release.json（生成即验签，保证清单与内容一致）
        let (out, n) = gen_release(name, &b.join("wbox-rs.exe"), &b.join("plugins"), &b).unwrap();
        assert_eq!(n, 1);
        assert!(out == b.join("release.json"));
        b
    }

    fn read_manifest(bundle: &Path) -> ReleaseManifest {
        let raw = fs::read_to_string(bundle.join("release.json")).unwrap();
        serde_json::from_str(&raw).unwrap()
    }

    fn write_manifest(bundle: &Path, man: &ReleaseManifest) {
        let s = serde_json::to_string_pretty(man).unwrap();
        fs::write(bundle.join("release.json"), s).unwrap();
    }

    /// 在保持清单 sha256 一致的前提下篡改 DLL 字节（只有 minisign 能发现）
    fn tamper_dll_same_sha(bundle: &Path) {
        let z = bundle.join("plugins").join("demo-1.0.0.zip");
        let mut man = read_manifest(bundle);
        let tmp = z.with_extension("zip.new");
        make_zip(
            &tmp,
            &[
                ("fake.dll", b"tampered-payload".as_slice()),
                ("plugin.json", &manifest_with_signature(crate::plugin_sign::UNIT_SIG)),
            ],
        );
        fs::rename(&tmp, &z).unwrap();
        // 更新清单 sha256，使 sha 层通过、minisign 层拦截
        for e in &mut man.plugins {
            if e.file == "demo-1.0.0.zip" {
                e.sha256 = sha256_file(&z).unwrap();
            }
        }
        write_manifest(bundle, &man);
    }

    #[test]
    fn init_creates_layout_idempotent() {
        let d = tdir("init");
        let l = Layout::new(&d);
        let st1 = init(&l).unwrap();
        assert_eq!(st1.version, "none");
        assert_eq!(st1.stage, Stage::Stable);
        assert!(d.join("bin").is_dir() && d.join("data").is_dir() && d.join("tasks").is_dir());
        let st2 = init(&l).unwrap();
        assert_eq!(st1.version, st2.version, "重复 init 幂等");
    }

    fn read_dacl_sddl(path: &Path) -> String {
        use windows::core::{PCWSTR, PWSTR};
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        use windows::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SDDL_REVISION_1, SE_FILE_OBJECT,
        };
        use windows::Win32::Security::{DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR};
        unsafe {
            let w: Vec<u16> = path
                .as_os_str()
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let rc = GetNamedSecurityInfoW(
                PCWSTR::from_raw(w.as_ptr()),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                None,
                None,
                None,
                None,
                &mut sd,
            );
            assert_eq!(rc.0, 0, "GetNamedSecurityInfoW({}) 失败: {}", path.display(), rc.0);
            let mut raw = PWSTR::null();
            ConvertSecurityDescriptorToStringSecurityDescriptorW(
                sd,
                SDDL_REVISION_1,
                DACL_SECURITY_INFORMATION,
                &mut raw,
                None,
            )
            .expect("DACL 转 SDDL 失败");
            let text = raw.to_string().expect("SDDL 转 UTF-8 失败");
            let _ = LocalFree(Some(HLOCAL(raw.0 as *mut core::ffi::c_void)));
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            text
        }
    }

    fn ace_for<'a>(sddl: &'a str, principal: &str) -> &'a str {
        let needle = format!(";;;{})", principal);
        let end = sddl
            .find(&needle)
            .unwrap_or_else(|| panic!("{principal} 缺少 ACE: {sddl}"))
            + needle.len() - 1;
        let start = sddl[..end].rfind('(').expect("ACE 起始");
        &sddl[start..=end]
    }

    fn ace_for_current_user<'a>(sddl: &'a str, sid: &str) -> &'a str {
        // SDDL 回显可能把本机内置管理员 SID（...-500）缩写成别名 LA。
        if sddl.contains(&format!(";;;{})", sid)) {
            ace_for(sddl, sid)
        } else if sid.ends_with("-500") && sddl.contains(";;;LA)") {
            ace_for(sddl, "LA")
        } else {
            panic!("当前用户 {sid} 缺少 ACE: {sddl}")
        }
    }

    #[test]
    fn apply_install_acl_tightens_bin_and_keeps_user_write_on_data_and_config() {
        let d = tdir("acl");
        let l = Layout::new(&d);
        init(&l).unwrap();
        fs::create_dir_all(l.version_dir("1.0.0").join("plugins")).unwrap();
        fs::write(l.exe_of("1.0.0"), b"fake-exe").unwrap();
        fs::write(l.plugins_of("1.0.0").join("demo.zip"), b"zip").unwrap();
        fs::write(l.data_dir().join("state.json"), "{}").unwrap();
        fs::write(d.join("config.json"), "{}").unwrap();

        apply_install_acl(&l).unwrap();
        let sid = current_user_sid_string().unwrap();

        let bin_dir = read_dacl_sddl(&l.bin_dir());
        assert!(bin_dir.starts_with("D:P"), "bin 目录必须是受保护 DACL: {bin_dir}");
        for s in ["SY", "BA", "BU", "AU"] {
            let _ = ace_for(&bin_dir, s);
        }
        for (principal, full) in [("SY", true), ("BA", true), ("BU", false), ("AU", false)] {
            let ace = ace_for(&bin_dir, principal);
            assert_eq!(ace.contains("FA"), full, "{principal} ACE={ace}");
            if !full {
                assert!(
                    ace.contains("FRFX") || ace.contains("0x1200a9"),
                    "{principal} 仅应保留读取执行权限: {ace}"
                );
            }
            assert!(ace.contains("OICI"), "bin 目录 ACE 必须可继承: {ace}");
        }
        for forbidden in ["WD", "OW"] {
            assert!(
                !bin_dir.contains(&format!(";;;{})", forbidden)),
                "bin 不得授予 {forbidden}: {bin_dir}"
            );
        }
        for (label, path) in [
            ("exe", l.exe_of("1.0.0")),
            ("plugin-zip", l.plugins_of("1.0.0").join("demo.zip")),
        ] {
            let sddl = read_dacl_sddl(&path);
            assert!(sddl.starts_with("D:P"), "{label} 必须是受保护 DACL: {sddl}");
            assert!(ace_for(&sddl, "SY").contains("FA"), "{label}: {sddl}");
            assert!(ace_for(&sddl, "BA").contains("FA"), "{label}: {sddl}");
            assert!(!ace_for(&sddl, "BU").contains("FA"), "{label}: {sddl}");
            assert!(!ace_for(&sddl, "AU").contains("FA"), "{label}: {sddl}");
            assert!(!ace_for(&sddl, "BU").contains("FW"), "{label}: {sddl}");
            assert!(!ace_for(&sddl, "AU").contains("GW"), "{label}: {sddl}");
            assert!(
                ace_for(&sddl, "BU").contains("FRFX") || ace_for(&sddl, "BU").contains("0x1200a9"),
                "{label} BU 应保留读取执行权限: {sddl}"
            );
            assert!(!sddl.contains(";;;WD)"), "{label} 不得放行 Everyone: {sddl}");
        }
        let exe_sddl_before = read_dacl_sddl(&l.exe_of("1.0.0"));
        let zip_sddl_before = read_dacl_sddl(&l.plugins_of("1.0.0").join("demo.zip"));

        let data_sddl = read_dacl_sddl(&l.data_dir());
        assert!(data_sddl.starts_with("D:P"), "data DACL: {data_sddl}");
        assert!(
            ace_for_current_user(&data_sddl, &sid).contains("FA"),
            "data 当前用户须可读写: {data_sddl}"
        );
        let data_file_sddl = read_dacl_sddl(&l.data_dir().join("state.json"));
        assert!(
            ace_for_current_user(&data_file_sddl, &sid).contains("FA"),
            "data 子文件当前用户须可读写: {data_file_sddl}"
        );
        let cfg_sddl = read_dacl_sddl(&d.join("config.json"));
        assert!(cfg_sddl.starts_with("D:P"), "config DACL: {cfg_sddl}");
        assert!(
            ace_for_current_user(&cfg_sddl, &sid).contains("FA"),
            "config 当前用户须可读写: {cfg_sddl}"
        );

        // 幂等：重复应用得到相同 DACL；且 bin 内容仍可读（当前用户/管理员可执行）
        apply_install_acl(&l).unwrap();
        assert_eq!(read_dacl_sddl(&l.bin_dir()), bin_dir, "ACL 应用必须幂等");
        assert_eq!(read_dacl_sddl(&l.exe_of("1.0.0")), exe_sddl_before, "exe ACL 幂等");
        assert_eq!(
            read_dacl_sddl(&l.plugins_of("1.0.0").join("demo.zip")),
            zip_sddl_before,
            "plugins ACL 幂等"
        );
        let _ = fs::remove_dir_all(&d);
    }

    // ---- P1 四类用例 ----

    /// 1) 正常：生成→校验→落盘→切换全链通过
    #[test]
    fn p1_normal_chain_passes() {
        let d = tdir("p1-ok");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "ok", b"fake-exe-bytes");
        let (vdir, n) = add_version(&l, "10.0.0", &b).unwrap();
        assert_eq!(n, 1);
        assert!(l.manifest_of("10.0.0").is_file(), "release.json 必须随版本落盘");
        assert_eq!(
            fs::read_to_string(vdir.join("release.json")).unwrap(),
            fs::read_to_string(b.join("release.json")).unwrap()
        );
        fs::write(l.version_dir("10.0.0").join("marker.txt"), "10.0.0").unwrap();
        let st = switch_current(&l, "10.0.0", &MockTask::ok()).unwrap();
        assert_eq!(st.stage, Stage::Committed);
        assert_eq!(fs::read_to_string(l.current().join("marker.txt")).unwrap(), "10.0.0");
    }

    /// 2) 清单篡改：exe sha256 / 插件 sha256 / 签名字段被改 → 拒绝
    #[test]
    fn p1_manifest_tamper_rejected() {
        let d = tdir("p1-tamper-man");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "t1", b"fake-exe-bytes");
        // exe sha 篡改一字节
        let mut man = read_manifest(&b);
        let c = man.exe_sha256.as_bytes()[0] as char;
        man.exe_sha256 = format!("{}{}", if c == '0' { '1' } else { '0' }, &man.exe_sha256[1..]);
        write_manifest(&b, &man);
        let err = add_version(&l, "10.1.0", &b).unwrap_err();
        assert!(err.contains("exe sha256 不符"), "{}", err);
        assert!(!l.version_dir("10.1.0").exists(), "拒绝后不得落盘");
        // 插件 sha 篡改（恢复 exe sha，隔离变量）
        let mut man = read_manifest(&b);
        man.exe_sha256 = sha256_file(&b.join("wbox-rs.exe")).unwrap();
        man.plugins[0].sha256 = "0".repeat(64);
        write_manifest(&b, &man);
        let err = add_version(&l, "10.1.1", &b).unwrap_err();
        assert!(err.contains("sha256 不符"), "{}", err);
        // 签名字段篡改（与包内不一致；恢复 sha，隔离变量）
        let mut man = read_manifest(&b);
        man.exe_sha256 = sha256_file(&b.join("wbox-rs.exe")).unwrap();
        man.plugins[0].sha256 = sha256_file(&b.join("plugins").join("demo-1.0.0.zip")).unwrap();
        man.plugins[0].signature = man.plugins[0].signature.replace('R', "S");
        write_manifest(&b, &man);
        let err = add_version(&l, "10.1.2", &b).unwrap_err();
        assert!(
            err.contains("签名与清单不一致") || err.contains("验签失败"),
            "{}",
            err
        );
    }

    /// 3) 清单缺失 → fail-closed（绝不退回「只验签名不看清单」）
    #[test]
    fn p1_manifest_missing_fail_closed() {
        let d = tdir("p1-noman");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "t2", b"fake-exe-bytes");
        fs::remove_file(b.join("release.json")).unwrap();
        let err = add_version(&l, "10.2.0", &b).unwrap_err();
        assert!(err.contains("缺 release.json") && err.contains("fail-closed"), "{}", err);
        assert!(!l.version_dir("10.2.0").exists(), "拒绝后不得落盘");
        // 版本目录缺清单（switch 层红线）
        let b2 = make_bundle(&d, "t2b", b"fake-exe-bytes");
        add_version(&l, "10.2.1", &b2).unwrap();
        fs::remove_file(l.manifest_of("10.2.1")).unwrap();
        let err2 = verify_version(&l, "10.2.1").unwrap_err();
        assert!(err2.contains("验签失败"), "{}", err2);
    }

    /// 4) 公钥指纹不符 → 拒收
    #[test]
    fn p1_fingerprint_mismatch_rejected() {
        let d = tdir("p1-fp");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "t3", b"fake-exe-bytes");
        let mut man = read_manifest(&b);
        man.pubkey_fingerprint = "deadbeef".repeat(8); // 64 hex，内容必不符
        write_manifest(&b, &man);
        let err = add_version(&l, "10.3.0", &b).unwrap_err();
        assert!(err.contains("公钥指纹不符"), "{}", err);
        assert!(!l.version_dir("10.3.0").exists(), "拒绝后不得落盘");
        assert_eq!(
            man.pubkey_fingerprint.len(),
            crate::plugin_sign::pubkey_fingerprint().len(),
            "指纹长度一致才排除了格式因素"
        );
    }

    /// 附加 fail-closed：zip 未列入清单 / 清单条目无文件
    #[test]
    fn p1_unlisted_zip_rejected() {
        let d = tdir("p1-unlisted");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "t4", b"fake-exe-bytes");
        let z2 = b.join("plugins").join("rogue-1.0.0.zip");
        make_zip(
            &z2,
            &[
                ("fake.dll", crate::plugin_sign::UNIT_PAYLOAD),
                ("plugin.json", &manifest_with_signature(crate::plugin_sign::UNIT_SIG)),
            ],
        );
        let err = add_version(&l, "10.4.0", &b).unwrap_err();
        assert!(err.contains("清单不含插件 rogue-1.0.0.zip"), "{}", err);
        assert!(!l.version_dir("10.4.0").exists());
        // 反向：清单多一条无文件条目
        let b2 = make_bundle(&d, "t4b", b"fake-exe-bytes");
        let mut man = read_manifest(&b2);
        man.plugins.push(ReleaseEntry {
            id: "ghost".into(),
            file: "ghost-1.0.0.zip".into(),
            sha256: "0".repeat(64),
            signature: String::new(),
        });
        write_manifest(&b2, &man);
        let err = add_version(&l, "10.4.1", &b2).unwrap_err();
        assert!(err.contains("无对应文件") || err.contains("不一致"), "{}", err);
    }

    /// minisign 层独立拦截：sha256 全对但 DLL 篡改（sha 层无法看穿 zip 内部）
    #[test]
    fn p1_minisign_catches_zip_inner_tamper() {
        let d = tdir("p1-inner");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "t5", b"fake-exe-bytes");
        tamper_dll_same_sha(&b);
        let err = add_version(&l, "10.5.0", &b).unwrap_err();
        assert!(err.contains("验签失败"), "{}", err);
        assert!(!l.version_dir("10.5.0").exists());
    }

    // ---- P0 事务回归（bundle 化适配）----

    #[test]
    fn switch_success_and_rollback_cycle() {
        let d = tdir("cycle");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "a", b"fake-exe-a");
        add_version(&l, "9.0.0", &b).unwrap();
        fs::write(l.version_dir("9.0.0").join("marker.txt"), "9.0.0").unwrap();
        let st = switch_current(&l, "9.0.0", &MockTask::ok()).unwrap();
        assert_eq!(st.stage, Stage::Committed);
        assert_eq!(st.version, "9.0.0");
        assert_eq!(st.prev_version, "none");
        assert_eq!(
            fs::read_to_string(l.current().join("marker.txt")).unwrap(),
            "9.0.0",
            "current 必须解析到新版本"
        );
        let b2 = make_bundle(&d, "b", b"fake-exe-b");
        add_version(&l, "9.0.1", &b2).unwrap();
        fs::write(l.version_dir("9.0.1").join("marker.txt"), "9.0.1").unwrap();
        let st2 = switch_current(&l, "9.0.1", &MockTask::ok()).unwrap();
        assert_eq!(st2.version, "9.0.1");
        assert_eq!(st2.prev_version, "9.0.0");
        assert_eq!(fs::read_to_string(l.current().join("marker.txt")).unwrap(), "9.0.1");
        assert!(l.version_dir("9.0.0").join("wbox-rs.exe").is_file(), "旧版本保留");
        let st3 = rollback(&l, &MockTask::ok()).unwrap();
        assert_eq!(st3.version, "9.0.0");
        assert_eq!(fs::read_to_string(l.current().join("marker.txt")).unwrap(), "9.0.0");
        let st4 = switch_current(&l, "9.0.0", &MockTask::ok()).unwrap();
        assert_eq!(st4.version, "9.0.0");
        assert_eq!(st4.stage, Stage::Committed);
    }

    #[test]
    fn switch_rejects_unverified_and_keeps_pointer() {
        let d = tdir("unsigned");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "good", b"fake-exe-bytes");
        add_version(&l, "9.1.0", &b).unwrap();
        fs::write(l.version_dir("9.1.0").join("marker.txt"), "9.1.0").unwrap();
        switch_current(&l, "9.1.0", &MockTask::ok()).unwrap();
        // 场景一：坏版本目录缺 release.json（模拟手工塞目录绕过 add_version）
        let bad = l.version_dir("9.2.0");
        fs::create_dir_all(bad.join("plugins")).unwrap();
        fs::write(bad.join("wbox-rs.exe"), b"fake-exe-bytes").unwrap();
        let task = MockTask::ok();
        let err = switch_current(&l, "9.2.0", &task).unwrap_err();
        assert!(err.contains("验签失败"), "{}", err);
        assert_eq!(
            fs::read_to_string(l.current().join("marker.txt")).unwrap(),
            "9.1.0",
            "未验签版本绝不能接管 current"
        );
        let st = read_state(&l).unwrap();
        assert_eq!(st.version, "9.1.0");
        assert_eq!(st.stage, Stage::Failed);
        assert!(task.calls.lock().unwrap().is_empty(), "验签前不得调用任务");
        // 场景二：sha 全对但 DLL 篡改，minisign 在 add 层拦截
        let b2 = make_bundle(&d, "bad-inner", b"fake-exe-bytes");
        tamper_dll_same_sha(&b2);
        add_version(&l, "9.2.1", &b2).unwrap_err();
        // 从 Failed 恢复正常升级仍可用
        let b3 = make_bundle(&d, "good2", b"fake-exe-bytes");
        add_version(&l, "9.1.1", &b3).unwrap();
        fs::write(l.version_dir("9.1.1").join("marker.txt"), "9.1.1").unwrap();
        let st2 = switch_current(&l, "9.1.1", &MockTask::ok()).unwrap();
        assert_eq!(st2.version, "9.1.1");
        assert_eq!(st2.stage, Stage::Committed);
    }

    #[test]
    fn task_failure_rolls_pointer_back() {
        let d = tdir("taskfail");
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "a", b"fake-exe-a");
        add_version(&l, "8.0.0", &b).unwrap();
        fs::write(l.version_dir("8.0.0").join("marker.txt"), "8.0.0").unwrap();
        switch_current(&l, "8.0.0", &MockTask::ok()).unwrap();
        let b2 = make_bundle(&d, "b", b"fake-exe-b");
        add_version(&l, "8.1.0", &b2).unwrap();
        fs::write(l.version_dir("8.1.0").join("marker.txt"), "8.1.0").unwrap();
        let err = switch_current(&l, "8.1.0", &MockTask::fail_at("verify")).unwrap_err();
        assert!(err.contains("verify 失败"), "{}", err);
        assert_eq!(
            fs::read_to_string(l.current().join("marker.txt")).unwrap(),
            "8.0.0",
            "verify 失败后指针必须回滚"
        );
        let st = read_state(&l).unwrap();
        assert_eq!(st.version, "8.0.0");
        assert_eq!(
            st.stage,
            Stage::Committed,
            "旧版本已恢复并启动成功，状态应回到 Committed 而非 Failed"
        );
        assert!(
            st.last_error.as_deref().unwrap_or("").contains("verify 失败"),
            "回滚后必须保留失败原因: {:?}",
            st.last_error
        );
        switch_current(&l, "8.0.0", &MockTask::ok()).unwrap(); // 幂等返回 committed
        let err2 = switch_current(&l, "8.1.0", &MockTask::fail_at("stop")).unwrap_err();
        assert!(err2.contains("stop 守护失败"), "{}", err2);
        assert_eq!(fs::read_to_string(l.current().join("marker.txt")).unwrap(), "8.0.0");
        assert_eq!(read_state(&l).unwrap().stage, Stage::Failed, "stop 失败未切换，保持 Failed");
        let err3 = switch_current(&l, "8.1.0", &MockTask::fail_at("start")).unwrap_err();
        assert!(err3.contains("start 失败"), "{}", err3);
        assert_eq!(fs::read_to_string(l.current().join("marker.txt")).unwrap(), "8.0.0");
        let st3 = read_state(&l).unwrap();
        assert_eq!(st3.version, "8.0.0");
        assert_eq!(
            st3.stage,
            Stage::Failed,
            "MockTask 注入 start 持续失败时旧版也拉不起来，必须保持 Failed 等人工处理"
        );
        let le = st3.last_error.as_deref().unwrap_or("");
        assert!(le.contains("start 失败") && le.contains("旧版重启失败"), "last_error={}", le);
    }

    // ===== P2（v0.9.11）：计划任务集成 =====

    #[test]
    fn task_state_mapping() {
        assert_eq!(TaskState::from_i32(0), TaskState::Unknown);
        assert_eq!(TaskState::from_i32(1), TaskState::Disabled);
        assert_eq!(TaskState::from_i32(2), TaskState::Queued);
        assert_eq!(TaskState::from_i32(3), TaskState::Ready);
        assert_eq!(TaskState::from_i32(4), TaskState::Running);
        assert_eq!(TaskState::from_i32(99), TaskState::Unknown);
    }

    /// wait_for_exit 成功路径：模拟守护 300ms 后删 flag（对齐 main.rs 退出行为）。
    #[test]
    fn wait_for_exit_succeeds_when_flag_removed() {
        let d = tdir("waitexit-ok");
        let flag = d.join("stop.flag");
        fs::write(&flag, "stop").unwrap();
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let _ = fs::remove_file(&f2);
        });
        wait_for_exit(&flag, Duration::from_secs(5)).unwrap();
        assert!(!flag.exists());
    }

    /// wait_for_exit 超时路径：flag 不消失 → Err（事务据此回滚）。
    #[test]
    fn wait_for_exit_times_out() {
        let d = tdir("waitexit-timeout");
        let flag = d.join("stop.flag");
        fs::write(&flag, "stop").unwrap();
        let err = wait_for_exit(&flag, Duration::from_millis(400)).unwrap_err();
        assert!(err.contains("超时"), "{}", err);
        assert!(flag.exists(), "超时后 flag 不应被本函数删除");
    }

    #[test]
    fn plugin_log_check_passes_on_full_load() {
        let d = tdir("log-ok");
        let log = d.join("guard_rs.log");
        fs::write(
            &log,
            "行1\nplugins: zip 插件加载完成: 8/8\n行3\n",
        )
        .unwrap();
        check_plugin_log(&log, 8).unwrap();
    }

    #[test]
    fn plugin_log_check_fails_on_missing_or_reject() {
        let d = tdir("log-bad");
        let log = d.join("guard_rs.log");
        // 1) 没有加载完成行
        fs::write(&log, "守护启动\n无插件信息\n").unwrap();
        let e1 = check_plugin_log(&log, 8).unwrap_err();
        assert!(e1.contains("8/8"), "{}", e1);
        // 2) 拒载
        fs::write(&log, "zip 插件加载完成: 8/8\n拒载: 坏签名\n").unwrap();
        let e2 = check_plugin_log(&log, 8).unwrap_err();
        assert!(e2.contains("拒载"), "{}", e2);
        // 3) 签名校验失败
        fs::write(&log, "zip 插件加载完成: 8/8\n签名校验失败: x.zip\n").unwrap();
        let e3 = check_plugin_log(&log, 8).unwrap_err();
        assert!(e3.contains("签名校验失败"), "{}", e3);
        // 4) 文件缺失
        let e4 = check_plugin_log(&d.join("nope.log"), 8).unwrap_err();
        assert!(e4.contains("读日志失败"), "{}", e4);
    }

    /// verify_running fail-closed 顺序：任务不存在 → 第一步 COM 查询即失败，
    /// 证明不会越过「任务 Running」检查去碰管道/日志（§6 顺序强制）。
    #[test]
    fn realtask_verify_fails_closed_on_missing_task() {
        let d = tdir("realtask-verify");
        let mut t = RealTask::new(
            "WBOX-RS-DRYRUN-NOTEXIST",
            &d,
            r"\\.\pipe\wbox-rs-dryrun-notexist",
            &d.join("guard_rs.log"),
            8,
        );
        t.verify_timeout = Duration::from_millis(500); // 不拖测试
        let err = t.verify_running().unwrap_err();
        assert!(err.contains("任务状态查询失败"), "{}", err);
    }

    /// stop：守护未在跑（无 pid 文件）→ Ok 且不写 flag（首装无可停）。
    #[test]
    fn realtask_stop_skips_when_daemon_not_running() {
        let d = tdir("realtask-stop-idle");
        let t = RealTask::new(
            "WBOX-P3-NOTEXIST",
            &d,
            r"\\.\pipe\wbox-p3-notexist",
            &d.join("guard_rs.log"),
            8,
        );
        t.stop().unwrap();
        assert!(!d.join("stop.flag").exists(), "无守护时不得写残留 flag");
    }

    /// stop：pid 存活（本测试进程）→ 写 flag 到 run_dir 并等待；用极短
    /// 超时验证失败链不 panic、flag 落位正确。
    #[test]
    fn realtask_stop_writes_flag_when_alive() {
        let d = tdir("realtask-stop-alive");
        fs::write(d.join("guard.pid"), std::process::id().to_string()).unwrap();
        let mut t = RealTask::new(
            "WBOX-P3-NOTEXIST",
            &d,
            r"\\.\pipe\wbox-p3-notexist",
            &d.join("guard_rs.log"),
            8,
        );
        t.stop_timeout = Duration::from_millis(300);
        let err = t.stop().unwrap_err();
        assert!(err.contains("超时"), "{}", err);
        assert!(d.join("stop.flag").exists(), "stop.flag 必须写在 run_dir");
    }

    /// process_alive：自身 pid 存活、明显不存在的 pid 判死。
    #[test]
    fn process_alive_basic() {
        assert!(process_alive(std::process::id()));
        // 4194303 是 Windows pids 上限附近的安全空档（不存在的 pid）
        assert!(!process_alive(4_194_303));
    }

    // ── P4 卸载 ─────────────────────────────────────────────

    /// 造一个已 Committed 的安装根 + 常见用户数据文件。
    fn setup_installed(name: &str) -> Layout {
        let d = tdir(name);
        let l = Layout::new(&d);
        init(&l).unwrap();
        let b = make_bundle(&d, "v100", b"exe-v100");
        add_version(&l, "1.0.0", &b).unwrap();
        switch_current(&l, "1.0.0", &MockTask::ok()).unwrap();
        seed_user_data(&d);
        l
    }

    fn seed_user_data(root: &Path) {
        fs::create_dir_all(root.join("data/skins/Blue")).unwrap();
        fs::create_dir_all(root.join("data/plugins")).unwrap();
        fs::write(root.join("config.json"), b"{}").unwrap();
        fs::write(root.join("data/plugins_state.json"), b"{}").unwrap();
        fs::write(root.join("data/ace_1.json"), b"{}").unwrap();
        fs::write(root.join("data/skins/Blue/skin.ini"), b"x").unwrap();
        fs::write(root.join("data/plugins/user.zip"), b"z").unwrap();
    }

    /// 默认路径：bin/ 与 state 清空，用户数据全保留，任务注销。
    #[test]
    fn uninstall_keeps_user_data_by_default() {
        let l = setup_installed("p4-keep");
        let root = l.root.clone();
        let opts = UninstallOpts { run_dir: root.clone(), ..Default::default() };
        let msg = uninstall(&l, &MockTask::ok(), &opts).unwrap();
        assert!(msg.contains("用户数据保留"), "{}", msg);
        assert!(!l.bin_dir().exists(), "bin/ 必须删除");
        assert!(!l.state_path().exists(), "state.json 必须删除");
        assert!(root.join("config.json").exists(), "config.json 必须保留");
        for p in ["data/plugins_state.json", "data/ace_1.json", "data/skins/Blue/skin.ini", "data/plugins/user.zip"] {
            assert!(root.join(p).exists(), "{} 必须保留", p);
        }
    }

    /// --purge + 正确确认串：data/ 删除，bin/ 删除；根下 config.json
    /// 按定义保留（purge 的作用域是 data/，见 §14）。
    #[test]
    fn uninstall_purge_removes_data_dir() {
        let l = setup_installed("p4-purge");
        let root = l.root.clone();
        let opts = UninstallOpts {
            run_dir: root.clone(),
            purge: true,
            purge_confirm: PURGE_CONFIRM_TOKEN.into(),
        };
        let msg = uninstall(&l, &MockTask::ok(), &opts).unwrap();
        assert!(msg.contains("--purge"), "{}", msg);
        assert!(!l.bin_dir().exists());
        assert!(!l.data_dir().exists(), "data/ 必须删除");
        assert!(root.join("config.json").exists(), "config.json 按 §14 定义保留");
    }

    /// --purge 缺二次确认：任何东西都不删、state 不动（Committed 原样）。
    #[test]
    fn uninstall_purge_without_confirm_rejected() {
        let l = setup_installed("p4-noconfirm");
        let opts = UninstallOpts {
            run_dir: l.root.clone(),
            purge: true,
            purge_confirm: String::new(),
        };
        let err = uninstall(&l, &MockTask::ok(), &opts).unwrap_err();
        assert!(err.contains("二次确认"), "{}", err);
        assert!(l.bin_dir().exists(), "bin/ 必须原样");
        assert!(l.data_dir().exists(), "data/ 必须原样");
        assert!(l.current().join("wbox-rs.exe").is_file(), "current 不得动");
        let st = read_state(&l).unwrap();
        assert_eq!(st.stage, Stage::Committed, "确认失败不得改 state");
    }

    /// 幂等：第二次卸载直接成功返回，不再报错。
    #[test]
    fn uninstall_idempotent_second_run() {
        let l = setup_installed("p4-idem");
        let root = l.root.clone();
        let opts = UninstallOpts { run_dir: root.clone(), ..Default::default() };
        uninstall(&l, &MockTask::ok(), &opts).unwrap();
        let msg2 = uninstall(&l, &MockTask::ok(), &opts).unwrap();
        assert!(msg2.contains("幂等"), "{}", msg2);
    }

    /// 失败中断不半删：优雅停失败（模拟 90s 超时）→ bin/current、版本
    /// 目录、用户数据全部原样，state 记 Failed + last_error（回滚源保留）。
    #[test]
    fn uninstall_stop_failure_keeps_current() {
        let l = setup_installed("p4-stopfail");
        let opts = UninstallOpts { run_dir: l.root.clone(), ..Default::default() };
        let err = uninstall(&l, &MockTask::fail_at("stop"), &opts).unwrap_err();
        assert!(err.contains("优雅停失败"), "{}", err);
        assert!(l.current().join("wbox-rs.exe").is_file(), "current 必须原样");
        assert!(l.version_dir("1.0.0").exists(), "版本目录（回滚源）必须保留");
        assert!(l.data_dir().exists(), "data/ 必须保留");
        assert!(l.state_path().exists());
        let st = read_state(&l).unwrap();
        assert_eq!(st.stage, Stage::Failed);
        assert!(st.last_error.unwrap().contains("优雅停"));
    }

    /// 注销任务失败（固定顺序的末步）：bin/ 已删（顺序使然）、data/ 与
    /// 任务保留、state 记 Failed，报错说明现场可手动收尾。
    #[test]
    fn uninstall_unregister_failure_records_state() {
        let l = setup_installed("p4-unregfail");
        let opts = UninstallOpts { run_dir: l.root.clone(), ..Default::default() };
        let err = uninstall(&l, &MockTask::fail_at("unregister"), &opts).unwrap_err();
        assert!(err.contains("注销任务失败"), "{}", err);
        assert!(!l.bin_dir().exists(), "按固定顺序 bin/ 已删");
        assert!(l.data_dir().exists(), "data/ 必须保留");
        let st = read_state(&l).unwrap();
        assert_eq!(st.stage, Stage::Failed);
    }

    /// P2/C37：默认保留 current + prev 共 2 代，清理更早的历史 bin\v* 目录，不动 current 指针。
    #[test]
    fn prune_old_versions_keeps_current_and_prev_removes_older() {
        let root = std::env::temp_dir().join(format!("wbox-p2-gc-keep2-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let l = Layout::new(&root);
        fs::create_dir_all(l.bin_dir()).unwrap();
        for v in ["0.9.15", "0.9.16", "0.9.17", "1.0.0-rc.4", "1.0.0-rc.5"] {
            fs::create_dir_all(l.version_dir(v)).unwrap();
            fs::write(l.version_dir(v).join("marker.txt"), v).unwrap();
        }
        create_junction(&l.current(), &l.version_dir("1.0.0-rc.5")).unwrap();
        let st = AppState {
            version: "1.0.0-rc.5".into(),
            prev_version: "1.0.0-rc.4".into(),
            stage: Stage::Committed,
            installed_at: now(),
            last_error: None,
        };
        let removed = prune_old_versions(&l, &st);
        assert_eq!(removed, vec!["v0.9.15", "v0.9.16", "v0.9.17"]);
        assert!(l.version_dir("1.0.0-rc.5").is_dir(), "current 必须保留");
        assert!(l.version_dir("1.0.0-rc.4").is_dir(), "prev 必须保留");
        assert!(fs::symlink_metadata(l.current()).is_ok(), "current junction 必须完好");
        assert!(!l.version_dir("0.9.15").exists());
        assert!(!l.version_dir("0.9.17").exists());
        let _ = fs::remove_dir_all(&root);
    }

    /// P2/C37：current 缺失或为 none 时触发防误删哨兵，任何旧版本目录都不删。
    #[test]
    fn prune_old_versions_skips_when_current_missing_or_none() {
        let root = std::env::temp_dir().join(format!("wbox-p2-gc-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let l = Layout::new(&root);
        fs::create_dir_all(l.version_dir("0.9.17")).unwrap();
        fs::create_dir_all(l.version_dir("0.9.18")).unwrap();

        let st_missing = AppState {
            version: "1.0.0-rc.5".into(), // 目录不存在
            prev_version: "0.9.18".into(),
            stage: Stage::Committed,
            installed_at: now(),
            last_error: None,
        };
        assert!(prune_old_versions(&l, &st_missing).is_empty());
        assert!(l.version_dir("0.9.17").is_dir());
        assert!(l.version_dir("0.9.18").is_dir());

        let st_none = AppState {
            version: "none".into(),
            prev_version: String::new(),
            stage: Stage::Stable,
            installed_at: now(),
            last_error: None,
        };
        assert!(prune_old_versions(&l, &st_none).is_empty());
        assert!(l.version_dir("0.9.17").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    /// P2/C37 + P1/C36：仅存在 2 代时不误删，且 prune_legacy_fonts 只清 4 份字体保留图标。
    #[test]
    fn prune_keeps_two_generations_and_cleans_only_legacy_fonts() {
        let root = std::env::temp_dir().join(format!("wbox-p2-gc-two-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let l = Layout::new(&root);
        fs::create_dir_all(l.version_dir("1.0.0-rc.4")).unwrap();
        fs::create_dir_all(l.version_dir("1.0.0-rc.5")).unwrap();
        fs::create_dir_all(root.join("assets")).unwrap();
        fs::write(root.join("assets").join("msyh.ttf"), b"font").unwrap();
        fs::write(root.join("assets").join("msyh.sub.ttf"), b"sub").unwrap();
        fs::write(root.join("assets").join("icon-test.ico"), b"ico").unwrap();

        let st = AppState {
            version: "1.0.0-rc.5".into(),
            prev_version: "1.0.0-rc.4".into(),
            stage: Stage::Committed,
            installed_at: now(),
            last_error: None,
        };
        assert!(prune_old_versions(&l, &st).is_empty());
        prune_legacy_fonts(&l);
        assert!(!root.join("assets").join("msyh.ttf").exists());
        assert!(!root.join("assets").join("msyh.sub.ttf").exists());
        assert!(root.join("assets").join("icon-test.ico").is_file(), "图标文件绝不能误删");
        let _ = fs::remove_dir_all(&root);
    }

    /// R9/B8：非 Committed 状态（如 Failed / Switching）绝不执行版本 GC。
    #[test]
    fn prune_old_versions_skips_when_not_committed() {
        let root = std::env::temp_dir().join(format!("wbox-p2-gc-stage-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let l = Layout::new(&root);
        for v in ["0.9.16", "0.9.17", "1.0.0-rc.5"] {
            fs::create_dir_all(l.version_dir(v)).unwrap();
        }
        let st_failed = AppState {
            version: "1.0.0-rc.5".into(),
            prev_version: "0.9.17".into(),
            stage: Stage::Failed,
            installed_at: now(),
            last_error: Some("mock fail".into()),
        };
        assert!(prune_old_versions(&l, &st_failed).is_empty());
        assert!(l.version_dir("0.9.16").is_dir(), "Failed 态不得删除历史版本");
        let _ = fs::remove_dir_all(&root);
    }
}
