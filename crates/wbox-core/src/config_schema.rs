//! 配置校验（对齐生产 src/config_schema.py）。
//!
//! 生产键名口径（脚本写顶层键、插件写嵌套段）在 Config::normalize 之前校验：
//! 能安全修正的就地修正（"6" -> 6、越界压到边界），修不了的用默认值回退，
//! 每一项记 {path, got, value, why}。未知键原样保留，校验失败不让守护起不来。
//!
//! 注意：本模块只处理配置 JSON 值，不向 Config 结构体加字段（插件 DLL 的隐式 ABI 红线）。
//! 依赖方向：config -> config_schema（单向）；本模块不引用 crate::config，默认值由调用方传入。

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Debug, Serialize)]
pub struct Issue {
    pub path: String,
    pub got: Value,
    pub value: Value,
    pub why: String,
}

#[derive(Clone, Copy)]
enum Kind {
    Bool,
    /// 安全关键布尔：只接受 JSON 布尔，字符串/数字等一律不自动转换并回退默认 false。
    StrictBool,
    Int,
    Float,
    List,
    Str,
    Enum(&'static [&'static str]),
}

#[derive(Clone, Copy)]
struct Rule {
    kind: Kind,
    lo: Option<f64>,
    hi: Option<f64>,
}

const fn bool_r() -> Rule { Rule { kind: Kind::Bool, lo: None, hi: None } }
const fn strict_bool_r() -> Rule { Rule { kind: Kind::StrictBool, lo: None, hi: None } }
const fn int_r(lo: f64, hi: f64) -> Rule { Rule { kind: Kind::Int, lo: Some(lo), hi: Some(hi) } }
const fn float_r(lo: f64, hi: f64) -> Rule { Rule { kind: Kind::Float, lo: Some(lo), hi: Some(hi) } }
const fn list_r() -> Rule { Rule { kind: Kind::List, lo: None, hi: None } }
const fn str_r() -> Rule { Rule { kind: Kind::Str, lo: None, hi: None } }
const fn enum_r(vals: &'static [&'static str]) -> Rule {
    Rule { kind: Kind::Enum(vals), lo: None, hi: None }
}

const HUD_POS: &[&str] = &[
    "top-right", "top-left", "bottom-right", "bottom-left",
    "top-center", "bottom-center", "left-center", "right-center", "custom",
];
const IDLE_WINDOW: &[&str] = &["night", "evening", "always"];
const PROTECT_MUST_HAVE: &[&str] = &["explorer.exe"];

/// 与生产 CORE_SPEC / PLUGIN_SPEC 逐项对应，并补齐 Rust 宿主实际读取的类型化字段
/// 与官方插件 manifest.settings 声明的字段，保证坏类型不会让 serde 整份配置反序列化失败。
static RULES: &[(&str, Rule)] = &[
    // ---- 生产 CORE_SPEC ----
    ("allow_unsigned_plugins", strict_bool_r()),
    ("poll_interval_sec", float_r(0.2, 60.0)),
    ("poll_fast_sec", float_r(0.1, 10.0)),
    ("exit_grace_sec", int_r(0.0, 300.0)),
    ("close_wait_sec", int_r(0.0, 120.0)),
    ("rescan_roots_sec", int_r(30.0, 86400.0)),
    ("log_max_kb", int_r(64.0, 8192.0)),
    ("min_game_exe_mb", float_r(0.0, 10240.0)),
    ("max_scan_depth", int_r(1.0, 32.0)),
    ("afterburner_path", str_r()),
    ("game_processes", list_r()),
    ("game_roots", list_r()),
    ("exclude_processes", list_r()),
    ("exclude_dir_keywords", list_r()),
    ("exclude_name_keywords", list_r()),
    ("rtss_processes", list_r()),
    ("force_close", bool_r()),
    ("manage_rtss", bool_r()),
    ("afterburner_enabled", bool_r()),
    ("desktop_hud_enabled", bool_r()),
    ("game_lib.enabled", bool_r()),
    ("game_lib.rescan_hours", int_r(1.0, 168.0)),
    ("game_lib.steam", bool_r()),
    ("game_lib.epic", bool_r()),
    ("game_lib.wegame", bool_r()),
    ("game_lib.gog", bool_r()),
    ("game_lib.ubisoft", bool_r()),
    ("ace_cleanup.enabled", bool_r()),
    ("ace_cleanup.grace_sec", int_r(0.0, 7200.0)),
    ("ace_cleanup.min_ace_age_sec", int_r(0.0, 7200.0)),
    ("ace_cleanup.quiet_after_update_sec", int_r(0.0, 600.0)),
    ("ace_cleanup.cooldown_sec", int_r(0.0, 86400.0)),
    ("ace_cleanup.eval_interval_sec", int_r(5.0, 3600.0)),
    ("ace_cleanup.max_idle_sec", int_r(60.0, 86400.0)),
    ("ace_cleanup.dry_run", bool_r()),
    ("ace_cleanup.ace_processes", list_r()),
    ("ace_cleanup.ace_services", list_r()),
    ("ace_cleanup.blockers", list_r()),
    ("ace_throttle.enabled", bool_r()),
    ("ace_throttle.delay_sec", int_r(0.0, 600.0)),
    ("ace_throttle.io_priority", int_r(0.0, 2.0)),
    ("ace_throttle.affinity_last_core", bool_r()),
    ("ace_throttle.processes", list_r()),
    ("ace_throttle.update_processes", list_r()),
    ("popup_guard.enabled", bool_r()),
    ("popup_guard.watch_sec", int_r(0.0, 3600.0)),
    ("popup_guard.early_close_enabled", bool_r()),
    ("popup_guard.early_max_tries", int_r(0.0, 100.0)),
    ("popup_guard.kill_tree", bool_r()),
    ("popup_guard.log_all_new", bool_r()),
    ("popup_guard.observe_only", bool_r()),
    ("popup_guard.process_names", list_r()),
    ("popup_guard.path_hints", list_r()),
    ("popup_guard.title_keywords", list_r()),
    ("popup_guard.path_keywords", list_r()),
    ("popup_guard.protect_names", list_r()),
    // ---- 生产 PLUGIN_SPEC ----
    ("gamepp.enabled", bool_r()),
    ("gamepp.path", str_r()),
    ("gamepp.manage_children", bool_r()),
    ("gamepp.force_close", bool_r()),
    ("gamepp.close_wait_sec", int_r(1.0, 120.0)),
    ("desktop_hud.refresh_ms", int_r(200.0, 10000.0)),
    ("desktop_hud.opacity", int_r(40.0, 255.0)),
    ("desktop_hud.font_size", int_r(9.0, 32.0)),
    ("desktop_hud.position", enum_r(HUD_POS)),
    ("desktop_hud.x", int_r(-100000.0, 100000.0)),
    ("desktop_hud.y", int_r(-100000.0, 100000.0)),
    // ---- 官方插件 manifest.settings 中的附加字段 ----
    ("ab_relaunch_sec", int_r(0.0, 300.0)),
    ("desktop_hud.show_cpu", bool_r()),
    ("desktop_hud.show_gpu", bool_r()),
    ("desktop_hud.show_vram", bool_r()),
    ("desktop_hud.show_ram", bool_r()),
    ("desktop_hud.show_cpu_freq", bool_r()),
    ("desktop_hud.show_gpu_freq", bool_r()),
    ("desktop_hud.pause_in_game", bool_r()),
    ("desktop_hud.desktop_only", bool_r()),
    ("desktop_hud.click_through", bool_r()),
    ("shutdown_bin_enabled", bool_r()),
    ("shutdown_bin.max_wait_sec", int_r(5.0, 60.0)),
    ("local_ai_enabled", bool_r()),
    ("local_ai.idle_timeout_sec", int_r(30.0, 600.0)),
    ("local_ai.startup_timeout_sec", int_r(60.0, 300.0)),
    ("local_ai.ctx_size", int_r(4096.0, 65536.0)),
    ("idle_shutdown_enabled", bool_r()),
    ("idle_shutdown.window", enum_r(IDLE_WINDOW)),
    ("idle_shutdown.idle_min", int_r(5.0, 60.0)),
    ("idle_shutdown.grace_sec", int_r(30.0, 300.0)),
    ("idle_shutdown.require_activity", bool_r()),
    // 废弃键（idle_shutdown v1.3.0 删了这两个设置项）：Config 布局冻结保留字段，
    // 校验规则留着，防旧配置里的坏类型把整份 serde 反序列化带崩。
    ("idle_shutdown.watch_doubao", bool_r()),
    ("idle_shutdown.nas_shutdown", bool_r()),
    // ---- Rust 宿主实际读取的其余类型化字段 ----
    ("afterburner.args", str_r()),
    ("gamepp.args", str_r()),
    ("desktop_hud.enabled", bool_r()),
    ("desktop_hud.margin", int_r(0.0, 400.0)),
    ("shutdown_bin.enabled", bool_r()),
    ("local_ai.enabled", bool_r()),
    ("local_ai.exe_path", str_r()),
    ("local_ai.model_path", str_r()),
    ("local_ai.mmproj_path", str_r()),
    ("local_ai.port", int_r(1.0, 65535.0)),
    ("local_ai.n_gpu_layers", int_r(0.0, 9999.0)),
    ("local_ai.probe_interval_sec", float_r(0.1, 60.0)),
    ("local_ai.signal_path", str_r()),
    ("idle_shutdown.enabled", bool_r()),
    ("idle_shutdown.require_idle_input", bool_r()),
    ("idle_shutdown.watch_workbuddy", bool_r()),
    ("idle_shutdown.watch_qoder", bool_r()),
    ("idle_shutdown.dry_run", bool_r()),
    ("idle_shutdown.poll_sec", int_r(0.0, 3600.0)),
    ("idle_shutdown.cpu_max", float_r(0.0, 100.0)),
    ("idle_shutdown.probe_processes", list_r()),
    ("idle_shutdown.nas_helper", str_r()),
    ("idle_shutdown.shutdown_reason", str_r()),
    ("watch_exes", list_r()),
    ("pipe_name", str_r()),
    ("tick_sec", int_r(1.0, 86400.0)),
    ("grace_sec", int_r(0.0, 86400.0)),
    ("ace_age_sec", int_r(0.0, 86400.0)),
    ("quiet_sec", int_r(0.0, 86400.0)),
    ("cooldown_sec", int_r(0.0, 86400.0)),
    ("notify_game_end", bool_r()),
    // C23：图标套件二选一；red 为测试版特色默认，black 与正式版一致。
    ("icon_style", enum_r(&["red", "black"])),
];

fn get_path<'a>(root: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = root;
    for k in path.split('.') {
        cur = cur.get(k)?;
    }
    Some(cur)
}

fn set_path(root: &mut Value, path: &str, val: Value) -> bool {
    let parts: Vec<&str> = path.split('.').collect();
    let mut cur = root;
    for (i, k) in parts.iter().enumerate() {
        if i == parts.len() - 1 {
            if !cur.is_object() { return false; }
            cur.as_object_mut().unwrap().insert((*k).to_string(), val);
            return true;
        }
        match cur.get_mut(*k) {
            Some(v) if v.is_object() => cur = v,
            _ => return false,
        }
    }
    false
}

fn as_num(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    if n.is_finite() { Some(n) } else { None }
}

fn coerce(value: &Value, rule: &Rule) -> (Option<Value>, Option<String>) {
    match rule.kind {
        Kind::Bool => match value {
            Value::Bool(b) => (Some(Value::Bool(*b)), None),
            Value::Number(n) if n.as_f64() == Some(0.0) || n.as_f64() == Some(1.0) => {
                (Some(Value::Bool(n.as_f64() == Some(1.0))), Some(format!("数值 {} 转布尔", value)))
            }
            Value::String(s) => {
                let t = s.trim().to_ascii_lowercase();
                if ["true", "1", "yes", "on", "开"].contains(&t.as_str()) {
                    (Some(Value::Bool(true)), Some(format!("字符串 {} 转布尔", value)))
                } else if ["false", "0", "no", "off", "关", ""].contains(&t.as_str()) {
                    (Some(Value::Bool(false)), Some(format!("字符串 {} 转布尔", value)))
                } else {
                    (None, Some(format!("需要布尔值，收到 {}", value)))
                }
            }
            _ => (None, Some(format!("需要布尔值，收到 {}", value))),
        },
        Kind::StrictBool => match value {
            Value::Bool(b) => (Some(Value::Bool(*b)), None),
            _ => (None, Some(format!("需要布尔值（不自动转换），收到 {}", value))),
        },
        Kind::Int | Kind::Float => {
            let n = match as_num(value) {
                Some(n) => n,
                None => return (None, Some(format!("不是数字：{}", value))),
            };
            let mut why: Option<String> = None;
            let mut out = if matches!(rule.kind, Kind::Int) { n.round() } else { n };
            if matches!(rule.kind, Kind::Int) {
                if value.is_string() {
                    why = Some(format!("字符串 {} 转整数", value));
                } else if value.is_f64() && (n - out).abs() > 1e-9 {
                    why = Some(format!("小数 {} 取整", value));
                }
            } else if value.is_string() {
                why = Some(format!("字符串 {} 转数字", value));
            }
            if let Some(lo) = rule.lo {
                if out < lo {
                    out = lo;
                    why = Some(format!("小于下限 {}，已提到下限", lo));
                }
            }
            if let Some(hi) = rule.hi {
                if out > hi {
                    out = hi;
                    why = Some(format!("大于上限 {}，已压到上限", hi));
                }
            }
            let val = if matches!(rule.kind, Kind::Int) {
                serde_json::json!(out as i64)
            } else {
                serde_json::json!(out)
            };
            (Some(val), why)
        }
        Kind::Enum(vals) => match value.as_str() {
            Some(s) if vals.contains(&s) => (Some(Value::String(s.to_string())), None),
            _ => (None, Some(format!("不在可选值 {:?} 内", vals))),
        },
        Kind::List => match value {
            Value::Array(items) => {
                let mut out = Vec::new();
                let mut dropped = 0usize;
                let mut trimmed = 0usize;
                for it in items {
                    if let Some(raw) = it.as_str() {
                        let s = raw.trim();
                        if !s.is_empty() {
                            if s.len() != raw.len() {
                                trimmed += 1;
                            }
                            out.push(Value::String(s.to_string()));
                            continue;
                        }
                    }
                    dropped += 1;
                }
                let why = if dropped > 0 {
                    Some(format!("丢弃 {} 个非字符串/空元素", dropped))
                } else if trimmed > 0 {
                    Some(format!("清理 {} 个列表项首尾空白", trimmed))
                } else {
                    None
                };
                (Some(Value::Array(out)), why)
            }
            _ => (None, Some("不是列表".into())),
        },
        Kind::Str => match value {
            Value::String(_) => (Some(value.clone()), None),
            Value::Null => (Some(Value::String(String::new())), Some("空值转空字符串".into())),
            other => (Some(Value::String(other.to_string())), Some(format!("非字符串 {} 转字符串", other))),
        },
    }
}

/// 校验并就地修正配置对象。`defaults` 为生产键名口径的默认值来源
/// （由 `Config::production_defaults()` 提供，避免本模块反向依赖 config）。
/// 返回问题列表（只包含被修正/回退的项）。
pub fn validate(root: &mut Value, defaults: &Value) -> Vec<Issue> {
    let mut issues = Vec::new();
    // 段不是对象：整段按默认对象处理，避免 serde 因一个坏段丢掉整份配置。
    let mut heads: Vec<&str> = Vec::new();
    for (path, _) in RULES {
        if let Some((head, _)) = path.split_once('.') {
            if !heads.contains(&head) {
                heads.push(head);
            }
        }
    }
    for head in heads {
        if let Some(v) = root.get(head) {
            if !v.is_object() {
                let got = v.clone();
                let fallback = defaults
                    .get(head)
                    .cloned()
                    .unwrap_or_else(|| serde_json::json!({}));
                if let Some(obj) = root.as_object_mut() {
                    obj.insert(head.to_string(), fallback.clone());
                }
                issues.push(Issue {
                    path: head.to_string(),
                    got,
                    value: fallback,
                    why: "段不是对象，整段被忽略".into(),
                });
            }
        }
    }
    for (path, rule) in RULES {
        let head = path.split('.').next().unwrap_or(path);
        if root.get(head).is_none() { continue; }
        if path.contains('.') && !root.get(head).map(|v| v.is_object()).unwrap_or(false) {
            issues.push(Issue {
                path: (*path).to_string(),
                got: root.get(head).cloned().unwrap_or(Value::Null),
                value: Value::Null,
                why: "段不是对象，整段被忽略".into(),
            });
            continue;
        }
        let got = match get_path(root, path) {
            Some(v) => v.clone(),
            None => continue,
        };
        let (new, why) = coerce(&got, rule);
        let Some(why) = why else { continue };
        let mut final_val = new.unwrap_or_else(|| {
            get_path(defaults, path).cloned().unwrap_or(Value::Null)
        });
        if matches!(rule.kind, Kind::StrictBool) {
            final_val = Value::Bool(final_val.as_bool().unwrap_or(false));
        }
        if set_path(root, path, final_val.clone()) {
            issues.push(Issue { path: (*path).to_string(), got, value: final_val, why });
        }
    }
    // popup_guard 保护名单硬底线：explorer.exe 必须留在名单里（与生产一致）
    if let Some(Value::Array(names)) = get_path(root, "popup_guard.protect_names").cloned() {
        let low: Vec<String> = names
            .iter()
            .filter_map(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase())
            .collect();
        let mut final_names = names.clone();
        let mut missing = Vec::new();
        for req in PROTECT_MUST_HAVE {
            if !low.iter().any(|n| n == req) {
                final_names.push(Value::String((*req).to_string()));
                missing.push(*req);
            }
        }
        if !missing.is_empty() {
            let _ = set_path(root, "popup_guard.protect_names", Value::Array(final_names.clone()));
            issues.push(Issue {
                path: "popup_guard.protect_names".into(),
                got: Value::Array(names),
                value: Value::Array(final_names),
                why: format!("补齐必需的保护项 {:?}", missing),
            });
        }
    }
    issues
}

/// 日志用一行描述。
pub fn describe(issues: &[Issue], limit: usize) -> String {
    let mut parts = Vec::new();
    for i in issues.iter().take(limit) {
        parts.push(format!("{}={}（{} -> {}）", i.path, i.got, i.why, i.value));
    }
    let mut out = parts.join("；");
    if issues.len() > limit {
        out.push_str(&format!(" 等 {} 项", issues.len()));
    }
    out
}

/// 同批问题日志去重键。
pub fn signature(issues: &[Issue]) -> String {
    issues.iter().map(|i| format!("{}:{}", i.path, i.why)).collect::<Vec<_>>().join("|")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 测试用默认值子集（与 Config::production_defaults() 对应；本模块保持不依赖 config）。
    fn test_defaults() -> Value {
        json!({
            "desktop_hud": { "position": "top-right" },
            "afterburner_enabled": true,
            "allow_unsigned_plugins": false,
            "tick_sec": 60,
            "poll_interval_sec": 2.0,
            "icon_style": "red"
        })
    }

    fn validate_t(root: &mut Value) -> Vec<Issue> {
        validate(root, &test_defaults())
    }

    #[test]
    fn coerces_string_int_and_clamps() {
        let mut v = json!({"ace_throttle": {"delay_sec": "999"}});
        let issues = validate_t(&mut v);
        assert_eq!(v["ace_throttle"]["delay_sec"], 600);
        assert!(issues.iter().any(|i| i.path == "ace_throttle.delay_sec"));
    }

    #[test]
    fn enum_and_bool_fallback_to_defaults() {
        let mut v = json!({"desktop_hud": {"position": "居中"}, "afterburner_enabled": "maybe"});
        let issues = validate_t(&mut v);
        assert_eq!(v["desktop_hud"]["position"], "top-right");
        assert_eq!(v["afterburner_enabled"], true);
        assert_eq!(issues.len(), 2);
    }

    #[test]
    fn list_filters_non_strings_and_unknown_keys_kept() {
        let mut v = json!({"rtss_processes": ["rtss.exe", 3, "", "  riva.exe "], "x_unknown": 7});
        let issues = validate_t(&mut v);
        assert_eq!(v["rtss_processes"], json!(["rtss.exe", "riva.exe"]));
        assert_eq!(v["x_unknown"], 7);
        assert_eq!(issues.len(), 1);
    }

    #[test]
    fn protect_names_gets_explorer_back() {
        let mut v = json!({"popup_guard": {"protect_names": ["qq.exe"]}});
        let issues = validate_t(&mut v);
        let names = v["popup_guard"]["protect_names"].as_array().unwrap();
        assert!(names.iter().any(|x| x == "explorer.exe"));
        assert!(issues.iter().any(|i| i.path == "popup_guard.protect_names"));
    }

    #[test]
    fn non_object_section_is_flagged_not_crash() {
        let mut v = json!({"desktop_hud": "oops"});
        let issues = validate_t(&mut v);
        assert!(issues.iter().any(|i| i.why.contains("段不是对象")));
        assert!(v["desktop_hud"].is_object());
        assert_eq!(v["desktop_hud"]["position"], "top-right");
    }

    #[test]
    fn icon_style_invalid_falls_back_to_red_and_is_flagged() {
        let mut v = json!({"icon_style": "blue"});
        let issues = validate_t(&mut v);
        assert_eq!(v["icon_style"], "red");
        assert!(
            issues.iter().any(|i| i.path == "icon_style" && i.got == json!("blue")),
            "invalid icon_style must be recorded: {issues:?}"
        );
        let mut ok = json!({"icon_style": "black"});
        let no_issues = validate_t(&mut ok);
        assert_eq!(ok["icon_style"], "black");
        assert!(!no_issues.iter().any(|i| i.path == "icon_style"));
    }

    #[test]
    fn non_finite_strings_fallback_and_trimmed_list_writes_back() {
        let mut v = json!({
            "tick_sec": "NaN",
            "poll_interval_sec": "inf",
            "rtss_processes": ["  rtss.exe  ", "afterburner.exe"]
        });
        let issues = validate_t(&mut v);
        assert_eq!(v["tick_sec"], 60);
        assert_eq!(v["poll_interval_sec"], 2.0);
        assert_eq!(v["rtss_processes"], json!(["rtss.exe", "afterburner.exe"]));
        assert!(issues.iter().any(|i| i.path == "tick_sec"));
        assert!(issues.iter().any(|i| i.path == "poll_interval_sec"));
        assert!(issues.iter().any(|i| i.path == "rtss_processes"));
    }

    #[test]
    fn allow_unsigned_plugins_requires_strict_bool_and_falls_back_false() {
        for bad in [
            json!("true"),
            json!("1"),
            json!(1),
            json!(0),
            json!(null),
            json!({}),
            json!([]),
        ] {
            let mut v = json!({"allow_unsigned_plugins": bad});
            let issues = validate_t(&mut v);
            assert_eq!(v["allow_unsigned_plugins"], false, "非法值必须回退 false: {bad}");
            assert!(
                issues.iter().any(|i| i.path == "allow_unsigned_plugins"),
                "非法值必须记录 Issue: {bad} -> {issues:?}"
            );
        }
        let mut ok = json!({"allow_unsigned_plugins": true});
        let issues = validate_t(&mut ok);
        assert_eq!(ok["allow_unsigned_plugins"], true);
        assert!(!issues.iter().any(|i| i.path == "allow_unsigned_plugins"));
        let mut off = json!({"allow_unsigned_plugins": false});
        let issues = validate_t(&mut off);
        assert_eq!(off["allow_unsigned_plugins"], false);
        assert!(issues.is_empty(), "缺省 false 不应产生 Issue: {issues:?}");
    }
}
