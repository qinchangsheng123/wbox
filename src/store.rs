// config.json 读改写：serde_json::Value 定点 patch + 原子写（temp + rename）
// 硬约束：不能用 Config 结构体反序列化再序列化写回——那会丢掉 JSON 里
// Config 没声明的键（生产的 ui_skin / ui_appearance / 其他段）。
// GUI 只许改自己知道的键，其余键原样保留。

use serde_json::{Map, Value};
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

/// 定点写入一个键（点分路径，如 ["afterburner", "enabled"]）。
/// 中途缺层自动补对象；写成功返回 Ok，I/O 失败返回 Err。
pub fn patch(path: &Path, key_path: &[&str], value: Value) -> Result<(), String> {
    let mut root = read(path);
    if !root.is_object() {
        root = Value::Object(Map::new());
    }
    let mut cur = &mut root;
    let last = key_path.len().saturating_sub(1);
    for (i, key) in key_path.iter().enumerate() {
        if i == last {
            set_leaf(cur, key, value.clone());
        } else {
            cur = ensure_object(cur, key);
        }
    }
    write_atomic(path, &root)
}

/// 多键写回：items = [(["ace_cleanup","enabled"], true), (["ace_throttle","enabled"], true)]
pub fn patch_multi(path: &Path, items: &[(&[&str], Value)]) -> Result<(), String> {
    let mut root = read(path);
    if !root.is_object() {
        root = Value::Object(Map::new());
    }
    for (key_path, value) in items {
        let mut cur = &mut root;
        let last = key_path.len().saturating_sub(1);
        for (i, key) in key_path.iter().enumerate() {
            if i == last {
                set_leaf(cur, key, value.clone());
            } else {
                cur = ensure_object(cur, key);
            }
        }
    }
    write_atomic(path, &root)
}

/// manifest 的 key 是点分路径（如 desktop_hud.show_cpu），拆成嵌套路径
pub fn split_key(key: &str) -> Vec<&str> {
    key.split('.').collect()
}

/// 用一个 manifest key 写入标量（点分路径自动拆层）
pub fn patch_key(path: &Path, key: &str, value: Value) -> Result<(), String> {
    let parts = split_key(key);
    patch(path, &parts, value)
}

fn ensure_object<'a>(cur: &'a mut Value, key: &str) -> &'a mut Value {
    if !cur.is_object() {
        *cur = Value::Object(Map::new());
    }
    let map = cur.as_object_mut().unwrap();
    map.entry(key.to_string()).or_insert(Value::Object(Map::new()));
    map.get_mut(key).unwrap()
}

fn set_leaf(cur: &mut Value, key: &str, value: Value) {
    if !cur.is_object() {
        *cur = Value::Object(Map::new());
    }
    cur.as_object_mut().unwrap().insert(key.to_string(), value);
}

/// 原子写：写同目录唯一临时文件 → 短重试 rename 覆盖（守护 mtime 热加载读到完整 JSON）
fn write_atomic(path: &Path, root: &Value) -> Result<(), String> {
    let text = serde_json::to_string_pretty(root).map_err(|e| e.to_string())?;
    wbox_core::win_util::atomic_write_bytes(path, text.as_bytes())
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
    fn patch_preserves_unknown_keys() {
        let p = tmpcfg("preserve");
        std::fs::write(&p, r#"{"ui_skin":"midnight","afterburner":{"enabled":true,"path":"C:/ab"}}"#).unwrap();
        patch(&p, &["afterburner", "enabled"], Value::Bool(false)).unwrap();
        let v = read(&p);
        assert_eq!(v["ui_skin"], "midnight", "未知键必须保留");
        assert_eq!(v["afterburner"]["enabled"], false);
        assert_eq!(v["afterburner"]["path"], "C:/ab");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn patch_creates_missing_layers() {
        let p = tmpcfg("create");
        std::fs::write(&p, "{}").unwrap();
        patch(&p, &["idle_shutdown", "idle_minutes"], json!(20)).unwrap();
        assert_eq!(read(&p)["idle_shutdown"]["idle_minutes"], 20);
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn patch_multi_writes_all() {
        let p = tmpcfg("multi");
        std::fs::write(&p, "{}").unwrap();
        patch_multi(&p, &[
            (&["ace_cleanup", "enabled"], Value::Bool(false)),
            (&["ace_throttle", "enabled"], Value::Bool(false)),
        ]).unwrap();
        let v = read(&p);
        assert_eq!(v["ace_cleanup"]["enabled"], false);
        assert_eq!(v["ace_throttle"]["enabled"], false);
        let _ = std::fs::remove_file(&p);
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
        patch(&p, &["n"], Value::from(7)).unwrap();
        s.invalidate();
        s.refresh();
        assert_eq!(s.get_i64("n", 0), 7, "GUI 自己写回后 invalidate 必须立刻可见");
        let _ = std::fs::remove_file(&p);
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
