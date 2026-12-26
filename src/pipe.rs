// 命名管道心跳：对齐 guard_beat.py 的管道模型（服务端 accept → 读 → 回 pong → 断开）
// 注意 WBOX 铁律：ConnectNamedPipe 不能跨线程 Disconnect（死锁），停机走自连接唤醒

use std::time::{Duration, Instant};
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, LocalFree, ERROR_PIPE_CONNECTED, HANDLE, HLOCAL, INVALID_HANDLE_VALUE,
};
use windows::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
use windows::Win32::Storage::FileSystem::{
    ReadFile, WriteFile, FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PeekNamedPipe, PIPE_READMODE_BYTE,
    PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE, PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

/// 命名管道 DACL：仅 SYSTEM、Administrators 与管道属主可完全访问；配合
/// PIPE_REJECT_REMOTE_CLIENTS 拒绝其它本地用户和远程客户端。
const PIPE_SDDL: &str = "D:P(A;;GA;;;SY)(A;;GA;;;BA)(A;;GA;;;OW)";
/// 连接后等待首个请求的 deadline；超时主动断开并重建监听，防止连上不发数据的客户端堵死心跳线程。
const SERVER_READ_TIMEOUT: Duration = Duration::from_secs(1);
const READ_POLL_INTERVAL: Duration = Duration::from_millis(10);
/// 写完响应后等待客户端读完并关闭的 deadline（替代可能无限阻塞的 FlushFileBuffers）。
const SERVER_RESPONSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(1);
const CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(5);
/// 单行请求最大字节数（配置补丁 JSON 可能超过旧版 256 字节读缓冲）。
const MAX_REQUEST_BYTES: usize = 256 * 1024;
/// 兼容无换行旧客户端（如直接写 "ping"）：收到数据后短暂静默即视为请求结束。
const REQUEST_IDLE_GAP: Duration = Duration::from_millis(20);
/// 客户端单次响应读取上限（配置读取响应可超过 4KiB）。
const MAX_CLIENT_RESPONSE_BYTES: usize = 1024 * 1024;
/// 客户端打开管道失败时的固定错误文案（上层据此区分“守护未运行”）。
pub const PIPE_OPEN_FAILED: &str = "管道打开失败";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn create_server_pipe(name: &str) -> Result<HANDLE, String> {
    let w = wide(name);
    let sddl = wide(PIPE_SDDL);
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
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR::from_raw(w.as_ptr()),
            PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT | PIPE_REJECT_REMOTE_CLIENTS,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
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

/// 以 deadline 轮询入站字节数（PeekNamedPipe 不会阻塞）；只有确认有数据后才 ReadFile，
/// 因此连上不发数据的客户端最多占用 SERVER_READ_TIMEOUT。相比全链路 overlapped 改造，改动更小。
/// 支持单行请求（以 '\n' 或 NUL 结束，最长 MAX_REQUEST_BYTES）；旧客户端不带结束符时
/// 以收到数据后的短暂静默作为请求结束，兼容 "ping"/"status" 裸文本。
fn wait_for_request(pipe: HANDLE, timeout: Duration) -> Result<Vec<u8>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let mut avail = 0u32;
        // 客户端关闭/断开时 Peek 会返回错误，直接按本轮失败处理。
        unsafe { PeekNamedPipe(pipe, None, 0, None, Some(&mut avail), None) }
            .map_err(|e| format!("PeekNamedPipe: {}", e))?;
        if avail > 0 {
            break;
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("等待管道请求超时（{}ms）", timeout.as_millis()));
        }
        std::thread::sleep(READ_POLL_INTERVAL.min(deadline - now));
    }
    let mut out: Vec<u8> = Vec::new();
    let mut last_data: Option<Instant> = None;
    loop {
        let mut avail = 0u32;
        if unsafe { PeekNamedPipe(pipe, None, 0, None, Some(&mut avail), None) }.is_err() {
            if out.is_empty() {
                return Err("PeekNamedPipe 失败".into());
            }
            break;
        }
        if avail > 0 {
            let want = (avail as usize).min(64 * 1024);
            let mut buf = vec![0u8; want];
            let mut got = 0u32;
            unsafe { ReadFile(pipe, Some(&mut buf), Some(&mut got), None) }
                .map_err(|e| format!("ReadFile: {}", e))?;
            if got == 0 {
                break;
            }
            out.extend_from_slice(&buf[..got as usize]);
            if out.len() > MAX_REQUEST_BYTES {
                return Err(format!("管道请求超过 {} 字节上限", MAX_REQUEST_BYTES));
            }
            last_data = Some(Instant::now());
            if out.contains(&b'\n') || out.contains(&0) {
                break;
            }
            continue;
        }
        match last_data {
            Some(t) if t.elapsed() >= REQUEST_IDLE_GAP => break,
            None if Instant::now() >= deadline => {
                return Err(format!("等待管道请求超时（{}ms）", timeout.as_millis()));
            }
            _ => {}
        }
        std::thread::sleep(CLOSE_POLL_INTERVAL);
    }
    Ok(out)
}

/// 客户端读完响应后通常立即关闭句柄；以 deadline 等待 Peek 报断开，代替会无限等待客户端读取的
/// FlushFileBuffers。超时则放弃未读数据，直接进入 Disconnect 恢复监听。
fn wait_for_client_close(pipe: HANDLE, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    loop {
        let mut avail = 0u32;
        if unsafe { PeekNamedPipe(pipe, None, 0, None, Some(&mut avail), None) }.is_err() {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        std::thread::sleep(CLOSE_POLL_INTERVAL.min(deadline - now));
    }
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

/// 阻塞服务一轮：等一个客户端 → 读 → 回 "pong"（请求 "status" 时回运行时快照 JSON）。
/// R9/B4：客户端若在 CreateNamedPipeW 与 ConnectNamedPipe 之间先连入，Win32 返回
/// ERROR_PIPE_CONNECTED（并非错误），须视为已连接继续服务，避免丢弃合法请求。
/// 读一轮请求并交由 handler 生成响应体（自动补 '\0' 结束符）。
pub fn serve_one_round_with(
    pipe: HANDLE,
    handler: &dyn Fn(&str) -> String,
) -> Result<String, String> {
    let result = (|| -> Result<String, String> {
        unsafe {
            if let Err(e) = ConnectNamedPipe(pipe, None) {
                if e.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                    return Err(format!("ConnectNamedPipe: {}", e));
                }
            }
        }
        let raw = wait_for_request(pipe, SERVER_READ_TIMEOUT)?;
        let text = String::from_utf8_lossy(&raw).to_string();
        let text = text.trim().trim_matches('\0').to_string();
        let reply = format!("{}\0", handler(&text));
        let mut sent = 0u32;
        unsafe {
            WriteFile(pipe, Some(reply.as_bytes()), Some(&mut sent), None).ok();
        }
        // 等客户端读完并关闭再断开：DisconnectNamedPipe 会丢弃未读数据（status 响应曾因此恒空）。
        wait_for_client_close(pipe, SERVER_RESPONSE_DRAIN_TIMEOUT);
        Ok(text)
    })();
    unsafe {
        let _ = DisconnectNamedPipe(pipe);
    }
    result
}

/// 兼容旧调用：请求为 "status" 时回 status()，其余回 "pong"。
#[allow(dead_code)]
pub fn serve_one_round(pipe: HANDLE, status: &dyn Fn() -> String) -> Result<String, String> {
    serve_one_round_with(pipe, &|text| {
        if text == "status" {
            status()
        } else {
            "pong".to_string()
        }
    })
}

/// 心跳服务线程：循环 serve_one_round；句柄由本线程持有与关闭（对齐铁律 10）。
/// R9/B4：在关闭当前已完成句柄后、调用 on_beat（同步写磁盘日志）之前立即预建下一监听实例，
/// 避免守护处于 IDLE_PRIORITY_CLASS + IoPriority=0 时高负载下连续 ping→status 命中 ERROR_PIPE_BUSY(231)。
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
    std::thread::spawn(move || {
        let mut next_pipe: Option<HANDLE> = None;
        loop {
            let pipe = match next_pipe.take() {
                Some(h) => h,
                None => match create_server_pipe(&pipe_name) {
                    Ok(h) => h,
                    Err(_) => {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        continue;
                    }
                },
            };
            let round = serve_one_round_with(pipe, &handler);
            unsafe {
                let _ = CloseHandle(pipe);
            }
            // 先挂出下一监听实例，再跑 on_beat 写日志，消除连续请求之间的空窗
            next_pipe = create_server_pipe(&pipe_name).ok();
            if let Ok(text) = round {
                on_beat(&text);
            }
        }
    });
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
        for _ in 0..10 {
            match std::fs::OpenOptions::new().read(true).write(true).open(&pipe_name) {
                Ok(f) => {
                    opened = Some(f);
                    break;
                }
                Err(_) => std::thread::sleep(std::time::Duration::from_millis(50)),
            }
        }
        let result = (|| -> Result<String, String> {
            let mut f = opened.ok_or_else(|| PIPE_OPEN_FAILED.to_string())?;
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
        // 不存在的管道：10×50ms 重试后返回 Err；有 deadline 保证整体不挂。
        let start = std::time::Instant::now();
        let r = client_ping(r"\\.\pipe\wbox-rs-nonexistent-test", "ping");
        assert!(r.is_err());
        assert!(start.elapsed() < std::time::Duration::from_secs(6),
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
}
