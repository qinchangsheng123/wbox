//! 插件 manifest 元数据（运行期动态发现，对齐生产 plugin_host.discover/parse_manifest）。
//!
//! 行顺序、名称、版本、tip、toggle、设置项文案/顺序/范围/选项都来自
//! `plugins/*.zip` 里的 plugin.json；不再在 UI 层写死 8 个官方插件。
//! 安装一个带完整 manifest 的第三方插件，面板会直接多一行；卸载后该行消失。

use serde_json::Value;
use std::path::Path;
use wbox_core::config::Config;

/// 生产 manifest.settings 默认只展开前 3 项（INLINE_MAX = 3）
pub const INLINE_MAX: usize = 3;
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SettingType {
    Bool,
    Int,
    Choice,
    Path,
}

#[derive(Clone, Debug)]
pub struct SettingSpec {
    pub key: String,
    pub label: String,
    pub typ: SettingType,
    pub hint: String,
    /// 统一用字符串表达：bool "true"/"false"，int 十进制，choice 选项值，path 空串
    pub default: String,
    pub min: i64,
    pub max: i64,
    pub step: i64,
    pub unit: String,
    pub options: Vec<(String, String)>,
}

impl SettingSpec {
    pub fn int_default(&self) -> i64 {
        self.default.parse().unwrap_or(self.min)
    }
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct PluginMeta {
    pub id: String,
    pub name: String,
    pub version: String,
    pub icon: String,
    pub order: u32,
    pub tip: String,
    pub toggle: Vec<String>,
    pub settings: Vec<SettingSpec>,
    pub requires_admin: bool,
    pub publisher: String,
    pub homepage: String,
    pub permissions: Vec<String>,
    pub description: String,
    pub builtin: bool,
}

fn text(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").to_string()
}

fn strings(v: &Value, key: &str) -> Vec<String> {
    v.get(key)
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|x| x.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default()
}

fn lookup<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    let mut cur = v;
    for k in path.split('.') {
        cur = cur.get(k)?;
    }
    Some(cur)
}

fn default_text_from_defaults(defaults: &Value, key: &str) -> Option<String> {
    let v = lookup(defaults, key)?;
    match v {
        Value::String(s) => Some(s.clone()),
        Value::Bool(b) => Some(b.to_string()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn parse_setting(raw: &Value, defaults: &Value) -> Option<SettingSpec> {
    let key = text(raw, "key");
    if key.is_empty() {
        return None;
    }
    let typ = match text(raw, "type").as_str() {
        "bool" => SettingType::Bool,
        "int" => SettingType::Int,
        "choice" => SettingType::Choice,
        "path" => SettingType::Path,
        _ => return None,
    };
    let label = {
        let l = text(raw, "label");
        if l.is_empty() { key.clone() } else { l }
    };
    let hint = text(raw, "hint");
    let unit = text(raw, "unit");
    let min = raw.get("min").and_then(|x| x.as_i64()).unwrap_or(0);
    let max = raw.get("max").and_then(|x| x.as_i64()).unwrap_or(if typ == SettingType::Int { i64::MAX } else { 0 });
    let step = raw.get("step").and_then(|x| x.as_i64()).unwrap_or(1);
    let options: Vec<(String, String)> = raw
        .get("options")
        .and_then(|x| x.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    let value = o.get("value").and_then(|x| x.as_str())?;
                    let label = o.get("label").and_then(|x| x.as_str()).unwrap_or(value);
                    Some((value.to_string(), label.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let manifest_default = raw.get("default");
    let default = match typ {
        SettingType::Bool => manifest_default
            .and_then(|x| x.as_bool())
            .or_else(|| lookup(defaults, &key).and_then(|x| x.as_bool()))
            .unwrap_or(false)
            .to_string(),
        SettingType::Int => {
            let value = manifest_default
                .and_then(|x| x.as_i64())
                .or_else(|| lookup(defaults, &key).and_then(|x| x.as_i64()))
                .unwrap_or(min);
            value.clamp(min, max).to_string()
        }
        SettingType::Choice => {
            let wanted = manifest_default
                .and_then(|x| x.as_str())
                .map(|s| s.to_string())
                .or_else(|| default_text_from_defaults(defaults, &key));
            match wanted {
                Some(s) if options.iter().any(|(v, _)| v == &s) => s,
                _ => options.first().map(|(v, _)| v.clone()).unwrap_or_default(),
            }
        }
        SettingType::Path => manifest_default
            .and_then(|x| x.as_str())
            .map(|s| s.to_string())
            .or_else(|| default_text_from_defaults(defaults, &key))
            .unwrap_or_default(),
    };
    Some(SettingSpec {
        key,
        label,
        typ,
        hint,
        default,
        min,
        max,
        step,
        unit,
        options,
    })
}

fn load_dynamic_settings(app_dir: &Path, rel: &str, defaults: &Value) -> Vec<SettingSpec> {
    let trimmed = rel.trim();
    if trimmed.is_empty() || trimmed.contains(':') || trimmed.starts_with('/') || trimmed.starts_with('\\') {
        return Vec::new();
    }
    let rel_path = Path::new(trimmed);
    if !rel_path.components().all(|c| matches!(c, std::path::Component::Normal(_))) {
        return Vec::new();
    }
    let Ok(text) = std::fs::read_to_string(app_dir.join(rel_path)) else {
        return Vec::new();
    };
    let Ok(v) = serde_json::from_str::<Value>(&text) else {
        return Vec::new();
    };
    v.get("settings")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(|s| parse_setting(s, defaults)).collect())
        .unwrap_or_default()
}

fn parse_meta(raw: &Value, defaults: &Value, app_dir: Option<&Path>) -> Option<PluginMeta> {
    let id = text(raw, "id");
    if id.is_empty() {
        return None;
    }
    let name = {
        let n = text(raw, "name");
        if n.is_empty() { id.clone() } else { n }
    };
    let version = {
        let v = text(raw, "version");
        if v.is_empty() { "0.0.0".to_string() } else { v }
    };
    let icon = {
        let i = text(raw, "icon");
        if i.is_empty() { "dot".to_string() } else { i }
    };
    let order = raw.get("order").and_then(|x| x.as_u64()).unwrap_or(50) as u32;
    let description = text(raw, "description");
    let tip = {
        let t = text(raw, "tip");
        if t.is_empty() { description.clone() } else { t }
    };
    let mut toggle = strings(raw, "toggle");
    if toggle.is_empty() {
        toggle.push(format!("{}_enabled", id));
    }
    let mut settings: Vec<SettingSpec> = raw
        .get("settings")
        .and_then(|x| x.as_array())
        .map(|arr| arr.iter().filter_map(|s| parse_setting(s, defaults)).collect())
        .unwrap_or_default();
    if let (Some(dir), Some(rel)) = (app_dir, raw.get("dynamic_settings_file").and_then(|x| x.as_str())) {
        for spec in load_dynamic_settings(dir, rel, defaults) {
            if !settings.iter().any(|s| s.key == spec.key) {
                settings.push(spec);
            }
        }
    }
    Some(PluginMeta {
        id,
        name,
        version,
        icon,
        order,
        tip,
        toggle,
        settings,
        requires_admin: raw.get("requires_admin").and_then(|x| x.as_bool()).unwrap_or(false),
        publisher: text(raw, "publisher"),
        homepage: text(raw, "homepage"),
        permissions: strings(raw, "permissions"),
        description,
        builtin: raw.get("builtin").and_then(|x| x.as_bool()).unwrap_or(false),
    })
}

fn defaults_value() -> &'static Value {
    static DEFAULTS: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
    DEFAULTS.get_or_init(Config::production_defaults)
}

/// R11/UI-B2：按与守护 `Config::normalize` + `Config::production_defaults` 同一口径判定插件是否启用。
/// 优先读 manifest.toggle 显式键；缺键时回退对应嵌套键（如 `desktop_hud_enabled` → `desktop_hud.enabled`）；
/// 仍缺键时回落 `Config::production_defaults()` 的真实默认值，消除空/缺键 config 下 GUI 全灰与守护全开相反的问题。
pub fn plugin_enabled_from_cfg(cfg: &crate::store::Snapshot, toggle: &[String]) -> bool {
    let defaults = defaults_value();
    toggle.iter().any(|k| {
        if let Some(v) = cfg.get_bool_opt(k) {
            return v;
        }
        if let Some(prefix) = k.strip_suffix("_enabled") {
            let nested = format!("{prefix}.enabled");
            if let Some(v) = cfg.get_bool_opt(&nested) {
                return v;
            }
        }
        lookup(defaults, k).and_then(|v| v.as_bool()).unwrap_or(false)
    })
}

/// 读取已安装插件包的 manifest 并按 order 排序（同 order 用 id 稳定排序）。
pub fn load(app_dir: &Path) -> Vec<PluginMeta> {
    let defaults = defaults_value();
    let mut metas: Vec<PluginMeta> = crate::plugins_loader::manifests(app_dir)
        .iter()
        .filter_map(|raw| parse_meta(raw, defaults, Some(app_dir)))
        .collect();
    metas.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
    metas
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(id: &str) -> Value {
        serde_json::json!({
            "id": id, "name": "测试", "version": "1.2.3", "icon": "pulse", "order": 5,
            "toggle": ["demo_enabled"], "requires_admin": true, "publisher": "T",
            "permissions": ["process.watch", "window.close"],
            "tip": "提示", "settings": [
                {"key": "afterburner_path", "type": "path", "label": "路径"},
                {"key": "manage_rtss", "type": "bool", "label": "开关"},
                {"key": "ace_throttle.delay_sec", "type": "int", "label": "等待", "min": 0, "max": 60, "step": 5, "unit": "秒"},
                {"key": "desktop_hud.position", "type": "choice", "label": "位置", "options": [
                    {"value": "top-right", "label": "右上"}, {"value": "top-left", "label": "左上"}
                ]}
            ]
        })
    }

    #[test]
    fn parses_manifest_metadata_and_settings_defaults() {
        let defaults = Config::production_defaults();
        let m = parse_meta(&manifest("demo"), &defaults, None).unwrap();
        assert_eq!(m.id, "demo");
        assert_eq!(m.version, "1.2.3");
        assert!(m.requires_admin);
        assert_eq!(m.permissions, vec!["process.watch", "window.close"]);
        assert_eq!(m.settings.len(), 4);
        assert_eq!(m.settings[0].default, "");
        assert_eq!(m.settings[1].default, "true");
        assert_eq!(m.settings[2].default, "20");
        assert_eq!(m.settings[3].default, "top-right");
    }

    #[test]
    fn missing_name_and_icon_fall_back() {
        let defaults = Config::production_defaults();
        let m = parse_meta(&serde_json::json!({"id": "third_party"}), &defaults, None).unwrap();
        assert_eq!(m.name, "third_party");
        assert_eq!(m.icon, "dot");
        assert_eq!(m.toggle, vec!["third_party_enabled"]);
    }

    #[test]
    fn empty_config_matches_production_defaults_enabled() {
        let dir = std::env::temp_dir().join(format!("wbox-r11-uib2-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, "{}").unwrap();
        let snap = crate::store::Snapshot::new(&p);
        for key in [
            "afterburner_enabled",
            "gamepp.enabled",
            "desktop_hud_enabled",
            "shutdown_bin_enabled",
            "local_ai_enabled",
            "idle_shutdown_enabled",
            "popup_guard.enabled",
        ] {
            assert!(
                plugin_enabled_from_cfg(&snap, &[key.to_string()]),
                "缺键 config 下 {} 应与 Config::production_defaults() 一致为 true",
                key
            );
        }
        assert!(plugin_enabled_from_cfg(
            &snap,
            &["ace_cleanup.enabled".into(), "ace_throttle.enabled".into()]
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn nested_enabled_fallback_matches_daemon_normalize() {
        let dir = std::env::temp_dir().join(format!("wbox-r11-uib2-nest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(&p, r#"{"desktop_hud":{"enabled":false},"shutdown_bin":{"enabled":false}}"#).unwrap();
        let snap = crate::store::Snapshot::new(&p);
        assert!(!plugin_enabled_from_cfg(&snap, &["desktop_hud_enabled".into()]));
        assert!(!plugin_enabled_from_cfg(&snap, &["shutdown_bin_enabled".into()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dynamic_settings_file_appends_and_dedups() {
        let dir = std::env::temp_dir().join(format!("wbox-reg-dyn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("data")).unwrap();
        std::fs::write(
            dir.join("data").join("agents.json"),
            serde_json::json!({
                "settings": [
                    {"key": "manage_rtss", "type": "bool", "label": "重复键应跳过"},
                    {"key": "idle_shutdown.watch_codex", "type": "bool", "default": true, "label": "监视 Codex"}
                ]
            })
            .to_string(),
        )
        .unwrap();
        let mut raw = manifest("demo");
        raw["dynamic_settings_file"] = serde_json::json!("data/agents.json");
        let defaults = Config::production_defaults();
        let m = parse_meta(&raw, &defaults, Some(&dir)).unwrap();
        assert_eq!(m.settings.len(), 5);
        assert_eq!(m.settings[1].label, "开关");
        assert_eq!(m.settings[4].key, "idle_shutdown.watch_codex");
        assert_eq!(m.settings[4].default, "true");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dynamic_settings_file_rejects_traversal() {
        let dir = std::env::temp_dir().join(format!("wbox-reg-trav-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let defaults = Config::production_defaults();
        for bad in ["../escape.json", "C:\\abs.json", "/etc/passwd", ""] {
            assert!(load_dynamic_settings(&dir, bad, &defaults).is_empty(), "bad={bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
