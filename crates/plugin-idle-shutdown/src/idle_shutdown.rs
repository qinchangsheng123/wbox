// idle_shutdown 插件 v1.4.0：动态扫描本机 AI Agent + 勾选隔离 + 进程树 CPU 归属 + 短活动窗
//   - 默认只在 00:00-08:00 动作（窗口外只待命）
//   - 默认 require_activity：没观察到任务在忙就绝不关机（armed）
//   - 动态扫描本机已安装的 Agent（WorkBuddy/Qoder/反重力/dsh/Orca/豆包工作/Codex 及常见扩展），
//     落盘 data/idle_shutdown_agents.json 供面板动态列举与逐项勾选，全部取消勾选时绝不关机
//   - 进程树 CPU 差分（PPID 子树归属）：只跟踪已勾选 Agent 自身及其拉起的子进程，不误伤无关脚本
//   - 会话文件与键鼠采用短活动窗 max(90s, poll_sec*3)，消除「idle_min × 2」双倍等待
//   - 取消口：app_dir 下出现 stop.flag / .cancelled -> AbortSystemShutdownW

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use wbox_core::config::IdleShutdownConf;
use wbox_core::host_api::{HostApi, HostHandle, NullHost};
use wbox_core::plugin::{Plugin, SessionEvent, TickEnv};
use std::sync::Arc;

/// 关机失败重试退避（秒）。失败不再永久卡死：每 300s 自动重试一次。
const SHUTDOWN_RETRY_SEC: u64 = 300;
/// 关机失败告警文件（*.tmp 后缀：观察窗文件数判据天然排除；守护 status 回合读取点亮面板红点）。
const SHUTDOWN_ALERT_FILE: &str = "shutdown_alert.tmp";
/// 本机已安装 Agent 动态清单路径（供宿主 registry.rs 读取并在设置页渲染）。
const AGENTS_CATALOG_REL: &str = "data/idle_shutdown_agents.json";
/// 后台周期重扫已安装 Agent 的间隔（30 分钟）。
const AGENT_RESCAN_SECS: u64 = 1800;

/// 内置 Agent 特征表。仅本机实际检出的条目会写入动态清单并展示在设置面板。
#[derive(Clone, Copy)]
pub struct AgentSpec {
    pub id: &'static str,
    pub display: &'static str,
    pub short: &'static str,
    pub procs: &'static [&'static str],
    pub install_hints: &'static [&'static str],
    pub reg_names: &'static [&'static str],
    pub sessions: &'static [&'static str],
}

pub const AGENT_CATALOG: &[AgentSpec] = &[
    AgentSpec {
        id: "workbuddy",
        display: "WorkBuddy",
        short: "WB",
        procs: &["workbuddy.exe", "WorkBuddy-app.exe"],
        install_hints: &["HOME:.workbuddy", "LOCAL:WorkBuddy"],
        reg_names: &["WorkBuddy"],
        sessions: &["HOME:.workbuddy\\projects"],
    },
    AgentSpec {
        id: "qoder",
        display: "Qoder",
        short: "Qoder",
        procs: &["qoder.exe"],
        install_hints: &["HOME:.qoder", "LOCAL:Qoder"],
        reg_names: &["Qoder"],
        sessions: &["HOME:.qoder\\projects"],
    },
    AgentSpec {
        id: "antigravity",
        display: "反重力 (Antigravity)",
        short: "反重力",
        procs: &["Antigravity.exe"],
        install_hints: &[
            "HOME:.gemini\\antigravity",
            "LOCAL:Programs\\antigravity",
            "LOCAL:Programs\\Antigravity IDE",
        ],
        reg_names: &["Antigravity"],
        sessions: &["HOME:.gemini\\antigravity\\conversations"],
    },
    AgentSpec {
        id: "dsh",
        display: "dsh (DeepSeek Harness)",
        short: "dsh",
        procs: &["DeepSeek Harness.exe", "dsh-cua-windows.exe"],
        install_hints: &["HOME:.dsh", "LOCAL:DeepSeekHarness"],
        reg_names: &["DeepSeek Harness"],
        sessions: &["HOME:.dsh\\sessions"],
    },
    AgentSpec {
        id: "orca",
        display: "Orca",
        short: "Orca",
        procs: &["Orca.exe"],
        install_hints: &["HOME:orca", "LOCAL:Orca"],
        reg_names: &["Orca"],
        sessions: &["HOME:orca\\projects"],
    },
    AgentSpec {
        id: "doubao",
        display: "豆包工作",
        short: "豆包",
        procs: &["DoubaoWork.exe"],
        install_hints: &["LOCAL:DoubaoWork", "HOME:.doubaowork"],
        reg_names: &["豆包工作", "DoubaoWork"],
        sessions: &[
            "LOCAL:DoubaoWork\\User Data\\Default\\.doubaowork\\agent_mode\\workspace\\.sessions",
        ],
    },
    AgentSpec {
        id: "codex",
        display: "Codex",
        short: "Codex",
        // 刻意不把 codex-windows-sandbox-service.exe 列入监视，避免后台常驻服务阻止关机
        procs: &[
            "Codex.exe",
            "codex.exe",
            "codex-computer-use.exe",
            "codex-command-runner.exe",
        ],
        install_hints: &["HOME:.codex", "LOCAL:Codex"],
        reg_names: &["OpenAI Codex", "Codex"],
        sessions: &[
            "HOME:.codex\\sessions",
            "HOME:.codex\\state_5.sqlite-wal",
            "HOME:.codex\\logs_2.sqlite-wal",
        ],
    },
    AgentSpec {
        id: "cursor",
        display: "Cursor",
        short: "Cursor",
        procs: &["Cursor.exe", "cursor.exe"],
        install_hints: &["HOME:.cursor", "LOCAL:Programs\\cursor"],
        reg_names: &["Cursor"],
        sessions: &["HOME:.cursor\\projects"],
    },
    AgentSpec {
        id: "trae",
        display: "Trae",
        short: "Trae",
        procs: &["Trae.exe", "Trae CN.exe"],
        install_hints: &[
            "HOME:.trae",
            "HOME:.trae-cn",
            "LOCAL:Programs\\Trae",
            "LOCAL:Programs\\Trae CN",
        ],
        reg_names: &["Trae"],
        sessions: &["HOME:.trae", "ROAMING:Trae"],
    },
    AgentSpec {
        id: "claude",
        display: "Claude Code",
        short: "Claude",
        procs: &["claude.exe", "Claude.exe"],
        install_hints: &["HOME:.claude", "LOCAL:AnthropicClaude"],
        reg_names: &["Claude"],
        sessions: &["HOME:.claude\\projects"],
    },
    AgentSpec {
        id: "windsurf",
        display: "Windsurf",
        short: "Windsurf",
        procs: &["Windsurf.exe"],
        install_hints: &["HOME:.codeium\\windsurf", "LOCAL:Programs\\Windsurf"],
        reg_names: &["Windsurf"],
        sessions: &["HOME:.codeium\\windsurf\\memories"],
    },
    AgentSpec {
        id: "kiro",
        display: "Kiro",
        short: "Kiro",
        procs: &["Kiro.exe"],
        install_hints: &["HOME:.kiro", "LOCAL:Programs\\Kiro"],
        reg_names: &["Kiro"],
        sessions: &["HOME:.kiro"],
    },
];

fn resolve_env_path(spec: &str) -> Option<PathBuf> {
    if let Some(rest) = spec.strip_prefix("HOME:") {
        return std::env::var_os("USERPROFILE").map(|h| PathBuf::from(h).join(rest));
    }
    if let Some(rest) = spec.strip_prefix("LOCAL:") {
        return std::env::var_os("LOCALAPPDATA").map(|l| PathBuf::from(l).join(rest));
    }
    if let Some(rest) = spec.strip_prefix("ROAMING:") {
        return std::env::var_os("APPDATA").map(|r| PathBuf::from(r).join(rest));
    }
    Some(PathBuf::from(spec))
}

/// 扫描本机已安装的 AI Agent（命中安装目录、Uninstall 注册表 DisplayName 或运行中进程任一即列入）。
fn scan_installed_agents(
    snap_names: &HashSet<String>,
    host: &dyn HostApi,
) -> Vec<&'static AgentSpec> {
    let reg_names: Vec<String> = host
        .uninstall_display_names()
        .into_iter()
        .map(|s| s.to_lowercase())
        .collect();
    let mut found = Vec::new();
    for spec in AGENT_CATALOG {
        let dir_hit = spec
            .install_hints
            .iter()
            .filter_map(|p| resolve_env_path(p))
            .any(|p| p.exists());
        let reg_hit = !dir_hit
            && spec.reg_names.iter().any(|needle| {
                let low = needle.to_lowercase();
                reg_names.iter().any(|dn| dn.contains(&low))
            });
        let proc_hit = !dir_hit
            && !reg_hit
            && spec
                .procs
                .iter()
                .any(|p| snap_names.contains(&p.to_lowercase()));
        if dir_hit || reg_hit || proc_hit {
            found.push(spec);
        }
    }
    found
}

fn build_agents_catalog_json(detected: &[&AgentSpec]) -> String {
    let settings: Vec<serde_json::Value> = detected
        .iter()
        .map(|spec| {
            serde_json::json!({
                "key": format!("idle_shutdown.watch_{}", spec.id),
                "type": "bool",
                "default": true,
                "label": format!("监视 {}", spec.display),
                "hint": format!("{} 正在运行任务时阻止自动关机", spec.display),
            })
        })
        .collect();
    let ids: Vec<&str> = detected.iter().map(|s| s.id).collect();
    serde_json::to_string_pretty(&serde_json::json!({
        "detected_ids": ids,
        "settings": settings,
    }))
    .unwrap_or_else(|_| "{\"detected_ids\":[],\"settings\":[]}".into())
}

fn write_agents_catalog_if_changed(
    app_dir: &Path,
    detected: &[&AgentSpec],
    cache: &mut String,
    host: &dyn HostApi,
) {
    let body = build_agents_catalog_json(detected);
    if body == *cache {
        return;
    }
    let path = app_dir.join(AGENTS_CATALOG_REL);
    if let Ok(existing) = std::fs::read_to_string(&path) {
        if existing == body {
            *cache = body;
            return;
        }
    }
    if host.atomic_write_bytes(&path, body.as_bytes()).is_ok() {
        *cache = body;
    }
}

fn default_watch_for(id: &str, conf: &IdleShutdownConf) -> bool {
    match id {
        "workbuddy" => conf.watch_workbuddy,
        "qoder" => conf.watch_qoder,
        "doubao" => conf.watch_doubao,
        _ => true,
    }
}

/// 从守护 config_get 返回的 idle_shutdown 子段解析每个 Agent 的勾选开关；
/// 缺键或未连接守护时回落 Config 字段默认值（P0-5：插件不直读 config.json）。
fn parse_agent_watches(
    raw_section: Option<&serde_json::Value>,
    detected: &[&AgentSpec],
    conf: &IdleShutdownConf,
) -> HashMap<String, bool> {
    let mut map = HashMap::with_capacity(detected.len());
    for spec in detected {
        let key = format!("watch_{}", spec.id);
        let val = raw_section
            .and_then(|sec| sec.get(&key))
            .and_then(|x| x.as_bool())
            .unwrap_or_else(|| default_watch_for(spec.id, conf));
        map.insert(spec.id.to_string(), val);
    }
    map
}

fn load_agent_watches_with(
    host: &dyn HostApi,
    pipe_name: &str,
    detected: &[&AgentSpec],
    conf: &IdleShutdownConf,
) -> HashMap<String, bool> {
    let raw_section = if pipe_name.trim().is_empty() {
        None
    } else {
        host.daemon_config_get(pipe_name)
            .ok()
            .and_then(|r| r.get("config").cloned())
            .and_then(|c| c.get("idle_shutdown").cloned())
    };
    parse_agent_watches(raw_section.as_ref(), detected, conf)
}

/// 收集指定根进程名及其整棵后代子进程树的 PID（BFS，防 PID 环）。
fn collect_descendant_pids(rows: &[(u32, String, u32)], root_exes: &[&str]) -> HashSet<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut queue = VecDeque::new();
    let mut visited = HashSet::new();

    for &(pid, ref exe, ppid) in rows {
        children.entry(ppid).or_default().push(pid);
        if root_exes.iter().any(|r| r.eq_ignore_ascii_case(exe)) && visited.insert(pid) {
            queue.push_back(pid);
        }
    }
    while let Some(cur) = queue.pop_front() {
        if let Some(kids) = children.get(&cur) {
            for &kid in kids {
                if visited.insert(kid) {
                    queue.push_back(kid);
                }
            }
        }
    }
    visited
}

/// 短活动窗秒数：max(90, poll_sec × 3)，上限不超过 idle_min 阈值。
/// 消除此前会话/键鼠阈值与 quiet_since 阈值叠加造成的「设 10 分钟实等 20 分钟」问题。
fn activity_window_secs(poll_sec: u64, threshold_secs: u64) -> u64 {
    poll_sec.saturating_mul(3).max(90).min(threshold_secs)
}

/// 启用 SeShutdownPrivilege（v0.9.14，P10 根因修复）。
fn enable_shutdown_privilege(host: &dyn HostApi) -> Result<(), String> {
    host.enable_privilege("SeShutdownPrivilege")
}

/// 时间窗判定（纯函数，可测）。start==end 表示全天。
pub fn in_window(window: &str, hour: u32, minute: u32) -> bool {
    let (start, end): (u32, u32) = match window {
        "night" => (0, 8 * 60),
        "evening" => (20 * 60, 23 * 60 + 59),
        "always" => return true,
        _ => return false,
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
fn process_times(pid: u32, host: &dyn HostApi) -> Option<(u64, u64)> {
    host.process_times(pid)
}

fn cpu_count() -> f64 {
    std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0)
}

/// 会话目录最新文件 mtime 龄（秒）；递归 6 层。
/// 目录不存在返回 None，目录存在但没文件返回 Some(u64::MAX)。
fn age_of_dir(root: &Path) -> Option<u64> {
    let mut newest: Option<SystemTime> = None;
    let mut any_dir = false;
    fn walk(dir: &Path, depth: u32, newest: &mut Option<SystemTime>, any_dir: &mut bool) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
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
            .map(|n| {
                SystemTime::now()
                    .duration_since(n)
                    .map(|d| d.as_secs())
                    .unwrap_or(0)
            })
            .unwrap_or(u64::MAX),
    )
}

/// 支持文件或目录的活动龄查询；不存在或空目录返回 None。
fn age_of_path(path: &Path) -> Option<u64> {
    if !path.exists() {
        return None;
    }
    if path.is_file() {
        let md = std::fs::metadata(path).ok()?;
        let m = md.modified().ok()?;
        return Some(
            SystemTime::now()
                .duration_since(m)
                .map(|d| d.as_secs())
                .unwrap_or(0),
        );
    }
    age_of_dir(path).filter(|&v| v != u64::MAX)
}

fn agent_session_age(spec: &AgentSpec) -> Option<u64> {
    let mut best: Option<u64> = None;
    for raw in spec.sessions {
        if let Some(p) = resolve_env_path(raw) {
            if let Some(age) = age_of_path(&p) {
                best = Some(best.map(|m| m.min(age)).unwrap_or(age));
            }
        }
    }
    best
}

pub struct IdleShutdown {
    conf: IdleShutdownConf,
    armed: bool,
    busy_streak: u32,
    quiet_since: Option<Instant>,
    /// CPU 差分上一拍：(时刻, pid → kernel+user)
    cpu_prev: Option<(Instant, HashMap<u32, (u64, u64)>)>,
    /// 上一次稳定 CPU 判忙（采样窗口 < 1.5s 时延续每 Agent 的状态）
    last_agent_cpu_busy: HashMap<String, bool>,
    shutdown_pending: bool,
    shutdown_fail: Option<(Instant, u32)>,
    last_flags: (bool, bool, bool),
    last_agent_summary: String,
    last_busy: Option<bool>,
    last_poll: Option<Instant>,
    /// 动态扫描结果与开关
    detected: Vec<&'static AgentSpec>,
    last_scan: Option<Instant>,
    catalog_cache: String,
    watches: HashMap<String, bool>,
    watches_dirty: bool,
    zero_selected_logged: bool,
    /// 守护命名管道名（配置读取经平台命名管道 config_get，不直读 config.json）
    pipe_name: String,
    host: HostHandle,
}

impl IdleShutdown {
    pub fn new() -> Self {
        IdleShutdown {
            conf: IdleShutdownConf::default(),
            armed: false,
            busy_streak: 0,
            quiet_since: None,
            cpu_prev: None,
            last_agent_cpu_busy: HashMap::new(),
            shutdown_pending: false,
            shutdown_fail: None,
            last_flags: (false, false, false),
            last_agent_summary: String::new(),
            last_busy: None,
            last_poll: None,
            detected: Vec::new(),
            last_scan: None,
            catalog_cache: String::new(),
            watches: HashMap::new(),
            watches_dirty: true,
            zero_selected_logged: false,
            pipe_name: String::new(),
            host: Arc::new(NullHost),
        }
    }

    fn write_alert(&self, env: &TickEnv, count: u32) {
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let body = format!("{{\"ts\":{},\"count\":{}}}", ts, count);
        let _ = self
            .host
            .atomic_write_bytes(&env.app_dir.join(SHUTDOWN_ALERT_FILE), body.as_bytes());
    }

    fn shutdown_fail_log_line(n: u32, err: &str, priv_msg: &str) -> String {
        format!(
            "关机请求失败(第{}次): {} | SeShutdownPrivilege: {} | {}s 后自动重试（面板标红直至成功，不再静默）",
            n, err, priv_msg, SHUTDOWN_RETRY_SEC
        )
    }

    fn record_shutdown_failure(&mut self, env: &TickEnv, err: &str, priv_msg: &str) -> bool {
        let n = self.shutdown_fail.map(|(_, n)| n).unwrap_or(0) + 1;
        self.shutdown_fail = Some((Instant::now(), n));
        env.log
            .write("idle_shutdown", &Self::shutdown_fail_log_line(n, err, priv_msg));
        self.write_alert(env, n);
        false
    }

    fn retry_due(fail: &Option<(Instant, u32)>, now: Instant) -> bool {
        match fail {
            None => true,
            Some((since, _)) => now.duration_since(*since).as_secs() >= SHUTDOWN_RETRY_SEC,
        }
    }

    fn threshold_secs(&self) -> u64 {
        (self.conf.idle_minutes * 60).max(60)
    }

    fn refresh_agents(&mut self, env: &TickEnv, force_scan: bool) {
        let host = self.host.clone();
        let need_scan = force_scan
            || self.last_scan.is_none()
            || self
                .last_scan
                .map(|t| t.elapsed().as_secs() >= AGENT_RESCAN_SECS)
                .unwrap_or(true);
        if need_scan {
            let snap_names: HashSet<String> = env
                .snapshot
                .entries
                .iter()
                .map(|e| e.name.to_lowercase())
                .collect();
            let scanned = scan_installed_agents(&snap_names, host.as_ref());
            let old_ids: Vec<&str> = self.detected.iter().map(|s| s.id).collect();
            let new_ids: Vec<&str> = scanned.iter().map(|s| s.id).collect();
            if old_ids != new_ids || force_scan {
                let names: Vec<&str> = scanned.iter().map(|s| s.short).collect();
                env.log.write(
                    "idle_shutdown",
                    &format!("扫描本机 Agent ({} 个): {}", scanned.len(), names.join(" / ")),
                );
                self.watches_dirty = true;
            }
            self.detected = scanned;
            self.last_scan = Some(Instant::now());
            write_agents_catalog_if_changed(
                env.app_dir,
                &self.detected,
                &mut self.catalog_cache,
                host.as_ref(),
            );
        }
        if self.watches_dirty {
            self.watches = load_agent_watches_with(
                host.as_ref(),
                &self.pipe_name,
                &self.detected,
                &self.conf,
            );
            self.watches_dirty = false;
        }
    }

    fn selected_agents(&self) -> Vec<&'static AgentSpec> {
        self.detected
            .iter()
            .copied()
            .filter(|spec| self.watches.get(spec.id).copied().unwrap_or(true))
            .collect()
    }

    /// 核心判忙逻辑（接受 PPID 进程表行，便于单测注入）：
    /// 返回 None 表示「0 个 Agent 被勾选（永不自动关机兜底）」，Some(busy) 表示判忙结果。
    fn probe_with_rows(&mut self, env: &TickEnv, rows: &[(u32, String, u32)]) -> Option<bool> {
        let host = self.host.clone();
        if self.detected.is_empty() {
            self.refresh_agents(env, true);
        } else if self.watches_dirty {
            self.watches = load_agent_watches_with(
                host.as_ref(),
                &self.pipe_name,
                &self.detected,
                &self.conf,
            );
            self.watches_dirty = false;
        }

        let selected = self.selected_agents();
        if selected.is_empty() {
            if !self.zero_selected_logged {
                env.log.write(
                    "idle_shutdown",
                    "未勾选任何监控 Agent，当前待命绝不自动关机",
                );
                self.zero_selected_logged = true;
            }
            return None;
        }
        self.zero_selected_logged = false;

        // 快照为空 = 探测失败 = 保守判忙
        if env.snapshot.entries.is_empty() && rows.is_empty() {
            return Some(true);
        }

        let threshold = self.threshold_secs();
        let act_win = activity_window_secs(self.conf.poll_sec, threshold);
        let now = Instant::now();

        // 1) 为每个已勾选 Agent 收集专属进程 + 整棵后代子进程树
        let mut agent_trees: Vec<(&'static AgentSpec, HashSet<u32>)> =
            Vec::with_capacity(selected.len());
        let mut all_pids = HashSet::new();
        for spec in &selected {
            let tree = collect_descendant_pids(rows, spec.procs);
            for &pid in &tree {
                all_pids.insert(pid);
            }
            agent_trees.push((*spec, tree));
        }

        let mut cur_times: HashMap<u32, (u64, u64)> = HashMap::with_capacity(all_pids.len());
        for pid in &all_pids {
            if let Some(t) = process_times(*pid, host.as_ref()) {
                cur_times.insert(*pid, t);
            }
        }

        let elapsed_dt = self
            .cpu_prev
            .as_ref()
            .map(|(t0, _)| now.duration_since(*t0).as_secs_f64())
            .filter(|&dt| dt >= 1.5);

        let mut cpu_pcts: HashMap<&'static str, f64> = HashMap::new();
        let mut any_cpu_busy = false;
        let mut any_sess_busy = false;
        let mut summary_parts: Vec<String> = Vec::with_capacity(self.detected.len());

        if let Some(dt) = elapsed_dt {
            let prev_map = &self.cpu_prev.as_ref().unwrap().1;
            for (spec, tree) in &agent_trees {
                let mut delta = 0u64;
                let mut matched = false;
                for pid in tree {
                    if let (Some(c), Some(p)) = (cur_times.get(pid), prev_map.get(pid)) {
                        delta += c.0.saturating_sub(p.0) + c.1.saturating_sub(p.1);
                        matched = true;
                    }
                }
                let pct = 100.0 * (delta as f64 / 1e7) / dt / cpu_count();
                let busy_i = if !tree.is_empty() && !matched {
                    true
                } else {
                    pct >= self.conf.cpu_max
                };
                self.last_agent_cpu_busy.insert(spec.id.to_string(), busy_i);
                cpu_pcts.insert(spec.id, pct);
                if busy_i {
                    any_cpu_busy = true;
                }
            }
            self.cpu_prev = Some((now, cur_times));
        } else {
            // 首拍仅建立 CPU 采样基线（或未满 1.5s 采样窗沿用上次稳定态），不因空闲进程点亮 armed
            for (spec, _tree) in &agent_trees {
                let busy_i = if self.cpu_prev.is_none() {
                    false
                } else {
                    self.last_agent_cpu_busy
                        .get(spec.id)
                        .copied()
                        .unwrap_or(false)
                };
                self.last_agent_cpu_busy.insert(spec.id.to_string(), busy_i);
                if busy_i {
                    any_cpu_busy = true;
                }
            }
            if self.cpu_prev.is_none() {
                self.cpu_prev = Some((now, cur_times));
            }
        }

        // 2) 对全部扫出的 Agent 逐个汇总（勾选的参与判忙，未选的标明未选）
        let mut selected_idx = 0usize;
        for spec in &self.detected {
            let watched = self.watches.get(spec.id).copied().unwrap_or(true);
            if !watched {
                summary_parts.push(format!("{}:未选", spec.short));
                continue;
            }
            let tree_len = agent_trees
                .get(selected_idx)
                .map(|(_, t)| t.len())
                .unwrap_or(0);
            selected_idx += 1;
            let cpu_b = self
                .last_agent_cpu_busy
                .get(spec.id)
                .copied()
                .unwrap_or(false);
            let age = agent_session_age(spec);
            let sess_b = age.map(|a| a < act_win).unwrap_or(false);
            if sess_b {
                any_sess_busy = true;
            }
            let st = if cpu_b || sess_b { "忙" } else { "闲" };
            let detail = match (cpu_pcts.get(spec.id), age) {
                (Some(p), Some(a)) => format!("{}pid/{:.1}%/{}s", tree_len, p, a),
                (Some(p), None) => format!("{}pid/{:.1}%", tree_len, p),
                (None, Some(a)) => format!("{}pid/{}s", tree_len, a),
                (None, None) => format!("{}pid", tree_len),
            };
            summary_parts.push(format!("{}:{}({})", spec.short, st, detail));
        }

        // 3) 键鼠短活动窗
        let input_busy = self.conf.require_idle_input && self.idle_secs() < act_win;
        let busy = any_cpu_busy || any_sess_busy || input_busy;
        self.last_flags = (any_cpu_busy, any_sess_busy, input_busy);
        self.last_agent_summary = summary_parts.join(" / ");
        Some(busy)
    }

    fn probe_busy(&mut self, env: &TickEnv) -> Option<bool> {
        let rows = self.host.proc_rows_ppid();
        if rows.is_empty() && !env.snapshot.entries.is_empty() {
            let fallback: Vec<(u32, String, u32)> = env
                .snapshot
                .entries
                .iter()
                .map(|e| (e.pid, e.name.to_lowercase(), 0))
                .collect();
            return self.probe_with_rows(env, &fallback);
        }
        self.probe_with_rows(env, &rows)
    }

    fn local_hm(&self) -> (u32, u32) {
        self.host.local_hm()
    }

    #[allow(dead_code)]
    fn idle_secs_from_ticks(now_ms: u32, last_ms: u32) -> u64 {
        now_ms.wrapping_sub(last_ms) as u64 / 1000
    }

    fn idle_secs(&self) -> u64 {
        self.host.input_idle_secs().unwrap_or(0)
    }

    fn cancel_flag_exists(&self, env: &TickEnv) -> bool {
        env.app_dir.join("stop.flag").exists() || env.app_dir.join(".cancelled").exists()
    }

    fn trigger_shutdown(&mut self, env: &TickEnv) -> bool {
        let host = self.host.clone();
        if self.conf.dry_run {
            env.log.write("idle_shutdown", "观察模式：只记录，不发起关机");
            return true;
        }
        let priv_msg = match enable_shutdown_privilege(host.as_ref()) {
            Ok(()) => "已启用".to_string(),
            Err(e) => format!("启用失败({})", e),
        };
        match host.initiate_shutdown(&self.conf.shutdown_reason, self.conf.countdown_sec as u32) {
            Ok(()) => {
                env.log.write(
                    "idle_shutdown",
                    &format!(
                        "已发起关机：{} 秒后（{}）",
                        self.conf.countdown_sec, self.conf.shutdown_reason
                    ),
                );
                let _ = std::fs::remove_file(env.app_dir.join(SHUTDOWN_ALERT_FILE));
                true
            }
            Err(e) => self.record_shutdown_failure(env, &e, &priv_msg),
        }
    }
}

impl Plugin for IdleShutdown {
    fn id(&self) -> &'static str {
        "idle_shutdown"
    }
    fn version(&self) -> &'static str {
        "1.4.1"
    }

    fn enabled(&self) -> bool {
        self.conf.enabled
    }

    fn bind_host(&mut self, host: HostHandle) {
        self.host = host;
    }

    fn on_start(&mut self, env: &mut TickEnv) {
        self.refresh_agents(env, true);
    }

    fn on_config(&mut self, cfg: &wbox_core::config::Config) {
        self.conf = cfg.idle_shutdown.clone();
        self.pipe_name = cfg.pipe_name.clone();
        self.watches_dirty = true;
        if !self.conf.enabled && self.shutdown_pending {
            let _ = self.host.abort_shutdown();
            self.shutdown_pending = false;
            self.armed = false;
            self.quiet_since = None;
        }
    }

    fn on_session(&mut self, _ev: SessionEvent, _env: &mut TickEnv) {}

    fn on_exit(&mut self, _reason: &str, log: &dyn Fn(&str)) {
        if self.shutdown_pending {
            let _ = self.host.abort_shutdown();
            self.shutdown_pending = false;
            self.armed = false;
            self.quiet_since = None;
            log("守护退出，已撤销排队中的关机计划");
        }
    }

    fn on_tick(&mut self, env: &mut TickEnv) {
        if self.shutdown_pending && self.cancel_flag_exists(env) {
            let _ = self.host.abort_shutdown();
            self.shutdown_pending = false;
            self.armed = false;
            self.quiet_since = None;
            env.log.write(
                "idle_shutdown",
                &format!("已取消关机（{}），撤销系统关机计划", self.conf.shutdown_reason),
            );
            return;
        }
        if self.shutdown_pending {
            return;
        }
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

        self.refresh_agents(env, false);

        let Some(busy) = self.probe_busy(env) else {
            self.quiet_since = None;
            self.armed = false;
            self.last_busy = None;
            return;
        };

        if self.last_busy != Some(busy) {
            let (c, j, i) = self.last_flags;
            let threshold = self.threshold_secs();
            let act_win = activity_window_secs(self.conf.poll_sec, threshold);
            env.log.write(
                "idle_shutdown",
                &format!(
                    "判忙翻转: {}｜CPU={} 会话={} 键鼠={} (活动窗={}s)｜{}",
                    if busy { "忙（不关机）" } else { "闲（开始计时）" },
                    c,
                    j,
                    i,
                    act_win,
                    self.last_agent_summary
                ),
            );
            self.last_busy = Some(busy);
        }
        if busy {
            self.armed = true;
            self.busy_streak += 1;
            if self.busy_streak >= 2 {
                self.quiet_since = None;
            }
            return;
        }
        self.busy_streak = 0;
        let armed = self.armed || !self.conf.require_activity;
        if !armed {
            return;
        }
        let threshold = self.threshold_secs();
        let qs = *self.quiet_since.get_or_insert(Instant::now());
        let (h, m) = self.local_hm();
        match decide(
            &self.conf.window,
            h,
            m,
            Some(qs.elapsed().as_secs()),
            threshold,
            false,
            true,
        ) {
            Decision::Shutdown => {
                env.log.write(
                    "idle_shutdown",
                    &format!(
                        "空闲已持续 {:.1} 分钟，判定任务结束，准备关机",
                        qs.elapsed().as_secs_f64() / 60.0
                    ),
                );
                if self.trigger_shutdown(env) {
                    self.shutdown_fail = None;
                    self.shutdown_pending = true;
                }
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

    #[derive(Default)]
    struct MockHost {
        initiated: std::sync::Mutex<Vec<(String, u32)>>,
        aborts: std::sync::atomic::AtomicU32,
    }

    impl HostApi for MockHost {
        fn enable_privilege(&self, _name: &str) -> Result<(), String> {
            Ok(())
        }
        fn initiate_shutdown(&self, message: &str, timeout_secs: u32) -> Result<(), String> {
            self.initiated
                .lock()
                .unwrap()
                .push((message.to_string(), timeout_secs));
            Ok(())
        }
        fn abort_shutdown(&self) -> Result<(), String> {
            self.aborts
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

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
        assert!(!in_window("evening", 23, 59));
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
        let d = decide("night", 3, 0, Some(599), 600, false, true);
        assert_eq!(d, Decision::Waiting);
        let d = decide("night", 3, 0, Some(600), 600, false, true);
        assert_eq!(d, Decision::Shutdown);
        let d = decide("night", 3, 0, None, 600, false, true);
        assert_eq!(d, Decision::Waiting);
    }

    #[test]
    fn threshold_floor_60s() {
        let mut c = IdleShutdownConf::default();
        c.idle_minutes = 1;
        let p = IdleShutdown {
            conf: c,
            ..IdleShutdown::new()
        };
        assert_eq!(p.threshold_secs(), 60);
    }

    #[test]
    fn out_of_window_standby() {
        let d = decide("night", 12, 0, Some(3600), 600, false, true);
        assert_eq!(d, Decision::Standby("out_of_window"));
    }

    fn test_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir()
            .join(format!("wbox-idle-shutdown-test-{}", std::process::id()))
            .join(tag);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn shutdown_fail_log_line_format() {
        let line = IdleShutdown::shutdown_fail_log_line(2, "os error 5", "启用失败(stub)");
        assert!(line.contains("关机请求失败(第2次)"), "line={}", line);
        assert!(line.contains("SeShutdownPrivilege: 启用失败(stub)"), "line={}", line);
        assert!(line.contains("300s 后自动重试"), "line={}", line);
    }

    #[test]
    fn shutdown_failure_records_alert_and_counts() {
        let dir = test_dir("p11_shutdown_fail");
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
        let alert = dir.join(SHUTDOWN_ALERT_FILE);
        assert!(!alert.exists());

        assert!(!p.record_shutdown_failure(&env, "os error 5", "启用失败(stub)"));
        assert!(alert.exists());
        let c1 = std::fs::read_to_string(&alert).unwrap();
        assert!(c1.contains("\"count\":1"), "c1={}", c1);
        assert_eq!(p.shutdown_fail.unwrap().1, 1);

        assert!(!p.record_shutdown_failure(&env, "os error 5", "启用失败(stub)"));
        let c2 = std::fs::read_to_string(&alert).unwrap();
        assert!(c2.contains("\"count\":2"), "c2={}", c2);
        assert_eq!(p.shutdown_fail.unwrap().1, 2);

        let logtxt = std::fs::read_to_string(dir.join("guard_rs.log")).unwrap();
        assert!(logtxt.contains("关机请求失败(第1次)"));
        assert!(logtxt.contains("300s 后自动重试"));
    }

    #[test]
    fn backoff_retry_not_permanent_lock() {
        use std::time::Duration;
        let now = Instant::now();
        assert!(!IdleShutdown::retry_due(&Some((now, 1)), now));
        assert!(!IdleShutdown::retry_due(
            &Some((now, 1)),
            now + Duration::from_secs(299)
        ));
        assert!(IdleShutdown::retry_due(
            &Some((now, 1)),
            now + Duration::from_secs(300)
        ));
        assert!(IdleShutdown::retry_due(&None, now));

        let mut p = IdleShutdown::new();
        p.shutdown_fail = Some((now, 1));
        assert!(IdleShutdown::retry_due(
            &p.shutdown_fail,
            now + Duration::from_secs(300)
        ));
        p.shutdown_fail = None;
        assert!(!p.shutdown_pending);
        let fail_ret = {
            let dir = test_dir("p11_backoff_state");
            let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
            let log = wbox_core::events::EventLog::new(&dir);
            let env = TickEnv {
                snapshot: &snap,
                log: &log,
                app_dir: &dir,
                session_active: false,
                now: Instant::now(),
            };
            p.record_shutdown_failure(&env, "os error 5", "启用失败(stub)")
        };
        assert!(!fail_ret);
        assert!(!p.shutdown_pending);
    }

    #[test]
    fn shutdown_success_aborts_immediately() {
        let dir = test_dir("p11_shutdown_ok");
        let snap = wbox_core::procs::ProcSnapshot { entries: vec![] };
        let log = wbox_core::events::EventLog::new(&dir);
        let env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: false,
            now: Instant::now(),
        };
        let mock = Arc::new(MockHost::default());
        let mut p = IdleShutdown::new();
        p.bind_host(mock.clone());
        p.conf.dry_run = false;
        p.conf.countdown_sec = 3600;
        p.conf.shutdown_reason = "P11 unit test; aborts immediately".into();

        let ok = p.trigger_shutdown(&env);
        assert!(ok, "initiate must succeed via injected HostApi");
        assert_eq!(
            *mock.initiated.lock().unwrap(),
            vec![("P11 unit test; aborts immediately".to_string(), 3600)],
            "关机请求必须经 HostApi 回调"
        );
        p.shutdown_pending = true;
        p.armed = true;
        p.quiet_since = Some(Instant::now());
        let mut cfg = wbox_core::config::Config::default();
        cfg.idle_shutdown.enabled = false;
        p.on_config(&cfg);
        assert!(!p.shutdown_pending);
        assert!(
            mock.aborts
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0,
            "取消关机必须经 HostApi 回调"
        );
    }

    #[test]
    fn idle_secs_wraparound_handles_49_day_rollover() {
        assert_eq!(
            IdleShutdown::idle_secs_from_ticks(5_000, u32::MAX - 4_999),
            10
        );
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
        let mock = Arc::new(MockHost::default());
        p.bind_host(mock.clone());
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
        assert!(
            mock.aborts
                .load(std::sync::atomic::Ordering::SeqCst)
                > 0,
            "热禁用撤销关机必须经 HostApi 回调"
        );
        assert!(!p.armed);
        assert!(p.quiet_since.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn collect_descendant_pids_isolates_selected_agent_tree() {
        let rows = vec![
            (100, "dsh-cua-windows.exe".into(), 10),
            (101, "python.exe".into(), 100),
            (102, "cargo.exe".into(), 101),
            (200, "qoder.exe".into(), 10),
            (201, "node.exe".into(), 200),
            (300, "python.exe".into(), 999), // 独立用户脚本，不属于任何 Agent
        ];
        let dsh_tree = collect_descendant_pids(&rows, &["DeepSeek Harness.exe", "dsh-cua-windows.exe"]);
        assert!(dsh_tree.contains(&100));
        assert!(dsh_tree.contains(&101));
        assert!(dsh_tree.contains(&102));
        assert!(!dsh_tree.contains(&200));
        assert!(!dsh_tree.contains(&201));
        assert!(!dsh_tree.contains(&300));
    }

    #[test]
    fn short_activity_window_avoids_double_wait() {
        assert_eq!(activity_window_secs(30, 600), 90);
        assert_eq!(activity_window_secs(60, 600), 180);
        assert_eq!(activity_window_secs(30, 60), 60);
    }

    #[test]
    fn zero_selected_agents_never_shuts_down() {
        let dir = test_dir("zero_selected");
        let wb = AGENT_CATALOG.iter().find(|a| a.id == "workbuddy").unwrap();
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
        p.conf.enabled = true;
        p.conf.require_activity = false;
        p.detected = vec![wb];
        p.last_scan = Some(Instant::now());
        p.watches.insert("workbuddy".into(), false);
        p.watches_dirty = false;
        p.armed = true;
        p.quiet_since = Some(Instant::now() - std::time::Duration::from_secs(3600));
        assert!(p.probe_with_rows(&env, &[]).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_agents_catalog_outputs_valid_dynamic_settings() {
        let dir = test_dir("agents_catalog");
        let wb = AGENT_CATALOG.iter().find(|a| a.id == "workbuddy").unwrap();
        let db = AGENT_CATALOG.iter().find(|a| a.id == "doubao").unwrap();
        let mut cache = String::new();
        let mock = MockHost::default();
        write_agents_catalog_if_changed(&dir, &[wb, db], &mut cache, &mock);
        let text = std::fs::read_to_string(dir.join(AGENTS_CATALOG_REL)).unwrap();
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        let arr = v["settings"].as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["key"], "idle_shutdown.watch_workbuddy");
        assert_eq!(arr[0]["default"], true);
        assert_eq!(arr[1]["key"], "idle_shutdown.watch_doubao");
        assert_eq!(arr[1]["default"], true);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn first_poll_baseline_does_not_arm_idle_agent() {
        let dir = test_dir("first_poll_baseline");
        let orca = AGENT_CATALOG.iter().find(|a| a.id == "orca").unwrap();
        let snap = wbox_core::procs::ProcSnapshot {
            entries: vec![wbox_core::procs::ProcEntry {
                pid: 4321,
                name: "orca.exe".into(),
                exe: None,
                start_time_sec: Some(1),
            }],
        };
        let log = wbox_core::events::EventLog::new(&dir);
        let env = TickEnv {
            snapshot: &snap,
            log: &log,
            app_dir: &dir,
            session_active: false,
            now: Instant::now(),
        };
        let mut p = IdleShutdown::new();
        p.conf.enabled = true;
        p.conf.require_idle_input = false;
        p.detected = vec![orca];
        p.last_scan = Some(Instant::now());
        p.watches.insert("orca".into(), true);
        p.watches_dirty = false;
        let rows = vec![(4321u32, "orca.exe".into(), 10u32)];
        // 首拍即使 Orca 窗口存在，只建立 CPU 基线，不应误点亮 busy
        assert_eq!(p.probe_with_rows(&env, &rows), Some(false));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
