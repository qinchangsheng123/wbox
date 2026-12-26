//! 计划任务平台封装（P2-2）：统一守护控制与安装器共用的 TaskScheduler COM / PowerShell 实现，
//! 避免 guardctl 与 installer 两套分叉代码。本模块自包含，供主程序与 wbox_installer 共同编译。

#![allow(dead_code)]

use windows::core::{BSTR, HRESULT};
use windows::Win32::Foundation::VARIANT_BOOL;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::TaskScheduler::{
    IExecAction, ITaskService, TaskScheduler, TASK_ACTION_EXEC, TASK_CREATE_OR_UPDATE,
    TASK_INSTANCES_IGNORE_NEW, TASK_LOGON_INTERACTIVE_TOKEN,
    TASK_RUNLEVEL_HIGHEST, TASK_TRIGGER_LOGON, TASK_UPDATE,
};
use windows::Win32::System::Variant::VARIANT;

const HR_FILE_NOT_FOUND: u32 = 0x8007_0002;
const HR_PATH_NOT_FOUND: u32 = 0x8007_0003;
const HR_TASK_DISABLED: u32 = 0x8004_1326;

fn fmt_hresult(e: &windows::core::Error) -> String {
    let hr: HRESULT = e.code();
    format!("HRESULT 0x{:08X} ({})", hr.0 as u32, e)
}

fn com_mta<T>(
    f: impl FnOnce(&ITaskService) -> windows::core::Result<T>,
) -> windows::core::Result<T> {
    unsafe {
        let init = CoInitializeEx(None, COINIT_MULTITHREADED);
        let owns_apartment = init.is_ok();
        let result = (|| {
            let svc: ITaskService = CoCreateInstance(&TaskScheduler, None, CLSCTX_INPROC_SERVER)?;
            let empty = VARIANT::default();
            svc.Connect(&empty, &empty, &empty, &empty)?;
            f(&svc)
        })();
        if owns_apartment {
            CoUninitialize();
        }
        result
    }
}

/// 计划任务快照：状态码（0..4）、任务启用位、是否存在任一启用触发器。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskStatus {
    pub state: i32,
    pub enabled: bool,
    pub trigger_enabled: bool,
}

/// 只读查询计划任务；任务不存在返回 Ok(None)，其它 COM 错误返回 Err。
pub fn query_task(name: &str) -> Result<Option<TaskStatus>, String> {
    let res = com_mta(|svc| unsafe {
        let folder = svc.GetFolder(&BSTR::from("\\"))?;
        let task = match folder.GetTask(&BSTR::from(name)) {
            Ok(t) => t,
            Err(e) => {
                let code = e.code().0 as u32;
                if code == HR_FILE_NOT_FOUND || code == HR_PATH_NOT_FOUND {
                    return Ok(None);
                }
                return Err(e);
            }
        };
        let state = task.State()?.0;
        let enabled = task.Enabled()?.as_bool();
        let def = task.Definition()?;
        let triggers = def.Triggers()?;
        let mut count: i32 = 0;
        triggers.Count(&mut count)?;
        let mut trigger_enabled = false;
        for i in 1..=count {
            if let Ok(trig) = triggers.get_Item(i) {
                let mut en = VARIANT_BOOL(0);
                if trig.Enabled(&mut en).is_ok() && en.0 != 0 {
                    trigger_enabled = true;
                    break;
                }
            }
        }
        Ok(Some(TaskStatus {
            state,
            enabled,
            trigger_enabled,
        }))
    });
    res.map_err(|e| fmt_hresult(&e))
}

/// 启动任务。`allow_enable_disabled=false` 时对禁用任务 fail-closed 拒绝启动（安装器红线）；
/// `true` 时先启用任务再启动并返回说明（守护控制面板）。
pub fn start_task(name: &str, allow_enable_disabled: bool) -> Result<String, String> {
    let res = com_mta(|svc| unsafe {
        let empty = VARIANT::default();
        let folder = svc.GetFolder(&BSTR::from("\\"))?;
        let task = folder.GetTask(&BSTR::from(name))?;
        let mut note = String::new();
        if task.Enabled()?.0 == 0 {
            if allow_enable_disabled {
                task.SetEnabled(VARIANT_BOOL::from(true))?;
                note = "任务原先被禁用，已启用后启动".to_string();
            } else {
                return Err(windows::core::Error::from_hresult(HRESULT(
                    HR_TASK_DISABLED as i32,
                )));
            }
        }
        let _running = task.Run(&empty)?;
        Ok(note)
    });
    res.map_err(|e| {
        if e.code().0 as u32 == HR_TASK_DISABLED {
            if allow_enable_disabled {
                fmt_hresult(&e)
            } else {
                format!("任务 {} 处于 Disabled，安装器禁止擅自启用（§5 fail-closed）", name)
            }
        } else {
            fmt_hresult(&e)
        }
    })
}

/// 只切换计划任务触发器启用位（不删任务，手动启动仍可用）。
pub fn set_triggers_enabled(name: &str, on: bool) -> Result<(), String> {
    let res = com_mta(|svc| unsafe {
        let empty = VARIANT::default();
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
        folder.RegisterTaskDefinition(
            &BSTR::from(name),
            &def,
            TASK_UPDATE.0,
            &empty,
            &empty,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &empty,
        )?;
        Ok(())
    });
    res.map_err(|e| fmt_hresult(&e))
}

/// 创建/更新登录触发的计划任务（Highest，IgnoreNew）。
pub fn register_logon_task(
    name: &str,
    exe: &str,
    args: &str,
    cwd: &str,
    description: &str,
) -> Result<(), String> {
    let res = com_mta(|svc| unsafe {
        use windows::core::Interface;
        let empty = VARIANT::default();
        let folder = svc.GetFolder(&BSTR::from("\\"))?;
        let def = svc.NewTask(0)?;
        def.RegistrationInfo()?.SetDescription(&BSTR::from(description))?;
        let settings = def.Settings()?;
        settings.SetMultipleInstances(TASK_INSTANCES_IGNORE_NEW)?;
        settings.SetStartWhenAvailable(VARIANT_BOOL::from(true))?;
        settings.SetExecutionTimeLimit(&BSTR::from("PT26H"))?;
        let principal = def.Principal()?;
        principal.SetRunLevel(TASK_RUNLEVEL_HIGHEST)?;
        principal.SetLogonType(TASK_LOGON_INTERACTIVE_TOKEN)?;
        let triggers = def.Triggers()?;
        triggers.Create(TASK_TRIGGER_LOGON)?;
        let actions = def.Actions()?;
        let action = actions.Create(TASK_ACTION_EXEC)?;
        let exec: IExecAction = action.cast()?;
        exec.SetPath(&BSTR::from(exe))?;
        exec.SetArguments(&BSTR::from(args))?;
        exec.SetWorkingDirectory(&BSTR::from(cwd))?;
        folder.RegisterTaskDefinition(
            &BSTR::from(name),
            &def,
            TASK_CREATE_OR_UPDATE.0,
            &empty,
            &empty,
            TASK_LOGON_INTERACTIVE_TOKEN,
            &empty,
        )?;
        Ok(())
    });
    res.map_err(|e| fmt_hresult(&e))
}

/// 注销计划任务（COM DeleteTask）；任务不存在（0x80070002）视为已注销（幂等）。
pub fn unregister_task(name: &str) -> Result<(), String> {
    let res = com_mta(|svc| unsafe {
        let folder = svc.GetFolder(&BSTR::from("\\"))?;
        if let Err(e) = folder.GetTask(&BSTR::from(name)) {
            if e.code().0 as u32 == HR_FILE_NOT_FOUND {
                return Ok(());
            }
            return Err(e);
        }
        folder.DeleteTask(&BSTR::from(name), 0)?;
        Ok(())
    });
    res.map_err(|e| fmt_hresult(&e))
}

// ---------------- PowerShell 兜底（与 COM 共用同一套接口） ----------------

/// 用 PowerShell 跑一句脚本，返回 stdout+stderr；不加 CREATE_NO_WINDOW 会弹管理员控制台。
pub fn ps_run(script: &str) -> Result<String, String> {
    use std::os::windows::process::CommandExt;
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

pub fn ps_task_exists(task: &str) -> Result<bool, String> {
    ps_run(&format!(
        "$t = Get-ScheduledTask -TaskName '{}' -ErrorAction SilentlyContinue; $null -ne $t",
        task
    ))
    .map(|s| s.trim().eq_ignore_ascii_case("true"))
}

pub fn ps_autostart_state(task: &str) -> Result<bool, String> {
    let script = format!(
        "$t = Get-ScheduledTask -TaskName '{}' -ErrorAction SilentlyContinue; \
         if ($t) {{ (@($t.Triggers | Where-Object {{ $_.Enabled }})).Count -gt 0 }} else {{ $false }}",
        task
    );
    ps_run(&script).map(|s| s.trim().eq_ignore_ascii_case("true"))
}

pub fn ps_set_autostart(task: &str, on: bool) -> Result<(), String> {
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

/// PowerShell 启动任务；SCHED_E_TASK_DISABLED 时先启用再启动。
pub fn ps_start_task(task: &str) -> Result<String, String> {
    match ps_run(&format!("Start-ScheduledTask -TaskName '{}'", task)) {
        Ok(_) => Ok(String::new()),
        Err(e) => {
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
