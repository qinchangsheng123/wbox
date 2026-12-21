// 事件日志：jsonl 追加 + 多代轮转（guard_rs.log → .1 → .2 → .3），任何失败都不 panic（WBOX「永不抛异常」约定）
//
// v0.7.12：原实现只在 .1 不存在或超龄时才轮转，一旦 .1 存在且未满 30 天就永久停摆，
// 主日志无限增长（实测 12-02 至 12-08 涨到 2.5MB）。参考 RustWTM 的日志保留策略改为
// 多代滚动：主超阈值就把最老一代挤掉，逐代后移；同时按 mtime 清理超龄（30 天）旧代。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

/// 保留代数：主日志 + .1/.2/.3 四份
pub const MAX_ROTATIONS: u32 = 3;
/// 旧日志保留天数（对齐原实现的 30 天口径）
pub const RETAIN_DAYS: u64 = 30;
pub const LOG_MAX_KB_MIN: u64 = 64;
pub const LOG_MAX_KB_MAX: u64 = 8192;
pub const LOG_MAX_KB_DEFAULT: u64 = 512;

fn log_max_kb_from_file(path: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(path).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    let kb = v
        .get("log_max_kb")
        .and_then(|x| x.as_u64())
        .unwrap_or(LOG_MAX_KB_DEFAULT);
    Some(kb.clamp(LOG_MAX_KB_MIN, LOG_MAX_KB_MAX))
}

struct EventLogInner {
    file: Option<File>,
    written_bytes: u64,
}

#[derive(serde::Serialize)]
struct LogEntry<'a> {
    ts: u64,
    kind: &'a str,
    detail: &'a str,
}

#[derive(Clone)]
pub struct EventLog {
    path: PathBuf,
    max_bytes: Arc<AtomicU64>,
    inner: Arc<Mutex<EventLogInner>>,
}

impl EventLog {
    pub fn new(app_dir: &Path) -> Self {
        let kb = log_max_kb_from_file(&app_dir.join("config.json")).unwrap_or(LOG_MAX_KB_DEFAULT);
        EventLog {
            path: app_dir.join("guard_rs.log"),
            max_bytes: Arc::new(AtomicU64::new(kb * 1024)),
            inner: Arc::new(Mutex::new(EventLogInner {
                file: None,
                written_bytes: 0,
            })),
        }
    }

    /// C18：按 config.json 的 log_max_kb 热更新上限；文件读不到/坏 JSON 时保持原值。
    /// 返回新的上限（字节）。
    pub fn reload_limit(&self, config_path: &Path) -> Option<u64> {
        let kb = log_max_kb_from_file(config_path)?;
        let bytes = kb * 1024;
        self.max_bytes.store(bytes, Ordering::Relaxed);
        Some(bytes)
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes.load(Ordering::Relaxed)
    }

    /// 第 n 代轮转文件路径（n>=1）
    fn rotated_path(&self, n: u32) -> PathBuf {
        let mut os = self.path.clone().into_os_string();
        os.push(format!(".{}", n));
        PathBuf::from(os)
    }

    /// 清理超龄旧代 + 超过 MAX_ROTATIONS 的代；返回仍存活的代号
    fn prune(&self) -> Vec<u32> {
        let mut alive = Vec::new();
        for n in (1..=MAX_ROTATIONS).rev() {
            let p = self.rotated_path(n);
            let keep = std::fs::metadata(&p)
                .ok()
                .and_then(|m| m.modified().ok())
                .map(|t| match t.elapsed() {
                    Ok(d) => d.as_secs() <= RETAIN_DAYS * 86400,
                    // 时钟回拨导致 mtime 晚于当前时间：视为刚写入的新日志，绝不误删
                    Err(_) => true,
                })
                .unwrap_or(false);
            if keep {
                alive.push(n);
            } else {
                let _ = std::fs::remove_file(&p);
            }
        }
        alive
    }

    /// 轮转：先关闭已持有句柄再后移各代（guard_rs.log -> .1 -> .2 -> .3），避免 Windows 共享锁失败。
    fn rotate_locked(&self, inner: &mut EventLogInner) {
        inner.file = None;
        inner.written_bytes = 0;
        let _ = self.prune();
        // 从最老一代往前移，避免覆盖：.3←.2←.1←main
        for n in (2..=MAX_ROTATIONS).rev() {
            let src = self.rotated_path(n - 1);
            let dst = self.rotated_path(n);
            if src.exists() {
                let _ = std::fs::remove_file(&dst); // Windows rename 不覆盖目标
                let _ = std::fs::rename(&src, &dst);
            }
        }
        let first = self.rotated_path(1);
        let _ = std::fs::remove_file(&first);
        let _ = std::fs::rename(&self.path, &first);
    }

    #[cfg(test)]
    fn rotate(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.rotate_locked(&mut inner);
    }

    pub fn write(&self, kind: &str, detail: &str) {
        let max_bytes = self.max_bytes.load(Ordering::Relaxed);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let mut buf = Vec::with_capacity(64 + kind.len() + detail.len());
        if serde_json::to_writer(&mut buf, &LogEntry { ts, kind, detail }).is_err() {
            return;
        }
        buf.push(b'\n');

        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if inner.file.is_none() {
            if let Ok(m) = std::fs::metadata(&self.path) {
                inner.written_bytes = m.len();
            }
        }
        if inner.written_bytes > max_bytes {
            self.rotate_locked(&mut inner);
        }
        if inner.file.is_none() {
            inner.file = OpenOptions::new().create(true).append(true).open(&self.path).ok();
            inner.written_bytes = inner
                .file
                .as_ref()
                .and_then(|f| f.metadata().ok())
                .map(|m| m.len())
                .unwrap_or(0);
        }
        if let Some(f) = inner.file.as_mut() {
            if f.write_all(&buf).is_ok() {
                inner.written_bytes = inner.written_bytes.saturating_add(buf.len() as u64);
            } else {
                // 写失败可能是外部移走/删掉文件：重置句柄下次重开
                inner.file = None;
                inner.written_bytes = 0;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_jsonl() {
        let dir = std::env::temp_dir().join("wbox-rs-test");
        std::fs::create_dir_all(&dir).unwrap();
        let log = EventLog::new(&dir);
        log.write("test", "hello");
        let text = std::fs::read_to_string(dir.join("guard_rs.log")).unwrap();
        let last = text.lines().last().unwrap();
        let v: serde_json::Value = serde_json::from_str(last).unwrap();
        assert_eq!(v["kind"], "test");
        assert_eq!(v["detail"], "hello");
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wbox-rs-logtest-{}", tag));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rotate_advances_generations_even_when_first_exists() {
        // 回归 v0.7.11 的真实缺陷：.1 存在且未超龄时旧实现永久停摆
        let d = tmpdir("gen");
        let log = EventLog::new(&d);
        let main = d.join("guard_rs.log");
        std::fs::write(&main, "MAIN").unwrap();
        std::fs::write(d.join("guard_rs.log.1"), "GEN1").unwrap();
        log.rotate();
        assert_eq!(std::fs::read_to_string(d.join("guard_rs.log.1")).unwrap(), "MAIN");
        assert_eq!(std::fs::read_to_string(d.join("guard_rs.log.2")).unwrap(), "GEN1");
        assert!(!main.exists(), "主日志应已移走");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotate_drops_oldest_generation() {
        let d = tmpdir("drop");
        let log = EventLog::new(&d);
        let main = d.join("guard_rs.log");
        std::fs::write(&main, "MAIN").unwrap();
        for n in 1..=MAX_ROTATIONS {
            std::fs::write(log.rotated_path(n), format!("GEN{}", n)).unwrap();
        }
        log.rotate();
        assert_eq!(std::fs::read_to_string(d.join("guard_rs.log.1")).unwrap(), "MAIN");
        assert_eq!(std::fs::read_to_string(d.join("guard_rs.log.2")).unwrap(), "GEN1");
        assert_eq!(std::fs::read_to_string(d.join("guard_rs.log.3")).unwrap(), "GEN2");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rotated_path_appends_generation_to_full_filename() {
        let d = tmpdir("path");
        let log = EventLog::new(&d);
        // 必须生成 guard_rs.log.1 而非 guard_rs.1.log（with_extension 的经典坑）
        assert_eq!(log.rotated_path(1), d.join("guard_rs.log.1"));
        assert_eq!(log.rotated_path(3), d.join("guard_rs.log.3"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn write_triggers_rotation_when_over_threshold() {
        let d = tmpdir("thresh");
        let log = EventLog {
            path: d.join("guard_rs.log"),
            max_bytes: Arc::new(AtomicU64::new(16)),
            inner: Arc::new(Mutex::new(EventLogInner {
                file: None,
                written_bytes: 0,
            })),
        };
        std::fs::write(&log.path, "x".repeat(100)).unwrap();
        log.write("after", "rotate");
        assert!(log.rotated_path(1).exists(), "超阈值应产生 .1");
        let text = std::fs::read_to_string(&log.path).unwrap();
        assert_eq!(text.lines().count(), 1, "轮转后主日志只含新写的一行");
        assert!(text.contains("\"kind\":\"after\""));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn log_limit_reads_bounded_values() {
        for (tag, raw, want) in [
            ("min1", r#"{"log_max_kb":1}"#, 64),
            ("min64", r#"{"log_max_kb":64}"#, 64),
            ("def", r#"{"log_max_kb":512}"#, 512),
            ("max", r#"{"log_max_kb":8192}"#, 8192),
            ("over", r#"{"log_max_kb":900000}"#, 8192),
            ("absent", r#"{}"#, 512),
        ] {
            let d = tmpdir(tag);
            let p = d.join("config.json");
            std::fs::write(&p, raw).unwrap();
            assert_eq!(log_max_kb_from_file(&p), Some(want), "tag={tag}");
        }
    }

    #[test]
    fn configured_64k_rotates_at_64k_threshold() {
        let d = tmpdir("config64");
        let cfg = d.join("config.json");
        std::fs::write(&cfg, r#"{"log_max_kb":64}"#).unwrap();
        let log = EventLog::new(&d);
        assert_eq!(log.max_bytes(), 64 * 1024);
        std::fs::write(&log.path, "x".repeat(64 * 1024 + 1)).unwrap();
        log.write("after", "rotate64");
        assert!(log.rotated_path(1).exists(), "64KB 上限应触发轮转");
        let text = std::fs::read_to_string(&log.path).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains("rotate64"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn hot_reload_changes_limit_for_existing_clones() {
        let d = tmpdir("hotlimit");
        let cfg = d.join("config.json");
        std::fs::write(&cfg, r#"{"log_max_kb":512}"#).unwrap();
        let log = EventLog::new(&d);
        let clone = log.clone();
        assert_eq!(log.max_bytes(), 512 * 1024);
        std::fs::write(&cfg, r#"{"log_max_kb":64}"#).unwrap();
        assert_eq!(log.reload_limit(&cfg), Some(64 * 1024));
        assert_eq!(clone.max_bytes(), 64 * 1024, "克隆实例必须共享新上限");
        std::fs::write(&cfg, r#"{"log_max_kb":8192}"#).unwrap();
        assert_eq!(log.reload_limit(&cfg), Some(8192 * 1024));
        assert_eq!(clone.max_bytes(), 8192 * 1024);
        std::fs::write(&cfg, r#"{"log_max_kb":512}"#).unwrap();
        assert_eq!(log.reload_limit(&cfg), Some(512 * 1024), "改回 512 应恢复默认上限");
        assert_eq!(clone.max_bytes(), 512 * 1024);
    }

    #[test]
    fn concurrent_writes_produce_valid_jsonl_lines() {
        let d = tmpdir("conc");
        let log = EventLog {
            path: d.join("guard_rs.log"),
            max_bytes: Arc::new(AtomicU64::new(1024)),
            inner: Arc::new(Mutex::new(EventLogInner {
                file: None,
                written_bytes: 0,
            })),
        };
        std::thread::scope(|s| {
            for tid in 0..8 {
                let lg = log.clone();
                s.spawn(move || {
                    for i in 0..40 {
                        lg.write("conc", &format!("t={tid} i={i} detail=并发压力测试行"));
                    }
                });
            }
        });
        let mut total = 0usize;
        for name in ["guard_rs.log", "guard_rs.log.1", "guard_rs.log.2", "guard_rs.log.3"] {
            let p = d.join(name);
            if let Ok(txt) = std::fs::read_to_string(&p) {
                for line in txt.lines() {
                    let v: serde_json::Value = serde_json::from_str(line)
                        .unwrap_or_else(|e| panic!("{} 非法 JSONL 行 {:?}: {}", name, line, e));
                    assert_eq!(v["kind"], "conc");
                    total += 1;
                }
            }
        }
        assert!(total > 0);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn prune_keeps_future_mtime_on_clock_rollback() {
        let d = tmpdir("future");
        let log = EventLog::new(&d);
        let rot = log.rotated_path(1);
        std::fs::write(&rot, "future-log").unwrap();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let f = std::fs::OpenOptions::new().write(true).open(&rot).unwrap();
        f.set_modified(future).unwrap();
        drop(f);
        let alive = log.prune();
        assert!(alive.contains(&1) && rot.exists(), "时钟回拨时未来 mtime 的日志绝不能误删");
        let _ = std::fs::remove_dir_all(&d);
    }
}
