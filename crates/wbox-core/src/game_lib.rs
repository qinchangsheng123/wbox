//! 游戏库自动识别（对齐生产 src/game_lib.py，v0.7.15）。
//!
//! 思路与生产一致：读各平台自己的安装清单，不扫全盘。
//! Steam 读 libraryfolders.vdf + appmanifest_*.acf，Epic 读 LauncherInstalled.dat，
//! GOG / Ubisoft 读注册表，WeGame 读目录约定。识别结果 =「游戏目录 + 主 exe 名」，
//! 运行时用进程名命中。所有读取都是只读；结果缓存 data/games_cache.json，
//! 默认 6 小时重扫。扫描在后台线程跑，完成前守护只用 watch_exes 手工名单。
//!
//! watch 名单口径（对齐生产 guard_core 刷新逻辑）：
//! 手工名单(watch_exes) ∪ 游戏库 exe 文件名 − exclude_processes。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::config::Config;
use crate::events::EventLog;
use crate::platform::{default_game_library_platform, GameLibraryPlatform, RegHive};

const CACHE_NAME: &str = "games_cache.json";
const CACHE_VERSION: u32 = 2;
/// 平台启动器进程绝不当作游戏进程（即便旧配置 watch_exes 误填也不触发游戏会话/小飞机）
const BUILTIN_EXCLUDE_PROCESSES: &[&str] = &[
    "wegame.exe",
    "wegame_env.exe",
    "rail.exe",
    "tgp_daemon.exe",
    "tcls_core.exe",
    "steam.exe",
    "steamwebhelper.exe",
    "epicgameslauncher.exe",
    "epicwebhelper.exe",
    "galaxyclient.exe",
    "upc.exe",
    "ubisoftconnect.exe",
    "battle.net.exe",
    "eadesktop.exe",
];
/// 目录/文件名里出现这些词一律不当游戏（启动器、运行库、反作弊、工具）
const EXCLUDE_NAME: &[&str] = &[
    "uninstall", "unins", "setup", "install", "redist", "vc_redist", "dxsetup",
    "crash", "report", "launcher", "updater", "update", "bootstrap", "helper",
    "repair", "diagnostics", "config", "benchmark", "editor", "server",
    "anticheat", "easyanti", "battleye", "sguard", "ace-", "tp3", "tgp",
    "wallpaper", "cefprocess", "cefsharp", "webhelper", "dotnet", "vcredist",
    "python", "node", "ffmpeg", "obs", "steam", "epicwebhelper", "wegame",
    "clientbrowser", "browser", "apputil", "webview", "crashhandler", "crashpad",
    "d3dconfig", "tcls", "tenprotect", "taslogin", "vconsole",
    "console", "tinydl", "bugreport", "assistant", "backgrounddownloader",
    "crossproxy", "esplayer", "msdkweb", "tensafe", "tpsvc", "rail",
    // 中文词（正式版词表只有英文，WeGame 目录常见中文命名工具，本机实测「卸载.exe」
    // 会被误选成主 exe——金铲铲之战目录根上唯一的 exe 就是它）
    "卸载", "修复", "更新",
];
const SKIP_DIRS: &[&str] = &[
    "steamworks shared", "benchmark tool", "steam library", "redistribut",
    "wallpaper_engine", "vaultcache",
];
/// 游戏内部扫描主 exe 时直接跳过的非游戏子目录（精确匹配目录名小写）
const SKIP_SUBDIRS: &[&str] = &[
    "engine", "anticheatexpert", "easyanticheat", "battleye", "sguard",
    "tenprotect", "tcls", "ntcls", "wegamelauncher", "wegamelauncher2",
    "tinydl", "clientbrowser", "clientbrowser2", "_commonredist", "redist",
    "directx", "vcredist", "vc2015", "vc2017", "vc2019", "vc2022",
    "dotnet", "crashpad", "tvstation", "installers", "installer", "vaultcache",
    "content", "movies", "videos", "audio", "sound", "sounds", "textures",
    "shaders", "maps", "localization", "locales", "mods", "workshop",
    "screenshots", "replays", "demos", "logs", "cache", "saved",
    "crashreport", "support", "docs", "manual", "soundtrack", "artbook",
    "paks", "resources",
];

#[derive(Clone, Debug, serde::Serialize)]
pub struct Game {
    pub name: String,
    pub dir: String,
    pub source: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exe: Option<String>,
}

// ---------------- 纯函数（可测） ----------------

/// 生产 _norm：只留小写字母数字
pub fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// 疑似哈希名（16 位以上纯十六进制），生产 _HEX_NAME
pub fn is_hex_name(s: &str) -> bool {
    let n = norm(s);
    n.len() >= 16 && n.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// 生产 _skip_dir：公共运行库/基准测试目录不是游戏
pub fn skip_dir(path: &str) -> bool {
    let base = Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    SKIP_DIRS.iter().any(|k| base.contains(k))
}

/// 生产 _expand：还原 vdf / 注册表里的转义反斜杠与引号
pub fn expand(p: &str) -> String {
    p.trim()
        .trim_matches('"')
        .replace("\\\\", "\\")
}

/// 生产 _vdf_paths：从 libraryfolders.vdf 文本里抠出所有 "path" 值（纯文本扫描）
pub fn vdf_paths_from(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text;
    while let Some(pos) = rest.find("\"path\"") {
        let after = &rest[pos + 6..];
        // "path" 之后的第一个引号 = 值的开引号
        let a = match after.find('"') {
            Some(a) => a,
            None => break,
        };
        let after2 = &after[a + 1..];
        let b = match after2.find('"') {
            Some(b) => b,
            None => break,
        };
        out.push(expand(&after2[..b]));
        rest = &after2[b + 1..];
    }
    out
}

/// 从 appmanifest_*.acf 文本里抠 (installdir, name)
pub fn acf_dir_name(text: &str) -> Option<(String, String)> {
    let grab = |key: &str| -> Option<String> {
        let pat = format!("\"{}\"", key);
        let pos = text.find(&pat)?;
        let rest = &text[pos + pat.len()..];
        let a = rest.find('"')?;
        let rest2 = &rest[a + 1..];
        let b = rest2.find('"')?;
        Some(rest2[..b].to_string())
    };
    let dir = grab("installdir")?;
    let name = grab("name").unwrap_or_else(|| dir.clone());
    Some((dir, name))
}

/// 主 exe 评分的路径加分项（生产 _pick_exe 的路径规则）
fn path_bonus(dir_low: &str) -> i32 {
    if dir_low.contains("\\win64") || dir_low.contains("\\x64") || dir_low.contains("x64_") {
        3
    } else if dir_low.contains("\\binaries\\") || dir_low.contains("\\bin\\") {
        1
    } else {
        0
    }
}

/// 生产 _pick_exe：在游戏目录里选最像主程序的 exe。
/// 名字像游戏名 / 词首缩写命中 / bin|x64 目录加分，同分取体积大的。
pub fn pick_exe(game_dir: &Path, name: &str, min_mb: f64) -> Option<String> {
    pick_exe_with(default_game_library_platform(), game_dir, name, min_mb)
}

/// 平台注入版 pick_exe（规则层测试可传入内存 mock 平台）。
pub fn pick_exe_with(
    sys: &dyn GameLibraryPlatform,
    game_dir: &Path,
    name: &str,
    min_mb: f64,
) -> Option<String> {
    let base = game_dir.to_string_lossy().to_string();
    if skip_dir(&base) || !sys.is_dir(game_dir) {
        return None;
    }
    let want = {
        let w = norm(name);
        if w.is_empty() {
            norm(&game_dir.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default())
        } else {
            w
        }
    };
    // 词首字母缩写：Counter-Strike 2 -> cs2
    let initials = norm(
        &name
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty())
            .filter_map(|w| w.chars().next())
            .collect::<String>(),
    );
    let min_bytes = (min_mb * 1048576.0) as u64;
    let mut best: Option<(i32, u64, PathBuf)> = None;
    // 深度 5 覆盖 depth 0..=4（兼容 Source 2 的 game\bin\win64\cs2.exe 与 UE4/5 的 <Proj>\Binaries\Win64\*-Shipping.exe）
    walk(sys, game_dir, 0, 5, &mut |full: &Path, dir_low: &str| {
        let fn_low = full
            .file_name()
            .map(|s| s.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        if !fn_low.ends_with(".exe") || EXCLUDE_NAME.iter().any(|k| fn_low.contains(k)) {
            return;
        }
        let Some(size) = sys.metadata_len(full) else { return };
        if size < min_bytes {
            return;
        }
        let stem = norm(&fn_low.trim_end_matches(".exe"));
        let mut score = 0;
        if !want.is_empty() && !stem.is_empty()
            && (stem == want || stem.starts_with(&want) || want.starts_with(&stem))
        {
            score += 5;
        } else if !want.is_empty() && !stem.is_empty() && want.contains(&stem) {
            score += 3;
        } else if !initials.is_empty() && stem == initials {
            score += 4;
        }
        score += path_bonus(dir_low);
        let better = match &best {
            None => true,
            Some((s, sz, _)) => score > *s || (score == *s && size > *sz),
        };
        if better {
            best = Some((score, size, full.to_path_buf()));
        }
    });
    best.map(|(_, _, p)| p.to_string_lossy().to_string())
}

fn walk(
    sys: &dyn GameLibraryPlatform,
    dir: &Path,
    depth: usize,
    max_depth: usize,
    f: &mut dyn FnMut(&Path, &str),
) {
    if depth >= max_depth {
        return;
    }
    let dir_low = dir.to_string_lossy().to_lowercase();
    for e in sys.read_dir(dir) {
        if e.is_symlink {
            continue;
        }
        let p = e.path;
        if e.is_dir {
            let base = p.file_name().map(|s| s.to_string_lossy().to_lowercase()).unwrap_or_default();
            if SKIP_DIRS.iter().any(|k| base.contains(k))
                || SKIP_SUBDIRS.contains(&base.as_str())
            {
                continue;
            }
            walk(sys, &p, depth + 1, max_depth, f);
        } else if e.is_file && p.extension().map(|x| x.eq_ignore_ascii_case("exe")).unwrap_or(false) {
            f(&p, &dir_low);
        }
    }
}

// ---------------- 平台扫描（仅通过 GameLibraryPlatform trait 访问系统） ----------------

/// 生产 _steam_roots：注册表 3 处 Steam 安装目录
fn steam_roots(sys: &dyn GameLibraryPlatform) -> Vec<String> {
    let mut out = Vec::new();
    for (path, value) in [
        (r"Software\Valve\Steam", "SteamPath"),
        (r"SOFTWARE\WOW6432Node\Valve\Steam", "InstallPath"),
        (r"SOFTWARE\Valve\Steam", "InstallPath"),
    ] {
        if let Some(v) = sys
            .registry_string(RegHive::Hkcu, path, value, None)
            .or_else(|| sys.registry_string(RegHive::Hklm, path, value, None))
        {
            let v = expand(&v);
            if !v.is_empty() && !out.contains(&v) {
                out.push(v);
            }
        }
    }
    out
}

fn scan_steam(sys: &dyn GameLibraryPlatform) -> Vec<Game> {
    let mut games = Vec::new();
    let mut libs: Vec<String> = Vec::new();
    for root in steam_roots(sys) {
        let vdf = Path::new(&root).join("steamapps").join("libraryfolders.vdf");
        if let Some(txt) = sys.read_to_string(&vdf) {
            libs.extend(vdf_paths_from(&txt));
        }
        libs.push(root);
    }
    let mut seen = HashSet::new();
    for lib in libs.into_iter().take(16) {
        let lib = lib.trim_end_matches(['\\', '/']).to_string();
        let key = lib.to_lowercase();
        if lib.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        let apps = Path::new(&lib).join("steamapps");
        let mut seen_dirs: HashSet<String> = HashSet::new();
        for e in sys.read_dir(&apps) {
            let fn_low = e
                .path
                .file_name()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !(fn_low.starts_with("appmanifest_") && fn_low.ends_with(".acf")) {
                continue;
            }
            let Some(txt) = sys.read_to_string(&e.path) else { continue };
            let Some((dir, name)) = acf_dir_name(&txt) else { continue };
            let gdir = apps.join("common").join(&dir);
            let gstr = gdir.to_string_lossy().to_string();
            if skip_dir(&gstr) {
                continue;
            }
            seen_dirs.insert(gstr.to_lowercase());
            let nm = if is_hex_name(&name) { dir.clone() } else { name };
            games.push(Game { name: nm, dir: gstr, source: "steam", exe: None });
        }
        // 补扫 steamapps\common 下尚未登记 .acf 的直接子目录（空目录会被 pick_exe 过滤）
        let common = apps.join("common");
        for e in sys.read_dir(&common) {
            let p = e.path;
            if !e.is_dir {
                continue;
            }
            let gstr = p.to_string_lossy().to_string();
            if skip_dir(&gstr) || !seen_dirs.insert(gstr.to_lowercase()) {
                continue;
            }
            let nm = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if !nm.is_empty() {
                games.push(Game { name: nm, dir: gstr, source: "steam", exe: None });
            }
        }
    }
    games
}

fn scan_epic(sys: &dyn GameLibraryPlatform) -> Vec<Game> {
    let mut games = Vec::new();
    let mut seen_dirs: HashSet<String> = HashSet::new();
    let mut parent_roots: HashSet<PathBuf> = HashSet::new();

    // 1) 优先读 Epic Manifests\*.item（带人类可读 DisplayName）
    let manifests_dir = Path::new(r"C:\ProgramData\Epic\EpicGamesLauncher\Data\Manifests");
    for e in sys.read_dir(manifests_dir) {
        let p = e.path;
        if !p.extension().map(|x| x.eq_ignore_ascii_case("item")).unwrap_or(false) {
            continue;
        }
        let Some(txt) = sys.read_to_string(&p) else { continue };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else { continue };
        let loc = expand(v.get("InstallLocation").and_then(|x| x.as_str()).unwrap_or(""));
        if loc.is_empty() || skip_dir(&loc) || !sys.is_dir(Path::new(&loc)) {
            continue;
        }
        let loc_norm = loc.trim_end_matches(['\\', '/']).to_string();
        if !seen_dirs.insert(loc_norm.to_lowercase()) {
            continue;
        }
        if let Some(parent) = Path::new(&loc_norm).parent() {
            parent_roots.insert(parent.to_path_buf());
        }
        let mut nm = v.get("DisplayName").and_then(|x| x.as_str()).unwrap_or("").trim().to_string();
        let base = Path::new(&loc_norm)
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        if nm.is_empty() || is_hex_name(&nm) {
            nm = base;
        }
        games.push(Game { name: nm, dir: loc_norm, source: "epic", exe: None });
    }

    // 2) 合并 LauncherInstalled.dat
    let dat = Path::new(r"C:\ProgramData\Epic\UnrealEngineLauncher\LauncherInstalled.dat");
    if let Some(txt) = sys.read_to_string(dat) {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) {
            for item in v.get("InstallationList").and_then(|l| l.as_array()).unwrap_or(&vec![]) {
                let loc = expand(item.get("InstallLocation").and_then(|x| x.as_str()).unwrap_or(""));
                if loc.is_empty() || skip_dir(&loc) || !sys.is_dir(Path::new(&loc)) {
                    continue;
                }
                let loc_norm = loc.trim_end_matches(['\\', '/']).to_string();
                if let Some(parent) = Path::new(&loc_norm).parent() {
                    parent_roots.insert(parent.to_path_buf());
                }
                if !seen_dirs.insert(loc_norm.to_lowercase()) {
                    continue;
                }
                let mut nm = item.get("AppName").and_then(|x| x.as_str()).unwrap_or("").to_string();
                let base = Path::new(&loc_norm)
                    .file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_default();
                if nm.is_empty() || is_hex_name(&nm) || base.len() >= 4 {
                    if base.len() >= 4 {
                        nm = base;
                    }
                }
                games.push(Game { name: nm, dir: loc_norm, source: "epic", exe: None });
            }
        }
    }

    // 3) 补扫已知 Epic 库父目录的直接子目录（如 C:\Games\epicgame\HogwartsLegacy，未进 LauncherInstalled.dat 也能识别）
    for root in parent_roots {
        for e in sys.read_dir(&root) {
            let p = e.path;
            if !e.is_dir {
                continue;
            }
            let loc_norm = p.to_string_lossy().trim_end_matches(['\\', '/']).to_string();
            if skip_dir(&loc_norm) || !seen_dirs.insert(loc_norm.to_lowercase()) {
                continue;
            }
            let base = p.file_name().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            if base.is_empty() || base.starts_with('.') {
                continue;
            }
            games.push(Game { name: base, dir: loc_norm, source: "epic", exe: None });
        }
    }
    games
}

fn scan_gog(sys: &dyn GameLibraryPlatform) -> Vec<Game> {
    let mut games = Vec::new();
    for view in [Some(0x0200u32), Some(0x0400u32)] {
        for sub in sys.registry_subkeys(RegHive::Hklm, r"SOFTWARE\GOG.com\Games", view) {
            let vals = sys.registry_values(
                RegHive::Hklm,
                &format!(r"SOFTWARE\GOG.com\Games\{}", sub),
                view,
            );
            if let Some(p) = vals.iter().find(|(k, _)| k == "path").map(|(_, v)| expand(v)) {
                if sys.is_dir(Path::new(&p)) {
                    let name = vals.iter().find(|(k, _)| k == "gamename").map(|(_, v)| v.clone()).unwrap_or(sub.clone());
                    games.push(Game { name, dir: p, source: "gog", exe: None });
                }
            }
        }
    }
    games
}

fn scan_ubisoft(sys: &dyn GameLibraryPlatform) -> Vec<Game> {
    let mut games = Vec::new();
    for view in [Some(0x0200u32), Some(0x0400u32)] {
        for sub in sys.registry_subkeys(RegHive::Hklm, r"SOFTWARE\Ubisoft\Launcher\Installs", view) {
            let vals = sys.registry_values(
                RegHive::Hklm,
                &format!(r"SOFTWARE\Ubisoft\Launcher\Installs\{}", sub),
                view,
            );
            if let Some(p) = vals.iter().find(|(k, _)| k == "installdir").map(|(_, v)| expand(v)) {
                if sys.is_dir(Path::new(&p)) {
                    let name = Path::new(&p)
                        .file_name()
                        .map(|s| s.to_string_lossy().to_string())
                        .unwrap_or_default();
                    games.push(Game { name, dir: p, source: "ubisoft", exe: None });
                }
            }
        }
    }
    games
}

fn scan_wegame(sys: &dyn GameLibraryPlatform) -> Vec<Game> {
    let mut games = Vec::new();
    let skip_children = ["rail_apps", "rail_files", "rail_user_data", "common_apps", "downloading", "version", "logs"];
    let mut roots = Vec::new();
    for d in sys.fixed_drive_letters() {
        for cand in [
            format!("{}:\\WeGameApps", d),
            format!("{}:\\Program Files\\WeGameApps", d),
            format!("{}:\\Program Files (x86)\\WeGameApps", d),
        ] {
            if sys.is_dir(Path::new(&cand)) {
                roots.push(cand);
            }
        }
    }
    let mut seen = HashSet::new();
    for root in roots {
        let key = root.to_lowercase();
        if !seen.insert(key) {
            continue;
        }
        let mut candidates = Vec::new();
        let rail = Path::new(&root).join("rail_apps");
        candidates.extend(sys.read_dir(&rail).into_iter().map(|e| e.path));
        for e in sys.read_dir(Path::new(&root)) {
            let n = e
                .path
                .file_name()
                .map(|s| s.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if !skip_children.contains(&n.as_str()) {
                candidates.push(e.path);
            }
        }
        for gdir in candidates {
            if !sys.is_dir(&gdir) {
                continue;
            }
            let s = gdir.to_string_lossy().to_string();
            if skip_dir(&s) {
                continue;
            }
            let name = gdir.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default();
            games.push(Game { name, dir: s, source: "wegame", exe: None });
        }
    }
    games
}

/// 生产 scan()：按配置跑各平台，选主 exe，同一 exe 去重。
pub fn scan(cfg: &Config, log: &EventLog) -> (Vec<Game>, Vec<(&'static str, usize)>) {
    scan_with(cfg, log, default_game_library_platform())
}

/// 平台注入版扫描：规则层测试可传入内存 mock 平台，不访问真实注册表/盘符/文件系统。
pub fn scan_with(
    cfg: &Config,
    log: &EventLog,
    sys: &dyn GameLibraryPlatform,
) -> (Vec<Game>, Vec<(&'static str, usize)>) {
    let gl = &cfg.game_lib;
    if !gl.enabled {
        return (Vec::new(), Vec::new());
    }
    let mut tasks: Vec<(&'static str, fn(&dyn GameLibraryPlatform) -> Vec<Game>)> = Vec::new();
    if gl.steam {
        tasks.push(("steam", scan_steam));
    }
    if gl.epic {
        tasks.push(("epic", scan_epic));
    }
    if gl.gog {
        tasks.push(("gog", scan_gog));
    }
    if gl.ubisoft {
        tasks.push(("ubisoft", scan_ubisoft));
    }
    if gl.wegame {
        tasks.push(("wegame", scan_wegame));
    }
    let mut raw_games: Vec<Game> = Vec::new();
    let mut sources: Vec<(&'static str, usize)> = Vec::new();
    for (label, f) in tasks {
        let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(sys)))
            .unwrap_or_else(|_| {
                log.write("game_lib", &format!("游戏库扫描 {} 失败", label));
                Vec::new()
            });
        sources.push((label, got.len()));
        raw_games.extend(got);
    }
    if !raw_games.is_empty() {
        let workers = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .min(raw_games.len())
            .clamp(1, 8);
        if workers <= 1 {
            for g in &mut raw_games {
                g.exe = pick_exe_with(sys, Path::new(&g.dir), &g.name, 0.2);
            }
        } else {
            let chunk = raw_games.len().div_ceil(workers);
            std::thread::scope(|s| {
                for part in raw_games.chunks_mut(chunk) {
                    s.spawn(move || {
                        for g in part {
                            g.exe = pick_exe_with(sys, Path::new(&g.dir), &g.name, 0.2);
                        }
                    });
                }
            });
        }
    }
    let games: Vec<Game> = raw_games.into_iter().filter(|g| g.exe.is_some()).collect();
    // 同一 exe 只留一条，优先名字更人类可读的
    let mut uniq: std::collections::HashMap<String, Game> = std::collections::HashMap::new();
    for g in games {
        let key = g.exe.as_ref().map(|e| e.to_lowercase()).unwrap_or_default();
        match uniq.get(&key) {
            None => {
                uniq.insert(key, g);
            }
            Some(old) => {
                if g.name.len() > old.name.len() && !is_hex_name(&g.name) {
                    uniq.insert(key, g);
                }
            }
        }
    }
    let mut out: Vec<Game> = uniq.into_values().collect();
    out.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
    (out, sources)
}

fn summary(games: &[Game], sources: &[(&'static str, usize)]) -> String {
    let parts: Vec<String> = sources
        .iter()
        .filter(|(_, n)| *n > 0)
        .map(|(k, n)| format!("{} {}", k, n))
        .collect();
    format!(
        "{} 个游戏（{}）",
        games.len(),
        if parts.is_empty() { "无来源".to_string() } else { parts.join("，") }
    )
}

// ---------------- 缓存与 Watcher ----------------

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn cache_path(app_dir: &Path) -> PathBuf {
    app_dir.join("data").join(CACHE_NAME)
}

/// 缓存是否仍然新鲜（纯函数，便于测试）
pub fn cache_fresh(scanned_at: u64, now: u64, rescan_hours: u64) -> bool {
    rescan_hours > 0 && now.saturating_sub(scanned_at) < rescan_hours * 3600
}

fn load_cache(app_dir: &Path) -> Option<(Vec<Game>, u64)> {
    let txt = std::fs::read_to_string(cache_path(app_dir)).ok()?;
    let v: serde_json::Value = serde_json::from_str(&txt).ok()?;
    // 扫描算法升级后，旧版本缓存自动失效触发一次重扫
    if v.get("cache_version").and_then(|x| x.as_u64()) != Some(CACHE_VERSION as u64) {
        return None;
    }
    let scanned_at = v.get("scanned_at")?.as_u64()?;
    let games: Vec<Game> = v
        .get("games")?
        .as_array()?
        .iter()
        .filter_map(|g| {
            let name = g.get("name")?.as_str()?.to_string();
            let dir = g.get("dir")?.as_str()?.to_string();
            let source = g.get("source")?.as_str()?.to_string();
            let exe = g.get("exe").and_then(|e| e.as_str()).map(|s| s.to_string());
            // 静态借用 source 字段麻烦，缓存里统一存成 &'static 由 source 名映射回
            Some(Game { name, dir, source: static_source(&source), exe })
        })
        .collect();
    Some((games, scanned_at))
}

fn static_source(s: &str) -> &'static str {
    match s {
        "steam" => "steam",
        "epic" => "epic",
        "gog" => "gog",
        "ubisoft" => "ubisoft",
        "wegame" => "wegame",
        _ => "unknown",
    }
}

fn save_cache(app_dir: &Path, games: &[Game], sources: &[(&'static str, usize)]) {
    let p = cache_path(app_dir);
    if let Some(parent) = p.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let v = serde_json::json!({
        "cache_version": CACHE_VERSION,
        "scanned_at": now_secs(),
        "sources": sources.iter().map(|(k, n)| (*k, n)).collect::<std::collections::BTreeMap<_, _>>(),
        "games": games,
    });
    let tmp = p.with_extension("json.tmp");
    if std::fs::write(&tmp, v.to_string()).is_ok() {
        let _ = std::fs::rename(&tmp, &p);
    }
}

/// 后台游戏库观察者：缓存优先，过期/配置变化时重扫；names() 给会话判定用。
pub struct Watcher {
    names: Mutex<HashSet<String>>,
    stop: AtomicBool,
}

impl Watcher {
    /// 启动后台扫描线程；完成前 names 为空（只用手工名单）。
    pub fn start(cfg: &Config, app_dir: PathBuf, log: EventLog) -> Arc<Watcher> {
        let w = Arc::new(Watcher {
            names: Mutex::new(HashSet::new()),
            stop: AtomicBool::new(false),
        });
        let cfg0 = cfg.clone();
        let w2 = Arc::clone(&w);
        std::thread::Builder::new()
            .name("game_lib".into())
            .spawn(move || w2.loop_forever(cfg0, app_dir, log))
            .ok();
        w
    }

    /// 停止后台扫描线程（唤醒由下次轮询或进程退出自然收尾）
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// 当前库识别的游戏进程名（小写文件名），与 watch_exes 合并后判定会话。
    pub fn names(&self) -> HashSet<String> {
        self.names.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn loop_forever(&self, mut cfg: Config, app_dir: PathBuf, log: EventLog) {
        let cfg_path = app_dir.join("config.json");
        let mut last_gl = cfg.game_lib.clone();
        let mut force_rescan = false;
        let mut scan_deadline = Instant::now(); // 启动即检查一次（缓存新鲜则免扫）
        loop {
            if self.stop.load(Ordering::SeqCst) {
                return;
            }
            // 配置热加载：使用 app_dir/config.json（避免 CWD 漂移失效），平台开关变化 → 强制绕过缓存重扫
            if cfg.reload_if_changed(&cfg_path) && cfg.game_lib != last_gl {
                last_gl = cfg.game_lib.clone();
                force_rescan = true;
                scan_deadline = Instant::now();
            }
            if !cfg.game_lib.enabled {
                let mut guard = self.names.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.is_empty() {
                    guard.clear();
                    log.write("game_lib", "游戏库自动识别已关闭，清空库名单");
                }
                scan_deadline = Instant::now() + Duration::from_secs(60);
            } else if scan_deadline <= Instant::now() {
                let fresh_games = if force_rescan {
                    None
                } else {
                    load_cache(&app_dir)
                        .filter(|(_, at)| cache_fresh(*at, now_secs(), cfg.game_lib.rescan_hours as u64))
                        .map(|(g, _)| g)
                };
                force_rescan = false;
                let games = match fresh_games {
                    Some(g) => g,
                    None => {
                        let t0 = Instant::now();
                        let (games, sources) = scan(&cfg, &log);
                        save_cache(&app_dir, &games, &sources);
                        log.write(
                            "game_lib",
                            &format!(
                                "游戏库识别（{}ms）：{}",
                                t0.elapsed().as_millis(),
                                summary(&games, &sources)
                            ),
                        );
                        games
                    }
                };
                let set: HashSet<String> = games
                    .iter()
                    .filter_map(|g| g.exe.as_ref())
                    .map(|e| {
                        Path::new(e)
                            .file_name()
                            .map(|s| s.to_string_lossy().to_lowercase())
                            .unwrap_or_default()
                    })
                    .filter(|n| !n.is_empty())
                    .collect();
                if set.is_empty() {
                    log.write("game_lib", "游戏库识别：0 个游戏（无来源或目录里没有主 exe）");
                }
                *self.names.lock().unwrap_or_else(|e| e.into_inner()) = set;
                // 下次重扫：rescan_hours 后（最小 10 分钟兜底）
                let hours = cfg.game_lib.rescan_hours as u64;
                scan_deadline = Instant::now() + Duration::from_secs((hours * 3600).max(600));
            }
            // 分段短睡（1s×5=5s），支持 stop / 配置变化更快响应
            for _ in 0..5 {
                if self.stop.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

/// 是否属于被排除进程（用户 exclude_processes ∪ 内置平台启动器黑名单）
pub fn is_excluded_process(cfg: &Config, name: &str) -> bool {
    let low = name.trim().to_lowercase();
    if low.is_empty() {
        return true;
    }
    BUILTIN_EXCLUDE_PROCESSES.contains(&low.as_str())
        || cfg.exclude_processes.iter().any(|e| e.eq_ignore_ascii_case(&low))
}

/// 判断单个进程名（大小写不敏感）是否命中监控名单且未被排除（供 WMI 唤醒复用）
pub fn is_watched_process(
    watch_exes: &[String],
    exclude_processes: &[String],
    lib_names: &HashSet<String>,
    proc_name: &str,
) -> bool {
    let low = proc_name.trim().to_lowercase();
    if low.is_empty()
        || BUILTIN_EXCLUDE_PROCESSES.contains(&low.as_str())
        || exclude_processes.iter().any(|e| e.eq_ignore_ascii_case(&low))
    {
        return false;
    }
    watch_exes.iter().any(|w| w.eq_ignore_ascii_case(&low))
        || lib_names.iter().any(|w| w.eq_ignore_ascii_case(&low))
}

/// 会话判定（对齐生产 watch 合并口径）：
/// 手工名单(watch_exes) ∪ 游戏库名单 − (exclude_processes ∪ 内置平台启动器)，任一进程在快照中出现 = active。
pub fn game_watch_hit(
    cfg: &Config,
    lib_names: &HashSet<String>,
    snap: &crate::procs::ProcSnapshot,
) -> bool {
    let wanted: HashSet<String> = cfg
        .watch_exes
        .iter()
        .chain(lib_names.iter())
        .filter(|n| !is_excluded_process(cfg, n))
        .map(|n| n.to_lowercase())
        .collect();
    !wanted.is_empty() && snap.entries.iter().any(|e| wanted.contains(&e.name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    #[test]
    fn vdf_paths_parse_all_entries() {
        let vdf = r#"
"library"
{
  "0" { "path" "C:\\SteamLibrary" }
  "1" { "path" "C:\\SteamLibrary" }
}"#;
        let v = vdf_paths_from(vdf);
        assert_eq!(v, vec!["C:\\SteamLibrary", "C:\\SteamLibrary"]);
    }

    #[test]
    fn acf_extracts_installdir_and_name() {
        let acf = r#"
"AppState"
{
  "name"  "Counter-Strike 2"
  "installdir"  "Counter-Strike Global Offensive"
}"#;
        let (dir, name) = acf_dir_name(acf).unwrap();
        assert_eq!(dir, "Counter-Strike Global Offensive");
        assert_eq!(name, "Counter-Strike 2");
    }

    #[test]
    fn norm_and_hex_name_match_production() {
        assert_eq!(norm("Counter-Strike 2"), "counterstrike2");
        assert!(is_hex_name("0123456789abcdef"));
        assert!(!is_hex_name("crossfire"));
    }

    #[test]
    fn skip_dir_matches_production_words() {
        assert!(skip_dir(r"C:\Steam\steamapps\common\Steam Library"));
        assert!(skip_dir(r"C:\Games\wallpaper_engine"));
        assert!(!skip_dir(r"C:\Games\WeGameApps\逆战"));
    }

    #[test]
    fn cache_fresh_boundary() {
        // 生产：now - scanned_at < hours*3600 才新鲜
        assert!(cache_fresh(1000, 1000 + 6 * 3600 - 1, 6));
        assert!(!cache_fresh(1000, 1000 + 6 * 3600, 6));
        assert!(!cache_fresh(1000, 1000, 0));
    }

    #[test]
    fn pick_exe_prefers_name_match_over_size() {
        // 目录 + 两个 exe：大但不匹配（起名像工具）vs 小但名字对得上
        let dir = std::env::temp_dir().join(format!("wbox-gl-{}", std::process::id()));
        let bin = dir.join("win64");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("somegame_launcher.exe"), vec![0u8; 3 * 1048576]).unwrap();
        std::fs::write(dir.join("SomeGame.exe"), vec![0u8; 1 * 1048576]).unwrap();
        let hit = pick_exe(&dir, "SomeGame", 0.2).unwrap();
        assert!(hit.to_lowercase().ends_with("somegame.exe"), "got {}", hit);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pick_exe_excludes_launcher_words() {
        let dir = std::env::temp_dir().join(format!("wbox-gl2-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("launcher.exe"), vec![0u8; 1048576]).unwrap();
        std::fs::write(dir.join("unins000.exe"), vec![0u8; 1048576]).unwrap();
        assert_eq!(pick_exe(&dir, "SomeGame", 0.2), None);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn pick_exe_initials_match() {
        // 词首缩写：Counter-Strike 2 -> cs2
        let dir = std::env::temp_dir().join(format!("wbox-gl3-{}", std::process::id()));
        let bin = dir.join("binaries");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("cs2.exe"), vec![0u8; 1048576]).unwrap();
        let hit = pick_exe(&dir, "Counter-Strike 2", 0.2).unwrap();
        assert!(hit.to_lowercase().ends_with("cs2.exe"), "got {}", hit);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn default_watch_names_cover_two_production_games() {
        let c = Config::default();
        assert!(c.watch_exes.contains(&"crossfire.exe".to_string()));
        assert!(c.game_lib.steam && c.game_lib.wegame && c.game_lib.enabled);
        assert_eq!(c.game_lib.rescan_hours, 6);
    }

    #[test]
    fn wegame_and_launchers_never_trigger_game_session() {
        let mut c = Config::default();
        c.watch_exes.push("wegame.exe".into());
        c.watch_exes.push("Steam.exe".into());
        let lib: HashSet<String> = ["epicgameslauncher.exe".to_string()].into_iter().collect();
        let make_snap = |names: &[&str]| crate::procs::ProcSnapshot {
            entries: names
                .iter()
                .enumerate()
                .map(|(i, n)| crate::procs::ProcEntry {
                    pid: (i + 100) as u32,
                    name: n.to_lowercase(),
                    exe: None,
                    start_time_sec: None,
                })
                .collect(),
        };
        let snap_launchers = make_snap(&[
            "wegame.exe",
            "Steam.exe",
            "EpicGamesLauncher.exe",
            "rail.exe",
        ]);
        assert!(!game_watch_hit(&c, &lib, &snap_launchers));
        assert!(!is_watched_process(&c.watch_exes, &c.exclude_processes, &lib, "wegame.exe"));
        assert!(is_watched_process(&c.watch_exes, &c.exclude_processes, &lib, "tgame.exe"));
        // 混合大小写的 watch_exes (如 TGame.exe) 也必须准确命中
        let snap_game = make_snap(&["TGame.exe"]);
        assert!(game_watch_hit(&c, &HashSet::new(), &snap_game));
    }

    #[test]
    fn pick_exe_finds_depth3_source2_and_ue_games_and_skips_tools() {
        let base = std::env::temp_dir().join(format!("wbox-gl-d3-{}", std::process::id()));
        // 1) Source 2 (CS2): depth=3 game\bin\win64\cs2.exe + vconsole2.exe
        let cs2_dir = base.join("Counter-Strike Global Offensive");
        let cs2_bin = cs2_dir.join("game").join("bin").join("win64");
        std::fs::create_dir_all(&cs2_bin).unwrap();
        std::fs::write(cs2_bin.join("vconsole2.exe"), vec![0u8; 4 * 1048576]).unwrap();
        std::fs::write(cs2_bin.join("cs2.exe"), vec![0u8; 2 * 1048576]).unwrap();
        let hit_cs2 = pick_exe(&cs2_dir, "Counter-Strike 2", 0.2).unwrap();
        assert!(hit_cs2.to_lowercase().ends_with("cs2.exe"), "got {}", hit_cs2);

        // 2) Unreal Engine (WARDOGS): depth=3 Wardogs\Binaries\Win64\WardogsClient-Win64-Shipping.exe
        let wd_dir = base.join("Wardogs");
        let wd_bin = wd_dir.join("Wardogs").join("Binaries").join("Win64");
        let eng_bin = wd_dir.join("Engine").join("Binaries").join("Win64");
        std::fs::create_dir_all(&wd_bin).unwrap();
        std::fs::create_dir_all(&eng_bin).unwrap();
        std::fs::write(wd_dir.join("WardogsLauncher-Shipping.exe"), vec![0u8; 1048576]).unwrap();
        std::fs::write(eng_bin.join("CrashReportClient.exe"), vec![0u8; 5 * 1048576]).unwrap();
        std::fs::write(wd_bin.join("WardogsClient-Win64-Shipping.exe"), vec![0u8; 3 * 1048576]).unwrap();
        let hit_wd = pick_exe(&wd_dir, "WARDOGS", 0.2).unwrap();
        assert!(hit_wd.to_lowercase().ends_with("wardogsclient-win64-shipping.exe"), "got {}", hit_wd);

        // 3) WeGame: skip WeGameLauncher\tinydl\TinyDL.exe
        let wg_dir = base.join("金铲铲之战");
        let wg_dl = wg_dir.join("WeGameLauncher").join("tinydl");
        let wg_pkg = wg_dir.join("x64").join("package");
        std::fs::create_dir_all(&wg_dl).unwrap();
        std::fs::create_dir_all(&wg_pkg).unwrap();
        std::fs::write(wg_dl.join("TinyDL.exe"), vec![0u8; 12 * 1048576]).unwrap();
        std::fs::write(wg_pkg.join("jkchess_hd.exe"), vec![0u8; 500_000]).unwrap();
        let hit_wg = pick_exe(&wg_dir, "金铲铲之战", 0.2).unwrap();
        assert!(hit_wg.to_lowercase().ends_with("jkchess_hd.exe"), "got {}", hit_wg);

        std::fs::remove_dir_all(&base).ok();
    }

    struct MemPlatform {
        dirs: std::collections::HashMap<PathBuf, Vec<crate::platform::DirEntryInfo>>,
        files: std::collections::HashMap<PathBuf, String>,
        sizes: std::collections::HashMap<PathBuf, u64>,
        dir_set: HashSet<PathBuf>,
        drives: Vec<char>,
    }

    impl GameLibraryPlatform for MemPlatform {
        fn registry_string(&self, _h: RegHive, _p: &str, _v: &str, _view: Option<u32>) -> Option<String> {
            None
        }
        fn registry_subkeys(&self, _h: RegHive, _p: &str, _view: Option<u32>) -> Vec<String> {
            Vec::new()
        }
        fn registry_values(&self, _h: RegHive, _p: &str, _view: Option<u32>) -> Vec<(String, String)> {
            Vec::new()
        }
        fn fixed_drive_letters(&self) -> Vec<char> {
            self.drives.clone()
        }
        fn read_to_string(&self, path: &Path) -> Option<String> {
            self.files.get(path).cloned()
        }
        fn read_dir(&self, path: &Path) -> Vec<crate::platform::DirEntryInfo> {
            self.dirs.get(path).cloned().unwrap_or_default()
        }
        fn metadata_len(&self, path: &Path) -> Option<u64> {
            self.sizes.get(path).copied()
        }
        fn is_dir(&self, path: &Path) -> bool {
            self.dir_set.contains(path)
        }
    }

    #[test]
    fn scan_with_in_memory_platform_mock_without_windows_api() {
        use crate::platform::DirEntryInfo;
        let root = PathBuf::from(r"D:\WeGameApps");
        let rail = root.join("rail_apps");
        let gdir = rail.join("DemoGame");
        let exe = gdir.join("DemoGame.exe");
        let mut dirs = std::collections::HashMap::new();
        dirs.insert(
            root.clone(),
            vec![DirEntryInfo { path: rail.clone(), is_dir: true, is_file: false, is_symlink: false }],
        );
        dirs.insert(
            rail.clone(),
            vec![DirEntryInfo { path: gdir.clone(), is_dir: true, is_file: false, is_symlink: false }],
        );
        dirs.insert(
            gdir.clone(),
            vec![DirEntryInfo { path: exe.clone(), is_dir: false, is_file: true, is_symlink: false }],
        );
        let mut sizes = std::collections::HashMap::new();
        sizes.insert(exe.clone(), 1_048_576u64);
        let mem = MemPlatform {
            dirs,
            files: std::collections::HashMap::new(),
            sizes,
            dir_set: [root.clone(), rail, gdir.clone()].into_iter().collect(),
            drives: vec!['D'],
        };
        let mut cfg = Config::default();
        cfg.game_lib.enabled = true;
        cfg.game_lib.steam = false;
        cfg.game_lib.epic = false;
        cfg.game_lib.gog = false;
        cfg.game_lib.ubisoft = false;
        cfg.game_lib.wegame = true;
        let log = EventLog::new(&std::env::temp_dir());
        let (games, sources) = scan_with(&cfg, &log, &mem);
        assert_eq!(games.len(), 1, "内存 mock 平台应识别出 WeGame 游戏: {:?}", games);
        assert_eq!(games[0].name, "DemoGame");
        assert_eq!(games[0].source, "wegame");
        assert_eq!(games[0].exe.as_deref(), Some(exe.to_string_lossy().as_ref()));
        assert!(sources.iter().any(|(k, n)| *k == "wegame" && *n == 1));
    }
}
