// 四道闸门状态机：与 WBOX v2.18.2 常量对齐（Grace 180 / AceAge 300 / 静默 30 / Cooldown 600，每 60s 判定）
// 语义来源：AfterburnerGuard 项目卡片 L2「四道闸门（全满足才 CLEAN）」

use std::path::Path;

pub const GRACE_SEC: u64 = 180;
pub const ACE_AGE_MIN_SEC: u64 = 300;
pub const QUIET_SEC: u64 = 30;
pub const COOLDOWN_SEC: u64 = 600;
pub const TICK_SEC: u64 = 60;

/// 主循环相位：游戏会话中(Active) → 会话结束后宽限期(Grace) → 闲置(Idle，才允许判定清理)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Phase {
    Active,
    Grace,
    Idle,
}

pub struct GateInput {
    pub phase: Phase,
    /// grace 剩余秒数；phase=Grace 时为 Some，其他相位 None
    pub grace_left_sec: Option<u64>,
    /// 有 blocker 进程（如 ClientBrowser / 游戏加载器）存活
    pub blocker_running: bool,
    /// ACE 服务连续存活秒数；None 视为 YOUNG（WBOX 约定：age is None 也 YOUNG）
    pub ace_age_sec: Option<u64>,
    /// observe() 后静默秒数；None = 未观测
    pub quiet_sec: Option<u64>,
    /// 冷却剩余秒数（ace_state.json 落盘恢复）
    pub cooldown_left_sec: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    /// 四道闸门全过，可以执行清理/停服
    Clean,
    /// 被某道闸门拦下，给出原因（写日志用，界面禁技术黑话由调用方处理）
    Blocked(&'static str),
}

/// 每 tick 调用一次（TICK_SEC=60 或 WMI 事件唤醒）。判定一行不改，只做移植。
pub fn evaluate(i: &GateInput) -> Verdict {
    if i.phase == Phase::Active {
        return Verdict::Blocked("session_active");
    }
    if i.phase == Phase::Grace {
        let left = i.grace_left_sec.unwrap_or(GRACE_SEC);
        if left > 0 {
            return Verdict::Blocked("grace");
        }
    }
    // 闸门 1：无 blocker
    if i.blocker_running {
        return Verdict::Blocked("blocker");
    }
    // 闸门 2：ACE 存活 >= 300s，None 也算 YOUNG
    match i.ace_age_sec {
        Some(age) if age >= ACE_AGE_MIN_SEC => {}
        _ => return Verdict::Blocked("ace_young"),
    }
    // 闸门 3：observe() 后静默 30s
    match i.quiet_sec {
        Some(q) if q >= QUIET_SEC => {}
        _ => return Verdict::Blocked("not_quiet"),
    }
    // 闸门 4：不在冷却期
    if i.cooldown_left_sec > 0 {
        return Verdict::Blocked("cooldown");
    }
    Verdict::Clean
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> GateInput {
        GateInput {
            phase: Phase::Idle,
            grace_left_sec: None,
            blocker_running: false,
            ace_age_sec: Some(ACE_AGE_MIN_SEC),
            quiet_sec: Some(QUIET_SEC),
            cooldown_left_sec: 0,
        }
    }

    #[test]
    fn all_gates_pass_is_clean() {
        assert_eq!(evaluate(&base()), Verdict::Clean);
    }

    #[test]
    fn session_active_blocks() {
        let mut i = base();
        i.phase = Phase::Active;
        assert_eq!(evaluate(&i), Verdict::Blocked("session_active"));
    }

    #[test]
    fn grace_blocks_until_expired() {
        let mut i = base();
        i.phase = Phase::Grace;
        i.grace_left_sec = Some(1);
        assert_eq!(evaluate(&i), Verdict::Blocked("grace"));
        i.grace_left_sec = Some(0);
        assert_eq!(evaluate(&i), Verdict::Clean);
    }

    #[test]
    fn blocker_blocks() {
        let mut i = base();
        i.blocker_running = true;
        assert_eq!(evaluate(&i), Verdict::Blocked("blocker"));
    }

    #[test]
    fn ace_age_none_is_young() {
        let mut i = base();
        i.ace_age_sec = None;
        assert_eq!(evaluate(&i), Verdict::Blocked("ace_young"));
        i.ace_age_sec = Some(ACE_AGE_MIN_SEC - 1);
        assert_eq!(evaluate(&i), Verdict::Blocked("ace_young"));
        i.ace_age_sec = Some(ACE_AGE_MIN_SEC);
        assert_eq!(evaluate(&i), Verdict::Clean);
    }

    #[test]
    fn quiet_and_cooldown_gates() {
        let mut i = base();
        i.quiet_sec = None;
        assert_eq!(evaluate(&i), Verdict::Blocked("not_quiet"));
        i.quiet_sec = Some(QUIET_SEC - 1);
        assert_eq!(evaluate(&i), Verdict::Blocked("not_quiet"));
        i.quiet_sec = Some(QUIET_SEC);
        i.cooldown_left_sec = 1;
        assert_eq!(evaluate(&i), Verdict::Blocked("cooldown"));
        i.cooldown_left_sec = 0;
        assert_eq!(evaluate(&i), Verdict::Clean);
    }

    #[test]
    fn constants_match_wbox_v2_18_2() {
        assert_eq!((GRACE_SEC, ACE_AGE_MIN_SEC, QUIET_SEC, COOLDOWN_SEC, TICK_SEC), (180, 300, 30, 600, 60));
    }
}

/// 纯函数：按最近清理时间戳与冷却锚点计算剩余冷却秒数（便于内存单测）。
pub fn cooldown_left_from_ts(last: f64, now: f64, cooldown_sec: u64) -> u64 {
    if last <= 0.0 {
        return 0;
    }
    let elapsed = now - last;
    if elapsed < 0.0 {
        return cooldown_sec;
    }
    let remain = cooldown_sec as f64 - elapsed;
    if remain <= 0.0 { 0 } else { remain.ceil() as u64 }
}

/// 闸门 4 的剩余冷却：经平台状态抽象（P0-1）注入最近清理时间戳，核心规则层不直接读文件。
pub fn cooldown_left_sec_with(
    source: &dyn crate::platform::AceStateSource,
    app_dir: &Path,
    cooldown_sec: u64,
) -> u64 {
    let last = source.last_clean_ts(app_dir).unwrap_or(0.0);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0);
    cooldown_left_from_ts(last, now, cooldown_sec)
}

/// 兼容入口：使用平台默认状态来源；宿主可通过 `cooldown_left_sec_with` 注入自有状态。
pub fn cooldown_left_sec(app_dir: &Path, cooldown_sec: u64) -> u64 {
    cooldown_left_sec_with(crate::platform::default_ace_state_source(), app_dir, cooldown_sec)
}

#[cfg(test)]
mod platform_mock_tests {
    use super::*;

    struct MockAceStateSource(Option<f64>);

    impl crate::platform::AceStateSource for MockAceStateSource {
        fn last_clean_ts(&self, _app_dir: &Path) -> Option<f64> {
            self.0
        }
    }

    #[test]
    fn cooldown_rules_use_in_memory_platform_state() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs_f64();
        let mock = MockAceStateSource(Some(now - 10.0));
        let left = cooldown_left_sec_with(&mock, Path::new("unused"), 600);
        assert!(left > 0 && left <= 600, "冷却剩余应落在 (0,600]：{}", left);
        assert_eq!(
            cooldown_left_sec_with(&MockAceStateSource(None), Path::new("unused"), 600),
            0
        );
        assert_eq!(cooldown_left_from_ts(1000.0, 1010.0, 600), 590);
        assert_eq!(cooldown_left_from_ts(1000.0, 1600.0, 600), 0);
        assert_eq!(cooldown_left_from_ts(2000.0, 1000.0, 600), 600);
    }
}
