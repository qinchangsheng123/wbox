//! 插件侧命名管道配置客户端（P0-5）：插件改配置必须经守护 config_patch 命令，
//! 由守护统一通过 config_schema 校验后原子落盘，严禁插件回退直写 config.json。

use serde_json::Value;
use std::io::{Read, Write};

/// 命令传输抽象：生产实现为命名管道，单测可注入内存 mock。
pub trait DaemonTransport: Send + Sync {
    fn request(&self, pipe_name: &str, request: &Value) -> Result<Value, String>;
}

/// 命名管道传输实现：与宿主 pipe.rs 的 JSON 单行协议一致（请求以 '\n' 结束，响应以 NUL 结束）。
pub struct NamedPipeTransport;

impl DaemonTransport for NamedPipeTransport {
    fn request(&self, pipe_name: &str, request: &Value) -> Result<Value, String> {
        let mut f = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(pipe_name)
            .map_err(|e| format!("守护未连接（{}）", e))?;
        let mut payload = request.to_string().into_bytes();
        payload.push(b'\n');
        f.write_all(&payload)
            .map_err(|e| format!("写管道失败: {}", e))?;
        let _ = f.flush();
        let mut out: Vec<u8> = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = f.read(&mut buf).map_err(|e| format!("读管道失败: {}", e))?;
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
            if out.contains(&0) || out.len() >= 1024 * 1024 {
                break;
            }
        }
        let text = String::from_utf8_lossy(&out);
        let body = text.split('\0').next().unwrap_or("").trim();
        serde_json::from_str(body).map_err(|e| format!("守护响应解析失败: {}", e))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn named_pipe_transport_reports_missing_daemon() {
        let pipe = format!(r"\\.\pipe\wbox-core-missing-daemon-{}", std::process::id());
        let err = NamedPipeTransport
            .request(&pipe, &json!({"cmd": "config_get"}))
            .unwrap_err();
        assert!(err.contains("守护未连接"), "{}", err);
    }
}
