//! 插件 manifest 元数据（P2-1：面板只消费守护侧经命名管道返回的元数据快照）。
//!
//! 行顺序、名称、版本、tip、toggle、设置项文案/顺序/范围/选项与 enabled 状态
//! 均由守护侧从 `plugins/*.zip` 的 plugin.json + 当前 config + 生产默认值统一生成；
//! 面板经 `plugin_list` 管道命令获取，不再本地扫 zip，也不复刻启用判定。

use serde_json::Value;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// 生产 manifest.settings 默认只展开前 3 项（INLINE_MAX = 3）
pub const INLINE_MAX: usize = 3;
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum SettingType {
    Bool,
    Int,
    Choice,
    Path,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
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

#[derive(Clone, Debug, Serialize, Deserialize)]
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
    /// 由守护按当前 config（含生产默认值回落）判定的启用状态（P0-4/P2-1）
    pub enabled: bool,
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
        enabled: false,
    })
}

/// 由原始 manifest 列表 + 默认值构造元数据并按 order/id 排序（守护侧元数据服务复用）。
/// `app_dir` 仅用于按 manifest.dynamic_settings_file 读取插件生成的动态设置项（如 idle_shutdown 的 Agent 勾选清单）。
pub fn parse_manifests(manifests: &[Value], defaults: &Value, app_dir: &Path) -> Vec<PluginMeta> {
    let mut metas: Vec<PluginMeta> = manifests
        .iter()
        .filter_map(|raw| parse_meta(raw, defaults, Some(app_dir)))
        .collect();
    metas.sort_by(|a, b| a.order.cmp(&b.order).then_with(|| a.id.cmp(&b.id)));
    metas
}

fn parse_plugin_list_reply(reply: Value) -> Result<Vec<PluginMeta>, String> {
    let plugins = reply
        .get("plugins")
        .cloned()
        .ok_or_else(|| "守护响应缺少 plugins 字段".to_string())?;
    serde_json::from_value(plugins).map_err(|e| format!("插件元数据解析失败: {}", e))
}

/// P0-4/P2-1：面板插件清单经命名管道向守护查询（元数据、默认值与 enabled 均由守护侧计算）。
/// 面板生产路径统一走 `load_for_panel`（含离线只读回退）；本函数保留供单测校验在线解析与离线报错语义。
#[cfg(test)]
pub fn load_from_daemon(pipe_name: &str) -> Result<Vec<PluginMeta>, String> {
    let reply = crate::store::daemon_command(
        pipe_name,
        serde_json::json!({"cmd": "plugin_list"}),
        "读取插件列表",
    )?;
    parse_plugin_list_reply(reply)
}

/// 面板读取插件清单：在线优先走命名管道 `plugin_list`；仅当管道明确打开失败（守护未运行）
/// 时只读回退调用组合根 `build_plugin_metadata` 展示本地已安装插件清单与启用状态；
/// 权限拒绝、管道忙、超时、非法响应、命令级失败一律严格报错且不回退。
pub fn load_for_panel(
    pipe_name: &str,
    app_dir: &Path,
    cfg_path: &Path,
) -> Result<Vec<PluginMeta>, String> {
    match crate::pipe::client_json(pipe_name, &serde_json::json!({"cmd": "plugin_list"})) {
        Ok(reply) => {
            if reply.get("ok").and_then(Value::as_bool) == Some(false) {
                return Err(crate::pipe::reply_error_message(&reply));
            }
            parse_plugin_list_reply(reply)
        }
        Err(err) => {
            if !crate::store::pipe_not_connected(&err) {
                return Err(crate::store::map_pipe_error(&err, "读取插件列表"));
            }
            eprintln!("[gui] 守护未运行，已按本地已安装插件清单只读展示");
            crate::commands::build_plugin_metadata(app_dir, cfg_path)
        }
    }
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
        // 默认值由守护侧传入；这里只验证 manifest 解析使用传入 defaults 的语义
        let defaults = serde_json::json!({
            "afterburner_path": "",
            "manage_rtss": true,
            "ace_throttle": {"delay_sec": 20},
            "desktop_hud": {"position": "top-right"}
        });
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
        let defaults = serde_json::json!({});
        let m = parse_meta(&serde_json::json!({"id": "third_party"}), &defaults, None).unwrap();
        assert_eq!(m.name, "third_party");
        assert_eq!(m.icon, "dot");
        assert_eq!(m.toggle, vec!["third_party_enabled"]);
    }

    #[test]
    fn parse_manifests_sorts_by_order_then_id() {
        let manifests = vec![
            serde_json::json!({"id": "b", "order": 10}),
            serde_json::json!({"id": "a", "order": 10}),
            serde_json::json!({"id": "z", "order": 1}),
        ];
        let metas = parse_manifests(&manifests, &serde_json::json!({}), Path::new("."));
        let ids: Vec<&str> = metas.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["z", "a", "b"]);
    }

    #[test]
    fn daemon_metadata_json_roundtrips_into_plugin_meta() {
        let defaults = serde_json::json!({"ace_throttle": {"delay_sec": 20}});
        let m = parse_meta(&manifest("demo"), &defaults, None).unwrap();
        let mut m = m;
        m.enabled = true;
        let v = serde_json::to_value(&m).expect("PluginMeta 必须可序列化给面板");
        let back: PluginMeta = serde_json::from_value(v).expect("面板必须可反序列化守护元数据");
        assert_eq!(back.id, "demo");
        assert_eq!(back.name, "测试");
        assert!(back.enabled, "enabled 必须随守护元数据往返");
        assert_eq!(back.settings.len(), 4);
        assert_eq!(back.settings[2].default, "20");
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
        let defaults = serde_json::json!({
            "afterburner_path": "",
            "manage_rtss": true,
            "ace_throttle": {"delay_sec": 20},
            "desktop_hud": {"position": "top-right"}
        });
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
        let defaults = serde_json::json!({});
        for bad in ["../escape.json", "C:\\abs.json", "/etc/passwd", ""] {
            assert!(load_dynamic_settings(&dir, bad, &defaults).is_empty(), "bad={bad}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn unique_pipe(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        format!(
            r"\\.\pipe\wbox-rs-reg-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        )
    }

    #[test]
    fn load_from_daemon_sends_plugin_list_and_parses_metadata() {
        let pipe = unique_pipe("list");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None::<Value>));
        let seen_srv = std::sync::Arc::clone(&seen);
        crate::pipe::serve_forever_with(&pipe, |_| {}, move |text| {
            *seen_srv.lock().unwrap() = serde_json::from_str(text).ok();
            serde_json::json!({
                "ok": true,
                "plugins": [{
                    "id": "demo",
                    "name": "演示插件",
                    "version": "1.2.3",
                    "icon": "dot",
                    "order": 10,
                    "tip": "提示",
                    "toggle": ["demo_enabled"],
                    "settings": [],
                    "requires_admin": false,
                    "publisher": "WBOX",
                    "homepage": "",
                    "permissions": [],
                    "description": "",
                    "builtin": false,
                    "enabled": true
                }]
            })
            .to_string()
        });
        std::thread::sleep(std::time::Duration::from_millis(80));

        let list = load_from_daemon(&pipe).expect("plugin_list 响应应解析为 PluginMeta");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "demo");
        assert_eq!(list[0].name, "演示插件");
        assert!(list[0].enabled);
        let req = seen.lock().unwrap().clone().expect("守护应收到 JSON 请求");
        assert_eq!(req["cmd"], "plugin_list");
    }

    #[test]
    fn load_from_daemon_offline_pipe_returns_actionable_err() {
        let pipe = unique_pipe("missing");
        let err = load_from_daemon(&pipe).expect_err("守护未运行必须返回 Err 而非空列表");
        assert!(err.contains("守护未运行"), "离线错误应可提示用户: {err}");
    }

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        use std::io::Write;
        let f = std::fs::File::create(path).unwrap();
        let mut z = zip::ZipWriter::new(f);
        let opt: zip::write::SimpleFileOptions = Default::default();
        for (name, data) in entries {
            z.start_file(*name, opt).unwrap();
            z.write_all(data).unwrap();
        }
        z.finish().unwrap();
    }

    #[test]
    fn load_for_panel_offline_falls_back_to_local_metadata() {
        let dir = std::env::temp_dir().join(format!("wbox-reg-panel-offline-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        let manifest = serde_json::json!({
            "id": "demo", "name": "本地插件", "version": "1.2.3", "icon": "dot",
            "order": 5, "tip": "提示", "toggle": ["demo_enabled"],
            "settings": [{"key": "demo_enabled", "type": "bool", "label": "开关"}]
        });
        make_zip(
            &plugins.join("demo-1.2.3.zip"),
            &[("plugin.json", manifest.to_string().as_bytes())],
        );
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"demo_enabled":true}"#).unwrap();
        let pipe = unique_pipe("panel-offline");

        let list = load_for_panel(&pipe, &dir, &cfg_path).expect("守护离线应只读回退本地插件清单");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "demo");
        assert_eq!(list[0].name, "本地插件");
        assert_eq!(list[0].version, "1.2.3");
        assert!(list[0].enabled, "离线回退必须按本地配置正确计算启用状态");

        let direct = crate::commands::build_plugin_metadata(&dir, &cfg_path).unwrap();
        assert_eq!(direct.len(), list.len());
        assert_eq!(direct[0].id, list[0].id);
        assert_eq!(direct[0].name, list[0].name);
        assert_eq!(direct[0].version, list[0].version);
        assert_eq!(direct[0].enabled, list[0].enabled);
        assert_eq!(direct[0].order, list[0].order);
        assert_eq!(direct[0].settings.len(), list[0].settings.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_for_panel_command_failure_does_not_fallback() {
        let dir = std::env::temp_dir().join(format!("wbox-reg-panel-cmdfail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        make_zip(
            &plugins.join("local-1.0.0.zip"),
            &[("plugin.json", br#"{"id":"local","version":"1.0.0"}"#)],
        );
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, "{}").unwrap();

        let pipe = unique_pipe("panel-cmdfail");
        crate::pipe::serve_forever_with(
            &pipe,
            |_| {},
            |_text| r#"{"ok":false,"error":"模拟命令失败"}"#.to_string(),
        );
        std::thread::sleep(std::time::Duration::from_millis(80));
        let err = load_for_panel(&pipe, &dir, &cfg_path)
            .expect_err("命令级失败必须严格报错，不得回退本地清单");
        assert!(err.contains("模拟命令失败"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_for_panel_bad_json_does_not_fallback() {
        let dir = std::env::temp_dir().join(format!("wbox-reg-panel-badjson-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        make_zip(
            &plugins.join("local-1.0.0.zip"),
            &[("plugin.json", br#"{"id":"local","version":"1.0.0"}"#)],
        );
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, "{}").unwrap();

        let pipe = unique_pipe("panel-badjson");
        crate::pipe::serve_forever_with(&pipe, |_| {}, |_text| "not-json".to_string());
        std::thread::sleep(std::time::Duration::from_millis(80));
        let err = load_for_panel(&pipe, &dir, &cfg_path)
            .expect_err("非法响应必须严格报错，不得回退本地清单");
        assert!(err.contains("读取插件列表失败"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_for_panel_auth_error_includes_code_and_does_not_fallback() {
        let dir = std::env::temp_dir().join(format!(
            "wbox-reg-panel-auth-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        make_zip(
            &plugins.join("local-1.0.0.zip"),
            &[("plugin.json", br#"{"id":"local","version":"1.0.0"}"#)],
        );
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, "{}").unwrap();
        let pipe = unique_pipe("panel-auth");
        crate::pipe::serve_forever_with(&pipe, |_| {}, |_text| {
            r#"{"ok":false,"code":"AUTH_REQUIRED","error":"该读取需要会话令牌"}"#.to_string()
        });
        std::thread::sleep(std::time::Duration::from_millis(80));
        let err = load_for_panel(&pipe, &dir, &cfg_path)
            .expect_err("鉴权失败必须显式报错，不得静默回退离线清单");
        assert!(err.contains("AUTH_REQUIRED"), "{}", err);
        assert!(err.contains("需要会话令牌"), "{}", err);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
