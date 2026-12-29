use super::*;

// ---------- 设置页 ----------

/// 设置页行绘制共享上下文（C33/C35：统一 16*s 边距、与首页同节距 row_h_v）
struct SPage<'a> {
    pal: &'a Pal<'a>,
    s: f32,
    /// 容器的窗口原点
    origin: (f32, f32),
    /// 滚动偏移（仅溢出时非 0）
    off: f32,
    off11: f32,
    off125: f32,
    /// 行内容高；行 canvas 高 = row_h + 1 == row_h_v
    row_h: f32,
    pad_x: f32,
    win_w: f32,
}

/// 行的本地指针（行窗口原点 = 滚动容器原点 + y - 滚动偏移）
fn row_ptr(ui: &Ui<'_>, sc: &SPage<'_>, y: f32) -> Option<(f32, f32)> {
    ui.pointer().map(|(x, py)| (x - sc.origin.0, py - (sc.origin.1 + y - sc.off)))
}

fn hit(ptr: Option<(f32, f32)>, r: Rect) -> bool {
    ptr.is_some_and(|(x, y)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h)
}

/// 分段控件命中矩形：从右缘向左依次排布（纯几何，便于无窗口单测）。
fn segment_rects(win_w: f32, pad_x: f32, cy: f32, bh: f32, widths: &[f32]) -> Vec<Rect> {
    let total: f32 = widths.iter().sum();
    let mut x = win_w - pad_x - total;
    let mut rects = Vec::with_capacity(widths.len());
    for bw in widths {
        rects.push(Rect::new(x, cy - bh / 2.0, *bw, bh));
        x += *bw;
    }
    rects
}

/// 设置页动作（点击后统一在 run_action 分发）
#[derive(Clone)]
enum SAction {
    OpenSub(SettingsSub),
    InstallPanel,
    UninstallPanel(String),
    ToggleAutostart(bool),
    ToggleUnsignedPlugins(bool),
    SetBool(&'static str, bool),
    OpenDataDir,
    OpenLogs,
    EditConfig,
    ExportDiag,
}

impl CPApp {
    pub(super) fn render_settings(&mut self, ui: &mut Ui<'_>, pal: &Pal<'_>, s: f32, title_h: f32, row_h_v: f32, target: f32, win_w: f32, sub: SettingsSub, off11: f32, off125: f32) {
        let avail_h = (target - title_h).max(50.0);
        let need_scroll = self.settings_content_h(sub, row_h_v) > avail_h + 0.5;
        let sc = SPage {
            pal, s,
            origin: (0.0, title_h),
            off: if need_scroll { self.scroll_off } else { 0.0 },
            off11, off125,
            // C35：行节距 = sc.row_h + 1.0 == row_h_v，与首页 8 插件完全同高、严丝合缝无滚动
            row_h: (row_h_v - 1.0).max(20.0),
            pad_x: 16.0 * s,
            win_w,
        };

        if need_scroll {
            let (_, area) = ui.scroll().w(win_w).h(avail_h).gap(0).bg(pal.bg())
                .children_with_response(|ui| {
                    self.render_settings_body(ui, &sc, sub);
                });
            self.scroll_origin = (0.0, title_h);
            self.scroll_off = ui.scroll_offset(&area);
        } else {
            ui.column().w(win_w).h(avail_h).gap(0).bg(pal.bg()).children(|ui| {
                self.render_settings_body(ui, &sc, sub);
            });
            self.scroll_origin = (0.0, title_h);
            self.scroll_off = 0.0;
        }

        // 独立线程的皮肤安装结果回 GUI 线程应用
        let install_done = self.skin_install.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(res) = install_done {
            match res {
                Ok(sk) => {
                    self.refresh_skins();
                    let is_panel = self.skins.iter()
                        .any(|e| e.id == sk.id && !e.builtin && e.panel && e.skin.is_some());
                    if is_panel {
                        self.notify(&format!("已安装并启用面板「{}」", sk.name));
                        self.set_panel(&sk.id);
                    } else {
                        // 旧 .wbskin / 无 panel.json 的颜色包不再进入面板列表，回滚安装避免留下不可见目录。
                        let _ = crate::skinpack::uninstall(&self.base, &sk.id);
                        self.refresh_skins();
                        self.notify("该包不含 panel.json，仅支持数据型面板包");
                    }
                }
                Err(e) => {
                    if e != "已取消" { self.notify(&format!("面板安装失败：{}", e)); }
                }
            }
        }
        if let Some((_, t)) = &self.confirm_skin_uninstall {
            if t.elapsed() > Duration::from_secs(3) { self.confirm_skin_uninstall = None; }
        }
        if let Some((_, t)) = &self.confirm_plugin_uninstall {
            if t.elapsed() > Duration::from_secs(3) { self.confirm_plugin_uninstall = None; }
        }
    }

    fn render_settings_body(&mut self, ui: &mut Ui<'_>, sc: &SPage<'_>, sub: SettingsSub) {
        let mut y = 0.0f32;
        match sub {
            // —— 二级：设置主页（8 行，与首页完全同大、零滚动：前 4 项高频直控 + 后 4 项三级菜单入口） ——
            SettingsSub::Home => {
                let pipe_name = self.pipe_name();
                let autostart = {
                    let mut c = self.autostart.lock().unwrap_or_else(|e| e.into_inner());
                    if !c.done && !c.loading {
                        c.loading = true;
                        let slot = Arc::clone(&self.autostart);
                        std::thread::spawn(move || {
                            // P0-4：开机自启状态经命名管道向守护查询，失败时置 done=true 防止无限刷线程
                            let res = store::daemon_command(
                                &pipe_name,
                                serde_json::json!({"cmd": "guard_task_state"}),
                                "查询开机自启",
                            );
                            let mut c = slot.lock().unwrap_or_else(|e| e.into_inner());
                            if let Ok(v) = res {
                                c.value = v["autostart"].as_bool().unwrap_or(false);
                            }
                            c.done = true;
                            c.loading = false;
                            drop(c);
                            if let Some(w) = WAKER.get() { w.wake(); }
                        });
                    }
                    c.value
                };
                let task_missing = *self.task_exists.lock().unwrap_or_else(|e| e.into_inner()) == Some(false);
                self.row_switch(ui, sc, &mut y, "开机自动启动", autostart, SAction::ToggleAutostart(!autostart), true);
                let tray = self.cfg.get_bool("start_in_tray", true);
                self.row_switch(ui, sc, &mut y, "启动后收进托盘", tray, SAction::SetBool("start_in_tray", !tray), true);
                let notify_end = self.cfg.get_bool("notify_game_end", false);
                self.row_switch(ui, sc, &mut y, "游戏结束提示", notify_end, SAction::SetBool("notify_game_end", !notify_end), true);
                let online = self.guard_online();
                let guard_text = if online { "运行中 · 空闲待命" } else { "未运行" };
                self.row_guard(ui, sc, &mut y, guard_text, online, true);

                // 后 4 行：三级分类入口（右侧附实时状态摘要 + 箭头）
                let color_name = match self.color.as_str() {
                    "kuan" => "酷安绿",
                    "google" => "谷歌蓝",
                    _ => "默认",
                };
                let theme_name = match self.theme.as_str() {
                    "dark" => "深色",
                    "light" => "浅色",
                    _ => if sc.pal.0.bg.r() < 110 { "深色" } else { "浅色" },
                };
                let size_name = match self.ui_size.as_str() {
                    "small" => "小",
                    "large" => "大",
                    _ => "中",
                };
                let appear_summary = format!("{} · {} · {}", color_name, theme_name, size_name);
                self.row_nav(ui, sc, &mut y, "外观与显示", &appear_summary, None, SettingsSub::Appearance, true);

                let panel_name = if self.panel == "plain" {
                    "默认面板".to_string()
                } else {
                    self.skins.iter()
                        .find(|e| e.id == self.panel)
                        .map(|e| e.name.clone())
                        .unwrap_or_else(|| "默认面板".to_string())
                };
                self.row_nav(ui, sc, &mut y, "面板管理", &panel_name, None, SettingsSub::Panel, true);

                let (g_online, g_has, g_degraded, g_on, g_total) = {
                    let g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
                    (g.online, g.has_status, g.degraded, g.plugins_on, g.plugins_total)
                };
                let (rt_summary, rt_accent) = if task_missing {
                    ("计划任务未创建".to_string(), Some(sc.pal.danger()))
                } else if g_online && g_has && g_degraded {
                    ("插件存在异常".to_string(), Some(sc.pal.danger()))
                } else {
                    let perm = if self.env_admin { "管理员" } else { "标准" };
                    let health = if !g_online {
                        "未运行".to_string()
                    } else if g_has {
                        format!("{}/{} 启用", g_on, g_total)
                    } else {
                        "正常".to_string()
                    };
                    (format!("{} · {}", perm, health), None)
                };
                self.row_nav(ui, sc, &mut y, "运行与健康", &rt_summary, rt_accent, SettingsSub::Runtime, true);

                let about_summary = format!("v{}", BUILD_VERSION);
                self.row_nav(ui, sc, &mut y, "日志与关于", &about_summary, None, SettingsSub::About, false);
            }

            // —— 三级 A：外观与显示（5 行，无滚动） ——
            SettingsSub::Appearance => {
                self.row_segment(ui, sc, &mut y, "配色", "ui_skin", &self.color.clone(),
                    &[("plain", "默认"), ("kuan", "酷安绿"), ("google", "谷歌蓝")], true);
                let icon_style_cur = match self.cfg.get_str(&["icon_style"], "red").as_str() {
                    "black" => "black",
                    _ => "red",
                };
                self.row_segment(ui, sc, &mut y, "图标风格", "icon_style", icon_style_cur,
                    &[("red", "红色"), ("black", "黑色")], true);
                let theme_cur = if self.theme == "system" {
                    if sc.pal.0.bg.r() < 110 { "dark" } else { "light" }.to_string()
                } else { self.theme.clone() };
                self.row_segment(ui, sc, &mut y, "明暗", "ui_theme", &theme_cur, &[("light", "浅色"), ("dark", "深色")], true);
                self.row_segment(ui, sc, &mut y, "窗口大小", "ui_size", &self.ui_size.clone(),
                    &[("small", "小"), ("medium", "中"), ("large", "大")], true);
                self.row_segment(ui, sc, &mut y, "插件状态点", "ui_plugin_dot", &self.dot_mode.clone(),
                    &[("row", "行内"), ("badge", "角标"), ("off", "不显示")], false);
            }

            // —— 三级 B：面板管理（常态 2 行，无滚动） ——
            SettingsSub::Panel => {
                let panels: Vec<skin::SkinEntry> = self.skins.iter()
                    .filter(|e| !e.builtin && e.panel && e.skin.is_some())
                    .cloned().collect();
                let panel_opts: Vec<(String, String)> = std::iter::once(("plain".to_string(), "默认面板".to_string()))
                    .chain(panels.iter().map(|e| (e.id.clone(), e.name.clone())))
                    .collect();
                if panel_opts.len() > 1 {
                    let cur = self.panel.clone();
                    let panel_refs: Vec<(&str, &str)> =
                        panel_opts.iter().map(|(v, t)| (v.as_str(), t.as_str())).collect();
                    self.row_segment(ui, sc, &mut y, "当前面板", "ui_panel", &cur, &panel_refs, true);
                } else {
                    self.row_text(ui, sc, &mut y, "当前面板", "默认面板", None, false, true);
                }
                for e in &panels {
                    let confirming = self.confirm_skin_uninstall.as_ref()
                        .is_some_and(|(pid, t)| pid == &e.id && t.elapsed() < Duration::from_secs(3));
                    let label = if confirming { "再次点击确认卸载".to_string() } else { format!("卸载「{}」", e.name) };
                    self.row_action(ui, sc, &mut y, &label, "删除面板包", Some(sc.pal.danger()), SAction::UninstallPanel(e.id.clone()), true, false);
                }
                self.row_action(ui, sc, &mut y, "安装面板…", ".wbpanel 仅数据型", None, SAction::InstallPanel, false, true);
            }

            // —— 三级 C：运行与健康（6~7 行，无滚动） ——
            SettingsSub::Runtime => {
                let (g_online, g_has, g_wmi, g_degraded, g_on, g_total) = {
                    let g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
                    (g.online, g.has_status, g.wmi_ok, g.degraded, g.plugins_on, g.plugins_total)
                };
                let ev_text = if !g_online { "未运行" } else if g_has { if g_wmi { "事件驱动" } else { "轮询兜底" } } else { "事件驱动" };
                self.row_text(ui, sc, &mut y, "进程事件", ev_text, None, false, true);
                let health = if !g_online { "未运行".to_string() }
                    else if g_has { format!("{} 启用 / {} 总计", g_on, g_total) }
                    else { "全部正常".to_string() };
                let health_col = if g_online && g_has && g_degraded { Some(sc.pal.danger()) } else { None };
                self.row_text(ui, sc, &mut y, "插件健康", &health, health_col, false, true);
                let allow_unsigned = self.cfg.get_bool("allow_unsigned_plugins", false);
                self.row_switch(ui, sc, &mut y, "允许未签名插件（高风险）", allow_unsigned,
                    SAction::ToggleUnsignedPlugins(!allow_unsigned), true);
                self.row_text(ui, sc, &mut y, "当前权限",
                    if self.env_admin { "管理员模式" } else { "标准模式" },
                    Some(if self.env_admin { sc.pal.on() } else { sc.pal.text2() }), false, true);
                let dir_label = if self.base.to_string_lossy().to_lowercase().contains("appdata") { "用户目录" } else { "程序目录" };
                self.row_action(ui, sc, &mut y, "数据目录", dir_label, None, SAction::OpenDataDir, true, true);
                let task_missing = *self.task_exists.lock().unwrap_or_else(|e| e.into_inner()) == Some(false);
                // C31：异步节流缓存探测，render_settings 主线程零同步磁盘打开
                let log_ok = self.log_writable_cached();
                self.row_text(ui, sc, &mut y, "日志写入", if log_ok { "正常" } else { "写入失败" },
                    Some(if log_ok { sc.pal.on() } else { sc.pal.danger() }), false, task_missing);
                if task_missing {
                    self.row_text(ui, sc, &mut y, "自启失效原因", "计划任务未创建", Some(sc.pal.danger()), false, false);
                }
            }

            // —— 三级 D：日志与关于（5 行，无滚动） ——
            SettingsSub::About => {
                self.row_text(ui, sc, &mut y, "WBOX",
                    &format!("{}（Rust 实验版）", BUILD_VERSION), None, false, true);
                self.row_text(ui, sc, &mut y, "运行参数", "检测 2s · 日志留 30 天", None, false, true);
                self.row_action(ui, sc, &mut y, "打开日志目录", crate::platform::CORE_LOG_FILE, None, SAction::OpenLogs, true, true);
                self.row_action(ui, sc, &mut y, "编辑配置文件", "config.json", None, SAction::EditConfig, true, true);
                self.row_action(ui, sc, &mut y, "导出诊断", "打包日志与配置", None, SAction::ExportDiag, false, true);
            }
        }
    }

    fn run_action(&mut self, action: SAction) {
        match action {
            SAction::OpenSub(sub) => {
                self.page = Page::Settings(sub);
                self.confirm_skin_uninstall = None;
            }
            SAction::InstallPanel => {
                if !self.skin_install_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let slot = Arc::clone(&self.skin_install);
                    let busy = Arc::clone(&self.skin_install_busy);
                    let base = self.base.clone();
                    std::thread::spawn(move || {
                        // 文件框与 COM STA 已收口到 platform 模块；独立线程跑模态循环
                        let result = match crate::platform::pick_panel_archive() {
                            Some(path) => crate::skinpack::install(&path, &base),
                            None => Err("已取消".into()),
                        };
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                        busy.store(false, std::sync::atomic::Ordering::SeqCst);
                        if let Some(w) = WAKER.get() { w.wake(); }
                    });
                }
            }
            SAction::UninstallPanel(id) => {
                let confirming = self.confirm_skin_uninstall.as_ref()
                    .is_some_and(|(pid, t)| pid == &id && t.elapsed() < Duration::from_secs(3));
                if confirming {
                    match crate::skinpack::uninstall(&self.base, &id) {
                        Ok(()) => {
                            if self.panel == id {
                                self.panel = "plain".into();
                                self.set_str("ui_panel", "plain");
                            }
                            self.refresh_skins();
                            self.notify("面板已卸载");
                        }
                        Err(e) => self.notify(&format!("卸载失败：{}", e)),
                    }
                    self.confirm_skin_uninstall = None;
                } else {
                    self.confirm_skin_uninstall = Some((id, Instant::now()));
                    self.notify("3 秒内再次点击确认卸载");
                }
            }
            SAction::ToggleAutostart(v) => {
                // R11/UI-B6：移至后台线程执行并加原子防重入，避免同步 powershell.exe 阻塞主渲染线程
                if !self.autostart_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let as_slot = Arc::clone(&self.autostart);
                    let res_slot = Arc::clone(&self.autostart_result);
                    let busy = Arc::clone(&self.autostart_busy);
                    let pipe_name = self.pipe_name();
                    std::thread::spawn(move || {
                        let res = store::daemon_command(
                            &pipe_name,
                            serde_json::json!({"cmd": "guard_autostart_set", "enabled": v}),
                            "设置开机自启",
                        )
                        .map(|_| v);
                        if res.is_ok() {
                            let mut c = as_slot.lock().unwrap_or_else(|e| e.into_inner());
                            c.value = v;
                            c.done = true;
                        }
                        *res_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(res);
                        busy.store(false, std::sync::atomic::Ordering::SeqCst);
                        if let Some(w) = WAKER.get() { w.wake(); }
                    });
                }
            }
            SAction::ToggleUnsignedPlugins(false) => {
                if self.set_bool("allow_unsigned_plugins", false) {
                    self.notify("已关闭未签名插件加载，强验签已恢复");
                }
            }
            SAction::ToggleUnsignedPlugins(true) => {
                if crate::platform::confirm_dialog(UNSIGNED_PLUGINS_RISK_TITLE, UNSIGNED_PLUGINS_RISK_BODY) {
                    if self.set_bool("allow_unsigned_plugins", true) {
                        self.notify("已开启未签名插件加载（高风险）；重启守护或重载插件后生效");
                    }
                } else {
                    self.notify("已取消，保持强验签（allow_unsigned_plugins=false）");
                }
            }
            SAction::SetBool(key, v) => { let _ = self.set_bool(key, v); }
            SAction::OpenDataDir => {
                let _ = crate::platform::open_folder(&self.base);
            }
            SAction::OpenLogs => {
                let dir = std::env::current_dir().unwrap_or_default();
                let _ = crate::platform::open_folder(&dir);
            }
            SAction::EditConfig => {
                let _ = crate::platform::edit_text_file(std::path::Path::new("config.json"));
            }
            SAction::ExportDiag => {
                if !self.diag_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
                    let pipe_name = self.pipe_name();
                    let slot = Arc::clone(&self.diag_result);
                    let busy = Arc::clone(&self.diag_busy);
                    std::thread::spawn(move || {
                        let r = store::daemon_command(
                            &pipe_name,
                            serde_json::json!({"cmd": "diag_export"}),
                            "导出诊断包",
                        )
                        .map(|v| v["path"].as_str().unwrap_or("").to_string());
                        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                        busy.store(false, std::sync::atomic::Ordering::SeqCst);
                        if let Some(w) = WAKER.get() {
                            w.wake();
                        }
                    });
                    self.notify("正在导出诊断包…");
                }
            }
        }
    }

    /// 文本行：label 左、value 右、内缩发丝线（末行 sep=false）。clickable 时整行点击。
    fn row_text(&mut self, ui: &mut Ui<'_>, sc: &SPage<'_>, y: &mut f32,
                label: &str, value: &str, accent: Option<Color>, clickable: bool, sep: bool) {
        let s = sc.s;
        let h = sc.row_h + 1.0;
        let cy = sc.row_h / 2.0;
        let vw = ui.font_system().measure(f_prop(12.5 * s), value);
        let ptr = row_ptr(ui, sc, *y);
        let vcol = accent.unwrap_or_else(|| sc.pal.text2());
        let resp = ui.canvas(sc.win_w, h).paint(|p| {
            let (w, _) = p.size();
            p.text(f_prop(12.5 * s), (sc.pad_x, cy + sc.off125), label, sc.pal.text());
            p.text(f_prop(12.5 * s), (w - sc.pad_x - vw, cy + sc.off125), value, vcol);
            if sep {
                p.line((sc.pad_x, sc.row_h - 0.5), (w - sc.pad_x, sc.row_h - 0.5), 1.0, sc.pal.hair());
            }
        });
        if clickable {
            let full = Rect::new(0.0, 0.0, sc.win_w, h);
            if resp.clicked() && hit(ptr, full) {
                self.run_action(SAction::OpenDataDir);
            }
        }
        *y += h;
    }

    /// 开关行：label 左，36×18 开关右；点开关切换
    fn row_switch(&mut self, ui: &mut Ui<'_>, sc: &SPage<'_>, y: &mut f32, label: &str, on: bool, action: SAction, sep: bool) {
        let s = sc.s;
        let h = sc.row_h + 1.0;
        let cy = sc.row_h / 2.0;
        let sw = q(36.0 * s);
        let sh = q(18.0 * s);
        let sw_r = Rect::new(sc.win_w - sc.pad_x - sw, cy - sh / 2.0, sw, sh);
        let ptr = row_ptr(ui, sc, *y);
        let resp = ui.canvas(sc.win_w, h).paint(|p| {
            let (w, _) = p.size();
            p.text(f_prop(12.5 * s), (sc.pad_x, cy + sc.off125), label, sc.pal.text());
            draw_switch(p, sc.pal, sw_r, on, s);
            if sep {
                p.line((sc.pad_x, sc.row_h - 0.5), (w - sc.pad_x, sc.row_h - 0.5), 1.0, sc.pal.hair());
            }
        });
        if resp.clicked() && hit(ptr, sw_r) {
            self.run_action(action);
        }
        *y += h;
    }

    /// 分段行：`标签 … [ 选项 | 选项 ]`，C33 微圆角 4*s + 24*s 高，选中格强调色底 + 反色字
    fn row_segment(&mut self, ui: &mut Ui<'_>, sc: &SPage<'_>, y: &mut f32,
                   label: &str, key: &str, cur: &str, opts: &[(&str, &str)], sep: bool) {
        let s = sc.s;
        let h = sc.row_h + 1.0;
        let cy = sc.row_h / 2.0;
        let bh = q(24.0 * s);
        let rad = 4.0 * s;
        let widths: Vec<f32> = opts.iter()
            .map(|(_, t)| q(ui.font_system().measure(f_prop(11.0 * s), t) + 18.0 * s))
            .collect();
        let total: f32 = widths.iter().sum();
        let ptr = row_ptr(ui, sc, *y);
        let mut clicks: Vec<(Rect, String)> = Vec::new();
        let resp = ui.canvas(sc.win_w, h).paint(|p| {
            let (w, _) = p.size();
            p.text(f_prop(12.5 * s), (sc.pad_x, cy + sc.off125), label, sc.pal.text());
            let bg = Rect::new(w - sc.pad_x - total, cy - bh / 2.0, total, bh);
            p.rounded(bg, rad, sc.pal.fill());
            let mut x = bg.x;
            for (i, (v, t)) in opts.iter().enumerate() {
                let bw = widths[i];
                let br = Rect::new(x, cy - bh / 2.0, bw, bh);
                let sel = cur == *v;
                if sel { p.rounded(br, rad, sc.pal.on()); }
                let tw2 = widths[i] - 18.0 * s;
                p.text(f_prop(11.0 * s), (br.x + bw / 2.0 - tw2 / 2.0, cy + sc.off11), *t,
                    if sel { sc.pal.on_knob() } else { sc.pal.text2() });
                x += bw;
            }
            if sep {
                p.line((sc.pad_x, sc.row_h - 0.5), (w - sc.pad_x, sc.row_h - 0.5), 1.0, sc.pal.hair());
            }
        });
        {
            // 闭包外按同一套数学排命中矩形（从右缘向左）
            let rects = segment_rects(sc.win_w, sc.pad_x, cy, bh, &widths);
            for (br, (v, _)) in rects.into_iter().zip(opts.iter()) {
                clicks.push((br, (*v).to_string()));
            }
        }
        if resp.clicked() {
            for (br, v) in clicks {
                if hit(ptr, br) {
                    match key {
                        "ui_skin" => self.set_color(&v),
                        "ui_panel" => self.set_panel(&v),
                        "ui_theme" => self.set_theme(&v),
                        "ui_size" => { if self.set_str(key, &v) { self.ui_size = v; } }
                        "ui_plugin_dot" => { if self.set_str(key, &v) { self.dot_mode = v; } }
                        _ => { let _ = self.set_str(key, &v); }
                    }
                    break;
                }
            }
        }
        *y += h;
    }

    /// C35：二级→三级分类导航行（左标题、右实时摘要 + 统一矢量箭头 chev_r，整行悬停与点击）
    fn row_nav(&mut self, ui: &mut Ui<'_>, sc: &SPage<'_>, y: &mut f32,
               label: &str, summary: &str, accent: Option<Color>, target: SettingsSub, sep: bool) {
        self.row_action(ui, sc, y, label, summary, accent, SAction::OpenSub(target), sep, true);
    }

    /// 整行可点的动作/导航行（悬停铺行底，show_chev=true 时右侧带统一 chev_r 箭头）
    fn row_action(&mut self, ui: &mut Ui<'_>, sc: &SPage<'_>, y: &mut f32,
                  label: &str, value: &str, accent: Option<Color>, action: SAction, sep: bool, show_chev: bool) {
        let s = sc.s;
        let h = sc.row_h + 1.0;
        let cy = sc.row_h / 2.0;
        let vw = if value.is_empty() { 0.0 } else { ui.font_system().measure(f_prop(12.0 * s), value) };
        let ptr = row_ptr(ui, sc, *y);
        let vcol = accent.unwrap_or_else(|| sc.pal.text2());
        let chev_gap = if show_chev { 20.0 * s } else { 0.0 };
        let resp = ui.canvas(sc.win_w, h).paint(|p| {
            let (w, _) = p.size();
            let full = Rect::new(0.0, 0.0, w, sc.row_h);
            if ptr.is_some_and(|(x, py)| x >= full.x && x < full.x + full.w && py >= full.y && py < full.y + full.h) {
                p.rect(full, sc.pal.row_bg());
            }
            p.text(f_prop(12.5 * s), (sc.pad_x, cy + sc.off125), label, sc.pal.text());
            if !value.is_empty() {
                p.text(f_prop(12.0 * s), (w - sc.pad_x - chev_gap - vw, cy + sc.off125), value, vcol);
            }
            if show_chev {
                icons::glyph(p, Rect::new(w - sc.pad_x - 14.0 * s, cy - 7.0 * s, 14.0 * s, 14.0 * s),
                    "chev_r", 14.0 * s, sc.pal.text3());
            }
            if sep {
                p.line((sc.pad_x, sc.row_h - 0.5), (w - sc.pad_x, sc.row_h - 0.5), 1.0, sc.pal.hair());
            }
        });
        if resp.clicked() {
            let full = Rect::new(0.0, 0.0, sc.win_w, h);
            if hit(ptr, full) {
                self.run_action(action);
            }
        }
        *y += h;
    }

    /// 守护状态行：label 左、状态值贴按钮左缘、微圆角自适应小按钮右缘（启动/停止守护）
    fn row_guard(&mut self, ui: &mut Ui<'_>, sc: &SPage<'_>, y: &mut f32, guard_text: &str, online: bool, sep: bool) {
        let s = sc.s;
        let h = sc.row_h + 1.0;
        let cy = sc.row_h / 2.0;
        let busy = self.guard_action_busy.load(std::sync::atomic::Ordering::SeqCst);
        let label = if busy {
            if online { "停止中…" } else { "启动中…" }
        } else if online {
            "停止守护"
        } else {
            "启动守护"
        };
        let bw = q(ui.font_system().measure(f_prop(11.0 * s), label) + 20.0 * s);
        let bh = q(24.0 * s);
        let gw = ui.font_system().measure(f_prop(12.5 * s), guard_text);
        let br = Rect::new(sc.win_w - sc.pad_x - bw, cy - bh / 2.0, bw, bh);
        let blw = bw - 20.0 * s;
        let ptr = row_ptr(ui, sc, *y);
        let resp = ui.canvas(sc.win_w, h).paint(|p| {
            let (w, _) = p.size();
            p.text(f_prop(12.5 * s), (sc.pad_x, cy + sc.off125), "守护状态", sc.pal.text());
            p.text(f_prop(12.5 * s), (br.x - 10.0 * s - gw, cy + sc.off125), guard_text, sc.pal.on());
            let hovered = !busy && hit(ptr, br);
            p.rounded(br, 4.0 * s, if online || busy { if hovered { sc.pal.hair() } else { sc.pal.fill() } }
                else if hovered { sc.pal.press() } else { sc.pal.on() });
            p.text(f_prop(11.0 * s), (br.x + bw / 2.0 - blw / 2.0, cy + sc.off11), label,
                if online || busy { sc.pal.text2() } else { sc.pal.on_knob() });
            if sep {
                p.line((sc.pad_x, sc.row_h - 0.5), (w - sc.pad_x, sc.row_h - 0.5), 1.0, sc.pal.hair());
            }
        });
        if resp.clicked() && hit(ptr, br) {
            if !self.guard_action_busy.swap(true, std::sync::atomic::Ordering::SeqCst) {
                let res_slot = Arc::clone(&self.guard_action_result);
                let busy_flag = Arc::clone(&self.guard_action_busy);
                let guard_slot = Arc::clone(&self.guard);
                let pipe_name = self.cfg.get_str(&["pipe_name"], crate::config::PIPE_NAME);
                std::thread::spawn(move || {
                    let r: Result<String, String> = if online {
                        store::daemon_command(
                            &pipe_name,
                            serde_json::json!({"cmd": "guard_stop"}),
                            "停止守护",
                        )
                        .map(|_| "已请求停止守护".to_string())
                    } else {
                        // 物理边界：守护未运行时只能由单一平台启动入口拉起计划任务
                        crate::platform::start_guard_when_offline().map(|note| {
                            if note.is_empty() { "守护已启动".to_string() } else { note }
                        })
                    };
                    if r.is_ok() {
                        // 操作提交后主动快轮询最多 3 秒（单次 status 探测，不等 2 秒慢拍即可立即翻转状态）
                        let want_online = !online;
                        for _ in 0..12 {
                            std::thread::sleep(Duration::from_millis(250));
                            let status_reply = crate::pipe::client_ping(&pipe_name, "status");
                            let now_online = status_reply.is_ok();
                            if now_online == want_online {
                                let status_str = status_reply.ok();
                                let mut g = guard_slot.lock().unwrap_or_else(|e| e.into_inner());
                                g.online = now_online;
                                g.last_check = Some(Instant::now());
                                match status_str.and_then(|s| serde_json::from_str::<serde_json::Value>(&s).ok()) {
                                    Some(v) => {
                                        let (wmi_ok, degraded, plugins_on, plugins_total) = parse_guard_status(&v);
                                        g.has_status = true;
                                        g.wmi_ok = wmi_ok;
                                        g.degraded = degraded;
                                        g.plugins_on = plugins_on;
                                        g.plugins_total = plugins_total;
                                    }
                                    None if !now_online => {
                                        g.has_status = false;
                                    }
                                    None => {}
                                }
                                break;
                            }
                        }
                    }
                    *res_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                    busy_flag.store(false, std::sync::atomic::Ordering::SeqCst);
                    if let Some(w) = WAKER.get() {
                        w.wake();
                    }
                });
                ui.request_repaint();
            }
        }
        *y += h;
    }
}

#[cfg(test)]
mod tests {
    use super::{hit, segment_rects};
    use cpui::Rect;

    #[test]
    fn hit_rejects_none_and_edges_and_accepts_inside_points() {
        let r = Rect::new(10.0, 20.0, 30.0, 18.0);
        assert!(!hit(None, r));
        assert!(hit(Some((10.0, 20.0)), r), "左上边界包含");
        assert!(hit(Some((39.9, 37.9)), r));
        assert!(!hit(Some((40.0, 20.0)), r), "右边界不包含");
        assert!(!hit(Some((10.0, 38.0)), r), "下边界不包含");
        assert!(!hit(Some((9.9, 20.0)), r));
    }

    #[test]
    fn segment_rects_pack_from_right_edge_without_overlap() {
        let rects = segment_rects(480.0, 16.0, 17.0, 24.0, &[42.0, 54.0, 48.0]);
        assert_eq!(rects.len(), 3);
        assert_eq!(rects[0].x, 480.0 - 16.0 - 144.0);
        assert_eq!(rects[1].x, rects[0].x + 42.0);
        assert_eq!(rects[2].x, rects[1].x + 54.0);
        assert_eq!(rects[2].x + rects[2].w, 464.0, "末段必须贴齐右内边距");
        assert_eq!(rects[0].y, 5.0);
        assert_eq!(rects[0].h, 24.0);
        for pair in rects.windows(2) {
            assert_eq!(pair[0].x + pair[0].w, pair[1].x, "分段不得重叠");
        }
    }
}
