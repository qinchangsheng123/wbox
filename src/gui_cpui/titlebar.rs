use super::*;

/// 标题栏悬停 ToolTip 判定（纯映射，无窗口可测）。
fn title_tooltip_text(
    back: Option<&str>,
    plus: bool,
    settings: bool,
    close: bool,
    maximize: bool,
    minimize: bool,
    maximized: bool,
) -> Option<String> {
    if let Some(tip) = back {
        return Some(tip.to_string());
    }
    if plus {
        return Some("安装插件…".to_string());
    }
    if settings {
        return Some("打开设置".to_string());
    }
    if close {
        return Some("关闭".to_string());
    }
    if maximize {
        return Some(if maximized { "还原" } else { "最大化" }.to_string());
    }
    if minimize {
        return Some("最小化".to_string());
    }
    None
}

impl CPApp {
    // ---------- 自绘标题栏 ----------
    pub(super) fn render_title(&mut self, ui: &mut Ui<'_>, pal: &Pal<'_>, s: f32, h: f32, layout_w: f32, off11: f32, off12: f32, off15b: f32) {
        let cy = h / 2.0;
        let sub_opt = self.page.settings_sub();
        let settings = sub_opt.is_some();
        let page_crumb = sub_opt.map(|sub| sub.title()).unwrap_or("");
        let env_admin = self.env_admin;
        let mut maximized = self.maximized;

        // 布局链与生产 build_titlebar 逐项对应。生产 Tk 每个尺寸都过 px() =
        // round(v×1.725) 物理取整（v0.8.4 实测反推：右边距 7、键 59、发丝区 7+2+7、
        // ＋ 间距 10、加号底 45、设置间距 7、设置 padx 16，物理 px）。连续乘算
        // 会让 min/max 右偏 4px，所以这里用 pp() 逐元素复刻取整。
        // pp(v) 返回逻辑 px，其 ×1.5 渲染 = round(v×总缩放) 物理整数。
        let total = font_snap_total();
        let pp = |v: f32| (v * total).round() * s / total;
        // 物理 px → 逻辑 px（给 GDI/cpui 字形步进差做 1-3px 微调用）
        let dpx = |v: f32| v * s / total;
        let ctrl_w = pp(34.0);
        let ctrl_h = pp(26.0);
        let plus_w = pp(26.0);
        let mut rx = (if self.maximized { layout_w } else { pp(480.0) }) - pp(4.0);
        let close_r = Rect::new(rx - ctrl_w, cy - ctrl_h / 2.0, ctrl_w, ctrl_h);
        rx -= ctrl_w;
        let sep_x = rx - pp(4.0) - pp(1.0); // 发丝线 2 物理 px 的左缘
        rx = sep_x - pp(4.0);
        let max_r = Rect::new(rx - ctrl_w, cy - ctrl_h / 2.0, ctrl_w, ctrl_h);
        rx -= ctrl_w;
        let min_r = Rect::new(rx - ctrl_w, cy - ctrl_h / 2.0, ctrl_w, ctrl_h);
        rx -= ctrl_w;

        // 列表页右侧：设置 距 ＋ 4px、＋ 距 min 6px；设置页只留窗口控制
        let set_label = "设置";
        let set_w = ui.font_system().measure(f_prop(12.5 * s), set_label) + pp(9.0) * 2.0;
        let mut right_edge = rx - pp(6.0);
        let plus_r = Rect::new(right_edge - plus_w, cy - plus_w / 2.0, plus_w, plus_w);
        let set_r = if !settings {
            right_edge -= plus_w + pp(4.0);
            Rect::new(right_edge - set_w, cy - ctrl_h / 2.0, set_w, ctrl_h)
        } else {
            plus_r // 占位（settings 页不画设置/＋）
        };

        // 设置页面包屑返回键（egui 版 back：24*s 宽，在字标左侧）
        let back_r = Rect::new(q(6.0 * s), cy - ctrl_h / 2.0, 24.0 * s, ctrl_h);

        // 预计算文字宽（canvas 闭包不能借 ui）
        let wbox_w = ui.font_system().measure(f_bold(15.0 * s), "WBOX");
        let chip_tw = ui.font_system().measure(f_prop(11.0 * s), "测试版");
        let back_tw = ui.font_system().measure(f_prop(12.0 * s), "←");
        // 指针（窗口坐标）→ 标题栏本地坐标（canvas 从 (0,0) 开始）。预捕获进闭包做同帧悬停。
        let ptr = ui.pointer();

        {
            use std::sync::atomic::{AtomicBool, Ordering};
            static ONCE: AtomicBool = AtomicBool::new(false);
            if !ONCE.swap(true, Ordering::SeqCst) && std::env::var_os("WBOX_RS_DEBUG").is_some() {
                eprintln!("[dbg] title canvas about to build");
            }
        }

        let resp = ui.canvas(Sizing::FILL, h).paint(|p| {
            let (w, _) = p.size();
            {
                use std::sync::atomic::{AtomicBool, Ordering};
                static ONCE: AtomicBool = AtomicBool::new(false);
                if !ONCE.swap(true, Ordering::SeqCst) && std::env::var_os("WBOX_RS_DEBUG").is_some() {
                    eprintln!("[dbg] title paint ran, canvas {w}x{h}");
                }
            }
            let over = |r: Rect| ptr.is_some_and(|(x, y)| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h);

            p.rect(Rect::new(0.0, 0.0, w, h), pal.title_bg());
            p.line((0.0, h - 0.5), (w, h - 0.5), 1.0, pal.hair());
            // 发丝线（max 与 close 之间那根）：生产 px(1) = 2 物理 px、pady 9
            p.line((sep_x, pp(9.0)), (sep_x, h - pp(9.0)), pp(1.0), pal.hair());

            // 左侧：WBOX 字标（15px bold）+ 权限锁 + 测试版角标；设置页在字标前多一枚 ←
            // 生产 brand：pack padx=(8,0) + Frame padx=8 → 文本框距窗缘 pp(16)；
            // GDI 字形左 bearing 比.cpui 光栅多 ~4 物理 px（v0.8.4 实测 ink 32 vs 27），补齐。
            let mut x = pp(16.0) + 4.0 * s / total;
            if settings {
                if over(back_r) { p.rect(back_r, pal.press()); }
                p.text(f_prop(12.0 * s), (back_r.x + back_r.w / 2.0 - back_tw / 2.0, cy + off12), "←", pal.text2());
                x = back_r.x + back_r.w + pp(8.0); // 生产 brand_wrap pack padx=(8,0)
            }
            p.text(f_bold(15.0 * s), (x, cy + off15b), "WBOX", pal.on());
            // +3 物理 px：cpui 的 WBOX advance 比 Tk 窄 3px（实测锁 ink 137 vs 140）
            x += wbox_w + pp(8.0) + dpx(3.0);
            let badge = pp(15.0);
            icons::glyph(p, Rect::new(x, cy - badge / 2.0, badge, badge),
                "admin", badge, if env_admin { pal.on() } else { pal.text3() });
            x += badge + pp(8.0);
            {
                // C33：去掉硬 1px 四边描边，改柔和圆角浅底胶囊，文字用 text2 提升协调度
                let label = "测试版";
                let fs = 11.0 * s;
                let tw = chip_tw;
                let chip = Rect::new(x, cy - q(18.0 * s) / 2.0, tw + 12.0 * s, q(18.0 * s));
                p.rounded(chip, 4.0 * s, pal.fill());
                p.text(f_prop(fs), (chip.x + chip.w / 2.0 - tw / 2.0, chip.y + chip.h / 2.0 + off11), label, pal.text2());
                x += chip.w + pp(8.0);
            }
            if settings {
                p.text(f_prop(12.5 * s), (x, cy + off12), page_crumb, pal.text2());
            }

            // C34：标题栏按钮风格统一——「设置」「＋」「－」「□」「×」常态均通透无灰底，仅悬停显柔和底
            if !settings && over(set_r) {
                p.rounded(set_r, 4.0 * s, pal.fill());
            }
            if !settings {
                if over(plus_r) {
                    p.rounded(plus_r, 4.0 * s, pal.fill());
                }
                let pg = pp(15.0);
                icons::glyph(p, Rect::new(plus_r.x + (plus_w - pg) / 2.0, cy - pg / 2.0, pg, pg),
                    "plus", pg, pal.text2());
            }
            let gw = pp(12.0);
            for (r, kind) in [(min_r, "min"), (max_r, "max"), (close_r, "close")] {
                if over(r) {
                    p.rect(r, pal.press());
                }
                icons::glyph(p, Rect::new(r.x + (ctrl_w - gw) / 2.0, cy - gw / 2.0, gw, gw),
                    kind, gw, pal.text3());
            }
            // 「设置」文字（列表页导航按钮）
            if !settings {
                p.text(f_prop(12.5 * s), (set_r.x + pp(9.0) - dpx(2.0), cy + off12), set_label, pal.text2());
            }
        });

        // R9/B7：记录实际画布宽度，最大化时首帧即对齐到真实窗宽
        let got_w = resp.rect().w;
        if got_w > 100.0 && (got_w - self.actual_win_w).abs() > 0.5 {
            self.actual_win_w = got_w;
            if maximized {
                ui.request_repaint();
            }
        }
        // 交互：拖动区 = 标题栏按钮之外的空白（C31：设置页纳入返回键 back_r，防止点「←」触发系统拖拽循环）
        let in_btn = |x: f32, y: f32| {
            let hit = |r: Rect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
            [min_r, max_r, close_r].iter().any(|&r| hit(r))
                || (!settings && (hit(plus_r) || hit(set_r)))
                || (settings && hit(back_r))
        };
        let ptr_now = ui.pointer();
        if let Some((x, y)) = ptr_now {
            if resp.pressed() && !in_btn(x, y) {
                ui.drag_window();
            }
            if resp.double_clicked() && !in_btn(x, y) {
                maximized = !maximized;
                ui.set_window_maximized(maximized);
                if !maximized {
                    self.actual_win_w = WIN_W * s;
                }
                ui.request_repaint();
            }
        }
        if let Some((x, y)) = ui.pointer() {
            if resp.clicked() {
            let hit = |r: Rect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
            if hit(min_r) {
                ui.minimize_window();
            } else if hit(max_r) {
                maximized = !maximized;
                ui.set_window_maximized(maximized);
                if !maximized {
                    self.actual_win_w = WIN_W * s;
                }
                ui.request_repaint();
            } else if hit(close_r) {
                // R9/B1：CPUI 0.2.0 的 ui.close_window() 绕过 close_requested() 直接销毁窗口，
                // 必须与 WM_CLOSE 走同一套 close_action(&self.cfg) 判定（start_in_tray=true 时隐藏到托盘）
                self.cfg.refresh();
                match close_action(&self.cfg) {
                    CloseAction::HideToTray => {
                        self.hide_next = true;
                        if let Some(w) = WAKER.get() {
                            w.wake();
                        }
                    }
                    CloseAction::Exit => ui.close_window(),
                }
            } else if let Some(sub) = sub_opt.filter(|_| hit(back_r)) {
                self.page = sub.back_page();
                self.expanded = None;
                self.confirm_skin_uninstall = None;
            } else if !settings && hit(set_r) {
                self.page = Page::Settings(SettingsSub::Home);
            } else if !settings && hit(plus_r) {
                // ＋：生产是安装插件——v0.8.0 对齐：原生文件对话框选 zip，
                // 拷入 plugins/ 并解压验证，坏包当场报错；守护空闲时按热重载标记生效
                self.choose_install_plugin();
            }
            }
        }
        // C16：标题栏按钮 ToolTip（插件列表 / 设置页两类）
        if let Some((x, y)) = ptr {
            let hit = |r: Rect| x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h;
            let tip = title_tooltip_text(
                sub_opt.filter(|_| hit(back_r)).map(|sub| sub.back_tip()),
                !settings && hit(plus_r),
                !settings && hit(set_r),
                hit(close_r),
                hit(max_r),
                hit(min_r),
                maximized,
            );
            if let Some(tip) = tip {
                ui.tooltip(&resp, tip);
            }
        }
        self.maximized = maximized;
    }

}

#[cfg(test)]
mod tests {
    use super::title_tooltip_text;

    #[test]
    fn title_tooltip_maps_each_button_and_page_state() {
        assert_eq!(title_tooltip_text(None, true, false, false, false, false, false).as_deref(), Some("安装插件…"));
        assert_eq!(title_tooltip_text(None, false, true, false, false, false, false).as_deref(), Some("打开设置"));
        assert_eq!(title_tooltip_text(None, false, false, true, false, false, false).as_deref(), Some("关闭"));
        assert_eq!(title_tooltip_text(None, false, false, false, true, false, false).as_deref(), Some("最大化"));
        assert_eq!(title_tooltip_text(None, false, false, false, true, false, true).as_deref(), Some("还原"));
        assert_eq!(title_tooltip_text(None, false, false, false, false, true, false).as_deref(), Some("最小化"));
        assert_eq!(title_tooltip_text(None, false, false, false, false, false, false), None);
        assert_eq!(
            title_tooltip_text(Some("返回设置"), true, true, true, true, true, true).as_deref(),
            Some("返回设置"),
            "返回键优先级最高"
        );
    }
}
