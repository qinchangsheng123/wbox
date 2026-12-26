// 低层进程能力：启动 / 关窗口 / 终止 / 身份（pid + 创建时刻双确认，对齐 WBOX v2.0.0 所有权语义）

use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, FILETIME, HWND, LPARAM};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
    TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    CreateProcessW, GetProcessTimes, OpenProcess, QueryFullProcessImageNameW,
    TerminateProcess, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    STARTUPINFOW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextLengthW, GetWindowTextW,
    GetWindowThreadProcessId, IsWindowVisible, PostMessageW, WNDENUMPROC, WM_CLOSE,
};

/// 启动 exe（工作目录 = exe 所在目录；args 追加到命令行），返回 pid
pub fn launch(path: &str, args: &str) -> Result<u32, String> {
    // 命令行 = "path" args（路径带空格必须加引号，对齐 CreateProcessW 解析规则）
    let mut cmdline = format!("\"{}\"", path);
    if !args.trim().is_empty() {
        cmdline.push(' ');
        cmdline.push_str(args.trim());
    }
    let mut wcmd: Vec<u16> = cmdline.encode_utf16().chain([0]).collect();
    // 工作目录 = exe 所在目录（对齐生产 Popen cwd=dirname；不少程序按 cwd 找资源）
    let dir = std::path::Path::new(path)
        .parent()
        .and_then(|p| p.to_str())
        .map(|s| s.encode_utf16().chain([0]).collect::<Vec<u16>>());
    let mut si = STARTUPINFOW::default();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut pi = PROCESS_INFORMATION::default();
    unsafe {
        CreateProcessW(
            PCWSTR::null(),
            Some(PWSTR::from_raw(wcmd.as_mut_ptr())),
            None,
            None,
            false,
            PROCESS_CREATION_FLAGS(0),
            None,
            dir.as_ref()
                .map(|d| PCWSTR::from_raw(d.as_ptr()))
                .unwrap_or(PCWSTR::null()),
            &si,
            &mut pi,
        )
        .map_err(|e| format!("CreateProcessW: {}", e))?;
        let pid = pi.dwProcessId;
        let _ = CloseHandle(pi.hProcess);
        let _ = CloseHandle(pi.hThread);
        Ok(pid)
    }
}

/// 进程创建时刻（epoch 秒）；失败返回 None
pub fn created_sec(pid: u32) -> Option<u64> {
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut create = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(h, &mut create, &mut exit, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return None;
        }
        let ft = ((create.dwHighDateTime as u64) << 32) | create.dwLowDateTime as u64;
        Some((ft / 10_000_000).saturating_sub(11_644_473_600))
    }
}

/// 给某 pid 的全部窗口发 WM_CLOSE，返回发送数
pub fn close_windows_of_pid(pid: u32) -> usize {
    close_windows_of_pids(&[pid])
}

/// 单次 EnumWindows 批量给一组 pid 的窗口发 WM_CLOSE，避免家族清理多次全桌枚举
pub fn close_windows_of_pids(pids: &[u32]) -> usize {
    if pids.is_empty() {
        return 0;
    }
    let mut hwnds: Vec<HWND> = Vec::new();
    unsafe {
        let cb: WNDENUMPROC = Some(enum_cb);
        let _ = EnumWindows(cb, LPARAM(&mut hwnds as *mut Vec<HWND> as isize));
    }
    let mut n = 0usize;
    for hwnd in hwnds {
        let mut wpid = 0u32;
        unsafe {
            GetWindowThreadProcessId(hwnd, Some(&mut wpid));
            if pids.contains(&wpid)
                && PostMessageW(Some(hwnd), WM_CLOSE as u32, windows::Win32::Foundation::WPARAM(0), LPARAM(0)).is_ok()
            {
                n += 1;
            }
        }
    }
    n
}

unsafe extern "system" fn enum_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let list = &mut *(lparam.0 as *mut Vec<HWND>);
    list.push(hwnd);
    windows::core::BOOL(1)
}

/// 强制结束进程；返回是否成功发出
pub fn terminate(pid: u32) -> bool {
    unsafe {
        if let Ok(h) = OpenProcess(PROCESS_TERMINATE, false, pid) {
            let r = TerminateProcess(h, 1).is_ok();
            let _ = CloseHandle(h);
            r
        } else {
            false
        }
    }
}

/// 进程完整路径；取不到返回空串（对齐 popup_guard.process_path）
pub fn process_path(pid: u32) -> String {
    unsafe {
        let h = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
            Ok(h) => h,
            Err(_) => return String::new(),
        };
        let mut buf = [0u16; 1024];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_FORMAT(0),
            PWSTR::from_raw(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if ok {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

/// [(pid, exe 文件名小写, 父 pid)]，按系统进程表顺序（对齐 popup_guard.enum_procs）
pub fn proc_rows_ppid() -> Vec<(u32, String, u32)> {
    unsafe {
        let snap = match CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) {
            Ok(h) => h,
            Err(_) => return Vec::new(),
        };
        let mut rows = Vec::new();
        let mut e = PROCESSENTRY32W::default();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        if Process32FirstW(snap, &mut e).is_ok() {
            loop {
                let len = e.szExeFile.iter().position(|&c| c == 0).unwrap_or(e.szExeFile.len());
                let exe = String::from_utf16_lossy(&e.szExeFile[..len]).to_lowercase();
                rows.push((e.th32ProcessID, exe, e.th32ParentProcessID));
                if Process32NextW(snap, &mut e).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snap);
        rows
    }
}

/// 顶层窗口信息：[(hwnd, pid, 类名小写, 标题)]（对齐 popup_guard.enum_windows）
pub struct WindowInfo {
    pub hwnd: isize,
    pub pid: u32,
    pub class: String,
    pub title: String,
}

pub fn enum_windows_info(include_untitled: bool) -> Vec<WindowInfo> {
    let mut out: Vec<WindowInfo> = Vec::new();
    unsafe {
        let cb: WNDENUMPROC = Some(enum_info_cb);
        let lp = LPARAM(&mut out as *mut Vec<WindowInfo> as isize);
        let _ = EnumWindows(cb, lp);
    }
    if !include_untitled {
        out.retain(|w| !w.title.is_empty());
    }
    out
}

unsafe extern "system" fn enum_info_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let out = &mut *(lparam.0 as *mut Vec<WindowInfo>);
    if !IsWindowVisible(hwnd).as_bool() {
        return windows::core::BOOL(1);
    }
    let n = GetWindowTextLengthW(hwnd);
    let title = if n > 0 {
        let mut buf = [0u16; 512];
        let got = GetWindowTextW(hwnd, &mut buf);
        String::from_utf16_lossy(&buf[..got.max(0) as usize])
    } else {
        String::new()
    };
    let mut cls_buf = [0u16; 256];
    let cn = GetClassNameW(hwnd, &mut cls_buf);
    let class = String::from_utf16_lossy(&cls_buf[..cn.max(0) as usize]).to_lowercase();
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    out.push(WindowInfo {
        hwnd: hwnd.0 as isize,
        pid,
        class,
        title,
    });
    windows::core::BOOL(1)
}

/// 给单个窗口发 WM_CLOSE；返回是否成功
pub fn close_hwnd(hwnd: isize) -> bool {
    let h = HWND(hwnd as *mut core::ffi::c_void);
    unsafe {
        PostMessageW(Some(h), WM_CLOSE as u32, windows::Win32::Foundation::WPARAM(0), LPARAM(0))
            .is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn created_sec_of_self_is_recent() {
        let pid = std::process::id();
        let c = created_sec(pid).expect("自身进程应可查询");
        // 创建时刻应在 2020-01-01 之后（1593264000）且不晚于现在+60
        assert!(c > 1_593_264_000, "created={} 应为 epoch 秒", c);
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as u64;
        assert!(c <= now + 60);
    }
}
