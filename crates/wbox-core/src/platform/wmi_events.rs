// WMI 进程启动事件订阅：替代 proc_events.py 的手写 vtable COM（类型化签名由编译器检查）
// crate: wmi（ohadravid/wmi-rs）。ProcessStartTrace 需要管理员权限，失败时调用方回落轮询（WBOX 约定：事件只做唤醒器）

use serde::Deserialize;
use std::time::{Duration, Instant};
use wmi::WMIConnection;

#[derive(Deserialize, Debug)]
#[serde(rename = "Win32_ProcessStartTrace")]
#[serde(rename_all = "PascalCase")]
pub struct ProcessStartTrace {
    pub process_id: u32,
    pub process_name: String,
}

#[derive(Deserialize, Debug)]
#[serde(rename = "Win32_ProcessStopTrace")]
#[serde(rename_all = "PascalCase")]
pub struct ProcessStopTrace {
    pub process_id: u32,
    pub process_name: String,
}

pub fn connect() -> Result<WMIConnection, String> {
    connect_staged(&|_| {})
}

/// P14-2 staged variant: every COM/WMI step emits one log line with its source
/// line number. Zero behavior change; the plain connect() delegates here with
/// a no-op hook. Used by watch_loop to localize 0xC0000374 inside stage 4->5.
pub fn connect_staged(stage: &dyn Fn(&str)) -> Result<WMIConnection, String> {
    stage(&format!("4c-wmi-WMIConnection-new-before L{}", line!()));
    let con = WMIConnection::new().map_err(|e| {
        stage(&format!("4c-wmi-WMIConnection-new-FAILED L{}", line!()));
        e.to_string()
    })?;
    stage(&format!("4d-wmi-WMIConnection-new-after L{}", line!()));
    Ok(con)
}

/// 订阅 dur 秒，逐条回调；返回收到的事件数。错误返回 Err（调用方记日志并回落轮询）。
pub fn run_for(
    dur: Duration,
    mut on_event: impl FnMut(&ProcessStartTrace),
) -> Result<usize, String> {
    let con = connect()?;
    let it = con
        .notification::<ProcessStartTrace>()
        .map_err(|e| e.to_string())?;
    let started = Instant::now();
    let mut count = 0usize;
    for ev in it {
        match ev {
            Ok(t) => {
                count += 1;
                on_event(&t);
            }
            Err(e) => return Err(e.to_string()),
        }
        if started.elapsed() >= dur {
            break;
        }
    }
    Ok(count)
}

/// 唤醒器语义：只报告「是否有关注的进程启动/退出」，闸门判定交给 gates::evaluate。
/// 对齐生产 proc_events.py：Start/Stop 双订阅各一线程；断连退避重订阅 60→600s；
/// health 按 bitmask 独立跟踪 Start(bit0) / Stop(bit1) 两路状态，互不覆盖。
pub fn watch_forever(
    is_watched: impl Fn(&str) -> bool + Send + Sync + 'static,
    wake: std::sync::Arc<std::sync::atomic::AtomicBool>,
    health: std::sync::Arc<std::sync::atomic::AtomicBool>,
    on_wake: impl Fn(&str) + Send + Sync + 'static,
    stage: impl Fn(&str) + Send + Sync + 'static,
) {
    use std::sync::atomic::AtomicU8;
    use std::sync::Arc;
    let is_watched = Arc::new(is_watched);
    let on_wake = Arc::new(on_wake);
    let stage = Arc::new(stage);
    let bits = Arc::new(AtomicU8::new(0));
    stage(&format!("4a-watch_forever-enter L{}", line!()));
    {
        let (is_watched, wake, health, bits, on_wake, stage) = (
            Arc::clone(&is_watched),
            Arc::clone(&wake),
            Arc::clone(&health),
            Arc::clone(&bits),
            Arc::clone(&on_wake),
            Arc::clone(&stage),
        );
        std::thread::spawn(move || {
            stage(&format!("4b-start-thread-enter L{}", line!()));
            watch_loop::<ProcessStartTrace, _>(
                "start",
                0b01,
                |t| t.process_name.clone(),
                move |n| is_watched(n),
                wake, health, bits,
                move |n| on_wake(&format!("proc start {}", n)),
                stage,
            );
        });
    }
    let stage = Arc::clone(&stage);
    std::thread::spawn(move || {
        stage(&format!("4b-stop-thread-enter L{}", line!()));
        watch_loop::<ProcessStopTrace, _>(
            "stop",
            0b10,
            |t| t.process_name.clone(),
            move |n| is_watched(n),
            wake, health, bits,
            move |n| on_wake(&format!("proc stop {}", n)),
            stage,
        );
    });
}

fn watch_loop<T, F>(
    tag: &'static str,
    bit: u8,
    name_of: impl Fn(&T) -> String + Send + 'static,
    is_watched: F,
    wake: std::sync::Arc<std::sync::atomic::AtomicBool>,
    health: std::sync::Arc<std::sync::atomic::AtomicBool>,
    bits: std::sync::Arc<std::sync::atomic::AtomicU8>,
    on_wake: impl Fn(&str) + Send + 'static,
    stage: std::sync::Arc<dyn Fn(&str) + Send + Sync>,
) where
    T: serde::de::DeserializeOwned + Send + 'static,
    F: Fn(&str) -> bool,
{
    use std::sync::atomic::Ordering;
    let mut backoff = Duration::from_secs(60);
    loop {
        stage(&format!("4e-watch_loop-iter L{}", line!()));
        let subscribed = (|| -> Result<(), String> {
            let con = connect_staged(&|s| stage(s))?;
            stage(&format!("4e-notification-before L{}", line!()));
            let it = con.notification::<T>().map_err(|e| {
                stage(&format!("4e-notification-FAILED L{}", line!()));
                e.to_string()
            })?;
            stage(&format!("4f-subscribe-OK L{}", line!()));
            let mask = bits.fetch_or(bit, Ordering::SeqCst) | bit;
            health.store(mask != 0, Ordering::SeqCst);
            backoff = Duration::from_secs(60);
            for ev in it {
                match ev {
                    Ok(t) => {
                        let name = name_of(&t).to_lowercase();
                        if is_watched(&name) {
                            wake.store(true, Ordering::SeqCst);
                            on_wake(&name);
                        }
                    }
                    Err(e) => return Err(format!("WMI {} Next 错误: {}", tag, e)),
                }
            }
            Ok(())
        })();
        if let Err(e) = subscribed {
            on_wake(&format!("wmi-err[{}]: {}", tag, e));
        }
        let mask = bits.fetch_and(!bit, Ordering::SeqCst) & !bit;
        health.store(mask != 0, Ordering::SeqCst);
        std::thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(600));
    }
}
