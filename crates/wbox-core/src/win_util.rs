//! Shared Win32 path, timestamp, and atomic file helpers across wbox-core, host, and plugins.

use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Convert a UTF-8 string slice into a NUL-terminated UTF-16 buffer for Win32 `*W` APIs.
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// Current Unix timestamp in seconds.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Current Unix timestamp in seconds as `f64`.
pub fn now_secs_f64() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Acquire a mutex guard, recovering inner data if the mutex was poisoned.
pub fn lock_or<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Write bytes atomically to a unique temporary file in the target directory and rename into place.
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> Result<(), String> {
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "tmp".into());
    let tmp = path.with_file_name(format!(".{}.{}.{}.tmp", name, std::process::id(), seq));
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    let mut last_err = None;
    for attempt in 0..5 {
        match std::fs::rename(&tmp, path) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                if attempt < 4 {
                    std::thread::sleep(std::time::Duration::from_millis(15));
                }
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(last_err
        .map(|e| e.to_string())
        .unwrap_or_else(|| "atomic rename failed".into()))
}
