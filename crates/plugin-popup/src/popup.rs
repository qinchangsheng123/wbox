// 弹窗拦截插件：移植生产 popup_guard.py v2.1.0（内核 PopupGuard）语义
//
// 安全边界逐条继承：
//   - 主手段在进程层：exe 名 ∩ 路径片段双命中才动手（同名 exe 遍地都是）
//   - protect_names / NEVER_KILL 一律不碰（宁可漏杀，不可误杀）
//   - 游戏运行期间只发 WM_CLOSE 绝不结束进程（ClientBrowser 还承载游戏内嵌页面）
//   - arm 后基线窗口不碰，只处理监视期内新出现的
//   - 观察模式只判定只记录

use wbox_core::config::PopupConf;
use wbox_core::host_api::{HostHandle, NullHost, WindowInfo};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// 进程树里可能混进来的系统进程，一律不碰（宁可漏杀，不可误杀）
const NEVER_KILL: &[&str] = &[
    "system", "smss.exe", "csrss.exe", "wininit.exe", "services.exe",
    "lsass.exe", "winlogon.exe", "fontdrvhost.exe", "dwm.exe",
    "explorer.exe", "conhost.exe", "ctfmon.exe", "sihost.exe",
];
/// 系统外壳自己的一次性窗口，不算新弹窗
const SHELL_NOISE_NAMES: &[&str] = &[
    "explorer.exe", "dwm.exe", "sihost.exe", "ctfmon.exe",
    "searchhost.exe", "startmenuexperiencehost.exe", "shellexperiencehost.exe",
    "textinputhost.exe", "applicationframehost.exe",
    "msedge.exe", "msedgewebview2.exe", "chrome.exe", "firefox.exe",
];
const SHELL_NOISE_CLASSES: &[&str] = &[
    "progman", "workerw", "shell_traywnd", "shell_secondarytraywnd",
    "tooltips_class32", "tasklistoverlaywnd", "windows.ui.core.corewindow",
    "multitaskingviewframe", "foregroundstaging", "default ime",
];
/// path_hints 缺省/清空时回落值；绝不能退化成"只看进程名"
const DEFAULT_PATH_HINTS: &str = "\\clientbrowser2\\";
/// 结束失败日志节流窗口（秒）
const KILL_FAIL_LOG_SEC: u64 = 60;

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn exe_name_of(path: &str) -> String {
    path.replace('/', "\\")
        .rsplit('\\')
        .next()
        .unwrap_or("")
        .to_lowercase()
}

/// 纯判定函数集：与 Win32 解耦，可单测（对齐 PopupGuard._hint_hit 等私有方法）
pub struct Rules {
    process_names: HashSet<String>,
    path_hints: Vec<String>,
    title_keywords: Vec<String>,
    path_keywords: Vec<String>,
    protect_names: HashSet<String>,
}

impl Rules {
    pub fn from_cfg(cfg: &PopupConf) -> Self {
        let mut path_hints: Vec<String> = cfg
            .path_hints
            .iter()
            .map(|s| s.trim().to_lowercase().replace('/', "\\"))
            .filter(|s| !s.is_empty())
            .collect();
        if path_hints.is_empty() {
            path_hints.push(DEFAULT_PATH_HINTS.to_lowercase());
        }
        Rules {
            process_names: cfg.process_names.iter().map(|s| s.to_lowercase()).collect(),
            path_hints,
            title_keywords: cfg.title_keywords.iter().map(|s| s.to_lowercase()).collect(),
            path_keywords: cfg.path_keywords.iter().map(|s| s.to_lowercase()).collect(),
            protect_names: cfg.protect_names.iter().map(|s| s.to_lowercase()).collect(),
        }
    }

    /// 路径片段命中（构造期已预归一化并保证非空；斜杠统一再比）
    pub fn hint_hit(&self, path: &str) -> bool {
        let p = path.to_lowercase().replace('/', "\\");
        if p.is_empty() {
            return false;
        }
        self.path_hints.iter().any(|h| p.contains(h.as_str()))
    }

    pub fn title_hit(&self, title: &str) -> bool {
        let t = title.to_lowercase();
        if t.is_empty() {
            return false;
        }
        self.title_keywords.iter().any(|k| t.contains(k))
    }

    pub fn path_kw_hit(&self, path: &str) -> bool {
        let p = path.to_lowercase();
        if p.is_empty() {
            return false;
        }
        self.path_keywords.iter().any(|k| p.contains(k))
    }

    pub fn name_hit(&self, name: &str) -> bool {
        !name.is_empty() && self.process_names.contains(&name.to_lowercase())
    }

    pub fn protected(&self, name: &str) -> bool {
        !name.is_empty() && self.protect_names.contains(&name.to_lowercase())
    }

    /// 窗口候选判定（必要条件，不充分）：进程名命中，或路径命中 hints 且不在保护名单
    pub fn candidate(&self, name: &str, path: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        let low = name.to_lowercase();
        if NEVER_KILL.contains(&low.as_str()) || self.protected(&low) {
            return false;
        }
        self.name_hit(&low) || self.hint_hit(path)
    }

    /// 宿主判定（充分条件）：exe 名与路径片段必须同时命中
    pub fn target(&self, name: &str, path: &str) -> bool {
        if name.is_empty() || self.protected(name) {
            return false;
        }
        let low = name.to_lowercase();
        if NEVER_KILL.contains(&low.as_str()) {
            return false;
        }
        self.name_hit(&low) && self.hint_hit(path)
    }

    /// 系统外壳一次性窗口
    pub fn shell_noise(name: &str, class: &str) -> bool {
        let n = name.to_lowercase();
        let c = class.to_lowercase();
        if SHELL_NOISE_NAMES.contains(&n.as_str()) {
            return true;
        }
        if SHELL_NOISE_CLASSES.contains(&c.as_str()) {
            return true;
        }
        c.starts_with("#32768") || c.contains("overlaywnd") || c.starts_with("tooltips_")
    }
}

/// PopupGuard 状态机移植
pub struct PopupGuard {
    pub cfg: PopupConf,
    rules: Rules,
    armed: bool,
    armed_at: u64,
    until: u64,
    baseline: HashSet<isize>,
    handled: HashSet<isize>,
    logged: HashSet<isize>,
    closed: usize,
    seen: usize,
    last_scan: u64,
    session_early: u32,
    early_attempts: HashMap<isize, u32>,
    early_logged: HashSet<isize>,
    early_failed: HashSet<isize>,
    kill_fail_logged: HashMap<(u32, String, Option<u64>), u64>,
    path_cache: HashMap<u32, String>,
    host: HostHandle,
}

impl PopupGuard {
    pub fn new(cfg: PopupConf) -> Self {
        let rules = Rules::from_cfg(&cfg);
        PopupGuard {
            cfg,
            rules,
            armed: false,
            armed_at: 0,
            until: 0,
            baseline: HashSet::new(),
            handled: HashSet::new(),
            logged: HashSet::new(),
            closed: 0,
            seen: 0,
            last_scan: 0,
            session_early: 0,
            early_attempts: HashMap::new(),
            early_logged: HashSet::new(),
            early_failed: HashSet::new(),
            kill_fail_logged: HashMap::new(),
            path_cache: HashMap::new(),
            host: Arc::new(NullHost),
        }
    }

    fn set_host(&mut self, host: HostHandle) {
        self.host = host;
    }

    fn begin_session(&mut self) {
        self.session_early = 0;
        self.early_attempts.clear();
        self.early_logged.clear();
        self.early_failed.clear();
        self.kill_fail_logged.clear();
    }

    pub fn update_cfg(&mut self, cfg: PopupConf) {
        self.rules = Rules::from_cfg(&cfg);
        self.cfg = cfg;
        if !self.cfg.enabled {
            self.armed = false;
        }
    }

    /// 游戏全部退出时调用：先清一轮进程，再拍窗口基线开始监视
    pub fn arm(&mut self, procs: &HashMap<u32, String>, game_alive: bool, log: &dyn Fn(&str)) {
        if !self.cfg.enabled {
            return;
        }
        self.armed = true;
        self.armed_at = now_secs();
        self.until = self.armed_at + self.cfg.watch_sec;
        self.handled.clear();
        self.logged.clear();
        self.closed = 0;
        self.seen = 0;
        self.last_scan = 0;
        self.early_attempts.clear();
        self.early_logged.clear();
        self.early_failed.clear();

        // 关键顺序：先清宿主进程再拍基线，否则复活的同名窗口会被基线放走
        if !game_alive {
            self.sweep("游戏退出", procs, game_alive, log);
        }
        let host = self.host.clone();
        self.baseline = host.proc_enum_windows_info(true).iter().map(|w| w.hwnd).collect();
        log(&format!(
            "弹窗监视开始：基线 {} 个窗口，往后 {} 秒内出现的新窗口才处理（本局提前拦截 {} 次）",
            self.baseline.len(),
            self.cfg.watch_sec,
            self.session_early
        ));
    }

    /// 结束宿主进程树（exe 名 + 路径片段双命中的根，后序先子后父）
    pub fn sweep(
        &mut self,
        why: &str,
        _procs: &HashMap<u32, String>,
        game_alive: bool,
        log: &dyn Fn(&str),
    ) -> usize {
        self.sweep_inner(why, _procs, game_alive, false, log)
    }

    fn sweep_inner(
        &mut self,
        why: &str,
        _procs: &HashMap<u32, String>,
        game_alive: bool,
        quiet_empty: bool,
        log: &dyn Fn(&str),
    ) -> usize {
        if !self.cfg.enabled || !self.cfg.kill_tree || game_alive {
            return 0;
        }
        let host = self.host.clone();
        let rows = host.proc_rows_ppid();
        if rows.is_empty() {
            return 0;
        }
        let mut kids: HashMap<u32, Vec<u32>> = HashMap::new();
        let mut parent: HashMap<u32, u32> = HashMap::new();
        let mut exe_of: HashMap<u32, String> = HashMap::new();
        for (pid, exe, ppid) in &rows {
            parent.insert(*pid, *ppid);
            exe_of.insert(*pid, exe.clone());
            kids.entry(*ppid).or_default().push(*pid);
        }

        let alive: HashSet<u32> = parent.keys().copied().collect();
        self.path_cache.retain(|pid, _| alive.contains(pid));
        let mut hits: Vec<(u32, String, String)> = Vec::new();
        for (pid, exe, _pp) in &rows {
            if *pid <= 4 {
                continue;
            }
            // 快路径：exe 名先粗筛，命中再 OpenProcess 查完整路径
            if !self.rules.name_hit(exe) {
                continue;
            }
            let path = self.cached_path(*pid);
            if path.is_empty() || !self.rules.hint_hit(&path) {
                continue;
            }
            if self.rules.target(exe, &path) {
                hits.push((*pid, exe.clone(), path));
            }
        }

        // 只处理树根：CEF 子进程跟着根走
        let hit_pids: HashSet<u32> = hits.iter().map(|h| h.0).collect();
        let roots: Vec<&(u32, String, String)> =
            hits.iter().filter(|h| !hit_pids.contains(&parent[&h.0])).collect();

        let mut done = 0;
        for (pid, exe, path) in roots {
            if self.cfg.observe_only {
                log(&format!(
                    "[观察模式] 本应结束宿主进程树 {} (pid {}) —— {}",
                    exe, pid, why
                ));
                continue;
            }
            // 后序收集：先叶子后根（带 visited 环保护）
            let mut order: Vec<u32> = Vec::new();
            let mut visited: HashSet<u32> = HashSet::new();
            fn walk(
                p: u32,
                kids: &HashMap<u32, Vec<u32>>,
                visited: &mut HashSet<u32>,
                order: &mut Vec<u32>,
                depth: u32,
            ) {
                if depth > 8 || !visited.insert(p) {
                    return;
                }
                if let Some(cs) = kids.get(&p) {
                    for c in cs.clone() {
                        walk(c, kids, visited, order, depth + 1);
                    }
                }
                order.push(p);
            }
            walk(*pid, &kids, &mut visited, &mut order, 0);
            let born = host.proc_created_sec(*pid);
            let mut sub_ok = 0;
            for p in &order[..order.len().saturating_sub(1)] {
                let sub_name = exe_of.get(p).cloned().unwrap_or_default().to_lowercase();
                if NEVER_KILL.contains(&sub_name.as_str()) || self.rules.protected(&sub_name) {
                    continue;
                }
                // ppid 复用保护：比宿主还老的进程不是它拉起来的
                if let Some(b) = born {
                    if let Some(cb) = host.proc_created_sec(*p) {
                        if cb + 1 < b {
                            continue;
                        }
                    }
                }
                if host.proc_terminate(*p) {
                    sub_ok += 1;
                }
            }
            let mut root_ok = false;
            if let Some(root) = order.last() {
                let rn = exe_of.get(root).cloned().unwrap_or_default().to_lowercase();
                if !NEVER_KILL.contains(&rn.as_str()) {
                    root_ok = host.proc_terminate(*root);
                }
            }
            if root_ok || sub_ok > 0 {
                done += 1;
                log(&format!(
                    "{}：结束弹窗宿主 {} (pid {}) 及 {} 个子进程 —— {}",
                    why, exe, pid, sub_ok, path
                ));
            } else {
                let key = (*pid, exe.to_lowercase(), born);
                let now = now_secs();
                let last = self.kill_fail_logged.get(&key).copied().unwrap_or(0);
                if now.saturating_sub(last) >= KILL_FAIL_LOG_SEC {
                    self.kill_fail_logged.insert(key, now);
                    log(&format!("{}：结束弹窗宿主失败 {} (pid {}) —— {}", why, exe, pid, path));
                }
            }
        }
        if hits.is_empty() && !quiet_empty {
            // quiet_empty=true 只抑制"未发现"，保留查杀/失败/观察日志
            log(&format!("{}：未发现弹窗宿主进程", why));
        }
        done
    }

    fn cached_path(&mut self, pid: u32) -> String {
        if let Some(p) = self.path_cache.get(&pid) {
            return p.clone();
        }
        let p = self.host.proc_process_path(pid);
        self.path_cache.insert(pid, p.clone());
        p
    }

    /// 会话中提前拦截：宿主窗口一显示就发 WM_CLOSE，绝不结束进程
    pub fn watch_early(
        &mut self,
        procs: &HashMap<u32, String>,
        log: &dyn Fn(&str),
    ) -> usize {
        if !self.cfg.enabled || !self.cfg.early_close_enabled {
            return 0;
        }
        let host = self.host.clone();
        let wins = host.proc_enum_windows_info(true);
        let visible: HashSet<isize> = wins.iter().map(|w| w.hwnd).collect();
        // 窗口消失后允许同一 hwnd 复用重新计数
        self.early_attempts.retain(|h, _| visible.contains(h));
        self.early_logged.retain(|h| visible.contains(h));
        self.early_failed.retain(|h| visible.contains(h));
        if wins.is_empty() {
            return 0;
        }

        let alive: HashSet<u32> = wins.iter().map(|w| w.pid).collect();
        self.path_cache.retain(|pid, _| alive.contains(pid));
        let mut by_pid: HashMap<u32, Vec<&WindowInfo>> = HashMap::new();
        for w in &wins {
            let name = procs.get(&w.pid).cloned().unwrap_or_default();
            if name.is_empty() {
                continue;
            }
            if self.rules.candidate(&name, "") {
                by_pid.entry(w.pid).or_default().push(w);
                continue;
            }
            if self.rules.protected(&name) || NEVER_KILL.contains(&name.to_lowercase().as_str()) {
                continue;
            }
            let path = self.cached_path(w.pid);
            if !path.is_empty() && self.rules.candidate(&name, &path) {
                by_pid.entry(w.pid).or_default().push(w);
            }
        }

        let max_tries = self.cfg.early_max_tries.max(1);
        let mut done = 0;
        for (pid, items) in by_pid {
            let path = self.cached_path(pid);
            if !self.rules.target(&exe_name_of(&path), &path) {
                continue;
            }
            let exe = exe_name_of(&path);
            for w in items {
                let tried = self.early_attempts.get(&w.hwnd).copied().unwrap_or(0);
                if tried >= max_tries {
                    if !self.early_failed.contains(&w.hwnd) {
                        self.early_failed.insert(w.hwnd);
                        log(&format!(
                            "提前拦截：WM_CLOSE 连发 {} 次窗口仍在 (pid {})，等游戏退干净后由进程树清理兜底",
                            tried, pid
                        ));
                    }
                    continue;
                }
                if self.cfg.observe_only {
                    log(&format!(
                        "[观察模式] 游戏会话中命中提前拦截规则 {} (pid {}) 标题={:?}（未关闭）",
                        exe, pid, w.title
                    ));
                    self.early_attempts.insert(w.hwnd, max_tries);
                    self.handled.insert(w.hwnd);
                    continue;
                }
                self.early_attempts.insert(w.hwnd, tried + 1);
                if host.proc_close_hwnd(w.hwnd) {
                    done += 1;
                    self.session_early += 1;
                    if !self.early_logged.contains(&w.hwnd) {
                        self.early_logged.insert(w.hwnd);
                        log(&format!("提前拦截弹窗：{} (pid {}) —— 已发送 WM_CLOSE", exe, pid));
                    }
                }
            }
        }
        done
    }

    /// 监视期主循环：窗口层兜底 + 新窗口判定关闭
    pub fn tick(
        &mut self,
        procs: &HashMap<u32, String>,
        game_alive: bool,
        log: &dyn Fn(&str),
    ) {
        if !self.armed || !self.cfg.enabled {
            return;
        }
        let now = now_secs();
        if now > self.until {
            log(&format!(
                "弹窗监视结束（到时间）：新窗口 {} 个，关闭 {} 个，提前拦截 {} 次",
                self.seen, self.closed, self.session_early
            ));
            self.armed = false;
            return;
        }
        // v2.2.0 对齐：delay_sec 已删（正式版减法），监视期从 armed 起立即扫描
        if self.cfg.scan_interval_sec > 0 && now.saturating_sub(self.last_scan) < self.cfg.scan_interval_sec {
            return;
        }
        self.last_scan = now;

        // 窗口层兜底：宿主被重新拉起时再清一次进程（仅静默未发现，命中查杀正常写日志）
        self.sweep_inner("监视期", procs, game_alive, true, log);

        let host = self.host.clone();
        let wins = host.proc_enum_windows_info(true);
        let alive: HashSet<u32> = wins.iter().map(|w| w.pid).collect();
        self.path_cache.retain(|pid, _| alive.contains(pid));
        for w in wins {
            if self.baseline.contains(&w.hwnd) || self.handled.contains(&w.hwnd) {
                continue;
            }
            let path = self.cached_path(w.pid);
            let name = if path.is_empty() {
                procs.get(&w.pid).cloned().unwrap_or_default()
            } else {
                exe_name_of(&path)
            };
            if Rules::shell_noise(&name, &w.class) {
                self.handled.insert(w.hwnd);
                continue;
            }
            let cand = self.rules.candidate(&name, &path);
            if !self.logged.contains(&w.hwnd) {
                self.logged.insert(w.hwnd);
                self.seen += 1;
                if self.cfg.log_all_new {
                    if cand {
                        log(&format!(
                            "弹窗监视：新窗口 {} (pid {}) 标题={:?}",
                            if name.is_empty() { "?" } else { &name },
                            w.pid,
                            w.title
                        ));
                    } else {
                        log(&format!(
                            "弹窗监视：跳过 {} (pid {}) 标题={:?} —— 不属于弹窗宿主候选",
                            if name.is_empty() { "?" } else { &name },
                            w.pid,
                            w.title
                        ));
                    }
                }
            }
            if self.rules.protected(&name) || !cand {
                continue;
            }
            let hit_proc = self.rules.target(&name, &path);
            let hit_kw = self.rules.title_hit(&w.title) && self.rules.path_kw_hit(&path);
            if !hit_proc && !hit_kw {
                continue;
            }
            let reason = if hit_proc { "proc" } else { "kw" };
            if self.cfg.observe_only {
                self.handled.insert(w.hwnd);
                log(&format!(
                    "[观察模式] 本应关闭 {} (pid {}) 标题={:?} 规则={}（未关闭）",
                    name, w.pid, w.title, reason
                ));
                continue;
            }
            if host.proc_close_hwnd(w.hwnd) {
                self.handled.insert(w.hwnd);
                self.closed += 1;
                log(&format!(
                    "已关闭弹窗：{} (pid {}) 标题={:?} —— {}",
                    name, w.pid, w.title, reason
                ));
            } else {
                log(&format!(
                    "关闭弹窗失败：{} (pid {}) 标题={:?}",
                    name, w.pid, w.title
                ));
            }
        }
    }
}

/// 插件壳：on_session/on_tick 接到 PopupGuard
pub struct PopupPlugin {
    guard: Option<PopupGuard>,
    host: HostHandle,
}

pub fn build() -> Box<dyn Plugin> {
    Box::new(PopupPlugin {
        guard: None,
        host: Arc::new(NullHost),
    })
}

fn snapshot_map(env: &TickEnv) -> HashMap<u32, String> {
    env.snapshot
        .entries
        .iter()
        .map(|e| (e.pid, e.name.clone()))
        .collect()
}

impl Plugin for PopupPlugin {
    fn id(&self) -> &'static str {
        "popup"
    }
    fn version(&self) -> &'static str {
        "1.1.3"
    }
    fn enabled(&self) -> bool {
        self.guard.as_ref().map(|g| g.cfg.enabled).unwrap_or(false)
    }

    fn bind_host(&mut self, host: HostHandle) {
        self.host = host;
        if let Some(g) = self.guard.as_mut() {
            g.set_host(self.host.clone());
        }
    }

    fn on_config(&mut self, cfg: &wbox_core::config::Config) {
        if self.guard.is_none() {
            let mut guard = PopupGuard::new(cfg.popup_guard.clone());
            guard.set_host(self.host.clone());
            self.guard = Some(guard);
        } else if let Some(g) = self.guard.as_mut() {
            g.update_cfg(cfg.popup_guard.clone());
        }
    }

    fn on_session(&mut self, ev: SessionEvent, env: &mut TickEnv) {
        let Some(g) = self.guard.as_mut() else { return };
        if !g.cfg.enabled {
            return;
        }
        let procs = snapshot_map(env);
        match ev {
            SessionEvent::Start => {
                g.begin_session();
            }
            SessionEvent::Resume => {
                // 宽限期内闪断重进：撤销已激活的监视期并拍回会话态，不再继续对空闲桌面查杀
                g.armed = false;
            }
            SessionEvent::End => {
                let game_alive = env.session_active;
                let app = env.log.clone();
                let log = move |s: &str| app.write("popup", s);
                g.arm(&procs, game_alive, &log);
            }
        }
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        let Some(g) = self.guard.as_mut() else { return };
        if !g.cfg.enabled {
            return;
        }
        let game_alive = env.session_active;
        if !game_alive && !g.armed {
            return;
        }
        let procs = snapshot_map(env);
        let app = env.log.clone();
        let log = move |s: &str| app.write("popup", s);
        // 会话中提前拦截；监视期窗口兜底
        if game_alive {
            g.watch_early(&procs, &log);
        } else if g.armed {
            g.tick(&procs, game_alive, &log);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wbox_core::host_api::HostApi;

    struct MockHost {
        terminated: std::sync::Mutex<Vec<u32>>,
    }

    impl HostApi for MockHost {
        fn proc_rows_ppid(&self) -> Vec<(u32, String, u32)> {
            vec![(100, "clientbrowser.exe".to_string(), 1)]
        }
        fn proc_process_path(&self, pid: u32) -> String {
            if pid == 100 {
                r"C:\Games\x\clientbrowser2\ClientBrowser.exe".to_string()
            } else {
                String::new()
            }
        }
        fn proc_created_sec(&self, pid: u32) -> Option<u64> {
            if pid == 100 { Some(1000) } else { None }
        }
        fn proc_terminate(&self, pid: u32) -> bool {
            self.terminated.lock().unwrap().push(pid);
            true
        }
        fn proc_close_hwnd(&self, _hwnd: isize) -> bool {
            false
        }
    }

    fn rules() -> Rules {
        Rules::from_cfg(&PopupConf::default())
    }

    #[test]
    fn hint_hit_requires_path_and_falls_back() {
        let r = rules();
        assert!(r.hint_hit("C:/Games/WeGameApps/x/clientbrowser2/ClientBrowser.exe"));
        assert!(r.hint_hit("c:\\games\\wegameapps\\a\\clientbrowser2\\b.exe"));
        assert!(!r.hint_hit("C:\\somewhere\\else\\clientbrowser.exe"));
        assert!(!r.hint_hit(""));
    }

    #[test]
    fn target_needs_name_and_hint() {
        let r = rules();
        assert!(r.target("clientbrowser.exe", "C:\\x\\clientbrowser2\\ClientBrowser.exe"));
        // 同名 exe 但路径不对：不杀（同名 exe 遍地都是）
        assert!(!r.target("clientbrowser.exe", "C:\\other\\clientbrowser.exe"));
        // 路径对但名字不对：不杀
        assert!(!r.target("qq.exe", "C:\\x\\clientbrowser2\\qq.exe"));
    }

    #[test]
    fn protect_and_never_kill() {
        let r = rules();
        assert!(r.protected("wegame.exe"));
        assert!(r.protected("QQ.exe"));
        assert!(!r.protected("clientbrowser.exe"));
        assert!(!r.candidate("explorer.exe", "C:\\x\\clientbrowser2\\a.exe"));
        assert!(!r.candidate("conhost.exe", "C:\\x\\clientbrowser2\\a.exe"));
    }

    #[test]
    fn candidate_or_target_distinction() {
        let r = rules();
        // 路径命中即候选（变体宿主），但 target 还要求名字
        assert!(r.candidate("somevariant.exe", "C:\\x\\clientbrowser2\\v.exe"));
        assert!(!r.target("somevariant.exe", "C:\\x\\clientbrowser2\\v.exe"));
        assert!(r.candidate("clientbrowser.exe", ""));
    }

    #[test]
    fn shell_noise_filter() {
        assert!(Rules::shell_noise("explorer.exe", ""));
        assert!(Rules::shell_noise("", "tooltips_class32"));
        assert!(Rules::shell_noise("", "TaskListOverlayWnd"));
        assert!(!Rules::shell_noise("clientbrowser.exe", "#32770"));
    }

    #[test]
    fn title_and_path_keywords() {
        let r = rules();
        assert!(r.title_hit("赛事直播中"));
        assert!(!r.title_hit(""));
        assert!(r.path_kw_hit("C:\\Games\\WeGameApps\\x\\a.exe"));
    }

    #[test]
    fn hint_empty_list_falls_back_to_default() {
        // 配置写成 ["  "]（纯空白）必须回落内置值，不能退化成"任意路径命中"
        let mut cfg = PopupConf::default();
        cfg.path_hints = vec!["  ".into()];
        let r = Rules::from_cfg(&cfg);
        assert!(r.hint_hit("C:\\a\\clientbrowser2\\b.exe"));
        assert!(!r.hint_hit("C:\\a\\other\\b.exe"));
    }

    #[test]
    fn update_cfg_preserves_active_watch_state() {
        let mut g = PopupGuard::new(PopupConf::default());
        g.armed = true;
        g.until = 12345;
        g.baseline.insert(77);
        g.handled.insert(88);
        let mut next = PopupConf::default();
        next.watch_sec = 99;
        g.update_cfg(next);
        assert!(g.armed);
        assert_eq!(g.until, 12345);
        assert!(g.baseline.contains(&77));
        assert!(g.handled.contains(&88));
    }

    #[test]
    fn sweep_uses_injected_host_callbacks() {
        let mut g = PopupGuard::new(PopupConf::default());
        let mock = Arc::new(MockHost {
            terminated: std::sync::Mutex::new(Vec::new()),
        });
        g.set_host(mock.clone());
        let n = g.sweep("单测", &HashMap::new(), false, &|_| {});
        assert_eq!(n, 1, "命中规则后应结束宿主进程树");
        assert_eq!(
            *mock.terminated.lock().unwrap(),
            vec![100],
            "结束进程必须经 HostApi 回调执行"
        );
    }
}
