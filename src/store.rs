// 面板只读配置状态 + 命名管道命令适配层（P0-3）。
// 硬约束：面板不再直接写 config.json——所有配置变更经命名管道命令发给守护，
// 由守护统一按 config_schema 校验后原子落盘并触发热刷新；未知键由守护侧保留。
// 面板本地只读快照仅用于绘制，写入成功后 invalidate() 让下一帧重读守护落盘结果。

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

fn map_pipe_error(err: &str, action: &str) -> String {
    if err.contains(crate::pipe::PIPE_OPEN_FAILED) {
        format!("守护未运行，无法{}（请先启动守护）", action)
    } else if err.contains("管道响应超时") {
        format!("守护响应超时，{}未完成", action)
    } else {
        format!("{}失败：{}", action, err)
    }
}

/// 通用命名管道命令适配：传输失败转为面板可读中文错误；命令级 `ok:false` 转为 Err。
pub fn daemon_command(pipe_name: &str, request: Value, action: &str) -> Result<Value, String> {
    let reply = crate::pipe::client_json(pipe_name, &request)
        .map_err(|e| map_pipe_error(&e, action))?;
    if reply.get("ok").and_then(Value::as_bool) == Some(false) {
        let msg = reply
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or("守护命令执行失败");
        return Err(msg.to_string());
    }
    Ok(reply)
}

/// 核心配置读取命令：由守护读取并按 config_schema 校验后返回配置与问题列表。
#[allow(dead_code)]
pub fn config_get(pipe_name: &str) -> Result<Value, String> {
    daemon_command(pipe_name, json!({"cmd": "config_get"}), "读取配置")
}

/// 核心配置补丁命令：items = [(["ui_theme"], "light"), ...]。
/// 守护统一校验、原子落盘并触发配置热刷新；返回守护响应（含 issues 与 validated config）。
pub fn config_patch(pipe_name: &str, items: &[(&[&str], Value)]) -> Result<Value, String> {
    let payload: Vec<Value> = items
        .iter()
        .map(|(path, value)| json!({"path": *path, "value": value}))
        .collect();
    daemon_command(
        pipe_name,
        json!({"cmd": "config_patch", "items": payload}),
        "修改配置",
    )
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

    #[test]
    fn config_patch_without_daemon_reports_not_running() {
        let pipe = format!(r"\\.\pipe\wbox-rs-store-missing-{}", std::process::id());
        let err = config_patch(&pipe, &[(&["icon_style"], json!("black"))]).unwrap_err();
        assert!(err.contains("守护未运行"), "守护未启动时必须明确返回未运行错误: {}", err);
        assert!(err.contains("修改配置"), "错误应说明动作: {}", err);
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
}
