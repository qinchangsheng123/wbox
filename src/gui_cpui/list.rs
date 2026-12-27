use super::*;
use crate::registry::{SettingSpec, SettingType};

/// 插件列表行几何（逻辑坐标，与生产 make_row 右缘锚定布局一致），抽为纯函数便于无窗口测试。
#[derive(Clone, Copy, Debug)]
struct ListRowLayout {
    pad_x: f32,
    icon_px: f32,
    icon_r: Rect,
    name_x: f32,
    name_r: Rect,
    chev_r: Rect,
    sw_r: Rect,
    ver_x: f32,
    dot_cx: f32,
    ver_r: Rect,
}

fn list_row_layout(s: f32, h: f32, win_w: f32, metrics_icon: f32) -> ListRowLayout {
    let cy = h / 2.0;
    let chev_w = 14.0 * s;
    let sw_w = 36.0 * s;
    let sw_h = 18.0 * s;
    let pad_x = 16.0 * s;
    let mut rx = win_w - pad_x - chev_w;
    let chev_r = Rect::new(rx, 0.0, chev_w, h);
    rx -= 10.0 * s + sw_w;
    let sw_r = Rect::new(rx, cy - sw_h / 2.0, sw_w, sw_h);
    rx -= 8.0 * s;
    let ver_x = rx;
    let dot_cx = ver_x - 44.0 * s - 5.0 * s - 3.0 * s;
    let ver_r = Rect::new(ver_x - 60.0 * s, 0.0, 60.0 * s, h);
    let icon_px = q(metrics_icon * s);
    let icon_r = Rect::new(q(pad_x), q(cy - icon_px / 2.0), icon_px, icon_px);
    let name_x = q(pad_x + icon_px + 10.0 * s);
    let name_r = Rect::new(name_x, 0.0, 150.0 * s, h);
    ListRowLayout {
        pad_x,
        icon_px,
        icon_r,
        name_x,
        name_r,
        chev_r,
        sw_r,
        ver_x,
        dot_cx,
        ver_r,
    }
}

impl CPApp {
    // ---------- 列表页一行 ----------
    fn render_row(&mut self, ui: &mut Ui<'_>, pal: &Pal<'_>, s: f32, h: f32, origin_y: f32, win_w: f32, idx: usize, meta: &PluginMeta, off11: f32, off13: f32) {
        let cy = h / 2.0;
        let on = self.enabled_of(meta);
        let dot_mode = self.dot_mode.clone();
        // 生产 plugin_dot_state 语义：bad 只看守护上报的 degraded/error_count（有状态才判），
        // 不把「守护离线」当异常（离线时 state=None，开关开即 ok）
        let (guard_degraded, guard_has) = {
            let g = self.guard.lock().unwrap_or_else(|e| e.into_inner());
            (g.degraded, g.has_status)
        };

        // 布局数学与生产 make_row 逐项对应（逻辑 ×s，右缘向左，v0.8.3 实测对齐）：
        // arrow 右距 12 · sw 右距 10+22+4=36 · ver 右锚 = sw 左缘 - 6（槽 44）
        // · dot 右缘 = ver锚 - 44 - 5（生产 dot 在版本号左侧，实测 608 vs 609 吻合）
        let lay = list_row_layout(s, h, win_w, self.metrics.icon);
        let pad_x = lay.pad_x;
        let ver = format!("v{}", meta.version);
        let ver_w = ui.font_system().measure(f_prop(11.0 * s), &ver);
        let chev_r = lay.chev_r;
        let sw_r = lay.sw_r;
        let ver_x = lay.ver_x; // 版本号右对齐锚
        let dot_cx = lay.dot_cx;
        let ver_r = lay.ver_r;
        let icon_px = lay.icon_px;
        let icon_r = lay.icon_r;
        let name_x = lay.name_x;
        let name_r = lay.name_r;

        // 指针本地坐标（行 canvas 原点 (0, origin_y)）
        let ptr = ui.pointer().map(|(x, y)| (x, y - origin_y));

        let resp = ui.canvas(Sizing::FILL, h).paint(|p| {
            let (w, _) = p.size();
            let over = |r: Rect| ptr.is_some_and(|(x, y)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h);

            // 行悬停底
            let row_all = Rect::new(0.0, 0.0, w, h);
            if over(row_all) {
                p.rect(row_all, pal.row_bg());
            }

            // 图标 + 名称（左右对称 16*s 边距，发丝线内缩 16*s）
            icons::glyph(p, icon_r, &meta.icon, icon_px, pal.text2());
            p.text(f_prop(13.0 * s), (name_x + 3.0 * s / font_snap_total(), cy + off13), &meta.name, pal.text());
            // 右缘箭头
            icons::glyph(p, Rect::new(win_w - pad_x - 14.0 * s, cy - 7.0 * s, 14.0 * s, 14.0 * s),
                "chev_r", 14.0 * s, pal.text3());
            draw_switch(p, pal, sw_r, on, s);

            // 圆点 / 角标三档（row：dot 在版本号左侧（生产顺序 dot→version）；
            // badge：图标右上角带隔离环；off 不画）
            // 生产取色：ok→on（在跑）· off→t4 · bad→danger（degraded/报错才红）
            let dot_col = if !on { pal.text4() }
                else if guard_has && guard_degraded { pal.danger() }
                else { pal.on() };
            match dot_mode.as_str() {
                "row" => { p.rounded(Rect::new(dot_cx - 3.0 * s, cy - 3.0 * s, 6.0 * s, 6.0 * s), 3.0 * s, dot_col); }
                "badge" if on => {
                    let c = (q(icon_r.x + icon_r.w + 1.0 * s), q(icon_r.y - 1.0 * s));
                    p.rounded(Rect::new(c.0 - 5.0 * s, c.1 - 5.0 * s, 10.0 * s, 10.0 * s), 5.0 * s, pal.bg());
                    p.rounded(Rect::new(c.0 - 3.5 * s, c.1 - 3.5 * s, 7.0 * s, 7.0 * s), 3.5 * s, dot_col);
                }
                _ => {}
            }
            // 版本号（右对齐到 ver_x）
            let vcol = if on { pal.text3() } else { pal.text4() };
            p.text(f_prop(11.0 * s), (ver_x - ver_w, cy + off11), &ver, vcol);
            // C34：行间发丝线左右内缩 16*s，视觉更通透简洁
            if idx > 0 {
                p.line((pad_x, 0.5), (w - pad_x, 0.5), 1.0, pal.hair());
            }
        });

        // 交互：开关 → 写回；名字/箭头 → 行内展开/收起
        if let Some((x, y)) = ui.pointer() {
            if resp.clicked() {
                let lx = x;
                let ly = y - origin_y;
                let hit = |r: Rect| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h;
                if hit(sw_r) {
                    self.toggle_plugin(meta, !on);
                } else if hit(name_r) || hit(chev_r) || hit(ver_r) {
                    self.expand(meta);
                }
            }
        }
        // C16：插件名称悬停显示 manifest 的 tip（registry 解析，空则回落 description）
        if let Some((x, y)) = ui.pointer() {
            let lx = x;
            let ly = y - origin_y;
            if resp.hovered()
                && lx >= name_r.x
                && lx < name_r.x + name_r.w
                && ly >= name_r.y
                && ly < name_r.y + name_r.h
                && !meta.tip.is_empty()
            {
                ui.tooltip(&resp, &meta.tip);
            }
        }
        let _ = resp.rect();
    }

    // ---------- 列表页（含行内展开） ----------
    fn render_empty(&mut self, ui: &mut Ui<'_>, pal: &Pal<'_>, s: f32, title_h: f32, off12: f32, off13: f32) {
        let h = EMPTY_STATE_H * s;
        let (msg, sub) = empty_list_copy(self.plugins_error.is_some());
        let msg_font = f_bold(15.0 * s);
        let sub_font = f_prop(12.0 * s);
        let btn_font = f_prop(12.0 * s);
        let msg_w = ui.font_system().measure(msg_font, msg);
        let sub_w = ui.font_system().measure(sub_font, sub);
        let install_w = ui.font_system().measure(btn_font, "安装插件");
        let lib_w = ui.font_system().measure(btn_font, "插件库");
        let off15b = text_top_off(ui, msg_font);
        let btn_w = 132.0 * s;
        let btn_h = 34.0 * s;
        let gap = 12.0 * s;
        let left = (WIN_W * s - (btn_w * 2.0 + gap)) / 2.0;
        let btn_y = 104.0 * s;
        let install_r = Rect::new(left, btn_y, btn_w, btn_h);
        let lib_r = Rect::new(left + btn_w + gap, btn_y, btn_w, btn_h);
        let ptr = ui.pointer().map(|(x, y)| (x, y - title_h));
        let resp = ui.canvas(Sizing::FILL, h).paint(|p| {
            let (w, _) = p.size();
            let over = |r: Rect| ptr.is_some_and(|(x, y)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h);
            p.text(msg_font, ((w - msg_w) / 2.0, 48.0 * s + off15b), msg, pal.text());
            p.text(sub_font, ((w - sub_w) / 2.0, 76.0 * s + off12), sub, pal.text3());
            p.rounded(install_r, 6.0 * s, pal.on());
            p.text(btn_font, (install_r.x + install_r.w / 2.0 - install_w / 2.0, install_r.y + install_r.h / 2.0 + off12), "安装插件", pal.on_knob());
            p.rounded(lib_r, 6.0 * s, if over(lib_r) { pal.press() } else { pal.fill() });
            stroke_1px(p, lib_r, pal.hair());
            p.text(btn_font, (lib_r.x + lib_r.w / 2.0 - lib_w / 2.0, lib_r.y + lib_r.h / 2.0 + off12), "插件库", pal.text2());
        });
        if let Some((lx, ly)) = ptr {
            if resp.clicked() {
                let hit = |r: Rect| lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h;
                if hit(install_r) {
                    self.choose_install_plugin();
                } else if hit(lib_r) {
                    self.open_plugin_library();
                }
            }
        }
        let _ = (off13, resp.rect());
    }

    pub(super) fn render_list(&mut self, ui: &mut Ui<'_>, pal: &Pal<'_>, s: f32, title_h: f32, row_h_v: f32, layout_w: f32, off11: f32, off12: f32, off13: f32) {
        if self.plugins.is_empty() {
            self.render_empty(ui, pal, s, title_h, off12, off13);
            return;
        }
        let visible = self.plugins.clone();
        let mut y = title_h;
        for (i, meta) in visible.iter().enumerate() {
            self.render_row(ui, pal, s, row_h_v, y, layout_w, i, meta, off11, off13);
            y += row_h_v;
            if self.expanded.as_deref() == Some(meta.id.as_str()) {
                let block_h = self.expand_block_h(meta, s);
                self.render_expand(ui, pal, s, y, block_h, layout_w, meta, off11, off12, off13);
                y += block_h;
            }
        }
    }

    // ---------- 行内展开块 ----------
    fn render_expand(&mut self, ui: &mut Ui<'_>, pal: &Pal<'_>, s: f32, origin_y: f32, block_h: f32,
                     win_w: f32, meta: &PluginMeta, off11: f32, off12: f32, off13: f32) {
        let n = if self.show_all { meta.settings.len() } else { meta.settings.len().min(INLINE_MAX) };
        let line_h = 30.0 * s;
        let show_more = meta.settings.len() > INLINE_MAX;
        let source_h = 22.0 * s;
        let _uninstall_h = 30.0 * s;
        let editing_here = self.editing_path.as_deref()
            .map(|k| meta.settings.iter().any(|sp| sp.key.as_str() == k))
            .unwrap_or(false);

        // 闭包外预计算：每行的绘制数据（值 + 宽度）。canvas 闭包里不能借 ui / self.cfg。
        let label_x = 14.0 * s + 26.0 * s;
        let ctrl_right = win_w - 32.0 * s;
        enum Ctrl {
            Bool { on: bool },
            Int { v: i64, vw: f32, tw: f32, mw: f32 },
            Choice { widths: Vec<(f32, bool)> }, // (标签宽, 选中)
            Path { shown: String },
        }
        let mut rows: Vec<(&SettingSpec, Ctrl)> = Vec::new();
        for spec in meta.settings.iter().take(n) {
            let ctrl = match spec.typ {
                SettingType::Bool => {
                    let def = spec.default == "true";
                    Ctrl::Bool { on: self.cfg.get_bool(spec.key.as_str(), def) }
                }
                SettingType::Int => {
                    let def = spec.int_default();
                    let v = self.cfg.get_i64(spec.key.as_str(), def).clamp(spec.min, spec.max);
                    let val = format!("{}{}", v, spec.unit);
                    Ctrl::Int {
                        v, vw: ui.font_system().measure(f_prop(12.0 * s), &val),
                        tw: ui.font_system().measure(f_prop(13.0 * s), "−"),
                        mw: ui.font_system().measure(f_prop(13.0 * s), "+"),
                    }
                }
                SettingType::Choice => {
                    let cur = self.cfg.get_str(&store::split_key(spec.key.as_str()), &spec.default);
                    Ctrl::Choice {
                        widths: spec.options.iter()
                            .map(|(value, label)| (ui.font_system().measure(f_prop(11.0 * s), label.as_str()), cur.as_str() == value.as_str()))
                            .collect(),
                    }
                }
                SettingType::Path => {
                    let cur = self.cfg.get_str(&store::split_key(spec.key.as_str()), &spec.default);
                    let raw_shown: String = if cur.is_empty() { "自动查找".into() } else {
                        Path::new(&cur).file_name().map(|x| x.to_string_lossy().into_owned()).unwrap_or(cur.clone())
                    };
                    let shown = truncate_with_ellipsis(&raw_shown, 138.0 * s, |t| ui.font_system().measure(f_prop(12.0 * s), t));
                    Ctrl::Path { shown }
                }
            };
            rows.push((spec, ctrl));
        }
        let more_label: String = if self.show_all { "收起额外设置".into() } else { format!("全部 {} 项设置…", meta.settings.len()) };
        let _more_w = ui.font_system().measure(f_prop(12.0 * s), &more_label);
        let admin = if meta.requires_admin { "需要管理员权限" } else { "不需要管理员权限" };
        let perm = if meta.permissions.is_empty() { "无".to_string() } else { meta.permissions.join("、") };
        let publisher = if meta.publisher.is_empty() { "未知" } else { meta.publisher.as_str() };
        let src_raw = format!("版本 v{} · 发布者：{} · {} · 权限：{}", meta.version, publisher, admin, perm);
        // R9/B7：超长来源/权限文本按可用宽省略截断，避免溢出右边界
        let src_max_w = (win_w - label_x - 16.0 * s).max(120.0 * s);
        let src = truncate_with_ellipsis(&src_raw, src_max_w, |t| ui.font_system().measure(f_prop(11.0 * s), t));
        let _src_w = ui.font_system().measure(f_prop(11.0 * s), &src);
        let confirming = self.confirm_plugin_uninstall.as_ref()
            .map(|(id, t)| id == &meta.id && t.elapsed() < Duration::from_secs(3))
            .unwrap_or(false);
        let un_label: &'static str = if confirming { "再次点击确认卸载" } else { "卸载此插件" };
        let un_w = ui.font_system().measure(f_prop(12.0 * s), un_label);
        let _show_all = self.show_all;
        let ptr = ui.pointer().map(|(x, y)| (x, y - origin_y));

        // 命中矩形（块本地坐标），绘制与交互共用同一套数学
        let mut hits: Vec<(Rect, ExpandHit<'_>)> = Vec::new();
        {
            let mut yy = 4.0 * s;
            for (spec, ctrl) in &rows {
                let cy = yy + line_h / 2.0;
                match ctrl {
                    Ctrl::Bool { .. } => {
                        let w = 30.0 * s;
                        let h = 16.0 * s;
                        hits.push((Rect::new(ctrl_right - w, cy - h / 2.0, w, h), ExpandHit::Bool(*spec)));
                    }
                    Ctrl::Int { .. } => {
                        let bw = 20.0 * s;
                        hits.push((Rect::new(ctrl_right - 2.0 * bw - 60.0 * s, cy - bw / 2.0, bw, bw), ExpandHit::Minus(*spec)));
                        hits.push((Rect::new(ctrl_right - bw, cy - bw / 2.0, bw, bw), ExpandHit::Plus(*spec)));
                    }
                    Ctrl::Choice { widths } => {
                        let mut x = ctrl_right;
                        for (i, (w, _)) in widths.iter().enumerate().rev() {
                            let w = *w + 10.0 * s;
                            x -= w + 2.0 * s;
                            hits.push((Rect::new(x, cy - 11.0 * s, w, 22.0 * s), ExpandHit::Choice(*spec, spec.options[i].0.as_str())));
                        }
                    }
                    Ctrl::Path { .. } => {
                        hits.push((Rect::new(ctrl_right - 150.0 * s, cy - 11.0 * s, 150.0 * s, 22.0 * s), ExpandHit::Path(*spec)));
                    }
                }
                yy += line_h;
            }
            if show_more {
                hits.push((Rect::new(label_x, yy, 220.0 * s, line_h), ExpandHit::ShowAll));
                yy += line_h;
            }
            yy += source_h;
            hits.push((Rect::new(label_x, yy, 110.0 * s, 26.0 * s), ExpandHit::Uninstall));
        }

        let canvas_h = block_h - if editing_here { 28.0 * s } else { 0.0 };
        let resp = ui.canvas(Sizing::FILL, canvas_h).paint(|p| {
            let (w, _) = p.size();
            let over = |r: Rect| ptr.is_some_and(|(x, y)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h);
            p.rect(Rect::new(0.0, 0.0, w, canvas_h), pal.row_bg());

            let mut yy = 4.0 * s;
            for (spec, ctrl) in &rows {
                let cy = yy + line_h / 2.0;
                p.text(f_prop(13.0 * s), (label_x, cy + off13), &spec.label, pal.text());
                match ctrl {
                    Ctrl::Bool { on } => {
                        let h = 16.0 * s;
                        draw_switch(p, pal, Rect::new(ctrl_right - 30.0 * s, cy - h / 2.0, 30.0 * s, h), *on, s * 0.85);
                    }
                    Ctrl::Int { v, vw, tw, mw } => {
                        let bw = 20.0 * s;
                        let minus = Rect::new(ctrl_right - 2.0 * bw - 60.0 * s, cy - bw / 2.0, bw, bw);
                        let plus = Rect::new(ctrl_right - bw, cy - bw / 2.0, bw, bw);
                        let vr = Rect::new(plus.x - 8.0 * s - vw, cy - bw / 2.0, *vw, bw);
                        p.rect(minus, pal.fill());
                        p.rect(plus, pal.fill());
                        p.text(f_prop(13.0 * s), (minus.x + bw / 2.0 - tw / 2.0, cy + off13), "−", pal.text2());
                        p.text(f_prop(13.0 * s), (plus.x + bw / 2.0 - mw / 2.0, cy + off13), "+", pal.text2());
                        p.text(f_prop(12.0 * s), (vr.x, cy + off12), &format!("{}{}", v, spec.unit), pal.text());
                    }
                    Ctrl::Choice { widths } => {
                        let mut x = ctrl_right;
                        for (i, (w, sel)) in widths.iter().enumerate().rev() {
                            let bw = *w + 10.0 * s;
                            x -= bw + 2.0 * s;
                            p.rect(Rect::new(x, cy - 11.0 * s, bw, 22.0 * s), if *sel { pal.on() } else { pal.fill() });
                            p.text(f_prop(11.0 * s), (x + bw / 2.0 - w / 2.0, cy + off11), spec.options[i].1.as_str(),
                                if *sel { pal.on_knob() } else { pal.text2() });
                        }
                    }
                    Ctrl::Path { shown, .. } => {
                        let r = Rect::new(ctrl_right - 150.0 * s, cy - 11.0 * s, 150.0 * s, 22.0 * s);
                        p.rect(r, pal.inset());
                        stroke_1px(p, r, pal.hair());
                        p.text(f_prop(12.0 * s), (r.x + 6.0 * s, cy + off12), shown, pal.text2());
                    }
                }
                yy += line_h;
            }
            if show_more {
                p.text(f_prop(12.0 * s), (label_x, yy + line_h / 2.0 + off12), &more_label, pal.text2());
                yy += line_h;
            }
            // 来源行
            p.text(f_prop(11.0 * s), (label_x, yy + source_h / 2.0 + off11), &src, pal.text3());
            yy += source_h;
            // 卸载按钮：3 秒内二次点击确认；成功后备份并写 reload flag
            let r = Rect::new(label_x, yy, 110.0 * s, 26.0 * s);
            stroke_1px(p, r, pal.hair_strong());
            p.text(f_prop(12.0 * s), (r.x + r.w / 2.0 - un_w / 2.0, r.y + r.h / 2.0 + off12), un_label, pal.danger());
            let _ = over; // 悬停底色暂不做（egui 版展开块无整行悬停）
        });

        // Path 编辑中：块底下的内嵌文本框（回车或失焦写回；R11/UI-B5 对齐 label_x 并加宽避免贴左裁切）
        if editing_here {
            let key = self.editing_path.clone().unwrap_or_default();
            let cur = self.cfg.get_str(&store::split_key(&key), "");
            let mut done: Option<String> = None;
            let input_w = (win_w - label_x - 32.0 * s).max(220.0 * s);
            ui.row().w_fill().bg(pal.row_bg()).gap(0).children(|ui| {
                ui.canvas(label_x, 24.0 * s).paint(|_| {});
                let buf = self.path_edits.entry(key.clone()).or_insert_with(|| cur.to_string());
                let r = ui.text_input(buf).autofocus().w(input_w).response();
                let submitted = r.submitted() || r.lost_focus();
                if submitted {
                    done = Some(buf.clone());
                }
            });
            if let Some(val) = done {
                let _ = self.set_str(&key, &val);
                self.editing_path = None;
            }
        }

        // 交互（窗口坐标 → 块本地）
        if let Some((x, y)) = ui.pointer() {
            if resp.clicked() {
                let (lx, ly) = (x, y - origin_y);
                for (r, hit) in &hits {
                    if lx >= r.x && lx < r.x + r.w && ly >= r.y && ly < r.y + r.h {
                        match hit {
                            ExpandHit::Bool(spec) => {
                                let def = spec.default == "true";
                                let on_v = self.cfg.get_bool(spec.key.as_str(), def);
                                let _ = self.set_bool(spec.key.as_str(), !on_v);
                            }
                            ExpandHit::Minus(spec) => {
                                let def = spec.int_default();
                                let v = self.cfg.get_i64(spec.key.as_str(), def).clamp(spec.min, spec.max);
                                let _ = self.set_i64(spec.key.as_str(), (v - spec.step).max(spec.min));
                            }
                            ExpandHit::Plus(spec) => {
                                let def = spec.int_default();
                                let v = self.cfg.get_i64(spec.key.as_str(), def).clamp(spec.min, spec.max);
                                let _ = self.set_i64(spec.key.as_str(), (v + spec.step).min(spec.max));
                            }
                            ExpandHit::Choice(spec, value) => { let _ = self.set_str(spec.key.as_str(), value); }
                            ExpandHit::Path(spec) => {
                                // R11/UI-B5：每次点开 Path 编辑框强制用最新配置刷新缓冲，避免回显外部改配前的旧值
                                let cur = self.cfg.get_str(&store::split_key(spec.key.as_str()), &spec.default);
                                self.editing_path = Some(spec.key.to_string());
                                self.path_edits.insert(spec.key.to_string(), cur);
                            }
                            ExpandHit::ShowAll => self.show_all = !self.show_all,
                            ExpandHit::Uninstall => {
                                if confirming {
                                    let pipe_name = self.pipe_name();
                                    match store::daemon_command(
                                        &pipe_name,
                                        serde_json::json!({"cmd": "plugin_uninstall", "id": meta.id}),
                                        "卸载插件",
                                    )
                                    .map(|r| {
                                        r["message"]
                                            .as_str()
                                            .unwrap_or("插件已卸载")
                                            .to_string()
                                    }) {
                                        Ok(msg) => {
                                            self.confirm_plugin_uninstall = None;
                                            self.expanded = None;
                                            self.refresh_plugins();
                                            self.notify(&msg);
                                        }
                                        Err(e) => self.notify(&format!("卸载失败: {}", e)),
                                    }
                                } else {
                                    self.confirm_plugin_uninstall = Some((meta.id.to_string(), Instant::now()));
                                    self.notify("3 秒内再次点击确认卸载");
                                }
                            }
                        }
                        break;
                    }
                }
            }
        }
        // C16：设置项 label 悬停显示 manifest 的 settings[].hint
        if let Some((lx, ly)) = ptr {
            let mut yy = 4.0 * s;
            for (spec, _) in &rows {
                let label_rect = Rect::new(label_x, yy, 170.0 * s, line_h);
                if !spec.hint.is_empty()
                    && lx >= label_rect.x
                    && lx < label_rect.x + label_rect.w
                    && ly >= label_rect.y
                    && ly < label_rect.y + label_rect.h
                {
                    ui.tooltip(&resp, &spec.hint);
                    break;
                }
                yy += line_h;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{list_row_layout, q};

    #[test]
    fn row_layout_anchors_right_controls_without_overlap() {
        let lay = list_row_layout(1.0, 34.0, 480.0, 16.0);
        assert_eq!(lay.pad_x, 16.0);
        assert_eq!(lay.icon_px, 16.0);
        assert_eq!(lay.icon_r.x, 16.0);
        assert_eq!(lay.name_x, 42.0);
        assert_eq!(lay.chev_r.x, 450.0);
        assert_eq!(lay.chev_r.w, 14.0);
        assert_eq!(lay.sw_r.x, 404.0);
        assert_eq!(lay.sw_r.w, 36.0);
        assert_eq!(lay.ver_x, 396.0);
        assert_eq!(lay.dot_cx, 344.0);
        assert_eq!(lay.ver_r.x, 336.0);
        assert!(lay.sw_r.x + lay.sw_r.w <= lay.chev_r.x);
        assert!(lay.ver_x <= lay.sw_r.x);
        assert!(lay.icon_r.y + lay.icon_px / 2.0 >= 16.0);
    }

    #[test]
    fn row_layout_scales_with_ui_size() {
        for (ui_size, s) in [("small", 1.0f32), ("medium", 1.15f32), ("large", 1.3f32)] {
            let win_w = 480.0 * s;
            let row_h = q(34.0 * s);
            let lay = list_row_layout(s, row_h, win_w, 16.0);
            assert_eq!(lay.chev_r.x + lay.chev_r.w + 16.0 * s, win_w, "{ui_size}");
            assert!(lay.sw_r.x + lay.sw_r.w < lay.chev_r.x, "{ui_size}");
            assert!(lay.name_r.x > lay.icon_r.x + lay.icon_px, "{ui_size}");
            assert!((lay.icon_r.y + lay.icon_px / 2.0 - row_h / 2.0).abs() <= 1.0, "{ui_size}");
        }
    }
}

/// 展开块交互命中项
enum ExpandHit<'a> {
    Bool(&'a SettingSpec),
    Minus(&'a SettingSpec),
    Plus(&'a SettingSpec),
    Choice(&'a SettingSpec, &'a str),
    Path(&'a SettingSpec),
    ShowAll,
    Uninstall,
}
