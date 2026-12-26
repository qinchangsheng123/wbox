// 限速：SetPriorityClass(IDLE) + NtSetInformationProcess(IoPriority=0)
// 唯一来源语义对齐 WBOX ACE_THROTTLE_DEFAULTS；ntdll 动态加载避免静态链接差异

use windows::core::PCSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::LibraryLoader::{GetModuleHandleA, GetProcAddress};
use windows::Win32::System::Threading::{
    GetCurrentProcess, OpenProcess, SetPriorityClass, IDLE_PRIORITY_CLASS,
    NORMAL_PRIORITY_CLASS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
};

/// ProcessIoPriority 信息类 = 33；IO_PRIORITY_HINT::IoPriorityVeryLow = 0
const PROCESS_IO_PRIORITY: u32 = 33;

type NtSetInformationProcessFn =
    unsafe extern "system" fn(HANDLE, u32, *mut core::ffi::c_void, u32) -> i32;

fn nt_set_io_priority_fn() -> Option<NtSetInformationProcessFn> {
    unsafe {
        let h = GetModuleHandleA(PCSTR::from_raw(b"ntdll.dll\0".as_ptr())).ok()?;
        let p = GetProcAddress(h, PCSTR::from_raw(b"NtSetInformationProcess\0".as_ptr()))?;
        Some(core::mem::transmute(p))
    }
}

pub fn apply_idle_throttle() -> Result<(), String> {
    unsafe {
        SetPriorityClass(GetCurrentProcess(), IDLE_PRIORITY_CLASS)
            .map_err(|e| format!("SetPriorityClass: {}", e))?;
    }
    let f = nt_set_io_priority_fn().ok_or("NtSetInformationProcess 未找到")?;
    let mut prio: u32 = 0; // IoPriorityVeryLow
    let r = unsafe {
        f(
            GetCurrentProcess(),
            PROCESS_IO_PRIORITY,
            &mut prio as *mut u32 as *mut core::ffi::c_void,
            4,
        )
    };
    // R10/P-B1：NtSetInformationProcess 返回 NTSTATUS，0（STATUS_SUCCESS）为成功，非零为失败
    if r != 0 {
        Err(format!("NtSetInformationProcess 返回失败 (0x{:08X})", r as u32))
    } else {
        Ok(())
    }
}

/// 对任意进程设 IoPriority（对齐 guard_core.throttle_process 的 IO 部分）
fn set_io_priority(handle: HANDLE, mut prio: u32) -> Result<(), String> {
    let f = nt_set_io_priority_fn().ok_or("NtSetInformationProcess 未找到")?;
    let r = unsafe {
        f(
            handle,
            PROCESS_IO_PRIORITY,
            &mut prio as *mut u32 as *mut core::ffi::c_void,
            4,
        )
    };
    // R10/P-B1：NTSTATUS 0 = STATUS_SUCCESS，非零才是失败
    if r != 0 {
        Err(format!("NtSetInformationProcess 返回失败（需管理员，0x{:08X}）", r as u32))
    } else {
        Ok(())
    }
}

/// 限速一个进程：IDLE 优先级 + IoPriority=0。返回读回说明。
pub fn throttle_process(pid: u32, io_priority: u32) -> Result<String, String> {
    unsafe {
        let h = OpenProcess(PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION, false, pid)
            .map_err(|e| format!("打不开进程(错误 {})", e.code().0))?;
        let cls = SetPriorityClass(h, IDLE_PRIORITY_CLASS);
        if cls.is_err() {
            let _ = windows::Win32::Foundation::CloseHandle(h);
            return Err("SetPriorityClass 失败（需管理员）".into());
        }
        let io = set_io_priority(h, io_priority);
        let _ = windows::Win32::Foundation::CloseHandle(h);
        io?;
        Ok(format!("CPU=IDLE, IoPriority={}", io_priority))
    }
}

/// 还原一个进程：NORMAL 优先级 + IoPriority=2（对齐 guard_core.restore_process）
pub fn restore_process(pid: u32) -> bool {
    unsafe {
        let h = match OpenProcess(
            PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
            false,
            pid,
        ) {
            Ok(h) => h,
            Err(_) => return false,
        };
        let mut ok = SetPriorityClass(h, NORMAL_PRIORITY_CLASS).is_ok();
        if !set_io_priority(h, 2).is_ok() {
            ok = false;
        }
        let _ = windows::Win32::Foundation::CloseHandle(h);
        ok
    }
}

/// 申请 SeDebugPrivilege（对齐生产 guard_core.enable_debug_privilege）：
/// ACE 限速要改其它进程优先级，普通进程令牌没有这个权限会拿不到 PROCESS_SET_QUOTA
/// 等访问权。返回 Ok(true)=已启用，Ok(false)=令牌没有该权限（普通用户模式），Err=流程异常。
pub fn enable_debug_privilege() -> Result<bool, String> {
    enable_debug_privilege_staged(&|_| {})
}

/// P14-2: same logic with a per-API stage hook (source-line tagged). The plain
/// version delegates here, so behavior is identical. Localizes the four
/// advapi32 call sites inside stage 5 without touching Config ABI.
pub fn enable_debug_privilege_staged(stage: &dyn Fn(&str)) -> Result<bool, String> {
    use windows::Win32::Foundation::{CloseHandle, ERROR_NOT_ALL_ASSIGNED, LUID, GetLastError};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_PRIVILEGES, TOKEN_QUERY, TOKEN_ACCESS_MASK, LUID_AND_ATTRIBUTES,
        SE_PRIVILEGE_ENABLED,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use windows::core::PCWSTR;

    let mut token = HANDLE::default();
    stage(&format!("5a-token-before L{}", line!()));
    unsafe {
        OpenProcessToken(
            GetCurrentProcess(),
            TOKEN_ACCESS_MASK(TOKEN_ADJUST_PRIVILEGES.0 | TOKEN_QUERY.0),
            &mut token,
        )
        .map_err(|e| format!("OpenProcessToken: {}", e))?;
    }
    stage(&format!("5b-lookup-before L{}", line!()));
    let name_w: Vec<u16> = "SeDebugPrivilege\0".encode_utf16().collect();
    let mut luid = LUID::default();
    let ok = unsafe {
        LookupPrivilegeValueW(
            PCWSTR::null(),
            PCWSTR::from_raw(name_w.as_ptr()),
            &mut luid,
        )
    };
    stage(&format!("5b-lookup-after L{}", line!()));
    if ok.is_err() {
        // v0.9.15: 失败路径也必须关句柄（原实现此分支直接 return，句柄泄漏）
        unsafe {
            let _ = CloseHandle(token);
        }
        return Ok(false); // 名字都不认识 = 环境异常，按不可用处理
    }
    let tp = TOKEN_PRIVILEGES {
        PrivilegeCount: 1,
        Privileges: [LUID_AND_ATTRIBUTES {
            Luid: luid,
            Attributes: SE_PRIVILEGE_ENABLED,
        }],
    };
    stage(&format!("5c-adjust-before L{}", line!()));
    unsafe {
        let rc = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        // 必须在 CloseHandle 与 stage() 回调之前立刻读取 GetLastError，否则误差码会被覆盖
        let err = GetLastError();
        stage(&format!("5d-close-handle-after-adjust L{}", line!()));
        let _ = CloseHandle(token);
        if rc.is_err() {
            return Err(format!("AdjustTokenPrivileges: {}", rc.unwrap_err()));
        }
        // 全部启用成功才算；ERROR_NOT_ALL_ASSIGNED = 令牌没有该权限（普通用户）
        if err == ERROR_NOT_ALL_ASSIGNED {
            Ok(false)
        } else {
            Ok(true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P15-2 回归守卫：v0.9.14 及以前把 OpenProcessToken 拿到的内核句柄交给
    /// LocalFree(HLOCAL(token.0))「释放」。该误用在同一进程内连调时必然自曝——
    /// 第一次误释放踩坏进程堆，第二次调用里的首个堆分配（format/Vec）就触发
    /// ntdll 堆校验，进程直接以 STATUS_HEAP_CORRUPTION 死掉，测试本体崩掉。
    /// 修后（CloseHandle）20 次必须全部 Ok 且进程存活。
    #[test]
    fn enable_debug_privilege_looped_20_times_no_heap_corruption() {
        let mut results: Vec<bool> = Vec::new();
        for i in 0..20 {
            // hook 签名是 &dyn Fn(&str)：用 Cell 做内部可变计数（Fn 只需 &self）
            let hits = std::cell::Cell::new(0usize);
            let r = enable_debug_privilege_staged(&|_s: &str| hits.set(hits.get() + 1));
            assert!(r.is_ok(), "第 {} 次调用返回 Err: {:?}", i + 1, r.err());
            assert!(hits.get() > 0, "第 {} 次调用没有产生 stage 埋点", i + 1);
            results.push(r.unwrap());
        }
        assert_eq!(results.len(), 20);
        // 同一令牌上下文 20 次结论必须一致（要么都 true，要么都 false）
        assert!(
            results.iter().all(|v| *v == results[0]),
            "同一令牌上下文下 20 次结论不一致: {:?}",
            results
        );
    }

    /// R10/P-B1 回归测试：NtSetInformationProcess 的 NTSTATUS=0 是 STATUS_SUCCESS；
    /// 对自身子进程做限速→还原往返必须全部返回 Ok / true（不再把 0 误判为失败）。
    #[test]
    fn throttle_and_restore_roundtrip_on_child_process() {
        let mut child = std::process::Command::new("cmd")
            .args(["/C", "ping", "127.0.0.1", "-n", "10", ">NUL"])
            .spawn()
            .expect("spawn helper child");
        let pid = child.id();
        let res = throttle_process(pid, 0);
        let restored = restore_process(pid);
        let _ = child.kill();
        let _ = child.wait();
        assert!(res.is_ok(), "对自有子进程限速（含 IoPriority=0）必须成功: {:?}", res);
        assert!(restored, "对自有子进程还原（NORMAL + IoPriority=2）必须成功");
    }
}
