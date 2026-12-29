//! 插件侧命名管道配置客户端（P0-5）：插件改配置必须经守护 config_patch 命令，
//! 由守护统一通过 config_schema 校验后原子落盘，严禁插件回退直写 config.json。

use serde_json::{json, Value};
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

fn check_ok(v: Value) -> Result<Value, String> {
    if v.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = v
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("守护命令执行失败")
            .to_string();
        let msg = match v.get("code").and_then(Value::as_str) {
            Some(code) if !code.is_empty() && !msg.starts_with(code) => {
                format!("{}：{}", code, msg)
            }
            _ => msg,
        };
        return Err(msg);
    }
    Ok(v)
}

/// 经注入传输发送 config_patch 命令；items 为 (键路径, 新值) 列表。
pub fn config_patch_with(
    transport: &dyn DaemonTransport,
    pipe_name: &str,
    items: &[(Vec<&str>, Value)],
) -> Result<Value, String> {
    let payload: Vec<Value> = items
        .iter()
        .map(|(path, value)| json!({"path": path, "value": value}))
        .collect();
    let reply = transport.request(
        pipe_name,
        &json!({"cmd": "config_patch", "items": payload}),
    )?;
    check_ok(reply)
}

/// 生产入口：经命名管道向守护发送 config_patch。
pub fn config_patch_named(
    pipe_name: &str,
    items: &[(Vec<&str>, Value)],
) -> Result<Value, String> {
    config_patch_with(&NamedPipeTransport, pipe_name, items)
}

/// 经注入传输读取守护侧校验后的完整配置（含未知扩展键）。
pub fn config_get_with(transport: &dyn DaemonTransport, pipe_name: &str) -> Result<Value, String> {
    let reply = transport.request(pipe_name, &json!({"cmd": "config_get"}))?;
    check_ok(reply)
}

/// 生产入口：经命名管道读取守护配置。
pub fn config_get_named(pipe_name: &str) -> Result<Value, String> {
    config_get_with(&NamedPipeTransport, pipe_name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    struct MockTransport {
        seen: Mutex<Vec<Value>>,
        reply: Value,
    }

    impl DaemonTransport for MockTransport {
        fn request(&self, _pipe: &str, request: &Value) -> Result<Value, String> {
            self.seen.lock().unwrap().push(request.clone());
            Ok(self.reply.clone())
        }
    }

    #[test]
    fn config_patch_builds_protocol_request_and_checks_ok() {
        let mock = MockTransport {
            seen: Mutex::new(Vec::new()),
            reply: json!({"ok": true, "config": {}, "issues": []}),
        };
        let out = config_patch_with(
            &mock,
            r"\\.\pipe\unused",
            &[(
                vec!["desktop_hud", "show_cpu"],
                json!(false),
            )],
        )
        .unwrap();
        assert_eq!(out["ok"], true);
        let seen = mock.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0]["cmd"], "config_patch");
        assert_eq!(seen[0]["items"][0]["path"][0], "desktop_hud");
        assert_eq!(seen[0]["items"][0]["path"][1], "show_cpu");
        assert_eq!(seen[0]["items"][0]["value"], false);
        assert!(
            seen[0].get("auth").is_none(),
            "写/控制请求不再携带 auth 字段，访问控制由命名管道 DACL 承担"
        );
    }

    #[test]
    fn config_commands_propagate_daemon_error() {
        let mock = MockTransport {
            seen: Mutex::new(Vec::new()),
            reply: json!({"ok": false, "error": "守护拒绝"}),
        };
        let err = config_patch_with(&mock, "p", &[(vec!["icon_style"], json!("red"))]).unwrap_err();
        assert!(err.contains("守护拒绝"), "{}", err);
        let err = config_get_with(&mock, "p").unwrap_err();
        assert!(err.contains("守护拒绝"), "{}", err);
    }

    #[test]
    fn named_pipe_transport_reports_missing_daemon() {
        let pipe = format!(r"\\.\pipe\wbox-core-missing-daemon-{}", std::process::id());
        let err = config_get_named(&pipe).unwrap_err();
        assert!(err.contains("守护未连接"), "{}", err);
    }

    #[test]
    fn command_error_code_is_preserved_for_callers() {
        let mock = MockTransport {
            seen: Mutex::new(Vec::new()),
            reply: json!({
                "ok": false,
                "code": "E_DENIED",
                "error": "权限不足"
            }),
        };
        let err = config_patch_with(&mock, "p", &[(vec!["icon_style"], json!("red"))]).unwrap_err();
        assert!(err.contains("E_DENIED"), "{}", err);
        assert!(err.contains("权限不足"), "{}", err);
    }
}
