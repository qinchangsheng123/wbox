// 命名管道心跳：对齐 guard_beat.py 的管道模型（服务端 accept → 读 → 回 pong → 断开）
// 注意 WBOX 铁律：ConnectNamedPipe 不能跨线程 Disconnect（死锁），停机走自连接唤醒

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::{ReadFile, WriteFile, PIPE_ACCESS_DUPLEX};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

fn create_server_pipe(name: &str) -> Result<HANDLE, String> {
    let w = wide(name);
    let h = unsafe {
        CreateNamedPipeW(
            PCWSTR::from_raw(w.as_ptr()),
            PIPE_ACCESS_DUPLEX,
            PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            4096,
            4096,
            0,
            None as Option<*const SECURITY_ATTRIBUTES>,
        )
    };
    if h == INVALID_HANDLE_VALUE {
        Err("CreateNamedPipeW 失败".into())
    } else {
        Ok(h)
    }
}

/// 阻塞服务一轮：等一个客户端 → 读 → 回 "pong"（请求 "status" 时回运行时快照 JSON）。
/// R9/B4：客户端若在 CreateNamedPipeW 与 ConnectNamedPipe 之间先连入，Win32 返回
/// ERROR_PIPE_CONNECTED（并非错误），须视为已连接继续服务，避免丢弃合法请求。
pub fn serve_one_round(pipe: HANDLE, status: &dyn Fn() -> String) -> Result<String, String> {
    unsafe {
        if let Err(e) = ConnectNamedPipe(pipe, None) {
            if e.code() != ERROR_PIPE_CONNECTED.to_hresult() {
                return Err(format!("ConnectNamedPipe: {}", e));
            }
        }
    }
    let mut buf = [0u8; 256];
    let mut got = 0u32;
    let _ = unsafe { ReadFile(pipe, Some(&mut buf), Some(&mut got), None) };
    let text = String::from_utf8_lossy(&buf[..got as usize]).to_string();
    let text = text.trim_end_matches(['\0', '\n', '\r']).to_string();
    let reply = if text == "status" {
        format!("{}\0", status())
    } else {
        "pong\0".to_string()
    };
    let mut sent = 0u32;
    unsafe {
        WriteFile(pipe, Some(reply.as_bytes()), Some(&mut sent), None).ok();
        // 等客户端读完再断开：DisconnectNamedPipe 会丢弃管道里未读数据（status 响应曾因此恒空）
        let _ = windows::Win32::Storage::FileSystem::FlushFileBuffers(pipe);
        let _ = DisconnectNamedPipe(pipe);
    }
    Ok(text)
}

/// 心跳服务线程：循环 serve_one_round；句柄由本线程持有与关闭（对齐铁律 10）。
/// R9/B4：在关闭当前已完成句柄后、调用 on_beat（同步写磁盘日志）之前立即预建下一监听实例，
/// 避免守护处于 IDLE_PRIORITY_CLASS + IoPriority=0 时高负载下连续 ping→status 命中 ERROR_PIPE_BUSY(231)。
pub fn serve_forever(
    pipe_name: &str,
    on_beat: impl Fn(&str) + Send + 'static,
    status: impl Fn() -> String + Send + 'static,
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
            let round = serve_one_round(pipe, &status);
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
            let mut f = opened.ok_or_else(|| "管道打开失败".to_string())?;
            f.write_all(msg.as_bytes()).map_err(|e| e.to_string())?;
            let mut buf = [0u8; 4096];
            let n = f.read(&mut buf).map_err(|e| e.to_string())?;
            Ok(String::from_utf8_lossy(&buf[..n])
                .trim_end_matches(['\0', '\n', '\r'])
                .to_string())
        })();
        let _ = tx.send(result);
    });
    rx.recv_timeout(CLIENT_IO_TIMEOUT)
        .map_err(|e| format!("管道响应超时: {}", e))?
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
