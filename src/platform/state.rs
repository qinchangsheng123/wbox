//! 宿主状态契约/适配（P1-1）：插件私有状态文件的读取与诊断清单集中在此，
//! 核心规则模块与主入口不再散落解析这些文件。

use std::path::Path;

/// 宿主业务任务名与回退策略（P2-3：不进入 guardctl 平台控制层）。
pub const GUARD_TASK_NAME: &str = "WBOX-RS";
pub const GUARD_LEGACY_TEST_TASK_NAME: &str = "WBOX-RS-TEST";

/// 纯策略：主任务存在优先用主任务；否则旧测试任务存在则兼容回退；都没有仍返回主任务名。
pub fn pick_guard_task(has_prod: bool, has_test: bool) -> &'static str {
    if has_prod {
        GUARD_TASK_NAME
    } else if has_test {
        GUARD_LEGACY_TEST_TASK_NAME
    } else {
        GUARD_TASK_NAME
    }
}

/// 运行期解析实际守护计划任务名（优先 WBOX-RS，兼容旧测试环境 WBOX-RS-TEST）。
pub fn resolve_guard_task() -> &'static str {
    let has_prod = matches!(crate::guardctl::query_task_state_com(GUARD_TASK_NAME), Ok((true, _)));
    if has_prod {
        return GUARD_TASK_NAME;
    }
    let has_test =
        matches!(crate::guardctl::query_task_state_com(GUARD_LEGACY_TEST_TASK_NAME), Ok((true, _)));
    pick_guard_task(has_prod, has_test)
}

/// 插件私有状态文件清单（相对 app_dir/data）：由宿主显式传给诊断打包接口，
/// guardctl 不再硬编码业务文件名列表。
pub const PLUGIN_PRIVATE_STATE_FILES: &[&str] = &[
    "hud.json",
    "ace_decisions.json",
    "ace_state.json",
    "ace_recovery.json",
    "local_ai_ready.json",
];

/// 诊断包需要的插件私有 data 文件清单（宿主元数据契约）。
pub fn plugin_state_files() -> &'static [&'static str] {
    PLUGIN_PRIVATE_STATE_FILES
}

/// 读取 plugin-ace 落盘的最近一次 ACE 清理时间戳（data/ace_state.json 的 last_clean_ts）。
/// 核心闸门不再直接读文件，由宿主读取后把数值注入 gates::cooldown_left_sec。
pub fn ace_last_clean_ts(app_dir: &Path) -> Option<f64> {
    let text = std::fs::read_to_string(app_dir.join("data").join("ace_state.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("last_clean_ts").and_then(|x| x.as_f64())
}

/// 当前 epoch 秒（f64），供冷却规则计算注入。
pub fn now_secs_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// P10/v0.9.14：读 idle_shutdown 关机失败告警（shutdown_alert.tmp）。
/// 1 小时内有效 → (degraded=true, 累计失败次数)；读不到/过期/损坏 = 无告警。
pub fn read_shutdown_alert(path: &Path) -> (bool, u64) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return (false, 0);
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return (false, 0);
    };
    let ts = v["ts"].as_u64().unwrap_or(0);
    let count = v["count"].as_u64().unwrap_or(1);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if now.saturating_sub(ts) < 3600 {
        (true, count.max(1))
    } else {
        (false, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pick_guard_task_prefers_primary_over_legacy_test() {
        assert_eq!(pick_guard_task(true, true), GUARD_TASK_NAME);
        assert_eq!(pick_guard_task(true, false), GUARD_TASK_NAME);
        assert_eq!(pick_guard_task(false, true), GUARD_LEGACY_TEST_TASK_NAME);
        assert_eq!(pick_guard_task(false, false), GUARD_TASK_NAME);
    }
}
