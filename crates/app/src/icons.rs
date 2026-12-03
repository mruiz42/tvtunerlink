//! Control glyphs painted with egui. No icon font and no emoji: each one is a few
//! shapes, and the words stay as hover text.

use eframe::egui::{
    self, Color32, CornerRadius, Pos2, Rect, Sense, Shape, Stroke, StrokeKind, Vec2, pos2, vec2,
};

/// Hit target for a control. Larger than the old text buttons.
pub const HIT: f32 = 36.0;

/// Which glyph to paint.
#[derive(Clone, Copy)]
pub enum Icon {
    Stop,
    Pause,
    Play,
    Back10,
    Forward10,
    Live,
    /// A circle. `on` fills the center with the record dot.
    Record {
        on: bool,
    },
    ChannelDown,
    ChannelUp,
    Back,
    Speaker,
    Mute,
    Fullscreen,
    ExitFullscreen,
    Settings,
    Guide,
    ChevronUp,
    ChevronDown,
}

/// A 36×36 button. `enabled` false still shows the glyph, dimmed, and ignores clicks.
pub fn button(
    ui: &mut egui::Ui,
    enabled: bool,
    tip: &str,
    icon: Icon,
    color: Option<Color32>,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(HIT, HIT),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    if enabled && response.hovered() {
        ui.painter().rect_filled(
            rect,
            CornerRadius::same(6),
            ui.visuals().widgets.hovered.bg_fill,
        );
    }
    let paint = match color {
        Some(c) if enabled => c,
        _ if enabled => ui.visuals().text_color(),
        _ => ui.visuals().weak_text_color(),
    };
    paint_icon(ui.painter(), rect, paint, icon);
    response.on_hover_text(tip)
}

pub fn paint_icon(painter: &egui::Painter, rect: Rect, color: Color32, icon: Icon) {
    let r = rect.shrink(9.0);
    match icon {
        Icon::Stop => {
            painter.rect_filled(r.shrink(2.0), CornerRadius::same(1), color);
        }
        Icon::Pause => bars(painter, r, color, 2),
        Icon::Play => triangle(painter, r, color, true),
        Icon::Back10 => {
            bar_x(painter, r.left(), r, color);
            triangle(
                painter,
                r.shrink2(vec2(4.0, 0.0)).translate(vec2(2.0, 0.0)),
                color,
                false,
            );
        }
        Icon::Forward10 => {
            bar_x(painter, r.right() - 2.2, r, color);
            triangle(
                painter,
                r.shrink2(vec2(4.0, 0.0)).translate(vec2(-2.0, 0.0)),
                color,
                true,
            );
        }
        Icon::Live => {
            let c = r.center();
            let radius = r.height() * 0.38;
            painter.circle_stroke(c, radius, Stroke::new(1.7, color));
            painter.circle_filled(c, radius * 0.38, color);
        }
        Icon::Record { on } => {
            let c = r.center();
            let radius = r.height() * 0.40;
            painter.circle_stroke(c, radius, Stroke::new(1.7, color));
            if on {
                painter.circle_filled(c, radius * 0.45, Color32::from_rgb(220, 48, 48));
            }
        }
        Icon::ChannelDown => chevron(painter, r, color, true),
        Icon::ChannelUp => chevron(painter, r, color, false),
        Icon::Back => arrow_left(painter, r, color),
        Icon::Speaker => speaker(painter, r, color, false),
        Icon::Mute => speaker(painter, r, color, true),
        Icon::Fullscreen => corners(painter, r, color, false),
        Icon::ExitFullscreen => corners(painter, r, color, true),
        Icon::Settings => gear(painter, r, color),
        Icon::Guide => grid(painter, r, color),
        Icon::ChevronUp => chevron(painter, r.shrink(1.0), color, false),
        Icon::ChevronDown => chevron(painter, r.shrink(1.0), color, true),
    }
}

fn bars(painter: &egui::Painter, r: Rect, color: Color32, n: i32) {
    let gap = 3.0;
    let w = (r.width() - gap * (n - 1) as f32) / n as f32;
    for i in 0..n {
        let x = r.left() + i as f32 * (w + gap);
        painter.rect_filled(
            Rect::from_min_max(pos2(x, r.top()), pos2(x + w, r.bottom())),
            CornerRadius::same(1),
            color,
        );
    }
}

fn bar_x(painter: &egui::Painter, x: f32, r: Rect, color: Color32) {
    painter.rect_filled(
        Rect::from_min_max(pos2(x, r.top() + 1.0), pos2(x + 2.2, r.bottom() - 1.0)),
        CornerRadius::ZERO,
        color,
    );
}

fn triangle(painter: &egui::Painter, r: Rect, color: Color32, right: bool) {
    let (tip, a, b) = if right {
        (pos2(r.right(), r.center().y), r.left_top(), r.left_bottom())
    } else {
        (
            pos2(r.left(), r.center().y),
            r.right_top(),
            r.right_bottom(),
        )
    };
    painter.add(Shape::convex_polygon(vec![tip, a, b], color, Stroke::NONE));
}

fn chevron(painter: &egui::Painter, r: Rect, color: Color32, down: bool) {
    let y0 = if down {
        r.top() + 2.0
    } else {
        r.bottom() - 2.0
    };
    let y1 = if down {
        r.bottom() - 3.0
    } else {
        r.top() + 3.0
    };
    let stroke = Stroke::new(1.8, color);
    let mid = r.center().x;
    painter.line_segment([pos2(r.left() + 1.0, y0), pos2(mid, y1)], stroke);
    painter.line_segment([pos2(r.right() - 1.0, y0), pos2(mid, y1)], stroke);
}

fn arrow_left(painter: &egui::Painter, r: Rect, color: Color32) {
    let stroke = Stroke::new(1.8, color);
    let y = r.center().y;
    painter.line_segment([pos2(r.right(), y), pos2(r.left() + 2.0, y)], stroke);
    painter.line_segment(
        [pos2(r.left() + 2.0, y), pos2(r.left() + 7.0, r.top() + 1.0)],
        stroke,
    );
    painter.line_segment(
        [
            pos2(r.left() + 2.0, y),
            pos2(r.left() + 7.0, r.bottom() - 1.0),
        ],
        stroke,
    );
}

fn speaker(painter: &egui::Painter, r: Rect, color: Color32, slash: bool) {
    let body = Rect::from_min_max(
        pos2(r.left(), r.center().y - r.height() * 0.18),
        pos2(
            r.left() + r.width() * 0.28,
            r.center().y + r.height() * 0.18,
        ),
    );
    painter.rect_filled(body, CornerRadius::ZERO, color);
    painter.add(Shape::convex_polygon(
        vec![
            pos2(body.right(), body.top()),
            pos2(r.left() + r.width() * 0.62, r.top()),
            pos2(r.left() + r.width() * 0.62, r.bottom()),
            pos2(body.right(), body.bottom()),
        ],
        color,
        Stroke::NONE,
    ));
    if slash {
        painter.line_segment(
            [r.right_top(), r.left_bottom() + Vec2::new(2.0, 0.0)],
            Stroke::new(1.7, color),
        );
    }
}

fn corners(painter: &egui::Painter, r: Rect, color: Color32, inward: bool) {
    let stroke = Stroke::new(1.7, color);
    let arm = r.width() * 0.32;
    let rect = if inward { r.shrink(1.5) } else { r };
    let pts: [Pos2; 4] = [
        rect.left_top(),
        rect.right_top(),
        rect.left_bottom(),
        rect.right_bottom(),
    ];
    for (i, p) in pts.into_iter().enumerate() {
        let sx: f32 = if i % 2 == 0 { 1.0 } else { -1.0 };
        let sy: f32 = if i < 2 { 1.0 } else { -1.0 };
        let dir = if inward { -1.0 } else { 1.0 };
        painter.line_segment([p, p + vec2(sx * dir * arm, 0.0)], stroke);
        painter.line_segment([p, p + vec2(0.0, sy * dir * arm)], stroke);
    }
}

fn gear(painter: &egui::Painter, r: Rect, color: Color32) {
    let c = r.center();
    let radius = r.height() * 0.5;
    let stroke = Stroke::new(1.6, color);
    painter.circle_stroke(c, radius * 0.38, stroke);
    for i in 0..8 {
        let a = i as f32 * std::f32::consts::TAU / 8.0;
        let d = vec2(a.cos(), a.sin());
        painter.line_segment([c + d * radius * 0.52, c + d * radius * 0.92], stroke);
    }
}

fn grid(painter: &egui::Painter, r: Rect, color: Color32) {
    let gap = 2.0;
    let w = (r.width() - gap) / 2.0;
    let h = (r.height() - gap) / 2.0;
    let stroke = Stroke::new(1.4, color);
    for iy in 0..2 {
        for ix in 0..2 {
            let min = pos2(
                r.left() + ix as f32 * (w + gap),
                r.top() + iy as f32 * (h + gap),
            );
            painter.rect_stroke(
                Rect::from_min_size(min, vec2(w, h)),
                CornerRadius::same(1),
                stroke,
                StrokeKind::Inside,
            );
        }
    }
}
