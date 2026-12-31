use super::*;

pub(super) fn font_snap_total() -> f32 {
    let bits = FONT_SNAP.load(std::sync::atomic::Ordering::Relaxed);
    if bits == 0 { 1.0 } else { f32::from_bits(bits) }
}

pub(super) fn snapped_px(px: f32) -> f32 {
    let total = font_snap_total();
    if total <= 1.0 { return px; }
    (px * total).round() / total
}

pub(super) fn scale(ui_size: &str) -> f32 {
    match ui_size { "small" => 1.0, "large" => 1.3, _ => 1.15 }
}

pub(super) fn q(v: f32) -> f32 { v.round().max(1.0) }

pub(super) fn row_h(s: f32, base: f32) -> f32 { q(base * s) }

// ---------- 颜色/字体换算 ----------

/// Color32（skin.rs）→ cpui Color
pub(super) fn c32(c: crate::skin::Color32) -> Color {
    Color { r: c.r() as f32 / 255.0, g: c.g() as f32 / 255.0, b: c.b() as f32 / 255.0, a: c.a() as f32 / 255.0 }
}

pub(super) fn f_prop(px: f32) -> Font { Font::ui(snapped_px(px)) }
pub(super) fn f_bold(px: f32) -> Font { Font::ui(snapped_px(px)).bold() }

pub(super) fn msyh_font_set() -> FontSet {
    let mut set = FontSet::default();
    // P1/C36：直接加载系统雅黑（Microsoft YaHei UI / Microsoft YaHei / C:\Windows\Fonts\msyh.ttc），
    // 不再随包分发 assets\msyh*.ttf（节省 6.60 MB）。
    let cand = vec![
        FontSpec::Name("Microsoft YaHei UI".into()),
        FontSpec::Name("Microsoft YaHei".into()),
        FontSpec::Path(PathBuf::from(r"C:\Windows\Fonts\msyh.ttc")),
        FontSpec::Path(PathBuf::from(r"C:\Windows\Fonts\Deng.ttf")),
        FontSpec::Path(PathBuf::from(r"C:\Windows\Fonts\simhei.ttf")),
    ];
    // FontSet 打不开的候选会静默跳过（文档语义），全按优先级排
    set.ui = cand;
    set.cjk_language = Some("zh-CN".into());
    set
}

pub(super) fn truncate_with_ellipsis<F: FnMut(&str) -> f32>(text: &str, max_w: f32, mut measure: F) -> String {
    if max_w <= 0.0 || measure(text) <= max_w {
        return text.to_string();
    }
    let ell = "…";
    if measure(ell) > max_w {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let mut cand: String = chars[..mid].iter().collect();
        cand.push_str(ell);
        if measure(&cand) <= max_w {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push_str(ell);
    out
}

pub(super) fn text_top_off(ui: &Ui<'_>, f: Font) -> f32 {
    // cpui 上层 Painter::text 的 at 是文字「左上角」（注意：底层 Frame::text 才是基线语义）。
    // 文字块高 = ascent + descent（cpui 的 descent 已取正，向下延伸），
    // 垂直居中 → top = 中心 - (ascent + descent) / 2。
    let m = ui.font_system().metrics(f);
    -(m.ascent + m.descent) / 2.0
}

/// Palette 的 Color32 → Color 换算薄封装
pub(super) struct Pal<'a>(pub(super) &'a Palette);

impl Pal<'_> {
    pub(super) fn bg(&self) -> Color { c32(self.0.bg) }
    pub(super) fn title_bg(&self) -> Color { c32(self.0.title_bg) }
    pub(super) fn row_bg(&self) -> Color { c32(self.0.row_bg) }
    pub(super) fn fill(&self) -> Color { c32(self.0.fill) }
    pub(super) fn press(&self) -> Color { c32(self.0.press) }
    pub(super) fn text(&self) -> Color { c32(self.0.text) }
    pub(super) fn text2(&self) -> Color { c32(self.0.text2) }
    pub(super) fn text3(&self) -> Color { c32(self.0.text3) }
    pub(super) fn text4(&self) -> Color { c32(self.0.text4) }
    pub(super) fn hair(&self) -> Color { c32(self.0.hair) }
    pub(super) fn hair_strong(&self) -> Color { c32(self.0.hair_strong) }
    pub(super) fn inset(&self) -> Color { c32(self.0.inset) }
    pub(super) fn switch_off(&self) -> Color { c32(self.0.switch_off) }
    pub(super) fn knob(&self) -> Color { c32(self.0.knob) }
    pub(super) fn on(&self) -> Color { c32(self.0.on) }
    pub(super) fn on_knob(&self) -> Color { c32(self.0.on_knob) }
    pub(super) fn danger(&self) -> Color { c32(self.0.danger) }
}

/// 开关（生产 draw_switch）：36×18 轨道 + 方角滑块
pub(super) fn draw_switch(p: &mut cpui::Painter<'_>, pal: &Pal<'_>, r: Rect, on: bool, s: f32) {
    p.rect(r, if on { pal.on() } else { pal.switch_off() });
    let pad = 2.0 * s;
    let knob = r.h - 2.0 * pad;
    let x = if on { r.x + r.w - pad - knob } else { r.x + pad };
    p.rect(Rect::new(x, r.y + pad, knob, knob), if on { pal.on_knob() } else { pal.knob() });
}

pub(super) fn rect_hit(r: Rect, x: f32, y: f32) -> bool {
    x >= r.x && x < r.x + r.w && y >= r.y && y < r.y + r.h
}

pub(super) fn stroke_1px(p: &mut cpui::Painter<'_>, r: Rect, col: Color) {
    p.rect(Rect::new(r.x, r.y, r.w, 1.0), col);
    p.rect(Rect::new(r.x, r.y + r.h - 1.0, r.w, 1.0), col);
    p.rect(Rect::new(r.x, r.y + 1.0, 1.0, r.h - 2.0), col);
    p.rect(Rect::new(r.x + r.w - 1.0, r.y + 1.0, 1.0, r.h - 2.0), col);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scale_and_pixel_rounding_rules_are_stable() {
        assert_eq!(scale("small"), 1.0);
        assert_eq!(scale("large"), 1.3);
        assert_eq!(scale("unknown"), 1.15, "未知档位必须回落默认中号");
        assert_eq!(q(0.2), 1.0, "像素取整下限为 1px");
        assert_eq!(q(10.6), 11.0);
        assert_eq!(row_h(1.0, 34.0), 34.0);
        assert_eq!(row_h(1.3, 34.0), 44.0, "44.2 必须四舍五入为 44");
    }

    #[test]
    fn truncate_with_ellipsis_handles_cjk_ascii_and_tiny_widths() {
        let measure = |s: &str| s.chars().map(|c| if c.is_ascii() { 1.0 } else { 2.0 }).sum::<f32>();
        assert_eq!(truncate_with_ellipsis("abc", 10.0, measure), "abc");
        assert_eq!(truncate_with_ellipsis("abc", 0.0, measure), "abc");
        // 省略号 '…' 在该测量器里按非 ASCII 计 2px：4px = "ab…"，5px 只能容 "中…"
        assert_eq!(truncate_with_ellipsis("abcdef", 4.0, measure), "ab…");
        assert_eq!(truncate_with_ellipsis("中文测试", 5.0, measure), "中…");
        assert_eq!(
            truncate_with_ellipsis("abc", 0.5, |_| 1.0),
            "",
            "省略号本身放不下时返回空串，避免溢出"
        );
    }

    #[test]
    fn color32_to_cpui_color_converts_all_channels() {
        let c = c32(crate::skin::Color32::from_rgb(255, 0, 128));
        assert!((c.r - 1.0).abs() < 1e-6);
        assert!((c.g - 0.0).abs() < 1e-6);
        assert!((c.b - 128.0 / 255.0).abs() < 1e-6);
        assert!((c.a - 1.0).abs() < 1e-6);
    }
}
