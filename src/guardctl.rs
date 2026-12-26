// 守护控制：开机自启 / 启停 / 诊断包（对齐生产 panel_state 语义）
// 默认使用安装器创建的正式计划任务 WBOX-RS；仅当 WBOX-RS 不存在而旧测试任务 WBOX-RS-TEST 存在时兼容回退。

pub const GUARD_TASK: &str = "WBOX-RS";
pub const LEGACY_TEST_TASK: &str = "WBOX-RS-TEST";

fn pick_guard_task(has_prod: bool, has_test: bool) -> &'static str {
    if has_prod {
        GUARD_TASK
    } else if has_test {
        LEGACY_TEST_TASK
    } else {
        GUARD_TASK
    }
}

/// 运行期解析实际守护计划任务名（优先 WBOX-RS，兼容旧测试环境 WBOX-RS-TEST）。
pub fn resolve_guard_task() -> &'static str {
    let has_prod = matches!(query_task_state_com(GUARD_TASK), Ok((true, _)));
    if has_prod {
        return GUARD_TASK;
    }
    let has_test = matches!(query_task_state_com(LEGACY_TEST_TASK), Ok((true, _)));
    pick_guard_task(has_prod, has_test)
}

/// 用 PowerShell 跑一句脚本，返回 (rc, stdout+stderr)。GUI 侧只关心成功与否。
fn ps_run(script: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
    // GUI 是 windows 子系统且管理员运行，不加 CREATE_NO_WINDOW 每次调用都会弹管理员控制台
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    let text = String::from_utf8_lossy(&out.stdout).to_string()
        + String::from_utf8_lossy(&out.stderr).as_ref();
    if out.status.success() {
        Ok(text)
    } else {
        Err(if text.trim().is_empty() {
            "PowerShell 执行失败".to_string()
        } else {
            text.trim().to_string()
        })
    }
}

/// C31：原生 COM 直连 TaskScheduler 查询任务存在性与开机自启状态（<2ms，零 powershell.exe 子进程）。
/// 返回 Ok((exists, autostart_enabled))；仅 COM 异常时返回 Err 供调用方回退 PowerShell。
fn query_task_state_com(name: &str) -> Result<(bool, bool), String> {
    use windows::core::{BSTR, HRESULT};
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
    use windows::Win32::System::Variant::VARIANT;

    const HR_FILE_NOT_FOUND: i32 = 0x8007_0002u32 as i32;
    const HR_PATH_NOT_FOUND: i32 = 0x8007_0003u32 as i32;

    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let owns_apartment = init.is_ok();
        let result: windows::core::Result<(bool, bool)> = (|| {
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            svc.Connect(&empty, &empty, &empty, &empty)?;
            let folder = svc.GetFolder(&BSTR::from("\\"))?;
            let task = match folder.GetTask(&BSTR::from(name)) {
                Ok(t) => t,
                Err(e) if e.code().0 == HR_FILE_NOT_FOUND || e.code().0 == HR_PATH_NOT_FOUND => {
                    return Ok((false, false));
                }
                Err(e) => return Err(e),
            };
            let def = task.Definition()?;
            let triggers = def.Triggers()?;
            let mut count: i32 = 0;
            triggers.Count(&mut count)?;
            let mut enabled = false;
            for i in 1..=count {
                if let Ok(trig) = triggers.get_Item(i) {
                    let mut en = windows::Win32::Foundation::VARIANT_BOOL(0);
                    if trig.Enabled(&mut en).is_ok() && en.0 != 0 {
                        enabled = true;
                        break;
                    }
                }
            }
            Ok((true, enabled))
        })();
        if owns_apartment {
            CoUninitialize();
        }
        result.map_err(|e| {
            let hr: HRESULT = e.code();
            format!("HRESULT 0x{:08X} ({})", hr.0 as u32, e)
        })
    }
}

/// 一次查询同时返回 (计划任务是否存在, 开机自启触发器是否启用)。
/// 优先原生 COM（<2ms、无 PowerShell CLR 冷启动争抢）；仅 COM 异常时回退 PowerShell。
pub fn query_task_state() -> Result<(bool, bool), String> {
    let task = resolve_guard_task();
    match query_task_state_com(task) {
        Ok(v) => Ok(v),
        Err(_) => {
            let exists = task_exists_ps(task)?;
            let auto = if exists { autostart_state_ps(task)? } else { false };
            Ok((exists, auto))
        }
    }
}

fn task_exists_ps(task: &str) -> Result<bool, String> {
    ps_run(&format!(
        "$t = Get-ScheduledTask -TaskName '{}' -ErrorAction SilentlyContinue; $null -ne $t",
        task
    ))
    .map(|s| s.trim().eq_ignore_ascii_case("true"))
}

fn autostart_state_ps(task: &str) -> Result<bool, String> {
    // @() 强制数组：PS 5.1 里单个 CimInstance 的 .Count 为空，会让单触发器任务恒判 false
    let script = format!(
        "$t = Get-ScheduledTask -TaskName '{}' -ErrorAction SilentlyContinue; \
         if ($t) {{ (@($t.Triggers | Where-Object {{ $_.Enabled }})).Count -gt 0 }} else {{ $false }}",
        task
    );
    ps_run(&script).map(|s| s.trim().eq_ignore_ascii_case("true"))
}

/// 计划任务是否存在（设置页自启失效提示用）。Err = 查询失败（调用方重试）
#[allow(dead_code)]
pub fn task_exists() -> Result<bool, String> {
    let task = resolve_guard_task();
    match query_task_state_com(task) {
        Ok((exists, _)) => Ok(exists),
        Err(_) => task_exists_ps(task),
    }
}

/// 开机自启是否生效：计划任务存在且触发器 enabled。Err = 查询失败（调用方重试，不缓存假值）
#[allow(dead_code)]
pub fn autostart_state() -> Result<bool, String> {
    let task = resolve_guard_task();
    match query_task_state_com(task) {
        Ok((_, enabled)) => Ok(enabled),
        Err(_) => autostart_state_ps(task),
    }
}

/// COM 直连 TaskScheduler 开关触发器（<2ms，免 powershell.exe 冷启动）；失败回退 PowerShell
fn set_autostart_com(name: &str, on: bool) -> Result<(), String> {
    use windows::core::{BSTR, HRESULT};
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
        COINIT_MULTITHREADED,
    };
    use windows::Win32::System::TaskScheduler::{
        ITaskService, TaskScheduler, TASK_LOGON_TYPE, TASK_UPDATE,
    };
    use windows::Win32::System::Variant::VARIANT;

    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let owns_apartment = init.is_ok();
        let result: windows::core::Result<()> = (|| {
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            svc.Connect(&empty, &empty, &empty, &empty)?;
            let folder = svc.GetFolder(&BSTR::from("\\"))?;
            let task = folder.GetTask(&BSTR::from(name))?;
            let def = task.Definition()?;
            let triggers = def.Triggers()?;
            let mut count: i32 = 0;
            triggers.Count(&mut count)?;
            let vbool = VARIANT_BOOL::from(on);
            for i in 1..=count {
                if let Ok(trig) = triggers.get_Item(i) {
                    trig.SetEnabled(vbool)?;
                }
            }
            let mut logon = TASK_LOGON_TYPE::default();
            def.Principal()?.LogonType(&mut logon)?;
            folder.RegisterTaskDefinition(
                &BSTR::from(name),
                &def,
                TASK_UPDATE.0,
                &empty,
                &empty,
                logon,
                &empty,
            )?;
            Ok(())
        })();
        if owns_apartment {
            CoUninitialize();
        }
        result.map_err(|e| {
            let hr: HRESULT = e.code();
            format!("HRESULT 0x{:08X} ({})", hr.0 as u32, e)
        })
    }
}

/// 开/关开机自启：只切触发器（不删任务，保证手动启动仍可用）。优先 COM，失败回退 PowerShell
pub fn set_autostart(on: bool) -> Result<(), String> {
    let task = resolve_guard_task();
    if set_autostart_com(task, on).is_ok() {
        return Ok(());
    }
    let flag = if on { "$true" } else { "$false" };
    let script = format!(
        "$t = Get-ScheduledTask -TaskName '{}'; \
         if ($t) {{ \
            $t.Triggers | ForEach-Object {{ $_.Enabled = {} }}; \
            Set-ScheduledTask -TaskName '{}' -Trigger $t.Triggers | Out-Null \
         }} else {{ throw '计划任务 {} 不存在' }}",
        task, flag, task, task
    );
    ps_run(&script).map(|_| ())
}

/// v0.9.3 灰度：COM 直连 TaskScheduler 启动任务，拿 HRESULT 精确判错。
/// GUI 线程可能已初始化 STA，此时 CoInitializeEx(MTA) 返回 RPC_E_CHANGED_MODE，
/// 但 COM 仍可用，所以不把 init 失败当致命，只在 init 成功时配对 CoUninitialize。
fn start_task_com(name: &str) -> Result<String, String> {
    use windows::core::{BSTR, HRESULT};
    use windows::Win32::Foundation::VARIANT_BOOL;
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::TaskScheduler::{ITaskService, TaskScheduler};
    use windows::Win32::System::Variant::VARIANT;

    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let owns_apartment = init.is_ok();
        let result: windows::core::Result<String> = (|| {
            // TaskScheduler 2.0 注册为 InprocServer32（taskschd.dll），不是 LocalServer32。
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            svc.Connect(&empty, &empty, &empty, &empty)?;
            let folder = svc.GetFolder(&BSTR::from("\\"))?;
            let task = folder.GetTask(&BSTR::from(name))?;
            let note = if task.Enabled()?.0 == 0 {
                task.SetEnabled(VARIANT_BOOL::from(true))?;
                "任务原先被禁用，已启用后启动".to_string()
            } else {
                String::new()
            };
            let _running = task.Run(&empty)?;
            Ok(note)
        })();
        if owns_apartment {
            CoUninitialize();
        }
        result.map_err(|e| {
            let hr: HRESULT = e.code();
            format!("HRESULT 0x{:08X} ({})", hr.0 as u32, e)
        })
    }
}

/// 立刻启动守护（计划任务）；任务被禁用时先启用再启动。
/// 优先 COM，失败回退 PowerShell；目标任务由 resolve_guard_task() 动态解析（优先 WBOX-RS）。
pub fn start_guard() -> Result<String, String> {
    let task = resolve_guard_task();
    match start_task_com(task) {
        Ok(note) => Ok(note),
        Err(com_err) => start_guard_ps(task).map_err(|ps_err| {
            format!("启动任务 {} 失败：COM({})；PS({})", task, com_err, ps_err)
        }),
    }
}

/// PowerShell 兜底
fn start_guard_ps(task: &str) -> Result<String, String> {
    match ps_run(&format!("Start-ScheduledTask -TaskName '{}'", task)) {
        Ok(_) => Ok(String::new()),
        Err(e) => {
            // SCHED_E_TASK_DISABLED (0x80041326)：先启用任务再启动
            if e.contains("0x80041326") || e.to_lowercase().contains("disabled") {
                let script = format!(
                    "Enable-ScheduledTask -TaskName '{}' | Out-Null; \
                     Start-ScheduledTask -TaskName '{}'",
                    task, task
                );
                ps_run(&script)?;
                Ok("任务原先被禁用，已启用后启动".to_string())
            } else {
                Err(e)
            }
        }
    }
}

/// 停止守护：Stop-ScheduledTask（实验版守护可被托盘退出，这里双保险）
/// 停止守护（对齐生产 panel：只写 stop.flag，守护循环看到后优雅退出——
/// 插件 on_exit 有机会还原 ACE / 关模型；守护退出后任务自然回到 Ready）。
/// Stop-ScheduledTask 是硬杀，会跳过退出钩子，只做兜底不默认用。
pub fn stop_guard(base: &std::path::Path) -> Result<(), String> {
    let path = base.join("stop.flag");
    std::fs::write(&path, "stop")
        .map_err(|e| format!("写停止标记失败（{}）：{}", path.display(), e))?;
    Ok(())
}

/// 生成诊断包（仅宿主固定运行态文件；插件私有状态文件清单由调用方传入）。
#[allow(dead_code)]
pub fn bundle_diag(base: &std::path::Path) -> Result<String, String> {
    bundle_diag_with(base, &[])
}

/// 生成诊断包：meta.json + 宿主运行态/日志 + 调用方传入的插件私有 data 文件清单。
pub fn bundle_diag_with(
    base: &std::path::Path,
    plugin_data_files: &[&str],
) -> Result<String, String> {
    let stamp = local_stamp();
    let out = base.join(format!("wbox-rs-diag-{}.zip", stamp));
    let tmp = base.join(format!("wbox-rs-diag-{}.zip.tmp", stamp));
    let meta = format!(
        "{{\"app\":\"WBOX-rs\",\"version\":\"{}\",\"created\":\"{}\",\"task\":\"{}\"}}",
        env!("CARGO_PKG_VERSION"),
        stamp,
        resolve_guard_task()
    );
    let mut files: Vec<(String, Vec<u8>)> = vec![("meta.json".into(), meta.into_bytes())];
    // 主日志 + 轮转代（v0.7.12：日志改成多代轮转后，历史在 .1/.2/.3 里，诊断包要一起收）
    for name in [
        "config.json", "config_issues.json", "plugins_state.json", "events.jsonl",
        "guard_rs.log", "guard_rs.log.1", "guard_rs.log.2", "guard_rs.log.3",
    ] {
        if let Ok(data) = std::fs::read(base.join(name)) {
            files.push((name.to_string(), data));
        }
    }
    // 守护固定运行态文件在 data\ 子目录；插件私有状态文件名由调用方参数化传入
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
    // C19：崩溃日志随诊断包一起带走（文件名带时间戳，可能出现多份）。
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

fn local_stamp() -> String {
    unsafe {
        let st = windows::Win32::System::SystemInformation::GetLocalTime();
        format!(
            "{:04}{:02}{:02}-{:02}{:02}{:02}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 真机灰度：COM 路径必须能把 WBOX-RS-TEST 拉到 Running。
    /// 依赖本机计划任务存在（项目约定），不联网、不改任务定义。
    ///
    /// P21/C1：默认跳过，避免每次 `cargo test --workspace` 真拉起
    /// WBOX-RS-TEST 撞观察窗/污染证据。显式设 `WBOX_ALLOW_LIVE_TASK_TEST=1`
    /// 才执行真机 COM 启动；门控开启时本用例仍按原断言通过。
    #[test]
    fn guard_task_constant_is_wbox_rs() {
        assert_eq!(GUARD_TASK, "WBOX-RS");
        assert_eq!(LEGACY_TEST_TASK, "WBOX-RS-TEST");
    }

    #[test]
    fn pick_guard_task_prefers_wbox_rs_over_legacy_test() {
        assert_eq!(pick_guard_task(true, true), "WBOX-RS");
        assert_eq!(pick_guard_task(true, false), "WBOX-RS");
        assert_eq!(pick_guard_task(false, true), "WBOX-RS-TEST");
        assert_eq!(pick_guard_task(false, false), "WBOX-RS");
    }

    #[test]
    fn com_start_task_live() {
        let allow = std::env::var("WBOX_ALLOW_LIVE_TASK_TEST")
            .map(|v| v == "1")
            .unwrap_or(false);
        if !allow {
            eprintln!("SKIP com_start_task_live: set WBOX_ALLOW_LIVE_TASK_TEST=1 to run the live COM start");
            return;
        }
        let r = start_task_com(resolve_guard_task());
        assert!(r.is_ok(), "COM 启动路径失败: {:?}", r);
    }

    #[test]
    fn com_query_missing_task_returns_false_fast() {
        let t0 = std::time::Instant::now();
        let res = query_task_state_com("__WBOX_NONEXISTENT_TASK_TEST_999__");
        let elapsed = t0.elapsed();
        assert_eq!(res, Ok((false, false)));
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
        let path = bundle_diag_with(&dir, &["plugin_a.json", "plugin_b.json"]).unwrap();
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
