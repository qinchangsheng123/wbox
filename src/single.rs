// 单实例互斥量：对齐 WBOX 单实例约定（CreateMutexW + ERROR_ALREADY_EXISTS）

use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;

pub const MUTEX_NAME: &str = r"Local\wbox-rs-single-instance";
/// GUI 唤醒事件（与单实例互斥量同命名空间）。第二个 GUI 只 SetEvent，
/// 第一个 GUI 收到后由 CPUI 的 update 把已有窗口 show/focus 出来。
pub const GUI_ACTIVATE_EVENT: &str = r"Local\wbox-rs-single-instance-gui-activate";

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain([0]).collect()
}

/// 返回 Err 表示已有实例在跑；Ok(handle) 必须持有保活
#[allow(dead_code)]
pub fn acquire() -> Result<HANDLE, String> {
    acquire_keyed("")
}

/// key 非空时互斥量名带后缀（v0.9.12 P3 干跑隔离）：
/// `Local\wbox-rs-single-instance-<key>`，与默认实例互不排斥。
pub fn acquire_keyed(key: &str) -> Result<HANDLE, String> {
    let name = if key.is_empty() {
        MUTEX_NAME.to_string()
    } else {
        format!("{}-{}", MUTEX_NAME, key)
    };
    let w = wide(&name);
    let h = unsafe { CreateMutexW(None, false, PCWSTR::from_raw(w.as_ptr())) }
        .map_err(|e| format!("CreateMutexW: {}", e))?;
    unsafe {
        if GetLastError() == ERROR_ALREADY_EXISTS {
            // 已有实例：必须释放本次 CreateMutexW 返回的句柄，否则对象永不析构，
            // 后续 acquire 仍会被判为“已存在”。
            let _ = CloseHandle(h);
            return Err("已有实例在运行".into());
        }
    }
    Ok(h)
}

/// 创建 GUI 激活事件；由 GUI 主进程在进入事件循环前调用并保活。
pub fn create_gui_activate_event() -> Result<HANDLE, String> {
    use windows::Win32::System::Threading::CreateEventW;
    let w = wide(GUI_ACTIVATE_EVENT);
    unsafe { CreateEventW(None, false, false, PCWSTR::from_raw(w.as_ptr())) }
        .map_err(|e| format!("CreateEventW: {}", e))
}

/// 第二个 GUI 调用：唤醒已有 GUI。首进程刚过互斥量、事件可能还没建好，
/// 最多重试约 2 秒。
pub fn signal_gui_activate() -> bool {
    use windows::Win32::System::Threading::{OpenEventW, SetEvent, EVENT_MODIFY_STATE};
    let w = wide(GUI_ACTIVATE_EVENT);
    for _ in 0..40 {
        if let Ok(handle) =
            unsafe { OpenEventW(EVENT_MODIFY_STATE, false, PCWSTR::from_raw(w.as_ptr())) }
        {
            let ok = unsafe { SetEvent(handle) }.is_ok();
            unsafe {
                let _ = CloseHandle(handle);
            }
            return ok;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyed_mutex_is_exclusive_and_released_after_drop() {
        let key = format!("c14-unit-{}", std::process::id());
        let first = acquire_keyed(&key).expect("首实例应创建成功");
        assert!(acquire_keyed(&key).is_err(), "同 key 第二实例必须被拒绝");
        // HANDLE 没有 Drop 自动关闭；这里显式关闭首实例句柄来验证释放。
        unsafe {
            let _ = CloseHandle(first);
        }
        let after = acquire_keyed(&key).expect("首实例释放后应能重新创建");
        unsafe {
            let _ = CloseHandle(after);
        }
    }
}
