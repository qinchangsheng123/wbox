// 面板只读配置状态 + 命名管道命令适配层（P0-3）。
// 面板不直接碰文件 IO 或 config_schema 规则：所有配置变更经本模块 config_patch，
// 优先走命名管道交给守护校验、原子落盘并触发热刷新；仅当明确判定守护未运行/管道
// 未打开时，才回退到 wbox_core::config::apply_config_patch 核心受控离线写通道。
// 面板本地只读快照仅用于绘制，写入成功后 invalidate() 让下一帧重读落盘结果。

use serde_json::{json, Map, Value};
use std::path::Path;
use std::time::SystemTime;

/// 读整个文件为 Value；失败（不存在/坏 JSON）返回空对象（GUI 首次启动也能开）
pub fn read(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| Value::Object(Map::new()))
}

/// 一帧内共享的配置快照（对齐 Argus 的 Arc<Snapshot>：一次采集，全页复用）。
///
/// 背景：面板设置页有 74 个控件，每个控件原实现都调 store::get_* → 一次完整的
/// read_to_string + serde_json::from_str，1Hz 重绘下每秒 74 次读盘+解析。
/// Snapshot 在帧初加载一次，全帧所有 get_* 走内存；用 mtime 判断是否被守护进程
/// 改写（守护热加载靠 mtime，这边同一口径），变了就重载。写入路径调 invalidate()
/// 让下一帧立刻看到自己的写回。
#[derive(Debug)]
pub struct Snapshot {
    path: std::path::PathBuf,
    value: Value,
    stamp: Option<SystemTime>,
    /// 强制失效标记：GUI 自己写完 config 后置位，下一帧无条件重载
    dirty: bool,
}

impl Snapshot {
    pub fn new(path: &Path) -> Self {
        let mut s = Snapshot { path: path.to_path_buf(), value: Value::Object(Map::new()), stamp: None, dirty: true };
        s.refresh();
        s
    }

    /// 帧初调用：mtime 没变且未标脏时零开销返回 false；否则重读一次文件并返回 true
    pub fn refresh(&mut self) -> bool {
        let stamp = std::fs::metadata(&self.path).ok().and_then(|m| m.modified().ok());
        if !self.dirty && stamp == self.stamp { return false; }
        self.value = read(&self.path);
        self.stamp = stamp;
        self.dirty = false;
        true
    }

    /// 写回后调用：下一帧强制重读，避免 mtime 粒度（NTFS 100ns 但某些盘秒级）导致读到旧值
    pub fn invalidate(&mut self) { self.dirty = true; }

    pub fn get(&self, key_path: &[&str]) -> Option<Value> {
        let mut cur = &self.value;
        for key in key_path {
            cur = cur.get(key)?;
        }
        Some(cur.clone())
    }

    pub fn get_str(&self, key_path: &[&str], default: &str) -> String {
        self.get(key_path)
            .and_then(|v| v.as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| default.to_string())
    }

    pub fn get_bool_opt(&self, key: &str) -> Option<bool> {
        self.get(&split_key(key)).and_then(|v| v.as_bool())
    }

    pub fn get_bool(&self, key: &str, default: bool) -> bool {
        self.get_bool_opt(key).unwrap_or(default)
    }

    pub fn get_i64(&self, key: &str, default: i64) -> i64 {
        self.get(&split_key(key)).and_then(|v| v.as_i64()).unwrap_or(default)
    }
}

/// manifest 的 key 是点分路径（如 desktop_hud.show_cpu），拆成嵌套路径
pub fn split_key(key: &str) -> Vec<&str> {
    key.split('.').collect()
}

pub(crate) fn map_pipe_error(err: &str, action: &str) -> String {
    if err.contains(crate::pipe::PIPE_OPEN_FAILED) {
        format!("守护未运行，无法{}（请先启动守护）", action)
    } else if err.contains("管道响应超时") {
        format!("守护响应超时，{}未完成", action)
    } else {
        format!("{}失败：{}", action, err)
    }
}

pub(crate) fn pipe_not_connected(err: &str) -> bool {
    err.contains(crate::pipe::PIPE_OPEN_FAILED)
}

/// 通用命名管道命令适配：传输失败转为面板可读中文错误；命令级 `ok:false` 转为 Err。
pub fn daemon_command(pipe_name: &str, request: Value, action: &str) -> Result<Value, String> {
    daemon_command_with_cfg(pipe_name, request, Path::new("config.json"), action)
}

/// 与 daemon_command 相同，但显式指定配置文件路径（用于测试与固定应用目录调用）。
pub(crate) fn daemon_command_with_cfg(
    pipe_name: &str,
    mut request: Value,
    cfg_path: &Path,
    action: &str,
) -> Result<Value, String> {
    // 受信 GUI/脚本调用通路：自动附带同用户运行期会话令牌（只读命令服务端不强制）。
    crate::pipe::attach_auth_from_cfg(&mut request, cfg_path, pipe_name);
    let reply = crate::pipe::client_json(pipe_name, &request)
        .map_err(|e| map_pipe_error(&e, action))?;
    if reply.get("ok").and_then(Value::as_bool) == Some(false) {
        return Err(crate::pipe::reply_error_message(&reply));
    }
    Ok(reply)
}

/// 配置补丁落盘模式：在线由守护落盘，离线由核心受控服务校验后本地落盘。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfigPatchMode {
    AppliedOnline,
    AppliedOffline,
}

/// 配置补丁结果：面板据此刷新只读快照并按模式提示用户。
#[derive(Clone, Debug)]
pub struct ConfigPatchOutcome {
    pub mode: ConfigPatchMode,
    pub notice: Option<String>,
}

pub const OFFLINE_PATCH_NOTICE: &str =
    "守护未运行，配置已校验并离线保存，启动守护后生效";

/// 核心配置补丁命令：items = [(["ui_theme"], "light"), ...]。
/// ① 优先发守护 config_patch（统一校验、原子落盘并触发热刷新）；
/// ② 仅当管道明确未打开（守护未运行）时回退核心受控离线写；
/// ③ 守护命令级失败、响应超时/非法、配置损坏/IO 失败一律报错不回退、不覆盖原文件。
pub fn config_patch(
    pipe_name: &str,
    cfg_path: &Path,
    items: &[(&[&str], Value)],
) -> Result<ConfigPatchOutcome, String> {
    let payload: Vec<Value> = items
        .iter()
        .map(|(path, value)| json!({"path": *path, "value": value}))
        .collect();
    let mut request = json!({"cmd": "config_patch", "items": payload});
    crate::pipe::attach_auth_from_cfg(&mut request, cfg_path, pipe_name);
    match crate::pipe::client_json(pipe_name, &request) {
        Ok(reply) => {
            if reply.get("ok").and_then(Value::as_bool) == Some(false) {
                return Err(crate::pipe::reply_error_message(&reply));
            }
            Ok(ConfigPatchOutcome {
                mode: ConfigPatchMode::AppliedOnline,
                notice: None,
            })
        }
        Err(err) => {
            if !pipe_not_connected(&err) {
                return Err(map_pipe_error(&err, "修改配置"));
            }
            let core_items: Vec<(Vec<String>, Value)> = items
                .iter()
                .map(|(path, value)| (path.iter().map(|s| s.to_string()).collect(), value.clone()))
                .collect();
            wbox_core::config::apply_config_patch(
                cfg_path,
                &core_items,
                env!("CARGO_PKG_VERSION"),
            )?;
            Ok(ConfigPatchOutcome {
                mode: ConfigPatchMode::AppliedOffline,
                notice: Some(OFFLINE_PATCH_NOTICE.to_string()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn tmpcfg(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join("wbox-rs-gui-store-test");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("{}.json", tag))
    }

    #[test]
    fn snapshot_reflects_external_mtime_change() {
        let p = tmpcfg("snap_mtime");
        std::fs::write(&p, r#"{"n":1}"#).unwrap();
        let mut s = Snapshot::new(&p);
        assert_eq!(s.get_i64("n", 0), 1);
        // Windows 文件系统 mtime 粒度：同进程瞬时覆写可能拿到完全相同的 stamp，
        // 真实守护进程跨进程改写有时间间隔、mtime 必变。等一个粒度边界再写，模拟真实场景。
        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&p, r#"{"n":2}"#).unwrap();
        s.refresh();
        assert_eq!(s.get_i64("n", 0), 2, "外部改写（守护进程）后必须重载");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn snapshot_invalidate_sees_own_write() {
        let p = tmpcfg("snap_invalidate");
        std::fs::write(&p, r#"{"n":1}"#).unwrap();
        let mut s = Snapshot::new(&p);
        assert_eq!(s.get_i64("n", 0), 1);
        // 模拟守护收到管道补丁后原子落盘，面板 invalidate 立即重读
        std::fs::write(&p, r#"{"n":7}"#).unwrap();
        s.invalidate();
        s.refresh();
        assert_eq!(s.get_i64("n", 0), 7, "GUI 自己写回后 invalidate 必须立刻可见");
        let _ = std::fs::remove_file(&p);
    }

    fn unique_pipe(tag: &str) -> String {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(r"\\.\pipe\wbox-rs-store-{}-{}-{}", tag, std::process::id(), nanos)
    }

    fn temp_cfg_dir(tag: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "wbox-rs-gui-store-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn config_patch_prefers_daemon_pipe_when_online() {
        let pipe = unique_pipe("online");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None::<String>));
        let seen_srv = std::sync::Arc::clone(&seen);
        crate::pipe::serve_forever_with(&pipe, |_| {}, move |text| {
            *seen_srv.lock().unwrap() = Some(text.to_string());
            r#"{"ok":true,"config":{"ui_theme":"light"},"issues":[]}"#.to_string()
        });
        let dir = temp_cfg_dir("online");
        let cfg_path = dir.join("config.json");
        let original = r#"{"ui_theme":"dark","keep":1}"#;
        std::fs::write(&cfg_path, original).unwrap();

        let outcome = config_patch(&pipe, &cfg_path, &[(&["ui_theme"], json!("light"))]).unwrap();
        assert_eq!(outcome.mode, ConfigPatchMode::AppliedOnline);
        assert!(outcome.notice.is_none());

        let req = seen.lock().unwrap().clone().expect("守护应收到 config_patch 请求");
        let req: Value = serde_json::from_str(&req).unwrap();
        assert_eq!(req["cmd"], "config_patch");
        assert_eq!(req["items"][0]["path"], json!(["ui_theme"]));
        assert_eq!(req["items"][0]["value"], json!("light"));
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            original,
            "在线路径必须由守护落盘，store 不得本地改写 config.json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_patch_daemon_command_error_does_not_fallback_or_overwrite() {
        let pipe = unique_pipe("reject");
        crate::pipe::serve_forever_with(&pipe, |_| {}, |_| {
            r#"{"ok":false,"error":"配置校验拒绝"}"#.to_string()
        });
        let dir = temp_cfg_dir("reject");
        let cfg_path = dir.join("config.json");
        let original = r#"{"ui_theme":"dark"}"#;
        std::fs::write(&cfg_path, original).unwrap();

        let err = config_patch(&pipe, &cfg_path, &[(&["ui_theme"], json!("light"))]).unwrap_err();
        assert!(err.contains("配置校验拒绝"), "{}", err);
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), original);
        assert!(!dir.join("config_issues.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_patch_without_daemon_falls_back_to_core_offline_controlled_write() {
        let dir = temp_cfg_dir("offline-ok");
        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"ui_skin":"midnight","x_unknown":7,"afterburner":{"enabled":true,"path":"C:/ab"}}"#,
        )
        .unwrap();
        let pipe = unique_pipe("missing");

        let outcome = config_patch(
            &pipe,
            &cfg_path,
            &[
                (&["afterburner", "enabled"], json!(false)),
                (&["ui_theme"], json!("light")),
            ],
        )
        .unwrap();
        assert_eq!(outcome.mode, ConfigPatchMode::AppliedOffline);
        assert_eq!(outcome.notice.as_deref(), Some(OFFLINE_PATCH_NOTICE));
        assert!(outcome.notice.unwrap().contains("守护未运行"));

        let disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(disk["ui_skin"], "midnight", "未知键必须保留");
        assert_eq!(disk["x_unknown"], 7, "未知键必须保留");
        assert_eq!(disk["afterburner"]["enabled"], false);
        assert_eq!(disk["afterburner"]["path"], "C:/ab");
        assert_eq!(disk["ui_theme"], "light");
        assert!(
            !dir.join("config_issues.json").exists(),
            "无校验问题时不应残留 config_issues.json"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_patch_offline_schema_corrects_values_and_writes_issues() {
        let dir = temp_cfg_dir("offline-issues");
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"x_unknown":1}"#).unwrap();
        let pipe = unique_pipe("missing-issues");

        let outcome = config_patch(
            &pipe,
            &cfg_path,
            &[
                (&["ace_throttle", "delay_sec"], json!(999)),
                (&["desktop_hud", "position"], json!("居中")),
            ],
        )
        .unwrap();
        assert_eq!(outcome.mode, ConfigPatchMode::AppliedOffline);

        let disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(disk["x_unknown"], 1, "未知键必须保留");
        assert_eq!(
            disk["ace_throttle"]["delay_sec"], 600,
            "越界值必须被 config_schema 压到上限"
        );
        assert_eq!(
            disk["desktop_hud"]["position"], "top-right",
            "非法枚举必须回落默认"
        );

        let issues_path = dir.join("config_issues.json");
        assert!(issues_path.exists(), "非法值必须输出 config_issues.json");
        let sidecar: Value =
            serde_json::from_str(&std::fs::read_to_string(&issues_path).unwrap()).unwrap();
        assert_eq!(sidecar["version"], env!("CARGO_PKG_VERSION"));
        assert!(
            sidecar["checked_at"].as_str().map(|s| s.ends_with('Z')).unwrap_or(false),
            "checked_at 必须是 UTC ISO-8601: {}",
            sidecar["checked_at"]
        );
        let items = sidecar["items"].as_array().unwrap();
        assert!(items.iter().any(|i| i["path"] == "ace_throttle.delay_sec"));
        assert!(items.iter().any(|i| i["path"] == "desktop_hud.position"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_patch_offline_corrupt_json_fails_closed_without_overwrite() {
        let dir = temp_cfg_dir("offline-bad");
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, "{broken").unwrap();
        let pipe = unique_pipe("missing-bad");

        let err = config_patch(&pipe, &cfg_path, &[(&["icon_style"], json!("black"))])
            .unwrap_err();
        assert!(err.contains("解析失败"), "{}", err);
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            "{broken",
            "离线配置损坏必须 fail-closed，绝不能覆盖原文件"
        );
        assert!(!dir.join("config_issues.json").exists());

        std::fs::write(&cfg_path, "[]").unwrap();
        let err = config_patch(&pipe, &cfg_path, &[(&["icon_style"], json!("black"))])
            .unwrap_err();
        assert!(err.contains("顶层不是 JSON 对象"), "{}", err);
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), "[]");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_defaults_and_nested_keys() {
        let p = tmpcfg("snap_defaults");
        std::fs::write(&p, r#"{"a":{"b":"x"},"flag":true}"#).unwrap();
        let s = Snapshot::new(&p);
        assert_eq!(s.get_str(&["a", "b"], "d"), "x");
        assert_eq!(s.get_str(&["missing"], "d"), "d");
        assert!(s.get_bool("flag", false));
        assert!(!s.get_bool("nope", false));
        assert_eq!(s.get_i64("nope", 42), 42);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn snapshot_handles_missing_file() {
        let p = tmpcfg("snap_missing");
        let _ = std::fs::remove_file(&p);
        let s = Snapshot::new(&p);
        assert_eq!(s.get_i64("anything", 9), 9);
    }

    #[test]
    fn config_patch_auth_failure_includes_code_and_never_falls_back_offline() {
        let pipe = unique_pipe("auth-fail");
        crate::pipe::serve_forever_with(&pipe, |_| {}, |_text| {
            r#"{"ok":false,"code":"AUTH_REQUIRED","error":"该写/控制命令需要守护会话令牌"}"#
                .to_string()
        });
        let dir = temp_cfg_dir("auth-fail");
        let cfg_path = dir.join("config.json");
        let original = r#"{"ui_theme":"dark"}"#;
        std::fs::write(&cfg_path, original).unwrap();
        let err = config_patch(&pipe, &cfg_path, &[(&["ui_theme"], json!("light"))]).unwrap_err();
        assert!(err.contains("AUTH_REQUIRED"), "鉴权失败必须带显式错误码: {}", err);
        assert!(err.contains("需要守护会话令牌"), "{}", err);
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            original,
            "AUTH_REQUIRED 绝不能触发离线写回退覆盖配置"
        );
        assert!(!dir.join("config_issues.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn config_patch_and_daemon_command_attach_runtime_token() {
        let dir = temp_cfg_dir("auth-attach");
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"instance_key":"inst-auth","ui_theme":"dark"}"#).unwrap();
        let pipe = unique_pipe("auth-attach");
        let token = "token-abc-123";
        let guard = crate::pipe::AuthTokenFile::create(&dir, "inst-auth", &pipe, token)
            .expect("令牌文件应创建成功");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let seen_srv = std::sync::Arc::clone(&seen);
        crate::pipe::serve_forever_with(&pipe, |_| {}, move |text| {
            let req: Value = serde_json::from_str(text).unwrap_or(Value::Null);
            seen_srv.lock().unwrap().push(req.clone());
            if req["auth"] == token {
                r#"{"ok":true,"config":{"ui_theme":"light"},"issues":[]}"#.to_string()
            } else {
                r#"{"ok":false,"code":"AUTH_REQUIRED","error":"缺少令牌"}"#.to_string()
            }
        });
        let outcome =
            config_patch(&pipe, &cfg_path, &[(&["ui_theme"], json!("light"))]).unwrap();
        assert_eq!(outcome.mode, ConfigPatchMode::AppliedOnline);
        assert_eq!(
            seen.lock().unwrap()[0]["auth"], token,
            "config_patch 必须自动附带运行期令牌"
        );
        // daemon_command 显式 cfg_path 路径同样自动附带
        let reply = daemon_command_with_cfg(
            &pipe,
            json!({"cmd": "guard_task_state"}),
            &cfg_path,
            "查询自启",
        )
        .unwrap();
        assert_eq!(reply["ok"], true);
        assert_eq!(
            seen.lock().unwrap()[1]["auth"], token,
            "daemon_command 必须自动附带运行期令牌"
        );
        drop(guard);
        assert!(
            !wbox_core::platform::daemon::auth_token_path(&dir, "inst-auth", &pipe).exists(),
            "令牌文件退出/Drop 后必须清理"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daemon_command_auth_error_is_visible_with_code() {
        let pipe = unique_pipe("auth-cmd");
        crate::pipe::serve_forever_with(&pipe, |_| {}, |_text| {
            r#"{"ok":false,"code":"AUTH_INVALID","error":"令牌无效或已过期"}"#.to_string()
        });
        let err = crate::store::daemon_command(
            &pipe,
            json!({"cmd": "guard_stop"}),
            "停止守护",
        )
        .unwrap_err();
        assert!(err.contains("AUTH_INVALID"), "{}", err);
        assert!(err.contains("令牌无效"), "{}", err);
    }
}
