//! Control glyphs painted with egui. No icon font and no emoji: each one is a few
//! shapes, and the words stay as hover text.

use eframe::egui::{
    self, Color32, CornerRadius, Pos2, Rect, Sense, Shape, Stroke, Vec2, pos2, vec2,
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
    /// The red record dot. `on` adds a ring around it while a capture runs.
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
    /// A few rows of program blocks.
    Guide,
    /// A cassette: two reels in a box.
    Recordings,
}

/// The record dot's color, on the control and on a channel row.
pub const REC: Color32 = Color32::from_rgb(220, 48, 48);

/// A 36×36 button. `enabled` false still shows the glyph, dimmed, and ignores clicks.
pub fn button(
    ui: &mut egui::Ui,
    enabled: bool,
    tip: &str,
    icon: Icon,
    color: Option<Color32>,
) -> egui::Response {
    button_sized(ui, HIT, enabled, tip, icon, color)
}

/// Same as [`button`], at a chosen square size. The top-bar gear is smaller than the bar.
pub fn button_sized(
    ui: &mut egui::Ui,
    size: f32,
    enabled: bool,
    tip: &str,
    icon: Icon,
    color: Option<Color32>,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        vec2(size, size),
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

/// An icon with a short word beside it, for controls whose glyph alone is unclear.
/// `selected` keeps the background lit (a toggle that is on). `tint` colors the glyph
/// only, so a red record dot keeps a plain label beside it.
pub fn labeled(
    ui: &mut egui::Ui,
    enabled: bool,
    selected: bool,
    tip: &str,
    icon: Icon,
    label: &str,
    tint: Option<Color32>,
) -> egui::Response {
    let font = egui::FontId::proportional(13.0);
    let text_color = if enabled {
        ui.visuals().text_color()
    } else {
        ui.visuals().weak_text_color()
    };
    let galley = ui
        .painter()
        .layout_no_wrap(label.to_string(), font, text_color);
    let glyph = 20.0;
    let pad = 8.0;
    let width = pad + glyph + 6.0 + galley.size().x + pad + 2.0;
    let (rect, response) = ui.allocate_exact_size(
        vec2(width, HIT),
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let bg = rect.shrink2(vec2(0.0, 3.0));
    if selected {
        ui.painter().rect_filled(
            bg,
            CornerRadius::same(6),
            ui.visuals().selection.bg_fill.gamma_multiply(0.55),
        );
    } else if enabled && response.hovered() {
        ui.painter().rect_filled(
            bg,
            CornerRadius::same(6),
            ui.visuals().widgets.hovered.bg_fill,
        );
    }
    let icon_rect = Rect::from_center_size(
        pos2(rect.left() + pad + glyph / 2.0, rect.center().y),
        vec2(glyph + 6.0, glyph + 6.0),
    );
    let icon_color = match tint {
        Some(c) if enabled => c,
        _ => text_color,
    };
    paint_icon(ui.painter(), icon_rect, icon_color, icon);
    let text_pos = pos2(
        rect.left() + pad + glyph + 6.0,
        rect.center().y - galley.size().y / 2.0,
    );
    ui.painter().galley(text_pos, galley, text_color);
    response.on_hover_text(tip)
}

pub fn paint_icon(painter: &egui::Painter, rect: Rect, color: Color32, icon: Icon) {
    let r = rect.shrink(rect.width() * 0.25);
    match icon {
        Icon::Stop => {
            painter.rect_filled(r.shrink(2.0), CornerRadius::same(1), color);
        }
        Icon::Pause => bars(painter, r, color, 2),
        Icon::Play => triangle(painter, r, color, true),
        Icon::Back10 => skip_marks(painter, r, color, false),
        Icon::Forward10 => skip_marks(painter, r, color, true),
        Icon::Record { on } => {
            let c = r.center();
            let radius = r.height() * 0.5;
            painter.circle_filled(c, radius * 0.6, color);
            if on {
                painter.circle_stroke(c, radius * 0.95, Stroke::new(1.5, color));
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
        Icon::Recordings => cassette(painter, r, color),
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

/// Two triangles, the rewind and fast-forward mark. A bar beside one triangle
/// is previous and next track, which these buttons are not.
fn skip_marks(painter: &egui::Painter, r: Rect, color: Color32, right: bool) {
    let gap = 1.5;
    let w = (r.width() - gap) / 2.0;
    let first = Rect::from_min_max(r.left_top(), pos2(r.left() + w, r.bottom()));
    let second = Rect::from_min_max(pos2(r.right() - w, r.top()), r.right_bottom());
    triangle(painter, first, color, right);
    triangle(painter, second, color, right);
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
    // Three rows of blocks, split at different times, like the guide itself.
    let gap = 2.0;
    let h = (r.height() - gap * 2.0) / 3.0;
    let splits = [0.35, 0.6, 0.45];
    for (i, split) in splits.into_iter().enumerate() {
        let y = r.top() + i as f32 * (h + gap);
        let mid = r.left() + r.width() * split;
        painter.rect_filled(
            Rect::from_min_max(pos2(r.left(), y), pos2(mid - gap / 2.0, y + h)),
            CornerRadius::same(1),
            color,
        );
        painter.rect_filled(
            Rect::from_min_max(pos2(mid + gap / 2.0, y), pos2(r.right(), y + h)),
            CornerRadius::same(1),
            color,
        );
    }
}

fn cassette(painter: &egui::Painter, r: Rect, color: Color32) {
    let stroke = Stroke::new(1.6, color);
    let body = Rect::from_center_size(r.center(), vec2(r.width(), r.height() * 0.72));
    painter.rect_stroke(
        body,
        CornerRadius::same(2),
        stroke,
        egui::StrokeKind::Inside,
    );
    let y = body.center().y;
    let reel = body.height() * 0.2;
    painter.circle_stroke(pos2(body.left() + body.width() * 0.3, y), reel, stroke);
    painter.circle_stroke(pos2(body.right() - body.width() * 0.3, y), reel, stroke);
}
