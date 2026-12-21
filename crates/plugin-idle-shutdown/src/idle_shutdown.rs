// idle_shutdown 插件：任务静默后自动关机（安全边界继承 WBOX idle_shutdown v1.0.0）
//   - 默认只在 00:00-08:00 动作（窗口外只待命）
//   - 默认 require_activity：没观察到任务在忙就绝不关机（armed）
//   - 三路判闲（生产 plugin.py:649-707）：进程组 CPU 差分 < cpu_max、
//     会话文件（~/.workbuddy/projects、~/.qoder/projects）最新 mtime 龄 ≥ 阈值、
//     键鼠空闲 ≥ 阈值（require_idle_input 控制），三者同时满足才算闲
//   - 时长制：quiet_since 起持续 ≥ max(60, idle_min×60) 才关；单轮忙不清零，连续两轮忙才归零
//   - 探测失败一律按「忙」处理，宁可不关
//   - 取消口：app_dir 下出现 stop.flag / .cancelled -> AbortSystemShutdownW
//   - 倒计时交给 Windows 关机倒计时（InitiateSystemShutdownExW）

use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use wbox_core::config::IdleShutdownConf;
use std::collections::HashMap;
use std::os::windows::process::CommandExt;
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use windows::Win32::System::Shutdown::{AbortSystemShutdownW, InitiateSystemShutdownExW};
use windows::Win32::System::SystemInformation::{GetLocalTime, GetTickCount};
use windows::Win32::Foundation::SYSTEMTIME;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};

/// 关机失败重试退避（秒）。失败不再永久卡死：每 300s 自动重试一次。
const SHUTDOWN_RETRY_SEC: u64 = 300;
/// 关机失败告警文件（*.tmp 后缀：观察窗文件数判据天然排除；守护 status 回合读取点亮面板红点）。
const SHUTDOWN_ALERT_FILE: &str = "shutdown_alert.tmp";

/// 启用 SeShutdownPrivilege（v0.9.14，P10 根因修复）。
/// 提权令牌里该权限默认 present-disabled，不启用直接调 InitiateSystemShutdownExW
/// 必报 0x80070005（2026-12-11 会话/Highest 任务双上下文实证，见 §22）。
fn enable_shutdown_privilege() -> Result<(), String> {
    use windows::Win32::Foundation::{CloseHandle, GetLastError, ERROR_NOT_ALL_ASSIGNED, HANDLE, LUID};
    use windows::Win32::Security::{
        AdjustTokenPrivileges, LookupPrivilegeValueW, LUID_AND_ATTRIBUTES,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_QUERY, SE_PRIVILEGE_ENABLED, TOKEN_PRIVILEGES,
    };
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = HANDLE::default();
        OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY | TOKEN_ADJUST_PRIVILEGES, &mut token)
            .map_err(|e| format!("OpenProcessToken: {}", e))?;
        let mut luid = LUID::default();
        if let Err(e) = LookupPrivilegeValueW(
            windows::core::PCWSTR::null(),
            windows::core::w!("SeShutdownPrivilege"),
            &mut luid,
        ) {
            let _ = CloseHandle(token);
            return Err(format!("LookupPrivilegeValue: {}", e));
        }
        let tp = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES { Luid: luid, Attributes: SE_PRIVILEGE_ENABLED }],
        };
        let r = AdjustTokenPrivileges(token, false, Some(&tp), 0, None, None);
        // 必须在 CloseHandle(token) 之前读取 GetLastError，避免被后续 Win32 调用覆写
        let last_err = GetLastError();
        let _ = CloseHandle(token);
        r.map_err(|e| format!("AdjustTokenPrivileges: {}", e))?;
        // 该 API 成功返回也可能 ERROR_NOT_ALL_ASSIGNED（令牌根本没持有此权限）
        if last_err == ERROR_NOT_ALL_ASSIGNED {
            return Err("ERROR_NOT_ALL_ASSIGNED（令牌未持有该权限）".into());
        }
        Ok(())
    }
}

/// 时间窗判定（纯函数，可测）。start==end 表示全天。
pub fn in_window(window: &str, hour: u32, minute: u32) -> bool {
    let (start, end): (u32, u32) = match window {
        "night" => (0, 8 * 60),        // 00:00 - 08:00
        "evening" => (20 * 60, 23 * 60 + 59), // 20:00 - 23:59
        "always" => return true,
        _ => return false, // 未知窗口 = 不动作（宁可不关）
    };
    if start == end {
        return true;
    }
    let now = hour * 60 + minute;
    now >= start && now < end
}

/// 关机决策（纯函数，可测）。时长制：quiet_secs 持续 ≥ threshold 才关。
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Standby(&'static str),
    Waiting,
    Shutdown,
}

pub fn decide(
    window: &str,
    hour: u32,
    minute: u32,
    quiet_secs: Option<u64>,
    threshold_secs: u64,
    busy: bool,
    armed: bool,
) -> Decision {
    if !in_window(window, hour, minute) {
        return Decision::Standby("out_of_window");
    }
    if busy {
        return Decision::Standby("busy");
    }
    if !armed {
        return Decision::Standby("never_busy");
    }
    match quiet_secs {
        Some(s) if s >= threshold_secs => Decision::Shutdown,
        _ => Decision::Waiting,
    }
}

/// 进程内核+用户时间（100ns 单位），OpenProcess(0x1000) 低权限查询
fn process_times(pid: u32) -> Option<(u64, u64)> {
    use windows::Win32::System::Threading::{GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};
    unsafe {
        let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut c = windows::Win32::Foundation::FILETIME::default();
        let mut e = windows::Win32::Foundation::FILETIME::default();
        let mut k = windows::Win32::Foundation::FILETIME::default();
        let mut u = windows::Win32::Foundation::FILETIME::default();
        let ok = GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u).is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(h);
        if !ok {
            return None;
        }
        let conv = |ft: windows::Win32::Foundation::FILETIME| ((ft.dwHighDateTime as u64) << 32) | ft.dwLowDateTime as u64;
        Some((conv(k), conv(u)))
    }
}

fn cpu_count() -> f64 {
    std::thread::available_parallelism().map(|n| n.get() as f64).unwrap_or(1.0)
}

/// 会话目录最新文件 mtime 龄（秒）；递归 6 层（豆包工作的 trajectory.jsonl 在
/// .sessions/<会话>/agents/<agent>/system/ 这层，比 WorkBuddy/Qoder 深两级）。
/// 单个会话目录的最新文件龄（递归 6 层，豆包工作的 trajectory.jsonl 在第 5 层）；
/// 目录不存在返回 None，目录存在但没文件返回 Some(u64::MAX)。
fn age_of_dir(root: &std::path::Path) -> Option<u64> {
    let mut newest: Option<SystemTime> = None;
    let mut any_dir = false;
    fn walk(dir: &std::path::Path, depth: u32, newest: &mut Option<SystemTime>, any_dir: &mut bool) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        *any_dir = true;
        for e in rd.filter_map(|e| e.ok()) {
            let Ok(ft) = e.file_type() else { continue };
            if ft.is_dir() {
                if depth < 6 {
                    walk(&e.path(), depth + 1, newest, any_dir);
                }
            } else if let Ok(md) = e.metadata() {
                if let Ok(m) = md.modified() {
                    if newest.map(|n| m > n).unwrap_or(true) {
                        *newest = Some(m);
                    }
                }
            }
        }
    }
    walk(root, 0, &mut newest, &mut any_dir);
    if !any_dir {
        return None;
    }
    Some(
        newest
            .map(|n| SystemTime::now().duration_since(n).map(|d| d.as_secs()).unwrap_or(0))
            .unwrap_or(u64::MAX),
    )
}

/// 三路会话目录的活动龄（WB / Qoder / 豆包工作），None = 该路没开或目录不存在。
fn activity_ages(watch_workbuddy: bool, watch_qoder: bool, watch_doubao: bool)
    -> (Option<u64>, Option<u64>, Option<u64>) {
    let wb = if watch_workbuddy {
        std::env::var("USERPROFILE").ok()
            .map(|h| std::path::PathBuf::from(h).join(".workbuddy").join("projects"))
            .and_then(|p| age_of_dir(&p))
    } else { None };
    let qd = if watch_qoder {
        std::env::var("USERPROFILE").ok()
            .map(|h| std::path::PathBuf::from(h).join(".qoder").join("projects"))
            .and_then(|p| age_of_dir(&p))
    } else { None };
    let db = if watch_doubao {
        // 豆包工作的 Agent 会话工作区：agent 在跑时 trajectory.jsonl 每轮落盘，
        // 目录很小（本机 6 会话 3.5MB），按 mtime 判活最直接
        std::env::var("LOCALAPPDATA").ok()
            .map(|l| std::path::PathBuf::from(l)
                .join("DoubaoWork").join("User Data").join("Default")
                .join(".doubaowork").join("agent_mode").join("workspace").join(".sessions"))
            .and_then(|p| age_of_dir(&p))
    } else { None };
    (wb, qd, db)
}

pub struct IdleShutdown {
    conf: IdleShutdownConf,
    armed: bool,
    busy_streak: u32,
    quiet_since: Option<Instant>,
    /// CPU 差分上一拍：(时刻, pid → kernel+user)
    cpu_prev: Option<(Instant, HashMap<u32, (u64, u64)>)>,
    shutdown_pending: bool,
    /// 关机失败退避：(首次失败时刻, 累计失败次数)。None = 无失败或退避到期。
    shutdown_fail: Option<(Instant, u32)>,
    /// 上一次判定的三路明细（cpu, 会话文件, 键鼠），只在状态翻转时写日志
    last_flags: (bool, bool, bool),
    /// 上一次三路会话目录的活动龄（WB / Qoder / 豆包工作），同一行日志里点名
    last_ages: (Option<u64>, Option<u64>, Option<u64>),
    last_busy: Option<bool>,
    last_poll: Option<Instant>,
}

impl IdleShutdown {
    pub fn new() -> Self {
        IdleShutdown {
            conf: IdleShutdownConf::default(), // enabled=false 占位，on_config 注入
            armed: false,
            busy_streak: 0,
            quiet_since: None,
            cpu_prev: None,
            shutdown_pending: false,
            shutdown_fail: None,
            last_flags: (false, false, false),
            last_ages: (None, None, None),
            last_busy: None,
            last_poll: None,
        }
    }

    /// 关机失败告警落盘（*.tmp）。守护 status 回合合并进 degraded/errors，面板圆点标红。
    fn write_alert(&self, env: &TickEnv, count: u32) {
        let ts = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let _ = std::fs::write(
            env.app_dir.join(SHUTDOWN_ALERT_FILE),
            format!("{{\"ts\":{},\"count\":{}}}", ts, count),
        );
    }

    /// 关机失败升级日志行（纯函数，可测）：第 N 次 + 特权状态 + 退避秒数（P11-2a）。
    fn shutdown_fail_log_line(n: u32, err: &str, priv_msg: &str) -> String {
        format!(
            "关机请求失败(第{}次): {} | SeShutdownPrivilege: {} | {}s 后自动重试（面板标红直至成功，不再静默）",
            n, err, priv_msg, SHUTDOWN_RETRY_SEC
        )
    }

    /// 记录一次关机失败：累计计数、置退避状态、升级日志、写告警文件。
    /// 从 trigger_shutdown 抽出以便对失败路径做确定性单测（P11-2a）。
    fn record_shutdown_failure(&mut self, env: &TickEnv, err: &str, priv_msg: &str) -> bool {
        let n = self.shutdown_fail.map(|(_, n)| n).unwrap_or(0) + 1;
        self.shutdown_fail = Some((Instant::now(), n));
        env.log.write("idle_shutdown", &Self::shutdown_fail_log_line(n, err, priv_msg));
        self.write_alert(env, n);
        false
    }

    /// 退避到期判定（纯函数，可测）：无失败 = 可重试；失败已过 300s = 可重试。
    /// 对应 on_tick 的退避门（P11-2c：一次失败不再永久锁）。
    fn retry_due(fail: &Option<(Instant, u32)>, now: Instant) -> bool {
        match fail {
            None => true,
            Some((since, _)) => now.duration_since(*since).as_secs() >= SHUTDOWN_RETRY_SEC,
        }
    }

    fn threshold_secs(&self) -> u64 {
        (self.conf.idle_minutes * 60).max(60)
    }

    /// 三路判忙：CPU 差分 / 会话文件龄 / 键鼠空闲，任一不满足即忙
    fn probe_busy(&mut self, env: &TickEnv) -> bool {
        // 快照为空 = 探测失败 = 忙（宁可不关）
        if env.snapshot.entries.is_empty() {
            return true;
        }
        let threshold = self.threshold_secs();
        // 1) 进程组 CPU 差分（间隔 ≥1.5s 才判，对齐生产 1.5s 采样）
        let now = Instant::now();
        let mut cur: HashMap<u32, (u64, u64)> = HashMap::new();
        for e in &env.snapshot.entries {
            if self.conf.probe_processes.iter().any(|n| n.eq_ignore_ascii_case(&e.name)) {
                if let Some(t) = process_times(e.pid) {
                    cur.insert(e.pid, t);
                }
            }
        }
        let mut cpu_busy = match &self.cpu_prev {
            None => !cur.is_empty(),
            Some(_) => self.last_flags.0,
        };
        let elapsed_ok = self.cpu_prev.as_ref()
            .map(|(t0, _)| now.duration_since(*t0).as_secs_f64() >= 1.5)
            .unwrap_or(false);
        if elapsed_ok {
            let (t0, prev) = self.cpu_prev.as_ref().unwrap();
            let dt = now.duration_since(*t0).as_secs_f64();
            let mut delta = 0u64;
            let mut matched = false;
            for (pid, t) in &cur {
                if let Some(p) = prev.get(pid) {
                    delta += (t.0.saturating_sub(p.0)) + (t.1.saturating_sub(p.1));
                    matched = true;
                }
            }
            // 有目标进程但全是新 pid（上一拍不在）= 刚启动 = 忙
            cpu_busy = if !cur.is_empty() && !matched {
                true
            } else {
                let pct = 100.0 * (delta as f64 / 1e7) / dt / cpu_count();
                pct >= self.conf.cpu_max
            };
            self.cpu_prev = Some((now, cur));
        } else if self.cpu_prev.is_none() {
            self.cpu_prev = Some((now, cur));
        }
        // 2) 会话文件龄（WB / Qoder / 豆包工作三路取最新那条）
        let ages = activity_ages(
            self.conf.watch_workbuddy,
            self.conf.watch_qoder,
            self.conf.watch_doubao,
        );
        self.last_ages = ages;
        let mut newest: Option<u64> = None;
        for a in [ages.0, ages.1, ages.2].into_iter().flatten() {
            newest = Some(newest.map(|m| m.min(a)).unwrap_or(a));
        }
        let watching = self.conf.watch_workbuddy || self.conf.watch_qoder || self.conf.watch_doubao;
        let jsonl_busy = if !watching {
            false // 一路都不看会话文件 = 该路不判忙
        } else {
            match newest {
                Some(age) => age < threshold,
                None => true, // 都开着却一个目录都读不到 = 探测失败 = 忙
            }
        };
        // 3) 键鼠空闲
        let input_busy = self.conf.require_idle_input && Self::idle_secs() < threshold;
        let busy = cpu_busy || jsonl_busy || input_busy;
        self.last_flags = (cpu_busy, jsonl_busy, input_busy);
        busy
    }

    fn local_hm() -> (u32, u32) {
        unsafe {
            let st: SYSTEMTIME = GetLocalTime();
            (st.wHour as u32, st.wMinute as u32)
        }
    }

    fn idle_secs_from_ticks(now_ms: u32, last_ms: u32) -> u64 {
        now_ms.wrapping_sub(last_ms) as u64 / 1000
    }

    fn idle_secs() -> u64 {
        unsafe {
            let mut li = LASTINPUTINFO {
                cbSize: core::mem::size_of::<LASTINPUTINFO>() as u32,
                dwTime: 0,
            };
            if GetLastInputInfo(&mut li).as_bool() {
                Self::idle_secs_from_ticks(GetTickCount(), li.dwTime)
            } else {
                0 // 读不到 = 无法确认空闲 = 保守判忙
            }
        }
    }

    fn cancel_flag_exists(&self, env: &TickEnv) -> bool {
        // v1.1.0 对齐：只认插件数据目录的取消标志，旧脚本目录兼容（legacy_stop_dir）已删除
        env.app_dir.join("stop.flag").exists() || env.app_dir.join(".cancelled").exists()
    }

    /// 发起关机。返回 true = 已受理（或 dry_run）；false = 失败（写告警 + 升级日志）。
    fn trigger_shutdown(&mut self, env: &TickEnv) -> bool {
        // 生产 nas_shutdown：关机前调旧脚本目录的 nas_poweroff.py（口令不进插件包）
        if !self.conf.dry_run && self.conf.nas_shutdown && !self.conf.nas_helper.is_empty() {
            let helper = std::path::PathBuf::from(&self.conf.nas_helper);
            if helper.exists() {
                const CREATE_NO_WINDOW: u32 = 0x0800_0000;
                let app_log = env.log.clone();
                std::thread::spawn(move || {
                    match std::process::Command::new("python")
                        .arg(&helper)
                        .creation_flags(CREATE_NO_WINDOW)
                        .output()
                    {
                        Ok(o) if o.status.success() => app_log.write("idle_shutdown", "飞牛 NAS 已关闭"),
                        Ok(o) => app_log.write("idle_shutdown", &format!("NAS 关机异常: {}", String::from_utf8_lossy(&o.stderr))),
                        Err(e) => app_log.write("idle_shutdown", &format!("NAS 关机异常: {}", e)),
                    }
                });
            }
        }
        if self.conf.dry_run {
            env.log.write("idle_shutdown", "观察模式：只记录，不发起关机");
            return true;
        }
        // v0.9.14：先启用 SeShutdownPrivilege。0x80070005 根因 = 权限 present-disabled
        // 且从未 AdjustTokenPrivileges（P10 双上下文实证）；启用后同 API 即成功。
        let priv_msg = match enable_shutdown_privilege() {
            Ok(()) => "已启用".to_string(),
            Err(e) => format!("启用失败({})", e),
        };
        let msg: Vec<u16> = self.conf.shutdown_reason.encode_utf16().chain([0]).collect();
        unsafe {
            match InitiateSystemShutdownExW(
                windows::core::PCWSTR::null(),
                windows::core::PCWSTR::from_raw(msg.as_ptr()),
                self.conf.countdown_sec as u32,
                false,
                false,
                windows::Win32::System::Shutdown::SHUTDOWN_REASON(0),
            ) {
                Ok(()) => {
                    env.log.write(
                        "idle_shutdown",
                        &format!("已发起关机：{} 秒后（{}）", self.conf.countdown_sec, self.conf.shutdown_reason),
                    );
                    // 成功即清告警，面板红点随下次 status 回合消失
                    let _ = std::fs::remove_file(env.app_dir.join(SHUTDOWN_ALERT_FILE));
                    true
                }
                Err(e) => self.record_shutdown_failure(env, &e.to_string(), &priv_msg)
            }
        }
    }
}

impl Plugin for IdleShutdown {
    fn id(&self) -> &'static str {
        "idle_shutdown"
    }

    fn enabled(&self) -> bool {
        self.conf.enabled
    }

    fn on_config(&mut self, cfg: &wbox_core::config::Config) {
        self.conf = cfg.idle_shutdown.clone();
        if !self.conf.enabled && self.shutdown_pending {
            unsafe {
                let _ = AbortSystemShutdownW(windows::core::PCWSTR::null());
            }
            self.shutdown_pending = false;
            self.armed = false;
            self.quiet_since = None;
        }
    }

    fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}

    /// 守护退出（对齐生产 on_exit 契约 ≤2s）：有排队中的关机就撤销——
    /// 守护退出 ≠ 任务结束，别留一个"没人管"的定时关机。
    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        if self.shutdown_pending {
            unsafe {
                let _ = AbortSystemShutdownW(windows::core::PCWSTR::null());
            }
            self.shutdown_pending = false;
            self.armed = false;
            self.quiet_since = None;
            log("守护退出，已撤销排队中的关机计划");
        }
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        // 取消口
        if self.shutdown_pending && self.cancel_flag_exists(env) {
            unsafe {
                let _ = AbortSystemShutdownW(windows::core::PCWSTR::null());
            }
            self.shutdown_pending = false;
            self.armed = false; // 取消后要求重新观察忙碌，宁可不关
            self.quiet_since = None;
            env.log.write("idle_shutdown", &format!("已取消关机（{}），撤销系统关机计划", self.conf.shutdown_reason));
            return;
        }
        if self.shutdown_pending {
            return;
        }
        // v0.9.14：关机失败退避——300s 内不重试；到期允许重试但保留累计失败次数（直到成功才清）
        if !Self::retry_due(&self.shutdown_fail, Instant::now()) {
            return;
        }
        if self.conf.poll_sec > 0 {
            let now = Instant::now();
            if self
                .last_poll
                .map(|t| now.duration_since(t).as_secs() < self.conf.poll_sec)
                .unwrap_or(false)
            {
                return;
            }
            self.last_poll = Some(now);
        }
        let busy = self.probe_busy(env);
        // 状态翻转才写一条：排查「为什么没关机 / 为什么关了」时不用现场加日志。
        // 豆包工作单独点名，方便确认它确实进了判据（v0.7.6 新增）。
        if self.last_busy != Some(busy) {
            let (c, j, i) = self.last_flags;
            let (wb, qd, db) = self.last_ages;
            let f = |a: Option<u64>| match a {
                Some(v) if v == u64::MAX => "无文件".to_string(),
                Some(v) => format!("{}s前", v),
                None => "无目录".to_string(),
            };
            env.log.write("idle_shutdown", &format!(
                "判忙翻转: {}｜CPU={} 会话={} 键鼠={}｜会话龄 WB {} / Qoder {} / 豆包工作 {}{}",
                if busy { "忙（不关机）" } else { "闲（开始计时）" },
                c, j, i, f(wb), f(qd), f(db),
                if self.conf.watch_doubao { "" } else { "（豆包工作未监视）" }
            ));
            self.last_busy = Some(busy);
        }
        if busy {
            self.armed = true;
            self.busy_streak += 1;
            // 单轮忙不清零，连续两轮忙才归零（生产语义）
            if self.busy_streak >= 2 {
                self.quiet_since = None;
            }
            return;
        }
        self.busy_streak = 0;
        let armed = self.armed || !self.conf.require_activity;
        if !armed {
            return; // 没见忙过：只待命
        }
        let threshold = self.threshold_secs();
        let qs = *self.quiet_since.get_or_insert(Instant::now());
        let (h, m) = Self::local_hm();
        match decide(&self.conf.window, h, m, Some(qs.elapsed().as_secs()), threshold, false, true) {
            Decision::Shutdown => {
                env.log.write("idle_shutdown", &format!("空闲已持续 {:.1} 分钟，判定任务结束，准备关机", qs.elapsed().as_secs_f64() / 60.0));
                if self.trigger_shutdown(env) {
                    self.shutdown_fail = None;
                    self.shutdown_pending = true;
                }
                // 失败时不置 pending：300s 退避后自动重试（v0.9.14 前失败会静默卡死）
            }
            _ => {}
        }
    }
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(IdleShutdown::new())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn night_window() {
        assert!(in_window("night", 0, 0));
        assert!(in_window("night", 7, 59));
        assert!(!in_window("night", 8, 0));
        assert!(!in_window("night", 8, 1));
        assert!(!in_window("night", 12, 0));
    }

    #[test]
    fn evening_and_always() {
        assert!(in_window("evening", 20, 0));
        assert!(!in_window("evening", 23, 59)); // 生产 start <= now < end
        assert!(!in_window("evening", 19, 59));
        assert!(in_window("always", 15, 30));
        assert!(!in_window("bogus", 3, 0));
    }

    #[test]
    fn busy_blocks_shutdown() {
        let d = decide("night", 3, 0, Some(3600), 600, true, true);
        assert_eq!(d, Decision::Standby("busy"));
    }

    #[test]
    fn never_busy_never_shuts_down() {
        let d = decide("night", 3, 0, Some(999999), 600, false, false);
        assert_eq!(d, Decision::Standby("never_busy"));
    }

    #[test]
    fn quiet_duration_gate() {
        // 时长制：quiet 持续不足阈值 = Waiting，达到 = Shutdown
        let d = decide("night", 3, 0, Some(599), 600, false, true);
        assert_eq!(d, Decision::Waiting);
        let d = decide("night", 3, 0, Some(600), 600, false, true);
        assert_eq!(d, Decision::Shutdown);
        let d = decide("night", 3, 0, None, 600, false, true);
        assert_eq!(d, Decision::Waiting);
    }

    #[test]
    fn threshold_floor_60s() {
        // idle_min=1 → 阈值下限 60s（生产 max(60, idle_min×60)）
        let mut c = IdleShutdownConf::default();
        c.idle_minutes = 1;
        let p = IdleShutdown { conf: c, ..IdleShutdown::new() };
        assert_eq!(p.threshold_secs(), 60);
    }

    #[test]
    fn out_of_window_standby() {
        let d = decide("night", 12, 0, Some(3600), 600, false, true);
        assert_eq!(d, Decision::Standby("out_of_window"));
    }

    // ---- P11-2：v0.9.14 关机可见性三处改动的用例 ----

    /// 测试专用 app_dir（工程 target 下，不碰 LOCALAPPDATA）
    fn test_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir()
            .join(format!("wbox-idle-shutdown-test-{}", std::process::id()))
            .join(tag);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// P11-2a 失败日志行格式：第 N 次 + SeShutdownPrivilege 状态 + 300s 退避
    #[test]
    fn shutdown_fail_log_line_format() {
        let line = IdleShutdown::shutdown_fail_log_line(2, "os error 5", "启用失败(stub)");
        assert!(line.contains("关机请求失败(第2次)"), "line={}", line);
        assert!(line.contains("SeShutdownPrivilege: 启用失败(stub)"), "line={}", line);
        assert!(line.contains("300s 后自动重试"), "line={}", line);
    }

    /// P11-2a 失败路径（特权未启用，stub 复现 err=5）：失败要累计计数、置退避、
    /// 落升级日志到 guard_rs.log，并写 shutdown_alert.tmp（面板红点数据源）。
    /// 不发起任何真实关机——只走失败分支。
    #[test]
    fn shutdown_failure_records_alert_and_counts() {
        let dir = test_dir("p11_shutdown_fail");
        let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
        let log = wbox_core::events::EventLog::new(&dir);
        let env = TickEnv {
            snapshot: &snap, log: &log, app_dir: &dir,
            session_active: false, now: Instant::now(),
        };
        let mut p = IdleShutdown::new();
        let alert = dir.join(SHUTDOWN_ALERT_FILE);
        assert!(!alert.exists());

        assert!(!p.record_shutdown_failure(&env, "os error 5", "启用失败(stub)"));
        assert!(alert.exists(), "alert file must be written on failure");
        let c1 = std::fs::read_to_string(&alert).unwrap();
        assert!(c1.contains("\"count\":1"), "c1={}", c1);
        assert_eq!(p.shutdown_fail.unwrap().1, 1);

        assert!(!p.record_shutdown_failure(&env, "os error 5", "启用失败(stub)"));
        let c2 = std::fs::read_to_string(&alert).unwrap();
        assert!(c2.contains("\"count\":2"), "c2={}", c2);
        assert_eq!(p.shutdown_fail.unwrap().1, 2);

        let logtxt = std::fs::read_to_string(dir.join("guard_rs.log")).unwrap();
        assert!(logtxt.contains("关机请求失败(第1次)"), "log must contain first-failure line");
        assert!(logtxt.contains("300s 后自动重试"), "log must mention backoff");
    }

    /// P11-2c 退避重试不回到「一次失败永久锁」：300s 内拒绝重试，到期放行；
    /// 失败不置 shutdown_pending（老行为是失败后永久卡死不再尝试）。
    #[test]
    fn backoff_retry_not_permanent_lock() {
        use std::time::Duration;
        let now = Instant::now();
        assert!(!IdleShutdown::retry_due(&Some((now, 1)), now), "just failed: no retry");
        assert!(!IdleShutdown::retry_due(&Some((now, 1)), now + Duration::from_secs(299)),
            "within backoff: no retry");
        assert!(IdleShutdown::retry_due(&Some((now, 1)), now + Duration::from_secs(300)),
            "backoff expired: retry allowed");
        assert!(IdleShutdown::retry_due(&None, now), "no failure: retry allowed");

        // 状态机：到期清理标志后可再次进入触发路径；pending 只在成功时才置位
        let mut p = IdleShutdown::new();
        p.shutdown_fail = Some((now, 1));
        assert!(IdleShutdown::retry_due(&p.shutdown_fail, now + Duration::from_secs(300)));
        p.shutdown_fail = None; // on_tick 到期清理动作
        assert!(!p.shutdown_pending, "failure must not latch shutdown_pending");
        // 失败返回 false → on_tick 不置 pending → 下轮 decide 仍可再次触发
        let fail_ret = { let dir = test_dir("p11_backoff_state");
            let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
            let log = wbox_core::events::EventLog::new(&dir);
            let env = TickEnv { snapshot: &snap, log: &log, app_dir: &dir,
                session_active: false, now: Instant::now() };
            p.record_shutdown_failure(&env, "os error 5", "启用失败(stub)")
        };
        assert!(!fail_ret);
        assert!(!p.shutdown_pending);
    }

    /// P11-2b 成功路径：启用 SeShutdownPrivilege → InitiateSystemShutdownExW 受理
    /// → 立即 AbortSystemShutdownW 撤销，绝不真关机。防真关机三重保险：
    /// 倒计时 3600s（非 1s）、受理后同步撤销、断言撤销成功（不留挂起关机）。
    /// 非提权上下文自动跳过（enable 失败时本用例无可测对象）。
    static SHUTDOWN_API_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn shutdown_success_aborts_immediately() {
        let _api_guard = SHUTDOWN_API_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if enable_shutdown_privilege().is_err() {
            eprintln!("skip: SeShutdownPrivilege not grantable in this context");
            return;
        }
        let dir = test_dir("p11_shutdown_ok");
        let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
        let log = wbox_core::events::EventLog::new(&dir);
        let env = TickEnv {
            snapshot: &snap, log: &log, app_dir: &dir,
            session_active: false, now: Instant::now(),
        };
        let mut p = IdleShutdown::new();
        p.conf.dry_run = false;
        p.conf.nas_shutdown = false;
        p.conf.countdown_sec = 3600; // 即使撤销失败也绝不在这台机器上 1 秒内真关机
        p.conf.shutdown_reason = "P11 unit test; aborts immediately".into();

        let ok = p.trigger_shutdown(&env);
        assert!(ok, "initiate must succeed after enabling privilege");
        // 立即撤销（同一函数体内，窗口为毫秒级），断言撤销成功
        unsafe {
            use windows::core::PCWSTR;
            let r = AbortSystemShutdownW(PCWSTR::null());
            assert!(
                r.is_ok(),
                "ABORT FAILED ({:?}): pending shutdown left behind, cancel manually now",
                r
            );
        }
        assert!(!p.shutdown_pending);
    }

    #[test]
    fn idle_secs_wraparound_handles_49_day_rollover() {
        assert_eq!(IdleShutdown::idle_secs_from_ticks(5_000, u32::MAX - 4_999), 10);
        assert_eq!(IdleShutdown::idle_secs_from_ticks(12_000, 2_000), 10);
    }

    #[test]
    fn age_of_dir_future_mtime_returns_zero() {
        let dir = test_dir("future_mtime");
        let file = dir.join("future.jsonl");
        std::fs::write(&file, "{}\n").unwrap();
        let future = SystemTime::now() + std::time::Duration::from_secs(3600);
        let f = std::fs::OpenOptions::new().write(true).open(&file).unwrap();
        f.set_modified(future).unwrap();
        drop(f);
        assert_eq!(age_of_dir(&dir), Some(0));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn hot_disable_clears_pending_and_retry_preserves_fail_count() {
        let _api_guard = SHUTDOWN_API_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = test_dir("hot_dis_retry");
        let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
        let log = wbox_core::events::EventLog::new(&dir);
        let env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: false,
            now: Instant::now(),
        };
        let mut p = IdleShutdown::new();
        p.record_shutdown_failure(&env, "err1", "stub");
        assert_eq!(p.shutdown_fail.unwrap().1, 1);
        p.record_shutdown_failure(&env, "err2", "stub");
        assert_eq!(p.shutdown_fail.unwrap().1, 2);

        p.shutdown_pending = true;
        p.armed = true;
        p.quiet_since = Some(Instant::now());
        let mut cfg = wbox_core::config::Config::default();
        cfg.idle_shutdown.enabled = false;
        p.on_config(&cfg);
        assert!(!p.shutdown_pending);
        assert!(!p.armed);
        assert!(p.quiet_since.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}