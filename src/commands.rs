// 守护侧命名管道命令分发与插件元数据组合根（从 main.rs 拆出，P5）。
// 鉴权策略与 plugin_list 缓存也在本模块集中实现。

use wbox_core::platform::daemon::{AUTH_FIELD, AUTH_INVALID, AUTH_REQUIRED};
use wbox_core::{config, config_schema, events};
use crate::{guardctl, plugins_loader, registry};

/// 守护侧命名管道命令上下文（入口与面板通过命令交互的共享状态）。
pub(crate) struct DaemonCtx {
    pub(crate) app_dir: std::path::PathBuf,
    pub(crate) cfg_path: std::path::PathBuf,
    pub(crate) config_refresh: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// 本守护会话随机令牌（启动时生成，校验写/控制命令）。
    pub(crate) auth_token: String,
    /// 守护日志：鉴权失败等安全事件写 EventLog。
    pub(crate) log: events::EventLog,
    /// plugin_list 响应缓存：按 config.json mtime/len + 插件目录指纹 + reload flag 失效。
    pub(crate) plugin_cache: std::sync::Arc<std::sync::Mutex<PluginListCache>>,
}

impl DaemonCtx {
    pub(crate) fn new(
        app_dir: std::path::PathBuf,
        cfg_path: std::path::PathBuf,
        config_refresh: std::sync::Arc<std::sync::atomic::AtomicBool>,
        auth_token: String,
    ) -> Self {
        let log = events::EventLog::new(&app_dir);
        DaemonCtx {
            app_dir,
            cfg_path,
            config_refresh,
            auth_token,
            log,
            plugin_cache: std::sync::Arc::new(std::sync::Mutex::new(PluginListCache::default())),
        }
    }
}

#[derive(Default)]
pub(crate) struct PluginListCache {
    key: String,
    reply: Option<serde_json::Value>,
    pub(crate) hits: u64,
    pub(crate) misses: u64,
}

fn parse_patch_items(
    req: &serde_json::Value,
) -> Result<Vec<(Vec<String>, serde_json::Value)>, String> {
    let arr = req
        .get("items")
        .and_then(|x| x.as_array())
        .ok_or_else(|| "config_patch 缺少 items 数组".to_string())?;
    let mut items = Vec::with_capacity(arr.len());
    for item in arr {
        let path = item
            .get("path")
            .and_then(|x| x.as_array())
            .ok_or_else(|| "config_patch item 缺少 path 数组".to_string())?;
        let mut segs = Vec::with_capacity(path.len());
        for seg in path {
            let s = seg
                .as_str()
                .ok_or_else(|| "config_patch path 元素必须是字符串".to_string())?;
            segs.push(s.to_string());
        }
        let value = item
            .get("value")
            .cloned()
            .ok_or_else(|| "config_patch item 缺少 value".to_string())?;
        items.push((segs, value));
    }
    Ok(items)
}

fn handle_config_get(
    path: &std::path::Path,
) -> Result<(serde_json::Value, Vec<config_schema::Issue>), String> {
    config::load_config_raw_validated(path)
}

fn lookup_json_path<'a>(v: &'a serde_json::Value, path: &str) -> Option<&'a serde_json::Value> {
    let mut cur = v;
    for key in path.split('.') {
        cur = cur.get(key)?;
    }
    Some(cur)
}

/// 守护侧按生产键/嵌套键/Config::production_defaults 同一口径判定插件启用状态。
fn plugin_enabled_in_config(
    cfg_raw: &serde_json::Value,
    toggle: &[String],
    defaults: &serde_json::Value,
) -> bool {
    toggle.iter().any(|k| {
        if let Some(v) = lookup_json_path(cfg_raw, k).and_then(|x| x.as_bool()) {
            return v;
        }
        if let Some(prefix) = k.strip_suffix("_enabled") {
            let nested = format!("{}.enabled", prefix);
            if let Some(v) = lookup_json_path(cfg_raw, &nested).and_then(|x| x.as_bool()) {
                return v;
            }
        }
        lookup_json_path(defaults, k)
            .and_then(|x| x.as_bool())
            .unwrap_or(false)
    })
}

/// 守护侧构造面板插件清单元数据（manifest 发现、默认值补全、enabled 判定均在此统一完成）。
/// 面板离线只读回退也复用本函数，保持插件清单构建的单一来源。
pub(crate) fn build_plugin_metadata(
    app_dir: &std::path::Path,
    cfg_path: &std::path::Path,
) -> Result<Vec<registry::PluginMeta>, String> {
    let manifests = plugins_loader::manifests(app_dir);
    let defaults = config::Config::production_defaults();
    let mut metas = registry::parse_manifests(&manifests, &defaults, app_dir);
    let cfg_raw: serde_json::Value = std::fs::read_to_string(cfg_path)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    for meta in &mut metas {
        meta.enabled = plugin_enabled_in_config(&cfg_raw, &meta.toggle, &defaults);
    }
    Ok(metas)
}

/// 写/控制高危命令必须携带本会话令牌；四个只读探活/读取命令保持无令牌可用。
pub(crate) fn command_requires_auth(cmd: &str) -> bool {
    matches!(
        cmd,
        "config_patch"
            | "guard_autostart_set"
            | "guard_stop"
            | "diag_export"
            | "plugin_confirm"
            | "plugin_install"
            | "plugin_uninstall"
    )
}

fn token_matches(provided: &str, expected: &str) -> bool {
    let a = provided.as_bytes();
    let b = expected.as_bytes();
    if a.is_empty() || b.is_empty() || a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn auth_failure(ctx: &DaemonCtx, cmd: &str, reply: serde_json::Value, log_detail: &str) -> serde_json::Value {
    ctx.log
        .write("auth", &format!("拒绝命令 {}：{}", cmd, log_detail));
    reply
}

/// plugin_list 缓存键：配置 mtime/len + 插件目录指纹（zip 元数据 + reload flag 状态）。
pub(crate) fn plugin_list_cache_key(app_dir: &std::path::Path, cfg_path: &std::path::Path) -> String {
    use std::time::UNIX_EPOCH;
    let cfg_stamp = std::fs::metadata(cfg_path)
        .ok()
        .map(|m| {
            let mt = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            format!("{}:{}", m.len(), mt)
        })
        .unwrap_or_else(|| "missing".to_string());
    format!(
        "cfg={};plugins={}",
        cfg_stamp,
        plugins_loader::plugin_list_fingerprint(app_dir)
    )
}

fn plugin_list_cached(ctx: &DaemonCtx) -> Result<serde_json::Value, String> {
    let key = plugin_list_cache_key(&ctx.app_dir, &ctx.cfg_path);
    let mut cache = ctx
        .plugin_cache
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if cache.key == key {
        if let Some(reply) = cache.reply.clone() {
            cache.hits += 1;
            return Ok(reply);
        }
    }
    let plugins = build_plugin_metadata(&ctx.app_dir, &ctx.cfg_path)?;
    let reply = serde_json::json!({"ok": true, "plugins": plugins});
    cache.key = key;
    cache.reply = Some(reply.clone());
    cache.misses += 1;
    Ok(reply)
}

pub(crate) fn dispatch_daemon_json(
    ctx: &DaemonCtx,
    req: &serde_json::Value,
) -> Result<serde_json::Value, String> {
    let cmd = req
        .get("cmd")
        .and_then(|x| x.as_str())
        .ok_or_else(|| "请求缺少 cmd 字段".to_string())?;
    if command_requires_auth(cmd) {
        match req.get(AUTH_FIELD).and_then(|v| v.as_str()) {
            Some(provided) if token_matches(provided, &ctx.auth_token) => {}
            Some(_) => {
                return Ok(auth_failure(
                    ctx,
                    cmd,
                    serde_json::json!({
                        "ok": false,
                        "code": AUTH_INVALID,
                        "error": "会话令牌无效或已过期，请重新打开面板并确认守护令牌可读后重试"
                    }),
                    "会话令牌无效",
                ));
            }
            None => {
                return Ok(auth_failure(
                    ctx,
                    cmd,
                    serde_json::json!({
                        "ok": false,
                        "code": AUTH_REQUIRED,
                        "error": "该写/控制命令需要守护会话令牌，请通过受信客户端或面板重试"
                    }),
                    "缺少会话令牌",
                ));
            }
        }
    }
    match cmd {
        "config_get" => {
            let (config, issues) = handle_config_get(&ctx.cfg_path)?;
            Ok(serde_json::json!({"ok": true, "config": config, "issues": issues}))
        }
        "config_patch" => {
            let items = parse_patch_items(req)?;
            let outcome = config::apply_config_patch(
                &ctx.cfg_path,
                &items,
                env!("CARGO_PKG_VERSION"),
            )?;
            ctx.config_refresh
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(serde_json::json!({
                "ok": true,
                "config": outcome.config,
                "issues": outcome.issues
            }))
        }
        "guard_task_state" => {
            let (exists, autostart) =
                guardctl::query_task_state(crate::platform::state::resolve_guard_task())?;
            Ok(serde_json::json!({"ok": true, "exists": exists, "autostart": autostart}))
        }
        "guard_autostart_set" => {
            let enabled = req
                .get("enabled")
                .and_then(|x| x.as_bool())
                .ok_or_else(|| "guard_autostart_set 缺少 enabled 布尔值".to_string())?;
            guardctl::set_autostart(crate::platform::state::resolve_guard_task(), enabled)?;
            Ok(serde_json::json!({"ok": true, "enabled": enabled}))
        }
        "guard_stop" => {
            guardctl::stop_guard(&ctx.app_dir)?;
            Ok(serde_json::json!({"ok": true}))
        }
        "diag_export" => {
            let path = guardctl::bundle_diag_with(
                &ctx.app_dir,
                crate::platform::state::resolve_guard_task(),
                crate::platform::state::plugin_state_files(),
            )?;
            Ok(serde_json::json!({"ok": true, "path": path}))
        }
        "plugin_list" => {
            plugin_list_cached(ctx)
        }
        "plugin_confirm" => {
            let zip = req
                .get("zip")
                .and_then(|x| x.as_str())
                .ok_or_else(|| "plugin_confirm 缺少 zip 路径".to_string())?;
            let body = plugins_loader::plugin_confirm_text(std::path::Path::new(zip))?;
            Ok(serde_json::json!({"ok": true, "body": body}))
        }
        "plugin_install" => {
            let zip = req
                .get("zip")
                .and_then(|x| x.as_str())
                .ok_or_else(|| "plugin_install 缺少 zip 路径".to_string())?;
            let message = plugins_loader::install_zip(&ctx.app_dir, std::path::Path::new(zip))?;
            Ok(serde_json::json!({"ok": true, "message": message}))
        }
        "plugin_uninstall" => {
            let id = req
                .get("id")
                .and_then(|x| x.as_str())
                .ok_or_else(|| "plugin_uninstall 缺少 id".to_string())?;
            let message = plugins_loader::uninstall_plugin(&ctx.app_dir, id)?;
            Ok(serde_json::json!({"ok": true, "message": message}))
        }
        other => Err(format!("未知命令: {}", other)),
    }
}


#[cfg(test)]
mod tests {
    use super::{dispatch_daemon_json, plugin_enabled_in_config, DaemonCtx};
    use serde_json::json;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_ctx(
        dir: std::path::PathBuf,
        cfg_path: std::path::PathBuf,
        refresh: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> DaemonCtx {
        DaemonCtx::new(dir, cfg_path, refresh, "test-session-token".to_string())
    }

    /// 旧用例统一走自动携带合法令牌的调用辅助；鉴权失败用例直接用 dispatch_daemon_json。
    fn call(ctx: &DaemonCtx, mut req: serde_json::Value) -> Result<serde_json::Value, String> {
        if req.get("auth").is_none() {
            if let Some(obj) = req.as_object_mut() {
                obj.insert("auth".to_string(), json!(ctx.auth_token));
            }
        }
        dispatch_daemon_json(ctx, &req)
    }

    fn temp_cfg_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "wbox-cmd-{}-{}-{}",
            tag,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }
    #[test]
    fn config_patch_validates_preserves_unknown_keys_and_triggers_refresh() {
        let dir = temp_cfg_dir("config-patch");
        let cfg_path = dir.join("config.json");
        std::fs::write(
            &cfg_path,
            r#"{"ui_skin":"midnight","ui_appearance":"dark","x_unknown":7,"afterburner":{"enabled":true,"path":"C:/ab"}}"#,
        )
        .unwrap();
        let refresh = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ctx = test_ctx(dir.clone(), cfg_path.clone(), std::sync::Arc::clone(&refresh));
        let resp = call(
            &ctx,
            json!({
                "cmd": "config_patch",
                "items": [
                    {"path": ["afterburner", "enabled"], "value": false},
                    {"path": ["ace_throttle", "delay_sec"], "value": 999},
                    {"path": ["desktop_hud", "position"], "value": "居中"},
                    {"path": ["icon_style"], "value": "black"},
                    {"path": ["ui_theme"], "value": "light"},
                    {"path": ["ui_appearance"], "value": "light"}
                ]
            }),
        )
        .expect("config_patch 应成功");
        assert_eq!(resp["ok"], true);
        assert!(
            refresh.load(std::sync::atomic::Ordering::SeqCst),
            "落盘后必须置位配置刷新标志"
        );
        let issues = resp["issues"].as_array().unwrap();
        assert!(issues.iter().any(|i| i["path"] == "ace_throttle.delay_sec"));
        assert!(issues.iter().any(|i| i["path"] == "desktop_hud.position"));
        let on_disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(on_disk["ui_skin"], "midnight", "未知键必须保留");
        assert_eq!(on_disk["x_unknown"], 7, "未知键必须保留");
        assert_eq!(on_disk["afterburner"]["enabled"], false);
        assert_eq!(on_disk["afterburner"]["path"], "C:/ab");
        assert_eq!(on_disk["ace_throttle"]["delay_sec"], 600, "越界值必须被 config_schema 压到上限");
        assert_eq!(on_disk["desktop_hud"]["position"], "top-right", "非法枚举必须回落默认");
        assert_eq!(on_disk["icon_style"], "black");
        assert_eq!(on_disk["ui_theme"], "light");
        assert_eq!(on_disk["ui_appearance"], "light", "主题双键必须同步");

        let got = call(&ctx, json!({"cmd": "config_get"})).unwrap();
        assert_eq!(got["ok"], true);
        assert_eq!(got["config"]["afterburner"]["enabled"], false);
        assert_eq!(got["config"]["ui_skin"], "midnight");
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn config_commands_report_bad_json_and_unknown_command() {
        let dir = temp_cfg_dir("config-bad");
        let cfg_path = dir.join("config.json");
        let ctx = test_ctx(
            dir.clone(),
            cfg_path.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        // 文件缺失：config_get 按空对象读取
        let resp = call(&ctx, json!({"cmd": "config_get"})).unwrap();
        assert_eq!(resp["ok"], true);
        assert_eq!(resp["config"], json!({}));
        // 损坏 JSON：明确报错且不覆写用户文件
        std::fs::write(&cfg_path, "{broken").unwrap();
        let err = call(&ctx, json!({"cmd": "config_get"})).unwrap_err();
        assert!(err.contains("解析失败"), "{}", err);
        let err = call(
            &ctx,
            json!({"cmd": "config_patch", "items": [{"path": ["icon_style"], "value": "red"}]}),
        )
        .unwrap_err();
        assert!(err.contains("解析失败"), "{}", err);
        assert_eq!(std::fs::read_to_string(&cfg_path).unwrap(), "{broken");
        // 非对象顶层拒绝
        std::fs::write(&cfg_path, "[]").unwrap();
        assert!(call(&ctx, json!({"cmd": "config_get"})).is_err());
        // 未知命令/非法路径
        assert!(call(&ctx, json!({"cmd": "nope"})).is_err());
        assert!(call(
            &ctx,
            json!({"cmd": "config_patch", "items": [{"path": [], "value": 1}]})
        )
        .is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
    fn make_test_zip(path: &std::path::Path, entries: &[(&str, &[u8])]) {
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
    fn daemon_plugin_commands_confirm_install_list_and_uninstall() {
        let dir = temp_cfg_dir("plugin-cmds");
        let ctx = test_ctx(
            dir.clone(),
            dir.join("config.json"),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let src = dir.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let zip_path = src.join("demo-1.0.0.zip");
        let sig = crate::plugin_sign::UNIT_SIG.replace('\n', "\\n");
        let manifest = format!(
            "{{\"id\":\"demo\",\"name\":\"演示插件\",\"version\":\"1.0.0\",\"entry\":\"fake.dll\",\
             \"toggle\":[\"afterburner_enabled\"],\"signature\":\"{}\",\
             \"settings\":[{{\"key\":\"desktop_hud.position\",\"type\":\"choice\",\"label\":\"位置\",\
             \"options\":[{{\"value\":\"top-right\",\"label\":\"右上\"}}]}}]}}",
            sig
        );
        make_test_zip(
            &zip_path,
            &[
                ("plugin.json", manifest.as_bytes()),
                ("fake.dll", crate::plugin_sign::UNIT_PAYLOAD),
            ],
        );
        let zip_str = zip_path.to_string_lossy().to_string();

        let confirm = call(
            &ctx,
            json!({"cmd": "plugin_confirm", "zip": zip_str}),
        )
        .expect("确认信息应由守护生成");
        assert!(confirm["body"].as_str().unwrap().contains("演示插件"));

        let installed = call(
            &ctx,
            json!({"cmd": "plugin_install", "zip": zip_str}),
        )
        .expect("zip 安装命令应成功");
        assert!(installed["message"].as_str().unwrap().contains("已安装"));
        assert!(dir.join("plugins").join("demo-1.0.0.zip").exists());
        assert!(dir.join("plugins_reload.flag").exists());

        let list = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        let plugins = list["plugins"].as_array().unwrap();
        assert_eq!(plugins.len(), 1);
        assert_eq!(plugins[0]["id"], "demo");
        assert_eq!(plugins[0]["name"], "演示插件");
        assert_eq!(
            plugins[0]["enabled"], true,
            "缺键 config 下应回落 production_defaults（afterburner_enabled=true）"
        );
        assert_eq!(
            plugins[0]["settings"][0]["default"], "top-right",
            "设置项默认值必须由守护按生产默认值补全"
        );

        let uninstalled =
            call(&ctx, json!({"cmd": "plugin_uninstall", "id": "demo"}))
                .expect("卸载命令应成功");
        assert!(uninstalled["message"].as_str().unwrap().contains("已卸载"));
        assert!(!dir.join("plugins").join("demo-1.0.0.zip").exists());
        let list2 = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert!(list2["plugins"].as_array().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn daemon_guard_stop_and_error_paths_are_wired() {
        let dir = temp_cfg_dir("guard-cmds");
        let ctx = test_ctx(
            dir.clone(),
            dir.join("config.json"),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let stop = call(&ctx, json!({"cmd": "guard_stop"})).unwrap();
        assert_eq!(stop["ok"], true);
        assert!(dir.join("stop.flag").exists(), "停止守护命令应写 stop.flag");
        assert!(call(
            &ctx,
            json!({"cmd": "guard_autostart_set"})
        )
        .is_err());
        assert!(call(
            &ctx,
            json!({"cmd": "plugin_confirm", "zip": dir.join("missing.zip").to_string_lossy()})
        )
        .is_err());
        assert!(call(
            &ctx,
            json!({"cmd": "plugin_uninstall", "id": "../escape"})
        )
        .is_err());
        let diag = call(&ctx, json!({"cmd": "diag_export"})).unwrap();
        let path = diag["path"].as_str().unwrap();
        assert!(std::path::Path::new(path).exists(), "诊断包应已生成: {}", path);
        let _ = std::fs::remove_dir_all(&dir);
    }
    #[test]
    fn plugin_enabled_in_config_matches_defaults_and_nested_fallback() {
        let defaults = wbox_core::config::Config::production_defaults();
        let empty = json!({});
        for key in [
            "afterburner_enabled",
            "gamepp.enabled",
            "desktop_hud_enabled",
            "shutdown_bin_enabled",
            "local_ai_enabled",
            "popup_guard.enabled",
        ] {
            assert!(
                plugin_enabled_in_config(&empty, &[key.to_string()], &defaults),
                "缺键 config 下 {} 应按生产默认值为 true",
                key
            );
        }
        assert!(
            !plugin_enabled_in_config(
                &empty,
                &["idle_shutdown_enabled".to_string()],
                &defaults
            ),
            "idle_shutdown 安全默认必须为 false（第一批 P1 契约）"
        );
        assert!(plugin_enabled_in_config(
            &empty,
            &["ace_cleanup.enabled".into(), "ace_throttle.enabled".into()],
            &defaults
        ));
        let nested = json!({"desktop_hud":{"enabled":false},"shutdown_bin":{"enabled":false}});
        assert!(!plugin_enabled_in_config(
            &nested,
            &["desktop_hud_enabled".into()],
            &defaults
        ));
        assert!(!plugin_enabled_in_config(
            &nested,
            &["shutdown_bin_enabled".into()],
            &defaults
        ));
    }
    #[test]
    fn plugin_list_enabled_reflects_config_patch_from_daemon() {
        let dir = temp_cfg_dir("plugin-enabled-sync");
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"desktop_hud_enabled":true}"#).unwrap();
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        let manifest = br#"{"id":"demo","version":"1.0.0","entry":"x.dll","toggle":["desktop_hud_enabled"]}"#;
        make_test_zip(&dir.join("plugins").join("demo.zip"), &[("plugin.json", manifest)]);
        let ctx = test_ctx(
            dir.clone(),
            cfg_path.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let before = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(before["plugins"][0]["enabled"], true);
        call(
            &ctx,
            json!({"cmd": "config_patch", "items": [
                {"path": ["desktop_hud_enabled"], "value": false}
            ]}),
        )
        .unwrap();
        let after = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(
            after["plugins"][0]["enabled"], false,
            "配置补丁后插件清单的 enabled 必须由守护侧重新判定"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn auth_required_for_control_commands_logged_and_readonly_commands_stay_open() {
        let dir = temp_cfg_dir("auth-policy");
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"ui_theme":"dark"}"#).unwrap();
        let ctx = test_ctx(
            dir.clone(),
            cfg_path.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );

        // 缺令牌：写命令拒绝、显式 AUTH_REQUIRED、日志留痕、配置不变
        let missing = dispatch_daemon_json(
            &ctx,
            &json!({"cmd": "config_patch", "items": [{"path": ["ui_theme"], "value": "light"}]}),
        )
        .expect("鉴权失败应返回结构化响应");
        assert_eq!(missing["ok"], false);
        assert_eq!(missing["code"], "AUTH_REQUIRED");
        assert!(
            missing["error"].as_str().unwrap_or("").contains("会话令牌"),
            "{}",
            missing
        );
        assert_eq!(
            std::fs::read_to_string(&cfg_path).unwrap(),
            r#"{"ui_theme":"dark"}"#,
            "未授权写命令不得修改配置"
        );
        let log = std::fs::read_to_string(dir.join("guard_rs.log")).unwrap_or_default();
        assert!(log.contains("auth") && log.contains("缺少会话令牌"), "{}", log);

        // 错令牌：显式 AUTH_INVALID 且同样不生效、记日志
        let wrong = dispatch_daemon_json(
            &ctx,
            &json!({
                "cmd": "config_patch",
                "auth": "wrong-token",
                "items": [{"path": ["ui_theme"], "value": "light"}]
            }),
        )
        .unwrap();
        assert_eq!(wrong["ok"], false);
        assert_eq!(wrong["code"], "AUTH_INVALID");
        let log = std::fs::read_to_string(dir.join("guard_rs.log")).unwrap_or_default();
        assert!(log.contains("令牌无效"), "{}", log);

        // 只读命令无需令牌
        let got = dispatch_daemon_json(&ctx, &json!({"cmd": "config_get"})).unwrap();
        assert_eq!(got["ok"], true);
        let listed = dispatch_daemon_json(&ctx, &json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(listed["ok"], true);

        // 正确令牌通过并落盘
        let ok = call(
            &ctx,
            json!({"cmd": "config_patch", "items": [{"path": ["ui_theme"], "value": "light"}]}),
        )
        .unwrap();
        assert_eq!(ok["ok"], true);
        let disk: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert_eq!(disk["ui_theme"], "light");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plugin_list_cache_hits_and_invalidates_on_config_plugin_and_reload_changes() {
        let dir = temp_cfg_dir("plugin-cache");
        let cfg_path = dir.join("config.json");
        std::fs::write(&cfg_path, r#"{"desktop_hud_enabled":true}"#).unwrap();
        std::fs::create_dir_all(dir.join("plugins")).unwrap();
        let manifest =
            br#"{"id":"demo","version":"1.0.0","entry":"x.dll","toggle":["desktop_hud_enabled"]}"#;
        make_test_zip(&dir.join("plugins").join("demo.zip"), &[("plugin.json", manifest)]);
        let ctx = test_ctx(
            dir.clone(),
            cfg_path.clone(),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        let stats = |c: &DaemonCtx| {
            let cache = c.plugin_cache.lock().unwrap_or_else(|e| e.into_inner());
            (cache.hits, cache.misses)
        };

        let first = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(first["plugins"][0]["enabled"], true);
        assert_eq!(stats(&ctx), (0, 1));
        let second = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(second["plugins"][0]["enabled"], true);
        assert_eq!(stats(&ctx), (1, 1), "未变更时第二次 plugin_list 必须命中缓存");

        // config.json 变更 → 缓存失效并重新判定 enabled
        call(
            &ctx,
            json!({"cmd": "config_patch", "items": [
                {"path": ["desktop_hud_enabled"], "value": false}
            ]}),
        )
        .unwrap();
        let after_cfg = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(after_cfg["plugins"][0]["enabled"], false);
        assert_eq!(stats(&ctx), (1, 2), "配置变更后必须失效重建");

        // 热重载标记出现/消失 → 指纹变化 → 缓存失效
        std::fs::write(dir.join("plugins_reload.flag"), "reload").unwrap();
        let _ = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(stats(&ctx), (1, 3));
        let _ = std::fs::remove_file(dir.join("plugins_reload.flag"));
        let _ = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert_eq!(stats(&ctx), (1, 4));

        // 插件安装/卸载（zip 增删）→ 缓存失效并反映列表
        std::fs::remove_file(dir.join("plugins").join("demo.zip")).unwrap();
        let empty = call(&ctx, json!({"cmd": "plugin_list"})).unwrap();
        assert!(empty["plugins"].as_array().unwrap().is_empty());
        assert_eq!(stats(&ctx), (1, 5), "插件目录变化后必须失效重建");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
