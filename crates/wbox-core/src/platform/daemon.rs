//! 插件侧命名管道配置客户端（P0-5）：插件改配置必须经守护 config_patch 命令，
//! 由守护统一通过 config_schema 校验后原子落盘，严禁插件回退直写 config.json。

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// 管道请求中附带会话令牌的字段名。
pub const AUTH_FIELD: &str = "auth";
/// 鉴权错误码：缺少令牌。
pub const AUTH_REQUIRED: &str = "AUTH_REQUIRED";
/// 鉴权错误码：令牌不匹配/已失效。
pub const AUTH_INVALID: &str = "AUTH_INVALID";

/// 运行期令牌文件名：按 instance_key + pipe_name 双因素哈希隔离，不暴露配置原文。
pub fn auth_token_file_name(instance_key: &str, pipe_name: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in instance_key
        .as_bytes()
        .iter()
        .chain(b"\0".iter())
        .chain(pipe_name.as_bytes().iter())
    {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("auth-token-{:016x}.token", h)
}

/// 令牌文件路径：固定落在应用目录的 data/ 下，与插件私有状态同受 app_dir 权限约束。
pub fn auth_token_path(base_dir: &Path, instance_key: &str, pipe_name: &str) -> PathBuf {
    base_dir
        .join("data")
        .join(auth_token_file_name(instance_key, pipe_name))
}

/// 读取运行期令牌文件；缺失/空文件返回 None（调用方应发送无令牌请求并处理 AUTH_REQUIRED）。
pub fn read_auth_token(base_dir: &Path, instance_key: &str, pipe_name: &str) -> Option<String> {
    let text = std::fs::read_to_string(auth_token_path(base_dir, instance_key, pipe_name)).ok()?;
    let token = text.trim().to_string();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

/// 给请求对象附带令牌（仅当未显式提供且令牌文件可读时）。
pub fn attach_auth_token(
    request: &mut Value,
    base_dir: &Path,
    instance_key: &str,
    pipe_name: &str,
) {
    if request.get(AUTH_FIELD).is_some() {
        return;
    }
    if let Some(token) = read_auth_token(base_dir, instance_key, pipe_name) {
        if let Some(obj) = request.as_object_mut() {
            obj.insert(AUTH_FIELD.to_string(), Value::String(token));
        }
    }
}

/// 供守护进程内运行的插件/HostApi 客户端使用：应用目录取进程当前目录（守护工作目录）。
pub fn attach_auth_token_from_cwd(request: &mut Value, pipe_name: &str) {
    let base = std::env::current_dir().unwrap_or_default();
    let key = crate::config::instance_key_from_file(&base.join("config.json"));
    attach_auth_token(request, &base, &key, pipe_name);
}

/// 命令传输抽象：生产实现为命名管道，单测可注入内存 mock。
pub trait DaemonTransport: Send + Sync {
    fn request(&self, pipe_name: &str, request: &Value) -> Result<Value, String>;
}

/// 命名管道传输实现：与宿主 pipe.rs 的 JSON 单行协议一致（请求以 '\n' 结束，响应以 NUL 结束）。
pub struct NamedPipeTransport;

impl DaemonTransport for NamedPipeTransport {
    fn request(&self, pipe_name: &str, request: &Value) -> Result<Value, String> {
        let mut request = request.clone();
        attach_auth_token_from_cwd(&mut request, pipe_name);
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
    fn auth_error_code_is_preserved_for_callers() {
        let mock = MockTransport {
            seen: Mutex::new(Vec::new()),
            reply: json!({
                "ok": false,
                "code": AUTH_REQUIRED,
                "error": "该写/控制命令需要守护会话令牌"
            }),
        };
        let err = config_patch_with(&mock, "p", &[(vec!["icon_style"], json!("red"))]).unwrap_err();
        assert!(err.contains(AUTH_REQUIRED), "{}", err);
        assert!(err.contains("需要守护会话令牌"), "{}", err);
    }

    #[test]
    fn auth_token_path_is_isolated_and_attach_reads_file() {
        let base = std::env::temp_dir().join(format!(
            "wbox-core-auth-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(base.join("data")).unwrap();
        let p1 = auth_token_path(&base, "inst-a", "pipe-a");
        let p2 = auth_token_path(&base, "inst-b", "pipe-a");
        let p3 = auth_token_path(&base, "inst-a", "pipe-b");
        assert_ne!(p1, p2, "不同 instance_key 必须隔离令牌文件");
        assert_ne!(p1, p3, "不同 pipe_name 必须隔离令牌文件");
        std::fs::write(&p1, b" token-abc \n").unwrap();
        assert_eq!(read_auth_token(&base, "inst-a", "pipe-a").as_deref(), Some("token-abc"));
        assert!(read_auth_token(&base, "inst-b", "pipe-a").is_none());
        let mut req = json!({"cmd": "config_patch"});
        attach_auth_token(&mut req, &base, "inst-a", "pipe-a");
        assert_eq!(req[AUTH_FIELD], "token-abc");
        // 已有显式令牌不覆盖
        let mut explicit = json!({"cmd": "config_patch", "auth": "manual"});
        attach_auth_token(&mut explicit, &base, "inst-a", "pipe-a");
        assert_eq!(explicit[AUTH_FIELD], "manual");
        let _ = std::fs::remove_dir_all(&base);
    }
}
