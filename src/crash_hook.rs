// C19：崩溃钩子与 crash-<时间戳>.log 落盘（从 main.rs 拆出，P5）。

pub(crate) type CrashHook =
    std::sync::Arc<dyn Fn(&std::panic::PanicHookInfo<'_>) + Send + Sync + 'static>;

/// C19：写 crash-<本地时间戳>.log；返回旧 hook，测试可在 catch_unwind 后恢复。
pub(crate) fn install_crash_hook(dir: std::path::PathBuf) -> CrashHook {
    let previous: CrashHook = std::sync::Arc::from(std::panic::take_hook());
    let prev = std::sync::Arc::clone(&previous);
    std::panic::set_hook(Box::new(move |info| {
        write_crash_report(&dir, info);
        prev(info);
    }));
    previous
}

fn write_crash_report(dir: &std::path::Path, info: &std::panic::PanicHookInfo<'_>) {
    use std::fmt::Write as _;
    let (stamp, human) = crate::platform::local_time_strings();
    let payload = info.payload();
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "<non-string panic payload>".to_string());
    let location = info
        .location()
        .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
        .unwrap_or_else(|| "<unknown>".to_string());
    let thread = std::thread::current();
    let thread_name = thread.name().unwrap_or("<unnamed>").to_string();
    let backtrace = std::backtrace::Backtrace::force_capture();
    let mut text = String::new();
    let _ = writeln!(text, "time: {}", human);
    let _ = writeln!(text, "version: {}", env!("CARGO_PKG_VERSION"));
    let _ = writeln!(text, "thread: {} ({:?})", thread_name, thread.id());
    let _ = writeln!(text, "location: {}", location);
    let _ = writeln!(text, "message: {}", message);
    let _ = writeln!(text, "backtrace:\n{}", backtrace);
    let path = dir.join(format!("crash-{}.log", stamp));
    let _ = std::fs::write(path, text);
}


#[cfg(test)]
mod tests {
    use super::install_crash_hook;
    use std::sync::Mutex;

    static CRASH_HOOK_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn crash_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
        std::fs::read_dir(dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .map(|n| n.starts_with("crash-") && n.ends_with(".log"))
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
    #[test]
    fn panic_hook_writes_crash_report() {
        let _lock = CRASH_HOOK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wbox-c19-hook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let previous = install_crash_hook(dir.clone());
        let result = std::panic::catch_unwind(|| panic!("C19 crash hook test marker"));
        std::panic::set_hook(Box::new(move |info| previous(info)));
        assert!(result.is_err(), "catch_unwind 仍须捕获 panic，不被 hook 干扰");
        let found = crash_files(&dir).into_iter().any(|p| {
            std::fs::read_to_string(p)
                .map(|t| t.contains("C19 crash hook test marker"))
                .unwrap_or(false)
        });
        assert!(found, "panic hook 应写入 crash-*.log");
        let text = crash_files(&dir)
            .into_iter()
            .filter_map(|p| std::fs::read_to_string(p).ok())
            .find(|t| t.contains("C19 crash hook test marker"))
            .unwrap();
        assert!(text.contains("time:"), "{}", text);
        assert!(text.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))), "{}", text);
        assert!(text.contains("location:"), "{}", text);
        assert!(text.contains("message:"), "{}", text);
        assert!(text.contains("backtrace:"), "{}", text);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    #[should_panic(expected = "C19 should_panic final marker")]
    fn panic_hook_should_panic_generates_crash_file() {
        let _lock = CRASH_HOOK_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("wbox-c19-should-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let previous = install_crash_hook(dir.clone());
        let inner = std::panic::catch_unwind(|| panic!("C19 should_panic inner marker"));
        assert!(inner.is_err());
        let found = crash_files(&dir).into_iter().any(|p| {
            std::fs::read_to_string(p)
                .map(|t| t.contains("C19 should_panic inner marker"))
                .unwrap_or(false)
        });
        assert!(found, "should_panic 场景也必须落盘 crash-*.log");
        std::panic::set_hook(Box::new(move |info| previous(info)));
        panic!("C19 should_panic final marker");
    }
}
