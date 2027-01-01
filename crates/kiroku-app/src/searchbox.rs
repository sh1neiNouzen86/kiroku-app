//! WCAG-safe search widgets: input box with a real text cursor, rule chips, tag badges.
//!
//! `kuro-ui`'s stock `search_box` draws muted text and hairline borders that miss WCAG AA in several
//! themes and can only show its caret at the end, so Kiroku paints its own.

use crate::client::truncate_chars;
use kiroku_search::{byte_index, Chip, ChipKind, ParsedQuery};
use kuro_ui::{Color, IconKind, Rect, TextAlign, TextStyle, Theme, Ui};
#[cfg(target_os = "linux")]
use kuro_ui::Canvas;
#[cfg(target_os = "linux")]
use std::cell::RefCell;
#[cfg(target_os = "linux")]
use std::collections::HashMap;

/// Slightly above the WCAG AA limits (4.5 text, 3.0 UI parts) to absorb 8-bit rounding.
const TEXT_MIN: f32 = 4.6;
const PART_MIN: f32 = 3.1;

pub fn relative_luminance(c: Color) -> f32 {
    let lin = |v: f32| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * lin(c.r) + 0.7152 * lin(c.g) + 0.0722 * lin(c.b)
}

pub fn contrast_ratio(a: Color, b: Color) -> f32 {
    let (la, lb) = (relative_luminance(a), relative_luminance(b));
    (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
}

/// Moves `fg` toward white or black only as far as needed to reach `min` on every background.
pub fn ensure_contrast(fg: Color, backgrounds: &[Color], min: f32) -> Color {
    let worst = |c: Color| {
        backgrounds
            .iter()
            .map(|b| contrast_ratio(c, *b))
            .fold(f32::INFINITY, f32::min)
    };
    let (white, black) = (Color::rgb(255, 255, 255), Color::rgb(0, 0, 0));
    let target = if worst(white) >= worst(black) {
        white
    } else {
        black
    };
    (0..=50)
        .map(|i| fg.lerp(target, i as f32 / 50.0))
        .find(|c| worst(*c) >= min)
        .unwrap_or(target)
}

/// Search colors that hold their contrast on every surface the search UI is drawn on.
#[derive(Debug, Clone, Copy)]
pub struct SearchPalette {
    pub bg: Color,
    pub bg_hover: Color,
    pub bg_focus: Color,
    pub bg_selected: Color,
    pub text: Color,
    pub muted: Color,
    pub accent_text: Color,
    pub error: Color,
    pub icon: Color,
    pub border: Color,
    pub focus: Color,
}

impl SearchPalette {
    pub fn new(theme: &Theme) -> Self {
        let c = theme.colors;
        let on = [
            c.bg_canvas,
            c.bg_surface,
            c.bg_subtle,
            c.bg_hover,
            c.bg_active,
        ];
        Self {
            bg: c.bg_subtle,
            bg_hover: c.bg_hover,
            bg_focus: c.bg_canvas,
            bg_selected: c.bg_active,
            text: ensure_contrast(c.text_primary, &on, TEXT_MIN),
            muted: ensure_contrast(c.text_muted, &on, TEXT_MIN),
            accent_text: ensure_contrast(c.accent, &on, TEXT_MIN),
            error: ensure_contrast(c.danger, &on, TEXT_MIN),
            icon: ensure_contrast(c.text_muted, &on, PART_MIN),
            border: ensure_contrast(c.border_strong, &on, PART_MIN),
            focus: ensure_contrast(c.accent, &on, PART_MIN),
        }
    }
}

// ---- Text measurement ----
// The canvas has no public measuring API, but it paints highlight pills with exact glyph bounds.
// Painting one on a small offscreen canvas and reading its extent gives the shaped width.

const RULER_W: f32 = 1600.0;
const RULER_H: f32 = 20.0;
#[cfg(target_os = "linux")]
const RULER_SCALE: f32 = 3.0;

#[cfg(target_os = "linux")]
struct Ruler {
    canvas: Canvas,
    pixels: Vec<u32>,
    cache: HashMap<(String, String), Option<f32>>,
}

#[cfg(target_os = "linux")]
impl Ruler {
    fn new() -> Self {
        let (w, h) = (
            (RULER_W * RULER_SCALE) as u32,
            (RULER_H * RULER_SCALE) as u32,
        );
        let canvas = Canvas::new(RULER_SCALE);
        canvas.set_scale(RULER_SCALE);
        canvas.ensure_size(w, h);
        Self {
            canvas,
            pixels: vec![0; (w * h) as usize],
            cache: HashMap::new(),
        }
    }

    /// Width of `n{text}n`; the sentinels keep edge whitespace measurable. `None` if it won't fit.
    fn pill(&mut self, text: &str, style: TextStyle) -> Option<f32> {
        let probe = format!("n{text}n");
        let white = Color::rgb(255, 255, 255);
        self.canvas.begin_draw(Color::rgb(0, 0, 0));
        self.canvas.draw_text_highlighted(
            &probe,
            Rect::new(8.0, 0.0, RULER_W - 16.0, RULER_H),
            style,
            TextAlign::Left,
            false,
            white,
            std::slice::from_ref(&probe),
            white,
        );
        self.canvas.present_to_xrgb(&mut self.pixels);
        let w = (RULER_W * RULER_SCALE) as usize;
        let row = &self.pixels[w * (8.0 * RULER_SCALE) as usize..][..w];
        let lit = |p: &u32| p & 0xFF_FFFF == 0xFF_FFFF;
        let (first, last) = (row.iter().position(lit)?, row.iter().rposition(lit)?);
        // Without a pill (the text was ellipsized) only broken glyph strokes are lit.
        row[first..=last]
            .iter()
            .all(lit)
            .then_some((last - first + 1) as f32 / RULER_SCALE)
    }
}

#[cfg(target_os = "linux")]
thread_local! {
    static RULER: RefCell<Option<Ruler>> = const { RefCell::new(None) };
}

/// Shaped width of single-line `text` in DIPs; infinite when wider than any search box.
#[cfg(target_os = "linux")]
pub fn text_width(text: &str, style: TextStyle) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    RULER.with_borrow_mut(|slot| {
        let ruler = slot.get_or_insert_with(Ruler::new);
        let key = (format!("{style:?}"), text.to_string());
        if let Some(w) = ruler.cache.get(&key) {
            return w.unwrap_or(f32::INFINITY);
        }
        let w = match (ruler.pill(text, style), ruler.pill("", style)) {
            (Some(full), Some(ends)) => Some((full - ends).max(0.0)),
            _ => None,
        };
        if ruler.cache.len() > 1024 {
            ruler.cache.clear();
        }
        ruler.cache.insert(key, w);
        w.unwrap_or(f32::INFINITY)
    })
}

/// Estimated width of single-line `text` in DIPs on platforms without a software offscreen canvas.
#[cfg(not(target_os = "linux"))]
pub fn text_width(text: &str, style: TextStyle) -> f32 {
    if text.is_empty() {
        return 0.0;
    }
    let scale = match style {
        TextStyle::Caption => 0.88,
        TextStyle::Mono => 1.0,
        _ => 1.0,
    };
    let mut width = 0.0f32;
    for ch in text.chars() {
        let adv = if matches!(style, TextStyle::Mono) {
            7.4
        } else {
            match ch {
                'i' | 'l' | '!' | '|' | '.' | ',' | ':' | ';' | '\'' | '`' => 3.5,
                ' ' | 'f' | 'j' | 'r' | 't' | '-' | '(' | ')' | '[' | ']' => 4.4,
                'm' | 'w' | 'M' | 'W' => 10.6,
                'A'..='Z' => 8.2,
                c if c.is_ascii() => 7.2,
                _ => 10.0,
            }
        };
        width += adv * scale;
        if width > RULER_W - 16.0 {
            return f32::INFINITY;
        }
    }
    width
}

/// Smallest index in `lo..=hi` for which the monotone predicate holds (`hi` if none does).
fn lower_bound(mut lo: usize, mut hi: usize, ok: impl Fn(usize) -> bool) -> usize {
    while lo < hi {
        let mid = (lo + hi) / 2;
        if ok(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

fn slice(q: &str, from: usize, to: usize) -> &str {
    &q[byte_index(q, from)..byte_index(q, to)]
}

/// First visible char so that the text before the cursor fits into `avail`.
fn visible_start(q: &str, cursor: usize, avail: f32, width: impl Fn(&str) -> f32) -> usize {
    lower_bound(0, cursor, |s| width(slice(q, s, cursor)) <= avail)
}

/// Char index whose left edge is nearest to `dx` from the first visible char.
fn index_at(q: &str, start: usize, dx: f32, width: impl Fn(&str) -> f32) -> usize {
    let len = q.chars().count();
    let after = lower_bound(start, len, |i| width(slice(q, start, i)) >= dx);
    if after > start {
        let (lo, hi) = (
            width(slice(q, start, after - 1)),
            width(slice(q, start, after)),
        );
        if dx - lo < hi - dx {
            return after - 1;
        }
    }
    after
}

// ---- Widgets ----

#[derive(Debug, Default)]
pub struct BoxResponse {
    /// The box was pressed and should take keyboard focus.
    pub pressed: bool,
    /// The query was emptied with the × button.
    pub cleared: bool,
}

/// Search input. `cursor` is a char index into `query`; a click moves it.
pub fn search_box(
    ui: &mut Ui<'_>,
    r: Rect,
    query: &mut String,
    cursor: &mut usize,
    placeholder: &str,
    focused: bool,
    enabled: bool,
) -> BoxResponse {
    const STYLE: TextStyle = TextStyle::BodySingleLine;
    let width = |s: &str| text_width(s, STYLE);
    let p = SearchPalette::new(&ui.theme);
    let radius = ui.theme.radius.sm;
    let hov = enabled && ui.is_hovered(r);
    let clear_r = Rect::new(r.right() - 30.0, r.y, 30.0, r.h);
    let text_r = Rect::new(r.x + 32.0, r.y, (r.w - 32.0 - 32.0).max(8.0), r.h);
    let avail = (text_r.w - 24.0).max(8.0);
    *cursor = (*cursor).min(query.chars().count());

    let mut out = BoxResponse {
        pressed: enabled
            && ui.input.mouse_just_pressed
            && r.contains(ui.input.mouse_x, ui.input.mouse_y),
        cleared: false,
    };
    if out.pressed && !clear_r.contains(ui.input.mouse_x, ui.input.mouse_y) {
        let start = if focused {
            visible_start(query, *cursor, avail, width)
        } else {
            0
        };
        *cursor = index_at(query, start, (ui.input.mouse_x - text_r.x).max(0.0), width);
    }
    if enabled && !query.is_empty() && ui.clicked(clear_r) {
        query.clear();
        *cursor = 0;
        out.cleared = true;
    }
    let focused = focused || out.pressed;

    let bg = if focused {
        p.bg_focus
    } else if hov {
        p.bg_hover
    } else {
        p.bg
    };
    ui.canvas.fill_rounded_rect(r, radius, bg);
    if focused {
        // Ring plus leading bar: recognizable by shape, not only by color.
        ui.canvas.stroke_rounded_rect(r, radius, 2.0, p.focus);
        ui.canvas
            .fill_rect(Rect::new(r.x, r.y, 4.0, r.h), p.focus);
    } else {
        ui.canvas.stroke_rounded_rect(r, radius, 1.0, p.border);
    }
    ui.canvas.draw_icon(
        IconKind::Search,
        Rect::new(r.x + 4.0, r.y, 28.0, r.h),
        if focused { p.focus } else { p.icon },
    );

    if query.is_empty() {
        let ph_r = Rect::new(text_r.x + 4.0, r.y, (r.right() - text_r.x - 10.0).max(0.0), r.h);
        ui.canvas
            .draw_text(placeholder, ph_r, STYLE, TextAlign::Left, true, p.muted);
    }
    let start = if focused {
        visible_start(query, *cursor, avail, width)
    } else {
        0
    };
    ui.canvas.draw_text(
        &query[byte_index(query, start)..],
        text_r,
        STYLE,
        TextAlign::Left,
        true,
        p.text,
    );
    if focused {
        let x = text_r.x + width(slice(query, start, *cursor)).min(text_r.w);
        ui.canvas
            .fill_rect(Rect::new(x - 0.5, r.y + 6.0, 1.5, r.h - 12.0), p.text);
    }
    if !query.is_empty() {
        let hot = enabled && ui.is_hovered(clear_r);
        ui.canvas
            .draw_icon(IconKind::Close, clear_r, if hot { p.text } else { p.icon });
    }
    out
}

/// Square button for previous / next match.
pub fn nav_button(ui: &mut Ui<'_>, r: Rect, label: &str, enabled: bool) -> bool {
    let p = SearchPalette::new(&ui.theme);
    let hov = enabled && ui.is_hovered(r);
    let radius = ui.theme.radius.sm;
    ui.canvas
        .fill_rounded_rect(r, radius, if hov { p.bg_selected } else { p.bg });
    ui.canvas
        .stroke_rounded_rect(r, radius, 1.0, if hov { p.focus } else { p.border });
    ui.canvas.draw_text(
        label,
        r,
        TextStyle::BodyStrong,
        TextAlign::Center,
        true,
        if enabled { p.text } else { p.muted },
    );
    enabled && ui.clicked(r)
}

pub const CHIP_H: f32 = 22.0;

/// One row of removable rule chips; returns the index of a chip whose × was clicked.
pub fn chip_row(ui: &mut Ui<'_>, r: Rect, chips: &[Chip], enabled: bool) -> Option<usize> {
    let p = SearchPalette::new(&ui.theme);
    let radius = ui.theme.radius.sm;
    let mut x = r.x;
    let mut removed = None;
    for (i, chip) in chips.iter().enumerate() {
        let label = truncate_chars(&chip.label, 28);
        let w = (text_width(&label, TextStyle::Caption) + 36.0).min(r.w);
        let more_w = if i + 1 < chips.len() { 34.0 } else { 0.0 };
        if i > 0 && x + w + more_w > r.right() {
            ui.canvas.draw_text(
                &format!("+{}", chips.len() - i),
                Rect::new(x, r.y, (r.right() - x).max(0.0), CHIP_H),
                TextStyle::Caption,
                TextAlign::Left,
                true,
                p.muted,
            );
            break;
        }
        let cr = Rect::new(x, r.y, w, CHIP_H);
        let (border, text) = match chip.kind {
            ChipKind::Error => (p.error, p.error),
            ChipKind::Excluded => (p.border, p.muted),
            ChipKind::Tag | ChipKind::Regex => (p.focus, p.accent_text),
            ChipKind::Field | ChipKind::Text => (p.border, p.text),
        };
        ui.canvas.fill_rounded_rect(cr, radius, p.bg);
        ui.canvas.stroke_rounded_rect(cr, radius, 1.0, border);
        ui.canvas.draw_text(
            &label,
            Rect::new(x + 8.0, r.y, w - 30.0, CHIP_H),
            TextStyle::Caption,
            TextAlign::Left,
            true,
            text,
        );
        let close = Rect::new(cr.right() - 22.0, r.y, 22.0, CHIP_H);
        let hot = enabled && ui.is_hovered(close);
        ui.canvas
            .draw_icon(IconKind::Close, close, if hot { p.text } else { p.icon });
        if enabled && ui.clicked(close) {
            removed = Some(i);
        }
        x += w + 6.0;
    }
    removed
}

const BADGE_H: f32 = 16.0;

fn badge_sizes(tags: &[String], max_w: f32, max: usize) -> Vec<(String, f32)> {
    let mut used = 0.0;
    tags.iter()
        .take(max)
        .map(|t| {
            let label = format!("#{}", truncate_chars(t, 18));
            let w = text_width(&label, TextStyle::Caption) + 12.0;
            (label, w)
        })
        .take_while(|(_, w)| {
            used += w + 4.0;
            used <= max_w
        })
        .collect()
}

/// Width taken by the badges that fit into `max_w`.
pub fn badges_width(tags: &[String], max_w: f32, max: usize) -> f32 {
    badge_sizes(tags, max_w, max).iter().map(|(_, w)| w + 4.0).sum()
}

#[derive(Debug, Default)]
pub struct BadgeResponse {
    pub hovered: bool,
    pub clicked: Option<String>,
}

/// Clickable `#tag` badges; tags already in the query get a stronger outline.
pub fn tag_badges(
    ui: &mut Ui<'_>,
    r: Rect,
    tags: &[String],
    max: usize,
    query: &ParsedQuery,
    enabled: bool,
) -> BadgeResponse {
    let p = SearchPalette::new(&ui.theme);
    let mut out = BadgeResponse::default();
    let mut x = r.x;
    for (tag, (label, w)) in tags.iter().zip(badge_sizes(tags, r.w, max)) {
        let br = Rect::new(x, r.y + (r.h - BADGE_H) * 0.5, w, BADGE_H);
        let hov = enabled && ui.is_hovered(br);
        let active = query.has_tag(tag);
        ui.canvas
            .fill_rounded_rect(br, 3.0, if hov { p.bg_selected } else { p.bg });
        ui.canvas.stroke_rounded_rect(
            br,
            3.0,
            if active { 2.0 } else { 1.0 },
            if active || hov { p.focus } else { p.border },
        );
        ui.canvas.draw_text(
            &label,
            br,
            TextStyle::Caption,
            TextAlign::Center,
            true,
            p.text,
        );
        out.hovered |= hov;
        if enabled && ui.clicked(br) {
            out.clicked = Some(tag.clone());
        }
        x += w + 4.0;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use kuro_ui::ThemePreset;

    fn assert_palette(theme: &Theme, name: &str) {
        let p = SearchPalette::new(theme);
        let surfaces = [
            p.bg,
            p.bg_hover,
            p.bg_focus,
            p.bg_selected,
            theme.colors.bg_surface,
        ];
        for bg in surfaces {
            for (part, fg, min) in [
                ("text", p.text, 4.5),
                ("muted", p.muted, 4.5),
                ("accent_text", p.accent_text, 4.5),
                ("error", p.error, 4.5),
                ("icon", p.icon, 3.0),
                ("border", p.border, 3.0),
                ("focus", p.focus, 3.0),
            ] {
                let ratio = contrast_ratio(fg, bg);
                assert!(
                    ratio >= min,
                    "{name}: {part} {} on {} is {ratio:.2}:1",
                    fg.to_hex_string(),
                    bg.to_hex_string()
                );
            }
        }
    }

    #[test]
    fn contrast_math_matches_wcag_reference_values() {
        let (w, b) = (Color::hex(0xFFFFFF), Color::hex(0x000000));
        assert!((contrast_ratio(w, b) - 21.0).abs() < 0.01);
        assert!((contrast_ratio(Color::hex(0x767676), w) - 4.54).abs() < 0.01);
    }

    #[test]
    fn search_palette_meets_wcag_aa_in_every_theme() {
        for preset in ThemePreset::ALL {
            let theme = Theme::resolve(preset);
            assert_palette(&theme, preset.label());
            // The System preset can adopt any OS accent.
            for accent in [0x000000, 0xFFFFFF, 0xFFFF00, 0x0000FF, 0x808080] {
                assert_palette(
                    &theme.clone().with_accent(Color::hex(accent)),
                    &format!("{} + {accent:06X}", preset.label()),
                );
            }
        }
    }

    #[test]
    fn measured_width_grows_with_text_and_counts_spaces() {
        let w = |s: &str| text_width(s, TextStyle::BodySingleLine);
        assert_eq!(w(""), 0.0);
        assert!(w("iii") > 0.0 && w("iii") < w("WWW"));
        assert!(w("ab ") > w("ab"));
        assert!((w("hello") * 2.0 - w("hellohello")).abs() < 2.0);
        assert!(w(&"W".repeat(1000)).is_infinite());
    }

    #[test]
    fn cursor_stays_visible_and_clicks_hit_the_nearest_gap() {
        let width = |s: &str| s.chars().count() as f32 * 10.0;
        let q = "é".repeat(50);
        assert_eq!(visible_start(&q, 5, 100.0, width), 0);
        assert_eq!(visible_start(&q, 30, 100.0, width), 20);
        assert_eq!(visible_start(&q, 50, 100.0, width), 40);
        assert_eq!(index_at(&q, 20, 0.0, width), 20);
        assert_eq!(index_at(&q, 20, 14.0, width), 21);
        assert_eq!(index_at(&q, 20, 16.0, width), 22);
        assert_eq!(index_at("abc", 0, 999.0, width), 3);
        assert_eq!(index_at("", 0, 50.0, width), 0);
    }
}
