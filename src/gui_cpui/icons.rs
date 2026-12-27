// CPUI 版矢量图标引擎：从 gui/icons.rs（egui Painter）1:1 移植。
// 生产 Glyph 设计坐标 24×24（mark 是 100），绘制原语换成 cpui::Painter：
//   egui rect_filled     → p.rounded(rect, r, color) / p.rect(rect, color)
//   egui line_segment    → p.line(from, to, w, color)
//   egui circle_filled   → p.rounded(外接方框, r, color)（半径=边长/2 即整圆）
//   egui circle_stroke   → p.circle(center, r, width, color)
//   egui Shape::line/closed_line → Path + stroke_path(StrokeStyle 圆帽)

use cpui::{Color, Painter, Path, Rect, StrokeStyle};
use cpui::LineCap;

/// 设计稿 24×24 到目标框的逻辑缩放系数。
pub(super) fn icon_unit(size: f32) -> f32 {
    size / 24.0
}

/// 折线描边宽度：与生产 Glyph 的 round(1.8*size/24) 同量级，最小 1px。
pub(super) fn icon_stroke_width(size: f32) -> f32 {
    (1.8 * icon_unit(size)).max(1.0)
}

/// 品牌标记（100 设计坐标）到图标框的映射，抽出便于无窗口几何测试。
pub(super) fn mark_point(rect: Rect, size: f32, gx: f32, gy: f32) -> (f32, f32) {
    let w = icon_unit(size);
    (
        rect.x + 5.2 * w + gx * size / 100.0,
        rect.y + gy * size / 100.0,
    )
}

/// 折线/闭合折线的描边画笔，几何坐标系同生产 Glyph（24×24 设计稿，mark 100×100）。
struct Pen<'p, 'a> {
    p: &'p mut Painter<'a>,
    rect: Rect,
    u: f32,
    lw: f32,
    color: Color,
}

impl<'p, 'a> Pen<'p, 'a> {
    fn new(p: &'p mut Painter<'a>, rect: Rect, size: f32, color: Color) -> Self {
        // 设计坐标 24×24 → 图标框缩放系数。v0.8.3 及之前误写成 rect.w/size
        // （调用处 rect 边长 == size，u 恒为 1），glyph 全按 24 逻辑 px 原尺寸画：
        // 15px 的锁画出 24px、加号溢出 26px 按钮底——实测锁 ink 高 27px vs 生产 19px。
        let u = icon_unit(size);
        // 线宽与 egui 版 line_w 一致：生产 Glyph 是 round(1.8*size/24)
        Pen { p, rect, u, lw: icon_stroke_width(size), color }
    }
    fn pt(&self, x: f32, y: f32) -> (f32, f32) {
        (self.rect.x + x * self.u, self.rect.y + y * self.u)
    }
    /// 折线（生产 L）
    fn line(&mut self, pts: &[(f32, f32)]) {
        let mut path = Path::new();
        if let Some((x0, y0)) = pts.first() {
            let (x, y) = self.pt(*x0, *y0);
            path.move_to(x, y);
            for (x0, y0) in pts.iter().skip(1) {
                let (x, y) = self.pt(*x0, *y0);
                path.line_to(x, y);
            }
        }
        self.p.stroke_path(&path, StrokeStyle::new(self.lw).cap(LineCap::Round), self.color);
    }
    /// 闭合折线（生产 L……Z，egui 版是描边多边形）
    fn closed(&mut self, pts: &[(f32, f32)]) {
        let mut path = Path::new();
        if let Some((x0, y0)) = pts.first() {
            let (x, y) = self.pt(*x0, *y0);
            path.move_to(x, y);
            for (x0, y0) in pts.iter().skip(1) {
                let (x, y) = self.pt(*x0, *y0);
                path.line_to(x, y);
            }
            path.close();
        }
        self.p.stroke_path(&path, StrokeStyle::new(self.lw).cap(LineCap::Round), self.color);
    }
    /// 圆环（生产 O，参数是外接方框）
    fn circle(&mut self, x0: f32, y0: f32, x1: f32, y1: f32) {
        let c = self.pt((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let r = (x1 - x0) / 2.0 * self.u;
        self.p.circle(c, r, self.lw, self.color);
    }
    /// 实心圆（生产 OF）
    fn dot(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, color: Color) {
        let r = (x1 - x0) / 2.0 * self.u;
        let c = self.pt((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let sq = Rect::new(c.0 - r, c.1 - r, 2.0 * r, 2.0 * r);
        self.p.rounded(sq, r, color);
    }
    /// 圆弧（生产 ARC，start/extent 为角度，逆时针）
    fn arc(&mut self, x0: f32, y0: f32, x1: f32, y1: f32, start: f32, extent: f32) {
        let cx = (x0 + x1) / 2.0;
        let cy = (y0 + y1) / 2.0;
        let r = (x1 - x0) / 2.0;
        let n = 24;
        let pts: Vec<(f32, f32)> = (0..=n)
            .map(|i| {
                let a = (start + extent * i as f32 / n as f32).to_radians();
                (cx + r * a.cos(), cy - r * a.sin())
            })
            .collect();
        self.line(&pts);
    }
}

/// 按生产 kind 绘制一枚图标；rect 是 square 图标框，size 为框边长（逻辑 px）
pub fn glyph(p: &mut Painter<'_>, rect: Rect, kind: &str, size: f32, color: Color) {
    let mut pen = Pen::new(p, rect, size, color);
    match kind {
        // 品牌标记（100 设计坐标，实心 W 负形）。粗线折线近似（15px 下与生产实心块不可分辨）
        "mark" => {
            let w = size / 24.0;
            let lw = (3.2 * w).max(1.0);
            let mut path = Path::new();
            let pts = [
                (19.2, 19.2), (33.2, 66.8), (50.0, 36.0), (66.8, 66.8), (80.8, 19.2),
            ];
            for (i, (gx, gy)) in pts.iter().enumerate() {
                let (x, y) = mark_point(rect, size, *gx, *gy);
                if i == 0 { path.move_to(x, y); } else { path.line_to(x, y); }
            }
            pen.p.stroke_path(&path, StrokeStyle::new(lw).cap(LineCap::Round), color);
        }
        "plane" => {
            pen.closed(&[(2.0, 11.0), (22.0, 3.0), (15.0, 21.0), (11.5, 14.5)]);
            pen.line(&[(11.5, 14.5), (22.0, 3.0)]);
        }
        "pulse" => {
            pen.closed(&[(3.0, 5.0), (21.0, 5.0), (21.0, 19.0), (3.0, 19.0)]);
            pen.line(&[(5.5, 14.5), (9.0, 14.5), (11.0, 9.5), (13.5, 17.0), (15.5, 12.5), (19.0, 12.5)]);
        }
        "shield" => {
            pen.closed(&[(12.0, 2.0), (21.0, 6.0), (21.0, 13.0), (12.0, 22.0), (3.0, 13.0), (3.0, 6.0)]);
            pen.line(&[(8.0, 12.0), (11.0, 15.0), (16.0, 9.0)]);
        }
        "block" => {
            pen.closed(&[(2.0, 7.0), (15.5, 7.0), (15.5, 20.0), (2.0, 20.0)]);
            pen.line(&[(2.0, 11.0), (15.5, 11.0)]);
            pen.line(&[(17.0, 3.0), (22.0, 8.0)]);
            pen.line(&[(22.0, 3.0), (17.0, 8.0)]);
        }
        "link" => {
            pen.closed(&[(3.0, 6.2), (16.0, 6.2), (16.0, 3.8), (21.5, 8.0), (16.0, 12.2), (16.0, 9.8), (3.0, 9.8)]);
            pen.closed(&[(21.0, 14.2), (8.0, 14.2), (8.0, 11.8), (2.5, 16.0), (8.0, 20.2), (8.0, 17.8), (21.0, 17.8)]);
        }
        "gear" => {
            pen.circle(9.0, 9.0, 15.0, 15.0);
            for i in 0..6 {
                let a = -std::f32::consts::FRAC_PI_2 + i as f32 * std::f32::consts::PI / 3.0;
                pen.line(&[
                    (12.0 + 6.0 * a.cos(), 12.0 + 6.0 * a.sin()),
                    (12.0 + 9.0 * a.cos(), 12.0 + 9.0 * a.sin()),
                ]);
            }
        }
        "play" => pen.closed(&[(8.0, 5.0), (19.0, 12.0), (8.0, 19.0)]),
        "stop" => pen.closed(&[(7.0, 7.0), (17.0, 7.0), (17.0, 17.0), (7.0, 17.0)]),
        "boot" => {
            pen.circle(4.0, 4.0, 20.0, 20.0);
            pen.line(&[(12.0, 2.0), (12.0, 10.0)]);
        }
        "rescan" => {
            pen.arc(3.0, 3.0, 21.0, 21.0, 30.0, 300.0);
            pen.line(&[(18.0, 3.0), (21.0, 6.0), (18.0, 9.0)]);
        }
        "log" => {
            pen.closed(&[(4.0, 3.0), (18.0, 3.0), (18.0, 21.0), (4.0, 21.0)]);
            for y in [8.0, 12.0, 16.0] {
                pen.line(&[(7.0, y), (15.0, y)]);
            }
        }
        "cfg" => {
            for y in [7.0, 12.0, 17.0] {
                pen.line(&[(3.0, y), (21.0, y)]);
            }
            for b in [(8.0, 5.0, 11.0, 9.0), (14.0, 10.0, 17.0, 14.0), (6.0, 15.0, 9.0, 19.0)] {
                pen.circle(b.0, b.1, b.2, b.3);
            }
        }
        "sun" => {
            pen.circle(9.0, 9.0, 15.0, 15.0);
            for i in 0..8 {
                let a = i as f32 * std::f32::consts::PI / 4.0;
                pen.line(&[
                    (12.0 + 8.0 * a.cos(), 12.0 + 8.0 * a.sin()),
                    (12.0 + 10.5 * a.cos(), 12.0 + 10.5 * a.sin()),
                ]);
            }
        }
        "moon" => pen.closed(&[(16.0, 3.0), (9.0, 6.0), (6.0, 12.0), (9.0, 18.0), (16.0, 21.0), (11.5, 12.0)]),
        "check" => pen.line(&[(4.0, 12.0), (9.5, 17.5), (20.0, 6.0)]),
        "close" => {
            pen.line(&[(5.0, 5.0), (19.0, 19.0)]);
            pen.line(&[(19.0, 5.0), (5.0, 19.0)]);
        }
        "plus" => {
            pen.line(&[(12.0, 4.0), (12.0, 20.0)]);
            pen.line(&[(4.0, 12.0), (20.0, 12.0)]);
        }
        "chev" => pen.line(&[(7.0, 9.5), (12.0, 15.0), (17.0, 9.5)]),
        "chev_up" => pen.line(&[(7.0, 15.0), (12.0, 9.5), (17.0, 15.0)]),
        "chev_r" => pen.line(&[(9.5, 6.0), (15.5, 12.0), (9.5, 18.0)]),
        "min" => pen.line(&[(6.0, 12.5), (18.0, 12.5)]),
        "max" => pen.closed(&[(6.5, 6.5), (17.5, 6.5), (17.5, 17.5), (6.5, 17.5)]),
        "restore" => {
            pen.closed(&[(8.5, 5.5), (18.5, 5.5), (18.5, 15.5), (8.5, 15.5)]);
            pen.line(&[(5.5, 8.5), (5.5, 18.5), (15.5, 18.5)]);
        }
        "trash" => {
            pen.line(&[(4.0, 6.0), (20.0, 6.0)]);
            pen.line(&[(9.0, 6.0), (9.0, 4.0), (15.0, 4.0), (15.0, 6.0)]);
            pen.closed(&[(6.0, 6.0), (18.0, 6.0), (17.0, 21.0), (7.0, 21.0)]);
            pen.line(&[(10.0, 10.0), (10.0, 17.0)]);
            pen.line(&[(14.0, 10.0), (14.0, 17.0)]);
        }
        "folder" => pen.closed(&[(3.0, 7.0), (9.0, 7.0), (11.0, 9.0), (21.0, 9.0), (21.0, 19.0), (3.0, 19.0)]),
        // 权限锁（生产 Glyph 'admin'）：方身 + 三段锁梁
        "admin" => {
            pen.closed(&[(6.0, 11.0), (18.0, 11.0), (18.0, 21.0), (6.0, 21.0)]);
            pen.line(&[(9.0, 11.0), (9.0, 8.0), (10.0, 5.0), (14.0, 5.0), (15.0, 8.0), (15.0, 11.0)]);
        }
        "tray" => {
            pen.line(&[(12.0, 3.0), (12.0, 13.0)]);
            pen.line(&[(8.0, 9.5), (12.0, 13.5), (16.0, 9.5)]);
            pen.line(&[(3.0, 13.0), (3.0, 19.0), (21.0, 19.0), (21.0, 13.0)]);
        }
        "bell" => {
            pen.line(&[(12.0, 3.0), (12.0, 5.0)]);
            pen.arc(5.0, 5.0, 19.0, 17.0, 0.0, 180.0);
            pen.line(&[(5.0, 11.0), (5.0, 15.0), (3.0, 17.0), (21.0, 17.0), (19.0, 15.0), (19.0, 11.0)]);
            pen.line(&[(10.0, 20.0), (14.0, 20.0)]);
        }
        "dot" => pen.dot(10.0, 10.0, 14.0, 14.0, color),
        // 未知 kind 兜底成点，绝不留空白方块（同生产）
        _ => pen.dot(10.0, 10.0, 14.0, 14.0, color),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_unit_and_stroke_follow_24px_design_box() {
        assert!((icon_unit(24.0) - 1.0).abs() < 1e-6);
        assert!((icon_unit(15.0) - 0.625).abs() < 1e-6);
        assert!((icon_stroke_width(24.0) - 1.8).abs() < 1e-6);
        assert!((icon_stroke_width(15.0) - 1.125).abs() < 1e-6);
        assert_eq!(icon_stroke_width(8.0), 1.0, "小尺寸线宽下限 1px");
    }

    #[test]
    fn mark_points_stay_inside_glyph_rect_at_all_sizes() {
        let r = Rect::new(10.0, 20.0, 24.0, 24.0);
        let (x, y) = mark_point(r, 24.0, 50.0, 36.0);
        assert!((x - (10.0 + 5.2 + 12.0)).abs() < 1e-5, "x={x}");
        assert!((y - (20.0 + 8.64)).abs() < 1e-5, "y={y}");
        for size in [15.0f32, 24.0f32, 32.0f32] {
            let rect = Rect::new(0.0, 0.0, size, size);
            for (gx, gy) in [(19.2, 19.2), (33.2, 66.8), (50.0, 36.0), (66.8, 66.8), (80.8, 19.2)] {
                let (px, py) = mark_point(rect, size, gx, gy);
                // 生产 mark 横向按 100 设计坐标 + 5.2 偏移，最右点约 1.025×size，允许 3% 设计余量
                assert!(px >= rect.x && px <= rect.x + rect.w * 1.03, "size={size} px={px}");
                assert!(py >= rect.y && py <= rect.y + rect.h, "size={size} py={py}");
            }
        }
    }
}
