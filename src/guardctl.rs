// 守护控制平台接口（P2-3/P2-2）：计划任务名与回退策略由宿主显式传入；
// COM / PowerShell 任务封装统一复用 crate::platform::task，不再与 installer 分叉。

use crate::platform::task;

/// 一次查询同时返回 (计划任务是否存在, 开机自启触发器是否启用)。
/// 优先原生 COM（<2ms、无 PowerShell CLR 冷启动争抢）；仅 COM 异常时回退 PowerShell。
pub fn query_task_state(task: &str) -> Result<(bool, bool), String> {
    match task::query_task(task) {
        Ok(Some(st)) => Ok((true, st.trigger_enabled)),
        Ok(None) => Ok((false, false)),
        Err(_) => {
            let exists = task::ps_task_exists(task)?;
            let auto = if exists { task::ps_autostart_state(task)? } else { false };
            Ok((exists, auto))
        }
    }
}

/// 计划任务是否存在（设置页自启失效提示用）。Err = 查询失败（调用方重试）
#[allow(dead_code)]
pub fn task_exists(task: &str) -> Result<bool, String> {
    match task::query_task(task) {
        Ok(Some(_)) => Ok(true),
        Ok(None) => Ok(false),
        Err(_) => task::ps_task_exists(task),
    }
}

/// 开机自启是否生效：计划任务存在且触发器 enabled。Err = 查询失败（调用方重试，不缓存假值）
#[allow(dead_code)]
pub fn autostart_state(task: &str) -> Result<bool, String> {
    match task::query_task(task) {
        Ok(Some(st)) => Ok(st.trigger_enabled),
        Ok(None) => Ok(false),
        Err(_) => task::ps_autostart_state(task),
    }
}

/// 开/关开机自启：只切触发器（不删任务，保证手动启动仍可用）。优先 COM，失败回退 PowerShell
pub fn set_autostart(task: &str, on: bool) -> Result<(), String> {
    if task::set_triggers_enabled(task, on).is_ok() {
        return Ok(());
    }
    task::ps_set_autostart(task, on)
}

/// 立刻启动指定计划任务；任务被禁用时先启用再启动。优先 COM，失败回退 PowerShell。
pub fn start_guard(task: &str) -> Result<String, String> {
    match task::start_task(task, true) {
        Ok(note) => Ok(note),
        Err(com_err) => task::ps_start_task(task).map_err(|ps_err| {
            format!("启动任务 {} 失败：COM({})；PS({})", task, com_err, ps_err)
        }),
    }
}

/// 停止守护：写 stop.flag，守护循环看到后优雅退出（插件 on_exit 有机会收尾）。
pub fn stop_guard(base: &std::path::Path) -> Result<(), String> {
    let path = base.join("stop.flag");
    std::fs::write(&path, "stop")
        .map_err(|e| format!("写停止标记失败（{}）：{}", path.display(), e))?;
    Ok(())
}

/// 生成诊断包：meta.json + 宿主运行态/日志 + 调用方传入的任务名与插件私有 data 文件清单。
pub fn bundle_diag_with(
    base: &std::path::Path,
    task_name: &str,
    plugin_data_files: &[&str],
) -> Result<String, String> {
    let stamp = crate::platform::local_stamp();
    let out = base.join(format!("wbox-rs-diag-{}.zip", stamp));
    let tmp = base.join(format!("wbox-rs-diag-{}.zip.tmp", stamp));
    let meta = format!(
        "{{\"app\":\"WBOX-rs\",\"version\":\"{}\",\"created\":\"{}\",\"task\":\"{}\"}}",
        env!("CARGO_PKG_VERSION"),
        stamp,
        task_name
    );
    let mut files: Vec<(String, Vec<u8>)> = vec![("meta.json".into(), meta.into_bytes())];
    for name in [
        "config.json", "config_issues.json", "plugins_state.json", "events.jsonl",
        "guard_rs.log", "guard_rs.log.1", "guard_rs.log.2", "guard_rs.log.3",
    ] {
        if let Ok(data) = std::fs::read(base.join(name)) {
            files.push((name.to_string(), data));
        }
    }
    let data_dir = base.join("data");
    let mut data_names: Vec<&str> = vec!["plugins_state.json", "config_issues.json"];
    for name in plugin_data_files {
        if !data_names.contains(name) {
            data_names.push(name);
        }
    }
    for name in data_names {
        if let Ok(data) = std::fs::read(data_dir.join(name)) {
            files.push((format!("data/{}", name), data));
        }
    }
    if let Ok(rd) = std::fs::read_dir(base) {
        let mut names: Vec<String> = rd
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("crash-") && n.ends_with(".log"))
            .collect();
        names.sort();
        for name in names {
            if let Ok(data) = std::fs::read(base.join(&name)) {
                files.push((name, data));
            }
        }
    }
    zip_deflated(&files, &tmp)?;
    std::fs::rename(&tmp, &out).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        e.to_string()
    })?;
    Ok(out.to_string_lossy().to_string())
}

fn zip_deflated(files: &[(String, Vec<u8>)], dst: &std::path::Path) -> Result<(), String> {
    use std::io::Write;
    let f = std::fs::File::create(dst).map_err(|e| e.to_string())?;
    let mut z = zip::ZipWriter::new(f);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, data) in files {
        z.start_file(name, opts).map_err(|e| e.to_string())?;
        z.write_all(data).map_err(|e| e.to_string())?;
    }
    z.finish().map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机灰度：COM 路径必须能把宿主解析出的旧测试任务拉到 Running。
    /// 依赖本机计划任务存在（项目约定），不联网、不改任务定义。
    ///
    /// P21/C1：默认跳过，避免每次 `cargo test --workspace` 真拉起
    /// 旧测试任务撞观察窗/污染证据。显式设 `WBOX_ALLOW_LIVE_TASK_TEST=1`
    /// 才执行真机 COM 启动；门控开启时本用例仍按原断言通过。
    #[test]
    fn com_start_task_live() {
        let allow = std::env::var("WBOX_ALLOW_LIVE_TASK_TEST")
            .map(|v| v == "1")
            .unwrap_or(false);
        if !allow {
            eprintln!("SKIP com_start_task_live: set WBOX_ALLOW_LIVE_TASK_TEST=1 to run the live COM start");
            return;
        }
        let r = task::start_task(crate::platform::state::resolve_guard_task(), true);
        assert!(r.is_ok(), "COM 启动路径失败: {:?}", r);
    }

    #[test]
    fn com_query_missing_task_returns_false_fast() {
        let t0 = std::time::Instant::now();
        let res = task::query_task("__WBOX_NONEXISTENT_TASK_TEST_999__");
        let elapsed = t0.elapsed();
        assert_eq!(res, Ok(None));
        assert!(elapsed < std::time::Duration::from_secs(1), "COM query too slow: {:?}", elapsed);
    }

    #[test]
    fn bundle_diag_collects_log_generations_and_crash_files() {
        let dir = std::env::temp_dir().join(format!("wbox-rs-diagtest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        for name in [
            "config.json", "config_issues.json", "plugins_state.json", "guard_rs.log",
            "guard_rs.log.1", "guard_rs.log.2", "guard_rs.log.3", "crash-20261215-000000-000.log",
        ] {
            std::fs::write(dir.join(name), format!("{}", name)).unwrap();
        }
        std::fs::create_dir_all(dir.join("data")).unwrap();
        for name in ["plugins_state.json", "config_issues.json", "plugin_a.json", "plugin_b.json"] {
            std::fs::write(dir.join("data").join(name), format!("data-{}", name)).unwrap();
        }
        let path =
            bundle_diag_with(&dir, "TEST-GUARD-TASK", &["plugin_a.json", "plugin_b.json"]).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let mut zip = zip::ZipArchive::new(file).unwrap();
        let names: Vec<String> = (0..zip.len())
            .map(|i| zip.by_index(i).unwrap().name().to_string())
            .collect();
        for required in [
            "meta.json", "config.json", "config_issues.json", "plugins_state.json",
            "data/plugins_state.json", "data/config_issues.json",
            "data/plugin_a.json", "data/plugin_b.json",
            "guard_rs.log", "guard_rs.log.1", "guard_rs.log.2", "guard_rs.log.3",
            "crash-20261215-000000-000.log",
        ] {
            assert!(names.iter().any(|n| n == required), "missing {required} in {names:?}");
        }
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
