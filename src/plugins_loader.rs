// zip 插件加载器（v0.8.0 对齐生产「空内核 + zip 插件」架构）：
//   plugins/*.zip  —— 安装包（用户/脚本放进来，安装即拷贝）
//   plugins/cache/ —— 解压产物（<zip 名>/.source 记 sha256 指纹，zip 变了自动重解压）
//   cache/<名>/plugin.json —— {id, version, entry}，entry 是 Rust cdylib DLL
// ABI 契约见 wbox-core::abi：wbox_abi_version / wbox_plugin_new / wbox_plugin_drop。
// 同一台机器同一 rustc 编出来的 core 与插件，Box<dyn Plugin> 胖指针布局一致；
// 版本不匹配一律拒载（守护照常起，只记日志），坏包不带走内核。
//
// 卸载策略：进程生命周期内不 FreeLibrary（插件起线程/窗口，安全卸载做不到）。
// 安装/卸载会写 plugins_reload.flag：守护空闲时重建插件宿主（先给旧宿主 on_exit("reload")），
// 游戏会话中等待本局结束（idle）后重载；重启守护进程同样会按当前 plugins/ 重新加载。

use crate::events::EventLog;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::ffi::c_void;
use std::io::Read;
use std::path::{Path, PathBuf};
use wbox_core::plugin::{Plugin, PluginHost};
use wbox_core::host_api::HostHandle;

/// 解压目录名（相对 app_dir/plugins）
pub const CACHE_DIR: &str = "cache";

// zip 解压限流（与 skinpack.rs 同口径）：先限包体积与条目数，再按实际写出的字节总数限流。
// 不信任条目头声明的 uncompressed size；所有入口（启动 sync_cache / 安装 install_zip）
// 都走 extract_zip，因此未签名/恶意 zip 不会无限解爆磁盘。
const MAX_ARCHIVE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_ZIP_ENTRIES: usize = 64;
const MAX_EXTRACTED_BYTES: u64 = 32 * 1024 * 1024;

pub struct Loaded {
    pub host: PluginHost,
    /// 保活句柄：进程生命周期内不释放（必须位于 host 之后，保证先 Drop DllPlugin 再释放 Library）
    pub libs: Vec<libloading::Library>,
}

/// 跨 DLL 边界安全包装：在插件 DLL 自己的分配器内析构 `Box<dyn Plugin>`，
/// 避免宿主直接 `Box::from_raw` 跨 allocator 释放引发堆损坏。
struct DllPlugin {
    raw: *mut c_void,
    drop_fn: unsafe extern "C" fn(*mut c_void),
}

unsafe impl Send for DllPlugin {}

impl DllPlugin {
    #[inline]
    fn inner(&self) -> &dyn Plugin {
        unsafe { (&*(self.raw as *const Box<dyn Plugin>)).as_ref() }
    }

    #[inline]
    fn inner_mut(&mut self) -> &mut dyn Plugin {
        unsafe { (&mut *(self.raw as *mut Box<dyn Plugin>)).as_mut() }
    }
}

impl Plugin for DllPlugin {
    fn id(&self) -> &'static str {
        self.inner().id()
    }
    fn version(&self) -> &'static str {
        self.inner().version()
    }
    fn enabled(&self) -> bool {
        self.inner().enabled()
    }
    fn on_config(&mut self, cfg: &wbox_core::config::Config) {
        self.inner_mut().on_config(cfg);
    }
    fn on_session(
        &mut self,
        ev: wbox_core::plugin::SessionEvent,
        env: &mut wbox_core::plugin::TickEnv,
    ) {
        self.inner_mut().on_session(ev, env);
    }
    fn on_tick(&mut self, env: &mut wbox_core::plugin::TickEnv) {
        self.inner_mut().on_tick(env);
    }
    fn on_start(&mut self, env: &mut wbox_core::plugin::TickEnv) {
        self.inner_mut().on_start(env);
    }
    fn on_exit(&mut self, reason: &str, log: &dyn Fn(&str)) {
        self.inner_mut().on_exit(reason, log);
    }
    fn bind_host(&mut self, host: HostHandle) {
        self.inner_mut().bind_host(host);
    }
}

impl Drop for DllPlugin {
    fn drop(&mut self) {
        if !self.raw.is_null() {
            unsafe {
                (self.drop_fn)(self.raw);
            }
            self.raw = std::ptr::null_mut();
        }
    }
}

fn file_sha256(path: &Path) -> String {
    let data = std::fs::read(path).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(&data);
    let out = h.finalize();
    out.iter().map(|b| format!("{:02x}", b)).collect::<String>()[..16].to_string()
}

/// 把 plugins/ 下全部 zip 解到 cache/（内容变了才重解）。
/// 逐包容错（R9/B2）：单个损坏或不可解压的 zip 清理其残缺缓存、记入 errors 后跳过，
/// 绝不连累其余健康插件。返回 (健康解压目录列表, 单包失败日志列表)。
fn sync_cache(plugins_dir: &Path) -> Result<(Vec<PathBuf>, Vec<String>), String> {
    let cache = plugins_dir.join(CACHE_DIR);
    std::fs::create_dir_all(&cache).map_err(|e| e.to_string())?;
    let mut dirs = Vec::new();
    let mut errors = Vec::new();
    let rd = std::fs::read_dir(plugins_dir).map_err(|e| e.to_string())?;
    let mut zips: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().map(|x| x == "zip").unwrap_or(false))
        .collect();
    zips.sort();
    let mut stems: Vec<String> = Vec::new();
    for zip_path in zips {
        let stem = zip_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if stem.is_empty() {
            continue;
        }
        let want = file_sha256(&zip_path);
        let out = cache.join(&stem);
        let stamp = out.join(".source");
        let have = std::fs::read_to_string(&stamp).unwrap_or_default();
        if have != want {
            let _ = std::fs::remove_dir_all(&out);
            let step = (|| -> Result<(), String> {
                std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
                extract_zip(&zip_path, &out)?;
                std::fs::write(&stamp, &want).map_err(|e| e.to_string())?;
                Ok(())
            })();
            if let Err(e) = step {
                let _ = std::fs::remove_dir_all(&out);
                let fname = zip_path.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| stem.clone());
                errors.push(format!("{} 解压失败（已跳过，不影响其余插件）: {}", fname, e));
                continue;
            }
        }
        stems.push(stem);
        dirs.push(out);
    }
    // P18：卸载或升级后遗留的旧 cache 目录没有对应 zip，随下次加载清掉。
    // 被当前进程加载的 DLL 可能删不掉，失败不拦启动，进程退出后的下一轮会再删。
    if let Ok(rd) = std::fs::read_dir(&cache) {
        for e in rd.flatten() {
            if !e.path().is_dir() { continue; }
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with(".probe-") { continue; }
            if !stems.iter().any(|s| s == &name) {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
    Ok((dirs, errors))
}

/// zip 解压（enclosed_name 防 zip-slip：拒绝 .. 与绝对路径条目）。
/// 三道闸：包文件 ≤16MB、条目数 ≤64、实际解压总量 ≤32MB（Read::take 计数）。
fn extract_zip(zip_path: &Path, out_dir: &Path) -> Result<(), String> {
    let f = std::fs::File::open(zip_path).map_err(|e| format!("{}: {}", zip_path.display(), e))?;
    let size = f.metadata().map_err(|e| e.to_string())?.len();
    if size > MAX_ARCHIVE_BYTES {
        return Err(format!("插件包超过 16MB 上限（{} 字节）", size));
    }
    let mut z = zip::ZipArchive::new(f).map_err(|e| e.to_string())?;
    if z.len() > MAX_ZIP_ENTRIES {
        return Err(format!("包内文件数 {} 超过上限 {}", z.len(), MAX_ZIP_ENTRIES));
    }
    let mut total: u64 = 0;
    for i in 0..z.len() {
        let mut e = z.by_index(i).map_err(|e| e.to_string())?;
        let rel = match e.enclosed_name() {
            Some(p) => p,
            None => return Err(format!("zip 内含不安全路径，拒载: {}", e.name())),
        };
        let target = out_dir.join(rel);
        if e.is_dir() {
            std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
        } else {
            if let Some(p) = target.parent() {
                std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
            }
            let mut out = std::fs::File::create(&target).map_err(|e| e.to_string())?;
            let remain = MAX_EXTRACTED_BYTES.saturating_sub(total);
            let written = std::io::copy(&mut (&mut e).take(remain + 1), &mut out)
                .map_err(|e| e.to_string())?;
            if written > remain {
                return Err("包内解压总量超过 32MB 上限".into());
            }
            total += written;
        }
    }
    Ok(())
}

/// 校验 manifest `entry` 为安全的相对路径（拒绝 .. / 盘符 / 绝对路径）
fn safe_rel_entry(entry: &str) -> Result<&str, String> {
    if entry.is_empty() || entry.contains(':') || entry.starts_with(['/', '\\']) {
        return Err(format!("非法 entry 路径: {}", entry));
    }
    let p = Path::new(entry);
    if p.is_absolute()
        || !p
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return Err(format!("非法 entry 路径: {}", entry));
    }
    Ok(entry)
}

/// 未签名放行的审计告警文案（仅在 allow_unsigned_plugins=true 时写入，带明确 [WARN] 前缀）。
fn unsigned_plugin_warning(id: &str, reason: &str) -> String {
    format!(
        "[WARN] allow_unsigned_plugins=true：放行未签名/未通过验签插件 {}（{}）",
        id, reason
    )
}

/// 第一阶段（可并行）：读 plugin.json + 校验路径 + 读入口 DLL 并验 Ed25519 签名。
/// 默认（allow_unsigned=false）强验签拒绝缺失/非法签名；仅显式 true 时放行并把
/// 审计告警追加到 warnings（由调用方写入 EventLog/标准错误）。
fn verify_plugin_dir(
    dir: &Path,
    allow_unsigned: bool,
    warnings: &std::sync::Mutex<Vec<String>>,
) -> Result<(String, String, PathBuf), String> {
    let manifest = std::fs::read_to_string(dir.join("plugin.json"))
        .map_err(|_| format!("{} 缺 plugin.json", dir.display()))?;
    let v: serde_json::Value =
        serde_json::from_str(&manifest).map_err(|e| format!("plugin.json 解析失败: {}", e))?;
    let id = v
        .get("id")
        .and_then(|x| x.as_str())
        .ok_or("plugin.json 缺 id")?
        .to_string();
    let version = v
        .get("version")
        .and_then(|x| x.as_str())
        .unwrap_or("0.0.0")
        .to_string();
    let entry = v
        .get("entry")
        .and_then(|x| x.as_str())
        .ok_or("plugin.json 缺 entry")?;
    let entry = safe_rel_entry(entry)?;
    let dll = dir.join(entry);
    if !dll.exists() {
        return Err(format!("{} 缺入口 DLL {}", id, dll.display()));
    }
    // v0.9.2: 公钥验签入口 DLL；默认未签名/被改过的包一律不进 libloading。
    // 高风险开关 allow_unsigned_plugins=true 时放行未签名/验签失败包，但必须留 [WARN] 审计。
    let signature = v
        .get("signature")
        .and_then(|x| x.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());
    let dll_bytes = std::fs::read(&dll)
        .map_err(|e| format!("{} 读入口 DLL 失败: {}", id, e))?;
    match signature {
        Some(sig) => {
            if let Err(e) = crate::plugin_sign::verify_dll(&dll_bytes, sig) {
                if !allow_unsigned {
                    return Err(format!("{} 签名校验失败，拒载: {}", id, e));
                }
                let reason = format!("签名校验失败: {}", e);
                warnings
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(unsigned_plugin_warning(&id, &reason));
            }
        }
        None if allow_unsigned => warnings
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(unsigned_plugin_warning(&id, "缺 signature 字段")),
        None => return Err(format!("{} 缺 signature 字段，拒载", id)),
    }
    Ok((id, version, dll))
}

/// 加载已验签的插件 DLL → (id, version, Box<dyn Plugin>, Library)
#[allow(clippy::type_complexity)]
fn check_abi_version(id: &str, dll_version: u32) -> Result<(), String> {
    if dll_version != wbox_core::abi::ABI_VERSION {
        return Err(format!(
            "{} ABI 版本不兼容（DLL={}，内核要求={}，明确拒绝旧 ABI 插件），请用同批构建并重签的 ABI v{} 插件包",
            id,
            dll_version,
            wbox_core::abi::ABI_VERSION,
            wbox_core::abi::ABI_VERSION
        ));
    }
    Ok(())
}

fn load_verified(
    id: String,
    version: String,
    dll: &Path,
    host: HostHandle,
) -> Result<(String, String, Box<dyn Plugin>, libloading::Library), String> {
    unsafe {
        let lib = libloading::Library::new(dll)
            .map_err(|e| format!("{} 加载失败: {}", id, e))?;
        let abi: libloading::Symbol<'_, unsafe extern "C" fn() -> u32> =
            lib.get(b"wbox_abi_version").map_err(|e| format!("{} 缺 wbox_abi_version: {}", id, e))?;
        check_abi_version(&id, abi())?;
        let drop_sym: libloading::Symbol<'_, unsafe extern "C" fn(*mut c_void)> =
            lib.get(b"wbox_plugin_drop").map_err(|e| format!("{} 缺 wbox_plugin_drop: {}", id, e))?;
        let drop_fn = *drop_sym;
        let new_fn: libloading::Symbol<'_, unsafe extern "C" fn() -> *mut c_void> =
            lib.get(b"wbox_plugin_new").map_err(|e| format!("{} 缺 wbox_plugin_new: {}", id, e))?;
        let raw = new_fn();
        if raw.is_null() {
            return Err(format!("{} wbox_plugin_new 返回空", id));
        }
        let mut wrapped = DllPlugin { raw, drop_fn };
        wrapped.bind_host(host);
        let wrapped: Box<dyn Plugin> = Box::new(wrapped);
        Ok((id, version, wrapped, lib))
    }
}

/// 单测及独立调用入口：验签后加载单个 cache 插件目录
#[cfg(test)]
#[allow(clippy::type_complexity)]
fn load_one(dir: &Path) -> Result<(String, String, Box<dyn Plugin>, libloading::Library), String> {
    let (id, version, dll) = verify_plugin_dir(dir, false, &std::sync::Mutex::new(Vec::new()))?;
    let host: HostHandle = std::sync::Arc::new(wbox_core::platform::RealHostApi);
    load_verified(id, version, &dll, host)
}

/// 插件目录解析（v0.9.12）：优先 app_dir/plugins（独立运行布局，cwd 相对）；
/// 那里没有 zip 时回退 exe 同级 plugins（安装器 bin/current 布局——守护经
/// junction 运行，插件在版本目录）。两处都没有 → 返回 cwd 路径（保持原报错语义）。
pub fn resolve_plugins_dir(app_dir: &Path, exe_dir: &Path) -> PathBuf {
    let cwd_p = app_dir.join("plugins");
    let exe_p = exe_dir.join("plugins");
    let has_zips = |d: &Path| {
        d.is_dir()
            && std::fs::read_dir(d)
                .map(|rd| {
                    rd.flatten()
                        .any(|e| e.path().extension().map(|x| x == "zip").unwrap_or(false))
                })
                .unwrap_or(false)
    };
    if has_zips(&cwd_p) {
        return cwd_p;
    }
    if exe_p != cwd_p && has_zips(&exe_p) {
        return exe_p;
    }
    cwd_p
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
        .unwrap_or_default()
}

/// 与 load_all 同一套插件目录解析（cwd/plugins 优先，退 exe_dir/plugins）。
fn plugins_dir_for(app_dir: &Path) -> PathBuf {
    resolve_plugins_dir(app_dir, &exe_dir())
}

/// 读 zip 内 plugin.json（只认包，不认目录名）。
fn zip_manifest_value(zip_path: &Path) -> Option<serde_json::Value> {
    let f = std::fs::File::open(zip_path).ok()?;
    let mut z = zip::ZipArchive::new(f).ok()?;
    let mut m = z.by_name("plugin.json").ok()?;
    let mut s = String::new();
    std::io::Read::read_to_string(&mut m, &mut s).ok()?;
    serde_json::from_str(&s).ok()
}

fn zip_manifest_id(zip_path: &Path) -> Option<String> {
    let v = zip_manifest_value(zip_path)?;
    v.get("id").and_then(|x| x.as_str()).map(|s| s.to_string())
}

/// 已安装插件包的原始 plugin.json 列表（GUI 动态发现插件行用）。
pub fn manifests(app_dir: &Path) -> Vec<serde_json::Value> {
    let dir = plugins_dir_for(app_dir);
    let mut zips: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "zip").unwrap_or(false) {
                zips.push(p);
            }
        }
    }
    zips.sort();
    zips.iter().filter_map(|p| zip_manifest_value(p)).collect()
}

/// 插件清单缓存指纹：已解析插件目录下所有 zip 的文件名/大小/mtime 排序拼接，
/// 并纳入 plugins_reload.flag 存在性；安装/卸载/热重载/配置变更后键必变。
pub fn plugin_list_fingerprint(app_dir: &Path) -> String {
    use std::time::UNIX_EPOCH;
    let dir = plugins_dir_for(app_dir);
    let mut parts: Vec<String> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().map(|x| x == "zip").unwrap_or(false) {
                let meta = std::fs::metadata(&p).ok();
                let len = meta.as_ref().map(|m| m.len()).unwrap_or(0);
                let mt = meta
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let name = p
                    .file_name()
                    .map(|n| n.to_string_lossy().to_string())
                    .unwrap_or_default();
                parts.push(format!("{}:{}:{}", name, len, mt));
            }
        }
    }
    parts.sort();
    let reload = app_dir.join("plugins_reload.flag").exists();
    format!("reload={};{}", reload, parts.join("|"))
}

fn epoch_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn touch_reload_flag(app_dir: &Path) -> Result<(), String> {
    std::fs::write(app_dir.join("plugins_reload.flag"), "reload")
        .map_err(|e| format!("写 plugins_reload.flag 失败: {}", e))
}

/// 卸载插件：zip 先备份到 data\removed-plugins-<epoch>\ 再删除，写 reload flag。
/// 已加载的 DLL 不会在本进程内卸载；守卫空闲时按 reload flag 重建宿主，
/// cache 目录的最终清理由下一次 sync_cache 完成。
pub fn uninstall_plugin(app_dir: &Path, id: &str) -> Result<String, String> {
    if id.is_empty() || !id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        return Err(format!("非法插件 id: {}", id));
    }
    let plugins_dir = plugins_dir_for(app_dir);
    if !plugins_dir.is_dir() {
        return Err(format!("插件目录不存在: {}", plugins_dir.display()));
    }
    let mut targets: Vec<(PathBuf, String)> = Vec::new();
    let rd = std::fs::read_dir(&plugins_dir).map_err(|e| e.to_string())?;
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().map(|x| x == "zip").unwrap_or(false)
            && zip_manifest_id(&p).as_deref() == Some(id)
        {
            let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            targets.push((p, stem));
        }
    }
    if targets.is_empty() {
        return Err(format!("未找到已安装插件: {}", id));
    }
    let backup_root = app_dir.join("data").join(format!("removed-plugins-{}", epoch_secs()));
    std::fs::create_dir_all(&backup_root).map_err(|e| format!("创建备份目录失败: {}", e))?;
    let mut removed = 0usize;
    for (zip, stem) in &targets {
        let backup = backup_root.join(zip.file_name().unwrap_or_default());
        std::fs::copy(zip, &backup).map_err(|e| format!("备份失败 {}: {}", zip.display(), e))?;
        std::fs::remove_file(zip).map_err(|e| format!("删除插件包失败 {}: {}", zip.display(), e))?;
        let _ = std::fs::remove_dir_all(plugins_dir.join(CACHE_DIR).join(stem));
        removed += 1;
    }
    touch_reload_flag(app_dir)?;
    Ok(format!(
        "已卸载 {}（{} 个包），备份在 {}；守护空闲时自动重载生效",
        id, removed, backup_root.display()
    ))
}

fn permission_text(p: &str) -> &str {
    match p {
        "process.watch" => "监视/枚举进程与窗口",
        "process.priority" => "调整进程优先级",
        "process.kill" => "结束进程",
        "shell.run" => "启动外部程序",
        "window.close" => "关闭窗口",
        "files.any" => "读取/写入文件",
        "network" => "访问网络",
        "shell" => "执行命令",
        _ => p,
    }
}

/// 安装前来源确认文本（发布者/权限/文件数/整包 SHA-256），由守护侧生成后经管道返回面板展示。
/// 非法包返回 Err(提示文案)；不执行包内代码。
pub fn plugin_confirm_text(zip_path: &Path) -> Result<String, String> {
    let v = zip_manifest_value(zip_path).ok_or_else(|| {
        "这个文件不是可读取的 WBOX 插件包（缺 plugin.json），已取消安装。".to_string()
    })?;
    let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?");
    let name = v.get("name").and_then(|x| x.as_str()).unwrap_or(id);
    let version = v.get("version").and_then(|x| x.as_str()).unwrap_or("?");
    let publisher = v.get("publisher").and_then(|x| x.as_str()).unwrap_or("未知");
    let perms: Vec<&str> = v
        .get("permissions")
        .and_then(|x| x.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
        .unwrap_or_default();
    let perms_text = if perms.is_empty() {
        "无".to_string()
    } else {
        perms
            .iter()
            .map(|p| format!("{}（{}）", permission_text(p), p))
            .collect::<Vec<_>>()
            .join("\n  ")
    };
    let admin = if v.get("requires_admin").and_then(|x| x.as_bool()).unwrap_or(false) {
        "是"
    } else {
        "否"
    };
    let bytes = std::fs::read(zip_path).unwrap_or_default();
    let mut h = Sha256::new();
    h.update(&bytes);
    let digest = h.finalize();
    let sha = digest.iter().map(|b| format!("{:02x}", b)).collect::<String>();
    let file_count = std::fs::File::open(zip_path)
        .ok()
        .and_then(|f| zip::ZipArchive::new(f).ok())
        .map(|z| z.len())
        .unwrap_or(0);
    let body = format!(
        "插件：{}（{}）v{}\n发布者：{}\n需要管理员权限：{}\n文件数：{}\n整包 SHA-256：{}\n\n权限：\n  {}\n\n安装后守护空闲时自动重载生效；会话中等待本局结束。\n确认安装？",
        name, id, version, publisher, admin, file_count, sha, perms_text
    );
    Ok(body)
}

/// 启动时加载全部插件。任何单个失败只记日志不拦守护（空内核也能起）。
/// `allow_unsigned` 由调用方从 config.json 的有效开关读取（默认 false 强验签）。
pub fn load_all(app_dir: &Path, log: &EventLog, allow_unsigned: bool) -> Loaded {
    if allow_unsigned {
        let msg = "[WARN] allow_unsigned_plugins=true：已启用未签名插件加载（高风险）";
        log.write("plugins", msg);
        eprintln!("{}", msg);
    }
    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
        .unwrap_or_else(|| app_dir.to_path_buf());
    let plugins_dir = resolve_plugins_dir(app_dir, &exe_dir);
    let mut host = PluginHost::with_plugins(Vec::new());
    let mut libs = Vec::new();
    let real_host: HostHandle = std::sync::Arc::new(wbox_core::platform::RealHostApi);
    let (dirs, sync_errors) = match sync_cache(&plugins_dir) {
        Ok(res) => res,
        Err(e) => {
            log.write("plugins", &format!("zip 同步失败: {}（空内核继续跑）", e));
            return Loaded { host, libs };
        }
    };
    for e in &sync_errors {
        log.write("plugins", &format!("拒载: {}", e));
    }
    if dirs.is_empty() {
        log.write("plugins", "plugins/ 下没有 zip 插件包（空内核启动）");
        return Loaded { host, libs };
    }
    // 并行校验所有 DLL 的 SHA256 + Ed25519 签名，再顺序 LoadLibrary 保证日志与宿主顺序确定
    let mut verified: Vec<Result<(String, String, PathBuf), String>> =
        (0..dirs.len()).map(|_| Err(String::new())).collect();
    let verify_warnings = std::sync::Mutex::new(Vec::<String>::new());
    std::thread::scope(|s| {
        for (slot, d) in verified.iter_mut().zip(dirs.iter()) {
            let verify_warnings = &verify_warnings;
            s.spawn(move || {
                *slot = verify_plugin_dir(d, allow_unsigned, verify_warnings);
            });
        }
    });
    for w in verify_warnings.into_inner().unwrap_or_else(|e| e.into_inner()) {
        log.write("plugins", &w);
        eprintln!("{}", w);
    }
    // 同 id 的候选按 zip 文件名升序分组；组内依次尝试，先成功加载者胜出。
    // 若先发现的候选验签通过但加载失败，后面的同 id 候选仍会被尝试。
    let (groups, failures) = group_verified_by_id(verified);
    for e in failures {
        log.write("plugins", &format!("拒载: {}", e));
    }
    let mut ok = 0usize;
    let mut dup_skipped = 0usize;
    for group in groups {
        let mut loaded = false;
        for (id, version, dll) in group {
            if loaded {
                let name = dll
                    .parent()
                    .and_then(|p| p.file_name())
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                dup_skipped += 1;
                log.write(
                    "plugins",
                    &format!(
                        "跳过重复 id 插件 {}：{} v{}（同 id 仅保留先加载成功的一份）",
                        id, name, version
                    ),
                );
                continue;
            }
            match load_verified(id.clone(), version.clone(), &dll, std::sync::Arc::clone(&real_host)) {
                Ok((id, version, p, lib)) => match host.push(p) {
                    Ok(()) => {
                        log.write("plugins", &format!("已加载 {} v{}（zip）", id, version));
                        // manifest 版本补位（第三方插件默认 version=0.0.0，以内置 manifest 为准）
                        host.fix_version(&id, &version);
                        libs.push(lib);
                        loaded = true;
                        ok += 1;
                    }
                    Err(e) => log.write(
                        "plugins",
                        &format!("拒载: 插件 {} v{} 元数据读取失败: {}", id, version, e),
                    ),
                },
                Err(e) => log.write("plugins", &format!("拒载: {}", e)),
            }
        }
    }
    if dup_skipped > 0 {
        log.write(
            "plugins",
            &format!("同 id 重复插件已跳过 {} 个（仅保留先加载成功的一份）", dup_skipped),
        );
    }
    log.write(
        "plugins",
        &format!("zip 插件加载完成: {}/{}", ok, dirs.len()),
    );
    Loaded { host, libs }
}

/// 按首次出现顺序把同 id 候选分组；每组内保持 zip 文件名升序（`dirs` 来自 `zips.sort()`）。
/// 选择「先成功加载者」而非比较版本号：顺序确定、无需解析任意第三方版本字符串；
/// 安装器升级同 id 时本就会先移除旧包，因此重复只会来自手动同时放入多个 zip。
fn group_verified_by_id(
    verified: Vec<Result<(String, String, PathBuf), String>>,
) -> (Vec<Vec<(String, String, PathBuf)>>, Vec<String>) {
    let mut groups: Vec<Vec<(String, String, PathBuf)>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut failures = Vec::new();
    for item in verified {
        match item {
            Ok((id, version, dir)) => {
                if let Some(&gi) = index.get(&id) {
                    groups[gi].push((id, version, dir));
                } else {
                    index.insert(id.clone(), groups.len());
                    groups.push(vec![(id, version, dir)]);
                }
            }
            Err(e) => failures.push(e),
        }
    }
    (groups, failures)
}

/// 安装/升级：zip 校验后落到 plugins/，同 id 旧包先备份到
/// data\replaced-plugins-<epoch>\ 再移除；写 plugins_reload.flag，守护空闲时
/// 重建宿主（会话中等待本局结束，不打断限速/弹窗监视）。
/// `allow_unsigned` 默认 false 保持强验签；显式 true 时放行未签名/验签失败包并写 [WARN] 审计。
pub fn install_zip(app_dir: &Path, zip_path: &Path, allow_unsigned: bool) -> Result<String, String> {
    if !zip_path.exists()
        || !zip_path
            .extension()
            .and_then(|x| x.to_str())
            .map(|x| x.eq_ignore_ascii_case("zip"))
            .unwrap_or(false)
    {
        return Err("请选择 .zip 插件包".into());
    }
    let plugins_dir = plugins_dir_for(app_dir);
    std::fs::create_dir_all(&plugins_dir).map_err(|e| e.to_string())?;
    let fname = zip_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let dest = plugins_dir.join(&fname);
    // 先直接对源文件做解压与验签探测，未通过绝不覆盖 plugins/ 中现有同名包
    let stem = zip_path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let probe = plugins_dir
        .join(CACHE_DIR)
        .join(format!(".probe-{}-{}", stem, std::process::id()));
    let _ = std::fs::remove_dir_all(&probe);
    let mut new_id = String::new();
    let mut audit_warnings: Vec<String> = Vec::new();
    let check = (|| -> Result<String, String> {
        extract_zip(zip_path, &probe)?;
        let manifest = std::fs::read_to_string(probe.join("plugin.json"))
            .map_err(|_| "包内缺 plugin.json，不是 WBOX 插件包".to_string())?;
        let v: serde_json::Value = serde_json::from_str(&manifest)
            .map_err(|e| format!("plugin.json 解析失败: {}", e))?;
        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("?").to_string();
        let ver = v.get("version").and_then(|x| x.as_str()).unwrap_or("?").to_string();
        let entry = v.get("entry").and_then(|x| x.as_str()).unwrap_or("");
        let entry = safe_rel_entry(entry).map_err(|_| format!("包内缺入口 DLL {}", entry))?;
        if !probe.join(entry).exists() {
            return Err(format!("包内缺入口 DLL {}", entry));
        }
        let signature = v
            .get("signature")
            .and_then(|x| x.as_str())
            .map(|s| s.trim())
            .filter(|s| !s.is_empty());
        let entry_bytes = std::fs::read(probe.join(entry))
            .map_err(|e| format!("读包内 DLL 失败: {}", e))?;
        match signature {
            Some(sig) => {
                if let Err(e) = crate::plugin_sign::verify_dll(&entry_bytes, sig) {
                    if !allow_unsigned {
                        return Err(format!("包内 DLL 签名校验失败: {}", e));
                    }
                    let reason = format!("包内 DLL 签名校验失败: {}", e);
                    audit_warnings.push(unsigned_plugin_warning(&id, &reason));
                }
            }
            None if allow_unsigned => {
                audit_warnings.push(unsigned_plugin_warning(&id, "包内 plugin.json 缺 signature 字段"));
            }
            None => return Err("包内 plugin.json 缺 signature 字段，拒装".into()),
        }
        new_id = id.clone();
        Ok(format!("已安装 {} v{}，守护空闲时自动重载生效", id, ver))
    })();
    let _ = std::fs::remove_dir_all(&probe);
    let msg = check?;

    let tmp_dest = plugins_dir.join(format!(".{}.{}.tmp", fname, std::process::id()));
    std::fs::copy(zip_path, &tmp_dest).map_err(|e| format!("拷贝失败: {}", e))?;
    if let Err(e) = std::fs::rename(&tmp_dest, &dest) {
        let _ = std::fs::remove_file(&tmp_dest);
        return Err(format!("安装落盘失败: {}", e));
    }
    // 升级/重装：同 id 的其他 zip 旧版本先备份再移除，避免加载器同时载入两份。
    let mut old: Vec<PathBuf> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&plugins_dir) {
        for e in rd.flatten() {
            let p = e.path();
            if p == dest { continue; }
            if p.extension().map(|x| x == "zip").unwrap_or(false)
                && zip_manifest_id(&p).as_deref() == Some(new_id.as_str())
            {
                old.push(p);
            }
        }
    }
    if !old.is_empty() {
        let backup_root = app_dir.join("data").join(format!("replaced-plugins-{}", epoch_secs()));
        std::fs::create_dir_all(&backup_root).map_err(|e| format!("创建备份目录失败: {}", e))?;
        for p in &old {
            let backup = backup_root.join(p.file_name().unwrap_or_default());
            std::fs::copy(p, &backup).map_err(|e| format!("备份旧包失败 {}: {}", p.display(), e))?;
        }
        for p in &old {
            std::fs::remove_file(p).map_err(|e| format!("移除旧包失败 {}: {}", p.display(), e))?;
        }
    }
    touch_reload_flag(app_dir)?;
    if !audit_warnings.is_empty() {
        let log = EventLog::new(app_dir);
        for w in &audit_warnings {
            log.write("plugins", w);
            eprintln!("{}", w);
        }
    }
    Ok(msg)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn tdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("wbox-rs-test-loader-{}", name));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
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
    fn extract_rejects_zip_slip() {
        let d = tdir("zipslip");
        let z = d.join("evil.zip");
        make_zip(&z, &[("../escape.txt", b"pwned")]);
        let out = d.join("out");
        let err = extract_zip(&z, &out).unwrap_err();
        assert!(err.contains("不安全路径"), "应拒载 zip-slip: {}", err);
        assert!(!d.join("escape.txt").exists());
    }

    #[test]
    fn extract_rejects_too_many_entries() {
        let d = tdir("too-many-entries");
        let z = d.join("many.zip");
        let names: Vec<String> = (0..=MAX_ZIP_ENTRIES)
            .map(|i| format!("f{}.txt", i))
            .collect();
        let entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), b"x".as_slice())).collect();
        make_zip(&z, &entries);
        let err = extract_zip(&z, &d.join("out")).unwrap_err();
        assert!(err.contains("文件数") && err.contains("上限"), "应拒载超量条目: {}", err);
    }

    #[test]
    fn extract_rejects_total_uncompressed_over_limit() {
        let d = tdir("too-many-bytes");
        let z = d.join("big.zip");
        // 实际解压出 32MB+1 字节，即使压缩后很小也必须按写出字节数拒绝。
        let data = vec![0u8; (MAX_EXTRACTED_BYTES + 1) as usize];
        make_zip(&z, &[("big.bin", data.as_slice())]);
        let err = extract_zip(&z, &d.join("out")).unwrap_err();
        assert!(err.contains("解压总量") && err.contains("32MB"), "应拒载超总量包: {}", err);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn extract_rejects_archive_over_size_limit() {
        let d = tdir("too-big-archive");
        let z = d.join("huge.zip");
        let f = std::fs::File::create(&z).unwrap();
        f.set_len(MAX_ARCHIVE_BYTES + 1).unwrap();
        let err = extract_zip(&z, &d.join("out")).unwrap_err();
        assert!(err.contains("16MB"), "应拒载超体积包: {}", err);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn sync_cache_skips_over_limit_zip_and_keeps_healthy() {
        let d = tdir("over-limit-isolate");
        let plugins = d.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        let names: Vec<String> = (0..=MAX_ZIP_ENTRIES)
            .map(|i| format!("f{}.txt", i))
            .collect();
        let entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), b"x".as_slice())).collect();
        make_zip(&plugins.join("a-too-many.zip"), &entries);
        make_zip(
            &plugins.join("b-good.zip"),
            &[("plugin.json", &manifest_id_only("good", "1.0.0"))],
        );
        let (dirs, errs) = sync_cache(&plugins).unwrap();
        assert_eq!(dirs.len(), 1, "超限包不能连累健康插件解压");
        assert!(dirs[0].ends_with("b-good"));
        assert_eq!(errs.len(), 1, "超限包必须走解压失败跳过路径");
        assert!(errs[0].contains("a-too-many.zip") && errs[0].contains("已跳过"));
        assert!(
            !plugins.join(CACHE_DIR).join("a-too-many").exists(),
            "超限包的残缺缓存目录应被清理"
        );
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn groups_verified_by_id_preserves_order_and_failures() {
        let verified = vec![
            Ok((
                "demo".to_string(),
                "1.0.0".to_string(),
                PathBuf::from(r"D:\cache\demo-1.0.0"),
            )),
            Ok((
                "demo".to_string(),
                "2.0.0".to_string(),
                PathBuf::from(r"D:\cache\demo-2.0.0"),
            )),
            Ok((
                "demo".to_string(),
                "3.0.0".to_string(),
                PathBuf::from(r"D:\cache\demo-3.0.0"),
            )),
            Ok((
                "other".to_string(),
                "1.0.0".to_string(),
                PathBuf::from(r"D:\cache\other-1.0.0"),
            )),
            Err("bad zip".to_string()),
        ];
        let (groups, failures) = group_verified_by_id(verified);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0][0].0, "demo");
        let versions: Vec<&str> = groups[0].iter().map(|(_, v, _)| v.as_str()).collect();
        assert_eq!(versions, vec!["1.0.0", "2.0.0", "3.0.0"]);
        assert_eq!(groups[1].len(), 1);
        assert_eq!(groups[1][0].0, "other");
        assert_eq!(failures, vec!["bad zip".to_string()]);
    }

    #[test]
    fn sync_cache_reextracts_when_zip_changes() {
        let d = tdir("cache");
        let plugins = d.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        let z = plugins.join("demo.zip");
        make_zip(&z, &[("plugin.json", br#"{"id":"demo","version":"1.0.0","entry":"x.dll"}"#)]);
        let (dirs, errs) = sync_cache(&plugins).unwrap();
        assert!(errs.is_empty());
        assert_eq!(dirs.len(), 1);
        let stamp1 = std::fs::read_to_string(dirs[0].join(".source")).unwrap();
        // 内容变了 → 重解压
        std::thread::sleep(std::time::Duration::from_millis(20));
        make_zip(&z, &[("plugin.json", br#"{"id":"demo","version":"1.0.1","entry":"x.dll"}"#)]);
        let (dirs, errs) = sync_cache(&plugins).unwrap();
        assert!(errs.is_empty());
        let stamp2 = std::fs::read_to_string(dirs[0].join(".source")).unwrap();
        assert_ne!(stamp1, stamp2, "zip 内容变化必须触发重解压");
    }

    #[test]
    fn install_rejects_bad_package() {
        let d = tdir("install");
        // 非 zip
        let notzip = d.join("not.zip");
        std::fs::write(&notzip, b"garbage").unwrap();
        let err = install_zip(&d, &notzip, false).unwrap_err();
        assert!(!err.is_empty());
        // 缺 plugin.json 的 zip
        let z = d.join("bare.zip");
        make_zip(&z, &[("readme.txt", b"hi")]);
        let err = install_zip(&d, &z, false).unwrap_err();
        assert!(err.contains("plugin.json"), "缺 manifest 必须报错: {}", err);
        // 拷进来的坏包要被清掉
        assert!(!d.join("plugins").join("bare.zip").exists(), "坏包不应留在安装位");
    }

    fn manifest_with_signature(sig: &str) -> Vec<u8> {
        format!(
            "{{\"id\":\"demo\",\"version\":\"1.0.0\",\"entry\":\"fake.dll\",\"signature\":\"{}\"}}",
            sig.replace('\n', "\\n")
        )
        .into_bytes()
    }

    #[test]
    fn load_one_rejects_tampered_dll() {
        let d = tdir("bad-sig");
        std::fs::write(d.join("fake.dll"), b"tampered-payload").unwrap();
        std::fs::write(
            d.join("plugin.json"),
            manifest_with_signature(crate::plugin_sign::UNIT_SIG),
        )
        .unwrap();
        let err = load_one(&d).err().expect("篡改 DLL 必须拒载");
        assert!(err.contains("签名校验失败"), "{}", err);
    }

    #[test]
    fn load_one_rejects_missing_signature() {
        let d = tdir("no-sig");
        std::fs::write(d.join("fake.dll"), crate::plugin_sign::UNIT_PAYLOAD).unwrap();
        std::fs::write(
            d.join("plugin.json"),
            br#"{"id":"demo","version":"1.0.0","entry":"fake.dll"}"#,
        )
        .unwrap();
        let err = load_one(&d).err().expect("缺签名必须拒载");
        assert!(err.contains("缺 signature"), "{}", err);
    }

    #[test]
    fn unsigned_or_bad_signature_allowed_only_when_switch_on_with_warn() {
        let no_sig = tdir("unsigned-no-sig");
        std::fs::write(no_sig.join("fake.dll"), crate::plugin_sign::UNIT_PAYLOAD).unwrap();
        std::fs::write(
            no_sig.join("plugin.json"),
            br#"{"id":"demo","version":"1.0.0","entry":"fake.dll"}"#,
        )
        .unwrap();
        let w = std::sync::Mutex::new(Vec::new());
        let err = verify_plugin_dir(&no_sig, false, &w)
            .err()
            .expect("默认必须拒未签名");
        assert!(err.contains("缺 signature"), "{}", err);
        let w = std::sync::Mutex::new(Vec::new());
        verify_plugin_dir(&no_sig, true, &w).expect("开启开关后放行未签名");
        let ws = w.into_inner().unwrap();
        assert_eq!(ws.len(), 1);
        assert!(
            ws[0].contains("[WARN]") && ws[0].contains("allow_unsigned_plugins=true"),
            "{}",
            ws[0]
        );
        assert!(ws[0].contains("demo") && ws[0].contains("缺 signature"), "{}", ws[0]);

        let bad_sig = tdir("unsigned-bad-sig");
        std::fs::write(bad_sig.join("fake.dll"), b"tampered-payload").unwrap();
        std::fs::write(
            bad_sig.join("plugin.json"),
            manifest_with_signature(crate::plugin_sign::UNIT_SIG),
        )
        .unwrap();
        let w = std::sync::Mutex::new(Vec::new());
        let err = verify_plugin_dir(&bad_sig, false, &w)
            .err()
            .expect("默认必须拒篡改");
        assert!(err.contains("签名校验失败"), "{}", err);
        let w = std::sync::Mutex::new(Vec::new());
        verify_plugin_dir(&bad_sig, true, &w).expect("开启开关后放行验签失败包");
        let ws = w.into_inner().unwrap();
        assert!(
            ws[0].contains("[WARN]") && ws[0].contains("签名校验失败"),
            "{}",
            ws[0]
        );

        let ok_sig = tdir("signed-ok");
        std::fs::write(ok_sig.join("fake.dll"), crate::plugin_sign::UNIT_PAYLOAD).unwrap();
        std::fs::write(
            ok_sig.join("plugin.json"),
            manifest_with_signature(crate::plugin_sign::UNIT_SIG),
        )
        .unwrap();
        let w = std::sync::Mutex::new(Vec::new());
        verify_plugin_dir(&ok_sig, false, &w).expect("合法签名应通过");
        assert!(w.into_inner().unwrap().is_empty());
    }

    #[test]
    fn abi_version_gate_rejects_v2_and_accepts_v3() {
        let err = check_abi_version("legacy", 2).unwrap_err();
        assert!(err.contains("ABI 版本不兼容"), "{}", err);
        assert!(err.contains("DLL=2") && err.contains("内核要求=3"), "{}", err);
        assert!(err.contains("拒绝旧 ABI 插件"), "{}", err);
        assert!(check_abi_version("current", 3).is_ok());
    }

    #[test]
    fn real_release_abi_v3_dll_bind_host_lifecycle() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let candidates = [
            ("plugin_afterburner.dll", "afterburner"),
            ("plugin_gamepp.dll", "gamepp"),
            ("plugin_ace.dll", "ace"),
        ];
        let mut tested = 0;
        for (dll, id) in candidates {
            let path = root.join("target").join("release").join(dll);
            if !path.is_file() {
                continue;
            }
            let host: HostHandle = std::sync::Arc::new(wbox_core::platform::RealHostApi);
            let (lid, _ver, mut plugin, _lib) =
                load_verified(id.to_string(), "real-dll".to_string(), &path, host)
                    .unwrap_or_else(|e| panic!("加载真实 release ABI v3 DLL 失败 {}: {}", dll, e));
            assert_eq!(lid, id);
            assert_eq!(plugin.id(), id);
            let mut cfg = wbox_core::config::Config::default();
            cfg.afterburner.enabled = false;
            cfg.gamepp.enabled = false;
            cfg.ace_cleanup.enabled = false;
            cfg.ace_throttle.enabled = false;
            plugin.on_config(&cfg);
            let dir = tdir(&format!("real-dll-{}", id));
            let log = EventLog::new(&dir);
            let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
            let mut env = wbox_core::plugin::TickEnv {
                snapshot: &snap,
                log: &log,
                app_dir: &dir,
                session_active: false,
                now: std::time::Instant::now(),
            };
            plugin.on_tick(&mut env);
            plugin.on_exit("test", &|_| {});
            drop(plugin);
            let _ = std::fs::remove_dir_all(&dir);
            tested += 1;
        }
        if tested == 0 {
            eprintln!("跳过真实 DLL 跨边界测试：先执行 cargo build --workspace --release --offline");
        }
    }

    /// 插件目录解析（v0.9.12）：cwd 有 zip 优先；cwd 无 zip 回退 exe 同级
    /// （安装器 bin/current 布局）；两处都无 → cwd（保持原报错语义）。
    #[test]
    fn resolve_plugins_dir_fallback() {
        let d = tdir("plugins-resolve");
        let app = d.join("app");
        let exe = d.join("exe");
        std::fs::create_dir_all(&app).unwrap();
        std::fs::create_dir_all(&exe).unwrap();
        // 两处都无 → cwd
        assert_eq!(resolve_plugins_dir(&app, &exe), app.join("plugins"));
        // exe 同级有 zip → 回退
        std::fs::create_dir_all(exe.join("plugins")).unwrap();
        std::fs::write(exe.join("plugins").join("a.zip"), b"z").unwrap();
        assert_eq!(resolve_plugins_dir(&app, &exe), exe.join("plugins"));
        // cwd 有 zip → 优先 cwd
        std::fs::create_dir_all(app.join("plugins")).unwrap();
        std::fs::write(app.join("plugins").join("b.zip"), b"z").unwrap();
        assert_eq!(resolve_plugins_dir(&app, &exe), app.join("plugins"));
        // 同一路径时不回退（exe_dir == app_dir）
        assert_eq!(resolve_plugins_dir(&app, &app), app.join("plugins"));
    }

    fn manifest_id_only(id: &str, ver: &str) -> Vec<u8> {
        format!("{{\"id\":\"{}\",\"version\":\"{}\",\"entry\":\"x.dll\"}}", id, ver).into_bytes()
    }

    #[test]
    fn uninstall_plugin_backs_up_and_writes_reload_flag() {
        let d = tdir("uninstall");
        let plugins = d.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        let z = plugins.join("demo-1.0.0.zip");
        make_zip(&z, &[("plugin.json", &manifest_id_only("demo", "1.0.0"))]);
        let cache = plugins.join(CACHE_DIR).join("demo-1.0.0");
        std::fs::create_dir_all(&cache).unwrap();
        std::fs::write(cache.join("x"), b"cache").unwrap();
        let msg = uninstall_plugin(&d, "demo").unwrap();
        assert!(!z.exists(), "卸载后 zip 必须移走");
        assert!(d.join("plugins_reload.flag").exists(), "必须写 reload flag");
        assert!(!cache.exists(), "无占用时 cache 目录应清掉");
        assert!(msg.contains("已卸载"));
        let got_backup = std::fs::read_dir(d.join("data")).unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().starts_with("removed-plugins-")
                && e.path().join("demo-1.0.0.zip").exists()
        });
        assert!(got_backup, "旧包应备份到 data\\removed-plugins-*");
    }

    #[test]
    fn install_zip_writes_reload_flag_and_replaces_same_id() {
        let d = tdir("install-replace");
        let src = d.join("src-zips");
        std::fs::create_dir_all(&src).unwrap();
        let sig = crate::plugin_sign::UNIT_SIG.replace('\n', "\\n");
        let make = |ver: &str, name: &str| {
            let p = src.join(name);
            let manifest = format!(
                "{{\"id\":\"demo\",\"version\":\"{}\",\"entry\":\"fake.dll\",\"signature\":\"{}\"}}",
                ver, sig
            );
            make_zip(&p, &[("plugin.json", manifest.as_bytes()), ("fake.dll", crate::plugin_sign::UNIT_PAYLOAD)]);
            p
        };
        let z1 = make("1.0.0", "demo-1.0.0.zip");
        let m1 = install_zip(&d, &z1, false).unwrap();
        assert!(m1.contains("自动重载"), "{}", m1);
        assert!(d.join("plugins").join("demo-1.0.0.zip").exists());
        assert!(d.join("plugins_reload.flag").exists());
        let _ = std::fs::remove_file(d.join("plugins_reload.flag"));
        let z2 = make("2.0.0", "demo-2.0.0.zip");
        install_zip(&d, &z2, false).unwrap();
        assert!(d.join("plugins").join("demo-2.0.0.zip").exists());
        assert!(!d.join("plugins").join("demo-1.0.0.zip").exists(), "同 id 旧包必须移除");
        assert!(d.join("plugins_reload.flag").exists(), "升级也必须写 reload flag");
        let replaced = std::fs::read_dir(d.join("data")).unwrap().flatten().any(|e| {
            e.file_name().to_string_lossy().starts_with("replaced-plugins-")
                && e.path().join("demo-1.0.0.zip").exists()
        });
        assert!(replaced, "被替换的旧包应备份到 data\\replaced-plugins-*");
    }

    #[test]
    fn install_zip_unsigned_rejected_by_default_and_allowed_with_audit_warn() {
        let d = tdir("install-unsigned");
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let z = src.join("unsigned-1.0.0.zip");
        make_zip(
            &z,
            &[
                (
                    "plugin.json",
                    br#"{"id":"unsigned","version":"1.0.0","entry":"fake.dll"}"#,
                ),
                ("fake.dll", b"not-a-real-dll"),
            ],
        );
        let err = install_zip(&d, &z, false).unwrap_err();
        assert!(err.contains("缺 signature"), "默认必须拒绝未签名包: {}", err);
        assert!(
            !d.join("plugins").join("unsigned-1.0.0.zip").exists(),
            "拒装不得落盘"
        );
        let msg = install_zip(&d, &z, true).expect("开启开关后应允许安装未签名包");
        assert!(msg.contains("已安装"), "{}", msg);
        assert!(d.join("plugins").join("unsigned-1.0.0.zip").exists());
        let log = std::fs::read_to_string(d.join("guard_rs.log")).unwrap_or_default();
        assert!(
            log.contains("[WARN] allow_unsigned_plugins=true") && log.contains("unsigned"),
            "{}",
            log
        );
    }

    #[test]
    fn install_zip_allow_unsigned_still_rejects_zip_slip_and_limits() {
        let d = tdir("install-unsigned-limits");
        let src = d.join("src");
        std::fs::create_dir_all(&src).unwrap();
        let slip = src.join("slip.zip");
        make_zip(
            &slip,
            &[
                (
                    "plugin.json",
                    br#"{"id":"slip","version":"1.0.0","entry":"fake.dll"}"#,
                ),
                ("fake.dll", b"x"),
                ("../escape.txt", b"pwned"),
            ],
        );
        let err = install_zip(&d, &slip, true).unwrap_err();
        assert!(err.contains("不安全路径"), "即使允许未签名也必须拒 Zip-Slip: {}", err);
        assert!(!d.join("escape.txt").exists() && !d.join("plugins").join("escape.txt").exists());

        let huge = src.join("huge.zip");
        let f = std::fs::File::create(&huge).unwrap();
        f.set_len(MAX_ARCHIVE_BYTES + 1).unwrap();
        let err = install_zip(&d, &huge, true).unwrap_err();
        assert!(err.contains("16MB"), "即使允许未签名也必须拒超体积包: {}", err);

        let many = src.join("many.zip");
        let names: Vec<String> = (0..=MAX_ZIP_ENTRIES).map(|i| format!("f{}.txt", i)).collect();
        let entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), b"x".as_slice())).collect();
        make_zip(&many, &entries);
        let err = install_zip(&d, &many, true).unwrap_err();
        assert!(err.contains("文件数") && err.contains("上限"), "{}", err);
    }

    #[test]
    fn load_all_audits_unsigned_plugin_when_enabled_and_rejects_by_default() {
        let d = tdir("load-all-audit");
        let plugins = d.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        make_zip(
            &plugins.join("unsigned-1.0.0.zip"),
            &[
                (
                    "plugin.json",
                    br#"{"id":"unsigned","version":"1.0.0","entry":"fake.dll"}"#,
                ),
                ("fake.dll", b"not-a-real-dll"),
            ],
        );
        let log1 = EventLog::new(&d);
        let _ = load_all(&d, &log1, false);
        let text1 = std::fs::read_to_string(d.join("guard_rs.log")).unwrap_or_default();
        assert!(text1.contains("缺 signature"), "默认强验签必须拒载: {}", text1);
        let _ = std::fs::remove_file(d.join("guard_rs.log"));
        let log2 = EventLog::new(&d);
        let _ = load_all(&d, &log2, true);
        let text2 = std::fs::read_to_string(d.join("guard_rs.log")).unwrap_or_default();
        assert!(text2.contains("[WARN] allow_unsigned_plugins=true"), "{}", text2);
        assert!(
            !text2.contains("拒载: unsigned 缺 signature"),
            "开启开关后不应再因缺签名拒载: {}",
            text2
        );
    }

    #[test]
    fn sync_cache_prunes_orphan_dirs() {
        let d = tdir("cache-prune");
        let plugins = d.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        make_zip(&plugins.join("demo-1.zip"), &[("plugin.json", &manifest_id_only("demo", "1.0.0"))]);
        let cache = plugins.join(CACHE_DIR);
        std::fs::create_dir_all(cache.join("old-0.9")).unwrap();
        std::fs::write(cache.join("old-0.9").join("stale"), b"x").unwrap();
        let (dirs, errs) = sync_cache(&plugins).unwrap();
        assert!(errs.is_empty());
        assert_eq!(dirs.len(), 1);
        assert!(!cache.join("old-0.9").exists(), "无对应 zip 的 cache 目录必须清掉");
        assert!(cache.join("demo-1").exists());
    }

    /// R9/B2 回归测试：单个损坏 zip 只跳过自身并记录错误，绝不导致其余健康插件全军覆没。
    #[test]
    fn sync_cache_skips_corrupt_zip_and_keeps_healthy() {
        let d = tdir("corrupt-isolate");
        let plugins = d.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::write(plugins.join("a-bad-1.0.0.zip"), b"NOT_A_VALID_ZIP_FILE").unwrap();
        make_zip(
            &plugins.join("b-good-1.0.0.zip"),
            &[("plugin.json", &manifest_id_only("good", "1.0.0"))],
        );
        let (dirs, errs) = sync_cache(&plugins).unwrap();
        assert_eq!(dirs.len(), 1, "健康插件必须照常解压");
        assert!(dirs[0].ends_with("b-good-1.0.0"));
        assert_eq!(errs.len(), 1, "坏包必须产出错误日志");
        assert!(errs[0].contains("a-bad-1.0.0.zip"));
        assert!(
            !plugins.join(CACHE_DIR).join("a-bad-1.0.0").exists(),
            "坏包的残缺缓存目录应被清理"
        );
    }
}
