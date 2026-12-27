// 命名管道心跳：对齐 guard_beat.py 的管道模型（服务端 accept → 读 → 回 pong → 断开）
// 注意 WBOX 铁律：ConnectNamedPipe 不能跨线程 Disconnect（死锁），停机走自连接唤醒

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use wbox_core::win_util::wide;
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_ACCESS_DENIED, ERROR_BROKEN_PIPE, ERROR_IO_PENDING,
    ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{
    GetTokenInformation, SetFileSecurityW, DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
    SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, FILE_FLAG_OVERLAPPED, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_REJECT_REMOTE_CLIENTS,
    PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};
use windows::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, OpenProcessToken, ResetEvent, WaitForSingleObject,
};

/// 命名管道基础 DACL：SYSTEM、Administrators 与管道属主可完全访问；同用户标准
/// 令牌所需的最小读写 ACE 由 build_pipe_sddl 追加，配合 PIPE_REJECT_REMOTE_CLIENTS
/// 拒绝远程客户端。
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)";
/// 当前登录用户（UAC 过滤/受限令牌）仅获读写权限，不含 WRITE_DAC/WRITE_OWNER。
/// 守护由高权限启动时管道属主是 Administrators，过滤令牌中的 BA 为 deny-only，
/// 无法命中 BA/OW，因此必须补一条当前用户 SID 的最小权限 ACE。
const PIPE_USER_RIGHTS: &str = "GRGW";
const SYSTEM_SID: &str = "S-1-5-18";
/// 连接后等待首个请求的 deadline；超时主动断开，防止连上不发数据的客户端长期占用工作线程。
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(1);
/// 写完响应后等待客户端读完并关闭的 deadline（替代可能无限阻塞的 FlushFileBuffers）。
const SERVER_RESPONSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
/// 命名管道并发工作线程数：每个线程独立持有一个管道实例（创建/连接/读写/关闭同线程），
/// 慢客户端最多占用一个线程，不再阻塞其它请求。
const PIPE_POOL_WORKERS: usize = 8;
/// 单次读取块大小；服务端按重叠 I/O 事件等待，不再使用 Peek 轮询。
const READ_CHUNK_BYTES: usize = 8192;
/// 单行请求最大字节数（配置补丁 JSON 可能超过旧版 256 字节读缓冲）。
const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// 兼容无换行旧客户端（如直接写 "ping"）：收到数据后短暂静默即视为请求结束。
const REQUEST_IDLE_GAP: Duration = Duration::from_millis(20);
/// 客户端单次响应读取上限（配置读取响应可超过 4KiB）。
const MAX_CLIENT_RESPONSE_BYTES: usize = 1024 * 1024;
/// 仅当管道确实不存在/未连接时返回的固定错误文案（上层据此区分“守护未运行”）；
/// 访问被拒绝、管道忙等在线故障不得复用该文案，避免误触发离线写回退。
pub const PIPE_OPEN_FAILED: &str = "管道打开失败";
/// 客户端打开管道重试预算：服务端已有 8 个预建实例，正常立即成功；仅在守护刚启动/极短空窗重试。
const CLIENT_OPEN_RETRY_TIMEOUT: Duration = Duration::from_millis(300);
const CLIENT_OPEN_RETRY_INTERVAL: Duration = Duration::from_millis(5);

#[link(name = "advapi32")]
extern "system" {
    fn SystemFunction036(pb_buffer: *mut u8, cb_buffer: u32) -> u8;
}

/// 生成 32 字节随机会话令牌（64 位十六进制）。优先使用系统 CSPRNG，失败回退到时间/PID 哈希。
pub fn generate_auth_token() -> String {
    let mut bytes = [0u8; 32];
    let ok = unsafe { SystemFunction036(bytes.as_mut_ptr(), bytes.len() as u32) } != 0;
    if !ok {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        h.update(std::process::id().to_le_bytes());
        h.update(now.to_le_bytes());
        h.update((&bytes as *const _ as usize).to_le_bytes());
        let d = h.finalize();
        bytes.copy_from_slice(&d[..32]);
    }
    let mut out = String::with_capacity(64);
    for b in bytes {
        out.push_str(&format!("{:02x}", b));
    }
    out
}

fn token_file_sddl() -> String {
    let mut sddl = "D:P(A;;FA;;;SY)(A;;FA;;;BA)".to_string();
    match current_user_sid_string().ok().as_deref() {
        Some(sid) if sid == SYSTEM_SID => sddl.push_str("(A;;FR;;;IU)"),
        Some(sid) if !sid.is_empty() => sddl.push_str(&format!("(A;;FA;;;{})", sid)),
        _ => {}
    }
    sddl
}

fn apply_token_file_dacl(path: &Path) -> Result<(), String> {
    let w = wide(&path.to_string_lossy());
    let sddl = wide(&token_file_sddl());
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR::from_raw(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| format!("令牌文件 ACL 解析失败: {}", e))?;
    let ok = unsafe {
        SetFileSecurityW(
            PCWSTR::from_raw(w.as_ptr()),
            DACL_SECURITY_INFORMATION,
            sd,
        )
    }
    .as_bool();
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    if ok {
        Ok(())
    } else {
        Err("给会话令牌文件设置受控 DACL 失败".into())
    }
}

/// 运行期会话令牌文件守卫：创建时写入并收紧 DACL，Drop 时按 instance_key/pipe_name 清理。
pub struct AuthTokenFile {
    path: PathBuf,
}

impl AuthTokenFile {
    pub fn create(
        base_dir: &Path,
        instance_key: &str,
        pipe_name: &str,
        token: &str,
    ) -> Result<Self, String> {
        let path = wbox_core::platform::daemon::auth_token_path(base_dir, instance_key, pipe_name);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("创建令牌目录失败: {}", e))?;
        }
        std::fs::write(&path, token.as_bytes()).map_err(|e| format!("写会话令牌文件失败: {}", e))?;
        if let Err(e) = apply_token_file_dacl(&path) {
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok(Self { path })
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for AuthTokenFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 为写/控制请求附带会话令牌（配置路径所在目录为应用目录；相对路径回落当前目录）。
pub fn attach_auth_from_cfg(
    request: &mut serde_json::Value,
    cfg_path: &Path,
    pipe_name: &str,
) {
    let base = cfg_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    let key = wbox_core::config::instance_key_from_file(cfg_path);
    wbox_core::platform::daemon::attach_auth_token(request, &base, &key, pipe_name);
}

/// 从命令级错误响应提取可展示文案：保留显式错误码前缀（如 AUTH_REQUIRED：...）。
pub fn reply_error_message(reply: &serde_json::Value) -> String {
    let msg = reply
        .get("error")
        .and_then(|v| v.as_str())
        .unwrap_or("守护命令执行失败");
    match reply.get("code").and_then(|v| v.as_str()) {
        Some(code) if !code.is_empty() && !msg.starts_with(code) => {
            format!("{}：{}", code, msg)
        }
        _ => msg.to_string(),
    }
}

fn current_user_sid_string() -> Result<String, String> {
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
            // TOKEN_USER 内含指针，按 usize 对齐分配，避免 Vec<u8> 对齐不足的 UB 风险
            let word_size = std::mem::size_of::<usize>();
            let words = (needed as usize + word_size - 1) / word_size;
            let mut buf = vec![0usize; words];
            GetTokenInformation(
                token,
                TokenUser,
                Some(buf.as_mut_ptr().cast()),
                needed,
                &mut needed,
            )
            .map_err(|e| format!("GetTokenInformation(TokenUser): {}", e))?;
            let user = &*(buf.as_ptr() as *const TOKEN_USER);
            let mut raw = windows::core::PWSTR::null();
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

/// 在当前基础 DACL 上补充同用户受限令牌可用的最小权限 ACE。守护以 SYSTEM
/// 运行时当前令牌用户是 SYSTEM，无法预知交互用户，退化为 INTERACTIVE 用户
/// 读写权限（PIPE_REJECT_REMOTE_CLIENTS 仍拒绝远程客户端）。
fn build_pipe_sddl(user_sid: Option<&str>) -> String {
    let mut sddl = PIPE_SDDL.to_string();
    match user_sid {
        Some(sid) if sid == SYSTEM_SID => {
            sddl.push_str(&format!("(A;;{};;;IU)", PIPE_USER_RIGHTS));
        }
        Some(sid) if !sid.is_empty() => {
            sddl.push_str(&format!("(A;;{};;;{})", PIPE_USER_RIGHTS, sid));
        }
        _ => {}
    }
    sddl
}

fn pipe_sddl() -> String {
    let sid = current_user_sid_string().ok();
    build_pipe_sddl(sid.as_deref())
}

fn create_server_pipe_full(name: &str, sddl_text: &str, first_instance: bool) -> Result<HANDLE, String> {
    let w = wide(name);
    let sddl = wide(sddl_text);
    let mut sd = PSECURITY_DESCRIPTOR::default();
    unsafe {
        ConvertStringSecurityDescriptorToSecurityDescriptorW(
            PCWSTR::from_raw(sddl.as_ptr()),
            SDDL_REVISION_1,
            &mut sd,
            None,
        )
    }
    .map_err(|e| format!("CreateNamedPipeW 安全描述符失败: {}", e))?;
    let sa = SECURITY_ATTRIBUTES {
        nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: sd.0,
        bInheritHandle: BOOL(0),
    };
    let mut open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
    if first_instance {
        open_mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
    }
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR::from_raw(w.as_ptr()),
            open_mode,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            64 * 1024,
            64 * 1024,
            0,
            Some(&sa),
        )
    };
    unsafe {
        let _ = LocalFree(Some(HLOCAL(sd.0)));
    }
    if h == INVALID_HANDLE_VALUE {
        Err("CreateNamedPipeW 失败".into())
    } else {
        Ok(h)
    }
}

#[cfg(test)]
fn create_server_pipe_with_sddl(name: &str, sddl_text: &str) -> Result<HANDLE, String> {
    create_server_pipe_full(name, sddl_text, true)
}

#[cfg(test)]
fn create_server_pipe(name: &str) -> Result<HANDLE, String> {
    let sddl_text = pipe_sddl();
    create_server_pipe_with_sddl(name, &sddl_text)
}

/// 将 Duration 向上取整到毫秒（至少 1ms），避免 0ms 等待退化成忙轮询。
fn wait_ms(d: Duration) -> u32 {
    let ms = (d.as_micros().saturating_add(999)) / 1000;
    ms.min(u32::MAX as u128) as u32
}

/// 取消一个 pending 的 overlapped 操作并等待其收尾；返回 (是否成功完成, 传输字节数)。
fn cancel_and_reap(pipe: HANDLE, ov: &OVERLAPPED, event: HANDLE) -> (bool, u32) {
    unsafe {
        let _ = CancelIoEx(pipe, Some(ov as *const OVERLAPPED));
        let _ = WaitForSingleObject(event, 1000);
    }
    let mut n = 0u32;
    let ok = unsafe { GetOverlappedResult(pipe, ov, &mut n, false) }.is_ok();
    (ok, n)
}

fn overlapped_transferred(pipe: HANDLE, ov: &OVERLAPPED) -> (bool, u32) {
    let mut n = 0u32;
    let ok = unsafe { GetOverlappedResult(pipe, ov, &mut n, false) }.is_ok();
    (ok, n)
}

/// 在独立工作线程中服务一个连接：重叠 I/O + 事件等待（无 Peek/sleep 轮询）。
/// 该函数负责关闭 pipe；同一线程完成创建/连接/读写/关闭，避免跨线程句柄操作。
fn serve_connection<H>(
    pipe: HANDLE,
    handler: &std::sync::Arc<std::sync::Mutex<H>>,
    log_tx: &std::sync::mpsc::Sender<String>,
) where
    H: Fn(&str) -> String + Send + 'static,
{
    let event = match unsafe { CreateEventW(None, true, false, None) } {
        Ok(e) => e,
        Err(_) => {
            unsafe {
                let _ = CloseHandle(pipe);
            }
            return;
        }
    };
    let _ = serve_connection_inner(pipe, event, handler, log_tx);
    unsafe {
        let _ = CloseHandle(event);
        let _ = CloseHandle(pipe);
    }
}

fn serve_connection_inner<H>(
    pipe: HANDLE,
    event: HANDLE,
    handler: &std::sync::Arc<std::sync::Mutex<H>>,
    log_tx: &std::sync::mpsc::Sender<String>,
) -> Result<(), String>
where
    H: Fn(&str) -> String + Send + 'static,
{
    const SERVER_WRITE_TIMEOUT: Duration = Duration::from_secs(2);
    let mut ov = Box::new(OVERLAPPED::default());
    ov.hEvent = event;

    // 1) 重叠 ConnectNamedPipe：客户端先连入时返回 ERROR_PIPE_CONNECTED，也视为已连接。
    unsafe {
        let _ = ResetEvent(event);
    }
    match unsafe { ConnectNamedPipe(pipe, Some(&mut *ov)) } {
        Ok(()) => {}
        Err(e) if e.code() == ERROR_PIPE_CONNECTED.to_hresult() => {}
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
            let w = unsafe { WaitForSingleObject(event, windows::Win32::System::Threading::INFINITE) };
            if w != WAIT_OBJECT_0 {
                return Err("等待客户端连接失败".into());
            }
            let mut n = 0u32;
            unsafe { GetOverlappedResult(pipe, &*ov, &mut n, false) }
                .map_err(|e| format!("ConnectNamedPipe: {}", e))?;
        }
        Err(e) => return Err(format!("ConnectNamedPipe: {}", e)),
    }

    // 2) 重叠读请求：数据到达/对端关闭由事件唤醒；无换行旧客户端用空闲超时收尾（非轮询）。
    let deadline = Instant::now() + SERVER_READ_TIMEOUT;
    let mut out: Vec<u8> = Vec::new();
    let mut last_data: Option<Instant> = None;
    let mut chunk = vec![0u8; READ_CHUNK_BYTES];
    loop {
        if !out.is_empty() && last_data.map(|t| t.elapsed() >= REQUEST_IDLE_GAP).unwrap_or(false) {
            break;
        }
        let now = Instant::now();
        let overall = deadline.saturating_duration_since(now);
        if overall.is_zero() {
            return Err("等待管道请求超时".into());
        }
        let wait_dur = match last_data {
            Some(t) => overall.min(REQUEST_IDLE_GAP.saturating_sub(t.elapsed())),
            None => overall,
        };
        if wait_dur.is_zero() {
            if !out.is_empty() {
                break;
            }
            return Err("等待管道请求超时".into());
        }
        unsafe {
            let _ = ResetEvent(event);
        }
        match unsafe { ReadFile(pipe, Some(&mut chunk), None, Some(&mut *ov)) } {
            Ok(()) => {
                let (ok, n) = overlapped_transferred(pipe, &ov);
                if !ok {
                    return Err("ReadFile 同步完成但取结果失败".into());
                }
                if n == 0 {
                    if !out.is_empty() {
                        break;
                    }
                    return Err("连接已关闭".into());
                }
                out.extend_from_slice(&chunk[..(n as usize).min(chunk.len())]);
                if out.len() > MAX_REQUEST_BYTES {
                    return Err(format!("管道请求超过 {} 字节上限", MAX_REQUEST_BYTES));
                }
                last_data = Some(Instant::now());
                if out.contains(&b'\n') || out.contains(&0) {
                    break;
                }
            }
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                let w = unsafe { WaitForSingleObject(event, wait_ms(wait_dur)) };
                if w == WAIT_OBJECT_0 {
                    let mut n = 0u32;
                    match unsafe { GetOverlappedResult(pipe, &*ov, &mut n, false) } {
                        Ok(()) => {
                            if n == 0 {
                                if !out.is_empty() {
                                    break;
                                }
                                return Err("连接已关闭".into());
                            }
                            out.extend_from_slice(&chunk[..(n as usize).min(chunk.len())]);
                            if out.len() > MAX_REQUEST_BYTES {
                                return Err(format!("管道请求超过 {} 字节上限", MAX_REQUEST_BYTES));
                            }
                            last_data = Some(Instant::now());
                            if out.contains(&b'\n') || out.contains(&0) {
                                break;
                            }
                        }
                        Err(err) => {
                            let _ = n;
                            return Err(format!("ReadFile: {}", err));
                        }
                    }
                } else if w == WAIT_TIMEOUT {
                    // 空闲间隔或整包 deadline 到：取消 pending 读并收尾；数据已到则按上面规则补齐。
                    let (_ok, n) = cancel_and_reap(pipe, &ov, event);
                    if n > 0 {
                        out.extend_from_slice(&chunk[..(n as usize).min(chunk.len())]);
                        if out.len() > MAX_REQUEST_BYTES {
                            return Err(format!("管道请求超过 {} 字节上限", MAX_REQUEST_BYTES));
                        }
                        last_data = Some(Instant::now());
                        if out.contains(&b'\n') || out.contains(&0) {
                            break;
                        }
                    }
                    if !out.is_empty()
                        && last_data.map(|t| t.elapsed() >= REQUEST_IDLE_GAP).unwrap_or(false)
                    {
                        break;
                    }
                    if Instant::now() >= deadline {
                        return Err("等待管道请求超时".into());
                    }
                    continue;
                } else {
                    return Err("等待管道请求事件失败".into());
                }
            }
            Err(e) => {
                let c = e.code();
                if c == ERROR_BROKEN_PIPE.to_hresult() || c == ERROR_NO_DATA.to_hresult() {
                    if !out.is_empty() {
                        break;
                    }
                    return Err("连接已关闭".into());
                }
                return Err(format!("ReadFile: {}", e));
            }
        }
    }

    // 3) 解析请求并执行 handler；handler 自身 panic 不外溢到 I/O 线程。
    let text = String::from_utf8_lossy(&out).to_string();
    let text = text.trim().trim_matches('\0').to_string();
    let reply = {
        let h = handler.lock().unwrap_or_else(|e| e.into_inner());
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| h(&text))).unwrap_or_else(|_| {
            eprintln!("[pipe] command handler panic，已隔离");
            if text.starts_with('{') {
                r#"{"ok":false,"error":"内部错误：命令处理异常"}"#.to_string()
            } else {
                "pong".to_string()
            }
        })
    };

    // 4) 重叠写响应（NUL 结束），等待客户端读取；慢客户端只占用当前工作线程并受 deadline 约束。
    let mut write_buf = reply.into_bytes();
    write_buf.push(0);
    let write_deadline = Instant::now() + SERVER_WRITE_TIMEOUT;
    let mut off = 0usize;
    while off < write_buf.len() {
        let rem = write_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err("写响应超时".into());
        }
        unsafe {
            let _ = ResetEvent(event);
        }
        match unsafe { WriteFile(pipe, Some(&write_buf[off..]), None, Some(&mut *ov)) } {
            Ok(()) => {
                let (ok, n) = overlapped_transferred(pipe, &ov);
                if !ok || n == 0 {
                    return Err("写响应失败".into());
                }
                off += (n as usize).min(write_buf.len() - off);
            }
            Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
                let w = unsafe { WaitForSingleObject(event, wait_ms(rem)) };
                if w == WAIT_OBJECT_0 {
                    let (ok, n) = overlapped_transferred(pipe, &ov);
                    if !ok || n == 0 {
                        return Err("写响应失败".into());
                    }
                    off += (n as usize).min(write_buf.len() - off);
                } else if w == WAIT_TIMEOUT {
                    let _ = cancel_and_reap(pipe, &ov, event);
                    return Err("等待客户端读取响应超时".into());
                } else {
                    return Err("等待写响应事件失败".into());
                }
            }
            Err(e) => return Err(format!("WriteFile: {}", e)),
        }
    }

    // 通知异步 on_beat 线程（写日志不阻塞 I/O 事件循环）。
    let _ = log_tx.send(text);

    // 5) 等待客户端读完并关闭：重叠读 1 字节，客户端关闭唤醒；超时则取消并关闭本实例。
    //    不调用 DisconnectNamedPipe（避免跨线程/丢弃未读数据风险），关闭句柄由本线程完成。
    let mut drain = [0u8; 1];
    unsafe {
        let _ = ResetEvent(event);
    }
    match unsafe { ReadFile(pipe, Some(&mut drain), None, Some(&mut *ov)) } {
        Ok(()) => {
            let _ = overlapped_transferred(pipe, &ov);
        }
        Err(e) if e.code() == ERROR_IO_PENDING.to_hresult() => {
            let w = unsafe {
                WaitForSingleObject(event, wait_ms(SERVER_RESPONSE_DRAIN_TIMEOUT))
            };
            if w == WAIT_TIMEOUT {
                let _ = cancel_and_reap(pipe, &ov, event);
            } else if w == WAIT_OBJECT_0 {
                let _ = overlapped_transferred(pipe, &ov);
            } else {
                let _ = cancel_and_reap(pipe, &ov, event);
            }
        }
        Err(_) => {}
    }
    Ok(())
}

/// 管道里收到的任意文本写日志前清洗为单行：控制字符（含 CR/LF/NUL）和 Unicode 行分隔符
/// 一律替换为空格，防止本地任意进程伪造日志行。
pub fn sanitize_log_text(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// 心跳服务：启动固定数量工作线程，每个线程独立创建并服务一个重叠 I/O 管道实例。
/// 慢客户端不会阻塞其它连接；on_beat 由独立日志线程异步执行，不阻塞请求响应。
pub fn serve_forever(
    pipe_name: &str,
    on_beat: impl Fn(&str) + Send + 'static,
    status: impl Fn() -> String + Send + 'static,
) {
    serve_forever_with(pipe_name, on_beat, move |text| {
        if text == "status" {
            status()
        } else {
            "pong".to_string()
        }
    });
}

/// 通用命令服务线程：handler 接收完整请求文本，返回响应体（不带 '\0'）。
pub fn serve_forever_with(
    pipe_name: &str,
    on_beat: impl Fn(&str) + Send + 'static,
    handler: impl Fn(&str) -> String + Send + 'static,
) {
    let pipe_name = pipe_name.to_string();
    let handler = std::sync::Arc::new(std::sync::Mutex::new(handler));
    let (log_tx, log_rx) = std::sync::mpsc::channel::<String>();
    std::thread::spawn(move || {
        while let Ok(text) = log_rx.recv() {
            on_beat(&text);
        }
    });
    let sddl = pipe_sddl();
    let first_try = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    for _ in 0..PIPE_POOL_WORKERS {
        let pipe_name = pipe_name.clone();
        let sddl = sddl.clone();
        let handler = std::sync::Arc::clone(&handler);
        let log_tx = log_tx.clone();
        let first_try = std::sync::Arc::clone(&first_try);
        std::thread::spawn(move || loop {
            let want_first = first_try.swap(false, std::sync::atomic::Ordering::SeqCst);
            let pipe = match create_server_pipe_full(&pipe_name, &sddl, want_first) {
                Ok(h) => h,
                Err(_) if want_first => {
                    match create_server_pipe_full(&pipe_name, &sddl, false) {
                        Ok(h) => h,
                        Err(_) => {
                            std::thread::sleep(Duration::from_millis(100));
                            continue;
                        }
                    }
                }
                Err(_) => {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };
            serve_connection(pipe, &handler, &log_tx);
        });
    }
}

/// 客户端读超时。对齐 PecoFence 的 IoDeadline 思路：命名管道本身没有超时，
/// 服务端若卡在 ReadFile（半开连接/恶意客户端），同步 read 会让调用线程永久挂住——
/// GUI 的状态轮询线程一旦挂住，面板就永远显示最后一次的守护状态（假在线/假离线）。
/// 参考项目把阻塞 I/O 包一层 deadline，这里用子线程 + recv_timeout 实现同等语义。
pub const CLIENT_IO_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// 客户端：std 层打开管道写入请求（ping / status），读回响应。
/// 服务端一轮一建实例，断开与重建之间有空窗：open 失败短重试（曾因此 status 恒失败）。
/// 整体带 3 秒 deadline：超时返回 Err，不阻塞调用方线程。
pub fn client_ping(pipe_name: &str, msg: &str) -> Result<String, String> {
    use std::io::{Read, Write};
    use std::sync::mpsc;

    let pipe_name = pipe_name.to_string();
    let msg = msg.to_string();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut opened = None;
        let mut last_open_error = None;
        let open_deadline = Instant::now() + CLIENT_OPEN_RETRY_TIMEOUT;
        loop {
            match std::fs::OpenOptions::new().read(true).write(true).open(&pipe_name) {
                Ok(f) => {
                    opened = Some(f);
                    break;
                }
                Err(e) => {
                    let code = e.raw_os_error();
                    last_open_error = code;
                    // 仅“管道不存在(2)”或“管道忙(231)”值得短暂重试；访问拒绝等立即返回。
                    let retryable = matches!(code, Some(2) | Some(231));
                    if !retryable || Instant::now() >= open_deadline {
                        break;
                    }
                    std::thread::sleep(CLIENT_OPEN_RETRY_INTERVAL);
                }
            }
        }
        let result = (|| -> Result<String, String> {
            let mut f = opened.ok_or_else(|| open_failure_message(last_open_error))?;
            let mut payload = msg.as_bytes().to_vec();
            if !payload.ends_with(b"\n") {
                payload.push(b'\n');
            }
            f.write_all(&payload).map_err(|e| e.to_string())?;
            let mut out: Vec<u8> = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = f.read(&mut buf).map_err(|e| e.to_string())?;
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&buf[..n]);
                if out.contains(&0) || out.len() >= MAX_CLIENT_RESPONSE_BYTES {
                    break;
                }
            }
            let text = String::from_utf8_lossy(&out);
            let body = text.split('\0').next().unwrap_or("");
            Ok(body.trim_end_matches(['\0', '\n', '\r']).to_string())
        })();
        let _ = tx.send(result);
    });
    rx.recv_timeout(CLIENT_IO_TIMEOUT)
        .map_err(|e| format!("管道响应超时: {}", e))?
}

/// 区分“守护未运行/管道未连接”与“访问被拒绝/管道忙”：后者必须 fail-closed，
/// 不能被 store::config_patch 当成离线场景回退本地写配置。
fn open_failure_message(last_os_error: Option<i32>) -> String {
    match last_os_error {
        Some(code) if code == ERROR_ACCESS_DENIED.0 as i32 => {
            "管道访问被拒绝（权限不足）".to_string()
        }
        Some(code) if code == ERROR_PIPE_BUSY.0 as i32 => {
            "命名管道忙（守护正处理其他请求）".to_string()
        }
        _ => PIPE_OPEN_FAILED.to_string(),
    }
}

/// 客户端：发送一条 JSON 命令（单行），解析守护返回的 JSON 响应。
/// 传输层失败（管道未开/超时）返回 Err；命令级失败由调用方检查 `ok` 字段。
pub fn client_json(pipe_name: &str, request: &serde_json::Value) -> Result<serde_json::Value, String> {
    let raw = client_ping(pipe_name, &request.to_string())?;
    serde_json::from_str(&raw).map_err(|e| format!("管道响应不是有效 JSON: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_pipe(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(r"\\.\pipe\wbox-rs-{}-{}-{}", tag, std::process::id(), nanos)
    }

    fn open_raw(pipe: &str) -> std::fs::File {
        for _ in 0..100 {
            if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(pipe) {
                return f;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("无法连接测试管道: {}", pipe);
    }

    #[test]
    fn server_pipe_rejects_second_first_instance() {
        let pipe = unique_pipe("first-instance");
        let first = create_server_pipe(&pipe).expect("首实例应创建成功");
        let second = create_server_pipe(&pipe);
        assert!(second.is_err(), "FILE_FLAG_FIRST_PIPE_INSTANCE 必须拒绝第二实例");
        unsafe {
            let _ = CloseHandle(first);
        }
    }

    #[test]
    fn sanitize_log_text_strips_line_breaks_and_controls() {
        let raw = "ok\nforged\r\nline\u{2028}next\0tail\tend";
        let clean = sanitize_log_text(raw);
        assert!(!clean.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}')));
        assert_eq!(clean, "ok forged  line next tail end");
    }

    #[test]
    fn client_timeout_is_between_1_and_10_seconds() {
        // 太短会把正常 status 查询误判超时（服务端一轮一建 + 打开重试最多 500ms），
        // 太长则面板状态假挂。3 秒是 PecoFence IoDeadline 的同量级取值。
        assert!(CLIENT_IO_TIMEOUT >= std::time::Duration::from_secs(1));
        assert!(CLIENT_IO_TIMEOUT <= std::time::Duration::from_secs(10));
    }

    #[test]
    fn client_ping_to_missing_pipe_returns_err_not_hang() {
        // 不存在的管道：总重试预算 300ms 后返回 Err；有 deadline 保证整体不挂。
        let start = std::time::Instant::now();
        let r = client_ping(r"\\.\pipe\wbox-rs-nonexistent-test", "ping");
        assert!(r.is_err());
        assert!(start.elapsed() < std::time::Duration::from_millis(1500),
            "不存在的管道必须在 deadline 内返回，实测 {:?}", start.elapsed());
    }

    /// R9/B4 回归测试：on_beat 存在磁盘/调度延迟时，连续快速 ping/status 仍应全部成功，
    /// 不触发 ERROR_PIPE_BUSY(231) 且不因 ERROR_PIPE_CONNECTED 丢请求。
    #[test]
    fn serve_forever_handles_rapid_back_to_back_ping_and_status_with_slow_on_beat() {
        let pipe = format!(r"\\.\pipe\wbox-rs-b4-unit-{}", std::process::id());
        serve_forever(
            &pipe,
            |_| std::thread::sleep(std::time::Duration::from_millis(15)),
            || r#"{"wmi":true,"on":8,"total":8,"degraded":false,"errors":0}"#.to_string(),
        );
        std::thread::sleep(std::time::Duration::from_millis(80));
        for i in 0..10 {
            let p = client_ping(&pipe, "ping").expect("快速连续 ping 不应失败");
            assert_eq!(p, "pong", "第 {i} 次 ping 响应异常");
            let s = client_ping(&pipe, "status").expect("紧跟 ping 的 status 不应因 BUSY 失败");
            assert!(s.contains(r#""total":8"#), "第 {i} 次 status 响应异常: {s}");
        }
    }

    #[test]
    fn serve_forever_times_out_silent_client_and_recovers() {
        let pipe = unique_pipe("silent-client");
        serve_forever(&pipe, |_| {}, || "{}".to_string());
        // 连上但不发数据，并保持连接；服务端必须在 deadline 后主动断开并恢复监听。
        let _silent = open_raw(&pipe);
        std::thread::sleep(SERVER_READ_TIMEOUT + Duration::from_millis(200));
        let reply = client_ping(&pipe, "ping").expect("沉默客户端超时后，新请求必须成功");
        assert_eq!(reply, "pong");
    }

    #[test]
    fn serve_forever_times_out_client_that_never_reads_and_recovers() {
        use std::io::Write;
        let pipe = unique_pipe("non-reading-client");
        serve_forever(&pipe, |_| {}, || "{}".to_string());
        let mut stubborn = open_raw(&pipe);
        stubborn.write_all(b"ping").expect("写入 ping");
        // 客户端已发请求但一直不读响应；服务端不能卡在 FlushFileBuffers/等待读。
        std::thread::sleep(
            SERVER_READ_TIMEOUT + SERVER_RESPONSE_DRAIN_TIMEOUT + Duration::from_millis(250),
        );
        let reply = client_ping(&pipe, "ping").expect("不读响应的客户端超时后，新请求必须成功");
        assert_eq!(reply, "pong");
        drop(stubborn);
    }

    #[test]
    fn json_command_roundtrip_supports_large_request_and_response() {
        let pipe = unique_pipe("json-command");
        serve_forever_with(
            &pipe,
            |_| {},
            |text| {
                let v: serde_json::Value = serde_json::from_str(text).expect("请求应为 JSON");
                assert_eq!(v["cmd"], "config_patch");
                assert_eq!(v["items"].as_array().unwrap().len(), 2);
                // 响应体超过旧版 4KiB 读缓冲，验证客户端循环读到 NUL 结束符
                serde_json::json!({
                    "ok": true,
                    "echo": v,
                    "pad": "x".repeat(9000)
                })
                .to_string()
            },
        );
        std::thread::sleep(Duration::from_millis(80));
        let long_val = "长".repeat(600);
        let req = serde_json::json!({
            "cmd": "config_patch",
            "items": [
                {"path": ["desktop_hud", "position"], "value": "top-right"},
                {"path": ["ui_skin"], "value": long_val}
            ]
        });
        assert!(req.to_string().len() > 1024, "请求必须大于旧版 256 字节读缓冲");
        let resp = client_json(&pipe, &req).expect("JSON 命令应完整往返");
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["echo"]["cmd"], "config_patch");
        assert_eq!(resp["echo"]["items"][0]["path"][1], "position");
        assert_eq!(resp["pad"].as_str().unwrap().len(), 9000);
    }

    #[test]
    fn pipe_sddl_grants_current_user_minimal_ace_and_keeps_other_users_out() {
        let base = build_pipe_sddl(None);
        assert_eq!(base, PIPE_SDDL, "无 SID 时不得静默放宽基础 DACL");

        let sid = current_user_sid_string().expect("应能读取当前令牌用户 SID");
        assert!(sid.starts_with("S-1-"), "SID 格式异常: {sid}");
        let sddl = build_pipe_sddl(Some(&sid));
        assert!(
            sddl.contains(&format!("(A;;{};;;{})", PIPE_USER_RIGHTS, sid)),
            "缺少当前用户最小权限 ACE: {sddl}"
        );
        assert!(!sddl.contains("(A;;GA;;;WD)"), "不得向 Everyone 放宽: {sddl}");
        assert!(!sddl.contains("(A;;GA;;;AU)"), "不得向所有已认证用户放宽: {sddl}");
        assert!(!sddl.contains("(A;;GA;;;IU)"), "同用户场景不得放宽到所有交互用户: {sddl}");

        let sys = build_pipe_sddl(Some(SYSTEM_SID));
        assert!(sys.contains("(A;;GRGW;;;IU)"), "SYSTEM 守护需允许交互用户最小读写: {sys}");

        // 生成的 DACL 必须能被 Windows SDDL 解析器接受（SID 不能加 `*` 前缀）
        let w = wide(&sddl);
        let mut sd = PSECURITY_DESCRIPTOR::default();
        unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                PCWSTR::from_raw(w.as_ptr()),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
        }
        .expect("生成的管道 SDDL 必须合法");
        unsafe {
            let _ = LocalFree(Some(HLOCAL(sd.0)));
        }
    }

    #[test]
    fn open_failure_message_keeps_offline_sentinel_only_for_not_connected() {
        assert_eq!(open_failure_message(Some(2)), PIPE_OPEN_FAILED);
        assert_eq!(open_failure_message(Some(3)), PIPE_OPEN_FAILED);
        assert_eq!(open_failure_message(Some(233)), PIPE_OPEN_FAILED);
        assert_eq!(open_failure_message(None), PIPE_OPEN_FAILED);

        let denied = open_failure_message(Some(ERROR_ACCESS_DENIED.0 as i32));
        assert!(denied.contains("拒绝"), "访问被拒绝必须保留可诊断文案: {denied}");
        assert!(store_offline_sentinel_not_matched(&denied));

        let busy = open_failure_message(Some(ERROR_PIPE_BUSY.0 as i32));
        assert!(busy.contains("忙"), "管道忙必须与离线文案区分: {busy}");
        assert!(store_offline_sentinel_not_matched(&busy));
    }

    /// 与 store::pipe_not_connected 的判定保持同口径（该函数私有，这里验证文案契约）。
    fn store_offline_sentinel_not_matched(err: &str) -> bool {
        !err.contains(PIPE_OPEN_FAILED)
    }

    #[test]
    fn client_ping_reports_access_denied_instead_of_daemon_offline() {
        let pipe = unique_pipe("access-denied");
        let sid = current_user_sid_string().expect("应能读取当前令牌用户 SID");
        // 显式拒绝当前用户，模拟高权限守护 DACL 未授予标准令牌时的 ERROR_ACCESS_DENIED(5)。
        let sddl = format!("D:P(D;;GA;;;{sid})(A;;GA;;;SY)(A;;GA;;;BA)");
        let server = create_server_pipe_with_sddl(&pipe, &sddl).expect("测试管道应创建成功");
        let err = client_ping(&pipe, "ping").expect_err("拒绝访问必须返回错误");
        assert!(err.contains("拒绝"), "ERROR_ACCESS_DENIED 不能被误报为守护离线: {err}");
        assert!(
            store_offline_sentinel_not_matched(&err),
            "访问被拒绝不得命中离线回退文案: {err}"
        );

        // 安全边界：访问被拒绝绝不能被 store::config_patch 当成“守护未运行”而离线写盘
        let dir = std::env::temp_dir().join(format!("wbox-pipe-denied-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"ui_skin":"midnight"}"#).unwrap();
        let patch_err = crate::store::config_patch(
            &pipe,
            &cfg_path,
            &[(&["ui_skin"], serde_json::json!("light"))],
        )
        .expect_err("访问被拒绝必须 fail-closed");
        assert!(patch_err.contains("拒绝"), "应提示权限不足: {patch_err}");
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            r#"{"ui_skin":"midnight"}"#,
            "不得在访问被拒绝时回退离线写配置"
        );
        unsafe {
            let _ = CloseHandle(server);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn slow_client_does_not_block_healthy_clients_and_concurrent_requests_succeed() {
        let pipe = unique_pipe("slow-client-nonblocking");
        serve_forever(&pipe, |_| {}, || r#"{"wmi":true,"on":8,"total":8}"#.to_string());
        std::thread::sleep(Duration::from_millis(80));
        // 一个沉默连接占住连接槽（旧版会阻塞整个单线程服务端约 1s）
        let _silent = open_raw(&pipe);
        let start = Instant::now();
        for i in 0..5 {
            let t = Instant::now();
            let reply = client_ping(&pipe, "ping").expect("慢客户端存在时其它请求仍应成功");
            assert_eq!(reply, "pong");
            assert!(
                t.elapsed() < Duration::from_millis(500),
                "第 {i} 次 ping 被慢客户端拖慢: {:?}",
                t.elapsed()
            );
        }
        assert!(
            start.elapsed() < Duration::from_millis(1500),
            "慢客户端不得阻塞其它请求: {:?}",
            start.elapsed()
        );

        // 并发多个客户端同时请求，互不队头阻塞
        let pipe_clone = pipe.clone();
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let p = pipe_clone.clone();
                std::thread::spawn(move || {
                    for _ in 0..3 {
                        assert_eq!(client_ping(&p, "ping").unwrap(), "pong");
                        assert!(client_ping(&p, "status").unwrap().contains("\"total\":8"));
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("并发客户端线程不得 panic");
        }
    }

    #[test]
    fn auth_token_file_generation_isolated_read_and_cleanup() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-pipe-auth-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let t1 = generate_auth_token();
        let t2 = generate_auth_token();
        assert_eq!(t1.len(), 64, "令牌应为 32 字节十六进制");
        assert!(t1.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(t1, t2, "每次生成的会话令牌必须随机唯一");

        let pipe = r"\\.\pipe\wbox-rs-auth-unit";
        let p1 = wbox_core::platform::daemon::auth_token_path(&dir, "inst-a", pipe);
        let p2 = wbox_core::platform::daemon::auth_token_path(&dir, "inst-b", pipe);
        assert_ne!(p1, p2, "令牌文件必须按 instance_key 隔离");
        let guard = AuthTokenFile::create(&dir, "inst-a", pipe, &t1).unwrap();
        assert_eq!(guard.path(), p1);
        assert_eq!(
            wbox_core::platform::daemon::read_auth_token(&dir, "inst-a", pipe).as_deref(),
            Some(t1.as_str())
        );
        assert!(
            wbox_core::platform::daemon::read_auth_token(&dir, "inst-b", pipe).is_none(),
            "不同 instance_key 不得读到别人的令牌"
        );
        // 受控 ACL：文件必须存在且可被当前用户读；外部用户 ACE 不应出现 Everyone
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"instance_key":"inst-a"}"#).unwrap();
        let mut req = serde_json::json!({"cmd": "config_patch"});
        attach_auth_from_cfg(&mut req, &cfg_path, pipe);
        assert_eq!(req["auth"], t1, "受信客户端应按配置目录/实例键自动附带令牌");
        drop(guard);
        assert!(!p1.exists(), "守卫 Drop 后必须清理运行期令牌文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reply_error_message_preserves_explicit_auth_code() {
        let reply = serde_json::json!({
            "ok": false,
            "code": "AUTH_REQUIRED",
            "error": "该写/控制命令需要守护会话令牌"
        });
        let msg = reply_error_message(&reply);
        assert!(msg.starts_with("AUTH_REQUIRED："), "{}", msg);
        assert!(msg.contains("需要守护会话令牌"), "{}", msg);
        let plain = serde_json::json!({"ok": false, "error": "普通失败"});
        assert_eq!(reply_error_message(&plain), "普通失败");
        let already = serde_json::json!({"ok": false, "code": "AUTH_REQUIRED", "error": "AUTH_REQUIRED：已带码"});
        assert_eq!(reply_error_message(&already), "AUTH_REQUIRED：已带码");
    }
}
