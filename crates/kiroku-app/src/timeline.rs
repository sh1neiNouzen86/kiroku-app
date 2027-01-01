//! Conversation timeline rail: one tick per user turn, error and search match of a transcript.
//!
//! Marker collection, sampling, layout and hit testing are pure; the two `draw_*` functions use only
//! `Canvas` methods that exist on every platform.

use crate::blocks::strip_agent_xml_wrappers;
use crate::client::{format_hms, sanitize_single_line, EventItem};
use crate::searchbox::{ensure_contrast, text_width, SearchPalette};
use kuro_ui::{anim_id, Rect, TextAlign, TextStyle, Ui};

pub const RAIL_W: f32 = 18.0;
/// Keeps the rail clear of the scrollbar thumb at the pane's right edge.
const EDGE_GAP: f32 = 8.0;
/// Free space above plus below the ticks.
const PAD_V: f32 = 24.0;
const MIN_GAP: f32 = 3.0;
const MAX_GAP: f32 = 14.0;
/// Above this count ordinary markers are thinned; pinned ones may still exceed it.
const MAX_TICKS: usize = 60;
const ACTIVE_W: f32 = 14.0;
const HOVER_W: f32 = 16.0;
const EXCERPT_CHARS: usize = 48;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkerKind {
    User,
    Error,
    Match,
}

impl MarkerKind {
    /// Kind of an event's marker, by priority: search match, error, user turn.
    fn of(ev: &EventItem, is_match: bool) -> Option<Self> {
        if is_match {
            Some(Self::Match)
        } else if ev.event_type.to_ascii_lowercase().contains("error") {
            Some(Self::Error)
        } else if ev.event_type.eq_ignore_ascii_case("user") {
            Some(Self::User)
        } else {
            None
        }
    }

    fn size(self) -> (f32, f32) {
        match self {
            Self::User => (10.0, 2.0),
            Self::Error => (8.0, 2.0),
            Self::Match => (12.0, 2.5),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Marker {
    /// Display position of the card, top to bottom.
    pub card: usize,
    pub seq: i64,
    pub kind: MarkerKind,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tick {
    pub marker: Marker,
    /// Vertical center.
    pub y: f32,
    pub active: bool,
}

/// The rail as last drawn. The default one is empty and is never hit.
#[derive(Debug, Default)]
pub struct Timeline {
    pub rail: Rect,
    pub ticks: Vec<Tick>,
}

impl Timeline {
    /// Index of the tick whose hit band contains the point.
    pub fn hit(&self, x: f32, y: f32) -> Option<usize> {
        marker_at_y(&self.ticks, y).filter(|_| self.rail.contains(x, y))
    }
}

/// Markers of `events`, which must come in display order.
pub fn collect<'a>(
    events: impl Iterator<Item = &'a EventItem>,
    is_match: impl Fn(i64) -> bool,
) -> Vec<Marker> {
    events
        .enumerate()
        .filter_map(|(card, ev)| {
            let kind = MarkerKind::of(ev, is_match(ev.seq))?;
            Some(Marker {
                card,
                seq: ev.seq,
                kind,
            })
        })
        .collect()
}

/// Where the rail goes inside the transcript body, if the body is tall enough for one.
pub fn rail_rect(body: Rect) -> Option<Rect> {
    let x = body.right() - EDGE_GAP - RAIL_W;
    (body.h >= PAD_V * 2.0).then(|| Rect::new(x, body.y, RAIL_W, body.h))
}

/// Picks `count` evenly spread items, including both ends when `count > 1`.
fn pick_evenly(pool: &[usize], count: usize) -> Vec<usize> {
    match count.min(pool.len()) {
        0 => Vec::new(),
        1 => vec![pool[pool.len() / 2]],
        n => (0..n)
            .map(|i| pool[i * (pool.len() - 1) / (n - 1)])
            .collect(),
    }
}

/// Thins `markers` to at most `capacity`. First, last, active and match markers are pinned: they are
/// dropped only when they alone exceed `capacity`, matches before active ones before the ends.
fn sample(markers: &[Marker], capacity: usize, is_active: impl Fn(usize) -> bool) -> Vec<Marker> {
    let last = markers.len().saturating_sub(1);
    let mut ranks: [Vec<usize>; 4] = Default::default();
    for (i, m) in markers.iter().enumerate() {
        let rank = if i == 0 || i == last {
            0
        } else if is_active(m.card) {
            1
        } else if m.kind == MarkerKind::Match {
            2
        } else {
            3
        };
        ranks[rank].push(i);
    }
    let pinned = markers.len() - ranks[3].len();
    let budget = capacity.min(pinned.max(MAX_TICKS));
    let mut kept: Vec<usize> = Vec::with_capacity(budget.min(markers.len()));
    for pool in &ranks {
        kept.extend(pick_evenly(pool, budget - kept.len()));
    }
    kept.sort_unstable();
    kept.into_iter().map(|i| markers[i]).collect()
}

/// Evenly spaced ticks, centered in `rail` and at least `MIN_GAP` apart.
pub fn layout(markers: &[Marker], rail: Rect, is_active: impl Fn(usize) -> bool) -> Vec<Tick> {
    let usable = (rail.h - PAD_V).max(0.0);
    let capacity = (usable / MIN_GAP) as usize + 1;
    let shown = sample(markers, capacity, &is_active);
    let steps = shown.len().saturating_sub(1) as f32;
    let gap = (usable / steps.max(1.0)).min(MAX_GAP);
    let top = rail.y + (rail.h - gap * steps) * 0.5;
    shown
        .into_iter()
        .enumerate()
        .map(|(i, marker)| Tick {
            marker,
            y: top + gap * i as f32,
            active: is_active(marker.card),
        })
        .collect()
}

/// Index of the tick nearest to `y`. The bands of neighbors touch; the outer two end half a
/// `MAX_GAP` beyond their tick.
fn marker_at_y(ticks: &[Tick], y: f32) -> Option<usize> {
    let (first, last) = (ticks.first()?, ticks.last()?);
    if y < first.y - MAX_GAP * 0.5 || y > last.y + MAX_GAP * 0.5 {
        return None;
    }
    let after = ticks.partition_point(|t| t.y < y);
    if after == 0 {
        return Some(0);
    }
    let before = after - 1;
    match ticks.get(after) {
        Some(t) if t.y - y < y - ticks[before].y => Some(after),
        _ => Some(before),
    }
}

/// The two lines of an event's hover preview.
pub fn preview_lines(ev: &EventItem) -> (String, String) {
    let mut head = format!("#{} · {}", ev.seq, ev.event_type.to_uppercase());
    let time = format_hms(ev.created_at);
    if !time.is_empty() {
        head = format!("{head} · {time}");
    }
    let raw = ev.content_text.as_deref().unwrap_or("");
    let mut excerpt = if ev.event_type.eq_ignore_ascii_case("user") {
        sanitize_single_line(&strip_agent_xml_wrappers(raw), EXCERPT_CHARS)
    } else {
        sanitize_single_line(raw, EXCERPT_CHARS)
    };
    if excerpt.is_empty() {
        excerpt = "(empty)".into();
    }
    (head, excerpt)
}

/// Preview box left of the rail, level with `y` but fully inside `body`.
fn preview_rect(body: Rect, rail: Rect, y: f32, w: f32, h: f32) -> Rect {
    const MARGIN: f32 = 6.0;
    let right = rail.x - MARGIN;
    let w = w.min(right - body.x - MARGIN).max(0.0);
    let top = (y - h * 0.5)
        .min(body.bottom() - MARGIN - h)
        .max(body.y + MARGIN);
    Rect::new(right - w, top, w, h)
}

pub fn draw_ticks(ui: &mut Ui<'_>, timeline: &Timeline, hovered: Option<usize>) {
    let c = ui.theme.colors;
    let on = [c.bg_canvas];
    let accent = ensure_contrast(c.accent, &on, 4.6);
    for (i, tick) in timeline.ticks.iter().enumerate() {
        let (base_w, h) = tick.marker.kind.size();
        let target = if hovered == Some(i) {
            HOVER_W
        } else if tick.active {
            ACTIVE_W
        } else {
            base_w
        };
        // Keyed by slot, so the animation map stays bounded across sessions.
        let w = ui.animate(anim_id("timeline_tick").wrapping_add(i as u64), target);
        let base = match tick.marker.kind {
            MarkerKind::User => ensure_contrast(c.text_secondary, &on, 4.6),
            MarkerKind::Error => ensure_contrast(c.danger, &on, 3.1),
            MarkerKind::Match => ensure_contrast(c.accent, &on, 3.1),
        };
        let lit = ((w - base_w) / (ACTIVE_W - base_w)).clamp(0.0, 1.0);
        let r = Rect::new(timeline.rail.right() - 1.0 - w, tick.y - h * 0.5, w, h);
        ui.canvas
            .fill_rounded_rect(r, h * 0.5, base.lerp(accent, lit));
    }
}

pub fn draw_preview(ui: &mut Ui<'_>, body: Rect, rail: Rect, y: f32, ev: &EventItem) {
    let (head, excerpt) = preview_lines(ev);
    let pal = SearchPalette::new(&ui.theme);
    let text_w =
        text_width(&head, TextStyle::Mono).max(text_width(&excerpt, TextStyle::Caption));
    let r = preview_rect(body, rail, y, text_w + 24.0, 46.0);
    let radius = ui.theme.radius.sm;
    ui.canvas.draw_soft_shadow(r, radius, ui.theme.is_dark);
    ui.canvas.fill_rounded_rect(r, radius, pal.bg);
    ui.canvas.stroke_rounded_rect(r, radius, 1.0, pal.border);
    let (top, bottom) = r.inset_xy(10.0, 6.0).split_top(17.0, 0.0);
    for (text, line, style, color) in [
        (&head, top, TextStyle::Mono, pal.text),
        (&excerpt, bottom, TextStyle::Caption, pal.muted),
    ] {
        ui.canvas
            .draw_text(text, line, style, TextAlign::Left, true, color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RAIL: Rect = Rect::new(100.0, 50.0, RAIL_W, 324.0);

    fn ev(seq: i64, event_type: &str) -> EventItem {
        serde_json::from_value(serde_json::json!({ "seq": seq, "event_type": event_type })).unwrap()
    }

    fn users(n: usize) -> Vec<Marker> {
        let events: Vec<_> = (0..n as i64).map(|i| ev(i, "user")).collect();
        collect(events.iter(), |_| false)
    }

    fn assert_fits(ticks: &[Tick], rail: Rect) {
        for t in ticks {
            assert!(t.y >= rail.y + 11.9 && t.y <= rail.bottom() - 11.9, "{t:?}");
        }
        for w in ticks.windows(2) {
            assert!(w[1].y - w[0].y >= MIN_GAP - 0.01);
            assert!(w[1].marker.card > w[0].marker.card);
        }
    }

    #[test]
    fn kinds_follow_priority_and_ignore_case() {
        let events = [
            ev(1, "User"),
            ev(2, "assistant"),
            ev(3, "tool_ERROR"),
            ev(4, "error"),
            ev(5, "user"),
            ev(6, "assistant"),
        ];
        let got: Vec<_> = collect(events.iter(), |seq| seq >= 4)
            .iter()
            .map(|m| (m.card, m.seq, m.kind))
            .collect();
        use MarkerKind::*;
        let expected = [
            (0, 1, User),
            (2, 3, Error),
            (3, 4, Match),
            (4, 5, Match),
            (5, 6, Match),
        ];
        assert_eq!(got, expected);
    }

    #[test]
    fn few_markers_are_all_kept_and_centered() {
        let ticks = layout(&users(3), RAIL, |c| c == 1);
        assert_eq!(ticks.iter().map(|t| t.y).collect::<Vec<_>>(), [198.0, 212.0, 226.0]);
        assert_eq!(ticks.iter().map(|t| t.active).collect::<Vec<_>>(), [false, true, false]);
        assert!(layout(&[], RAIL, |_| true).is_empty());
    }

    #[test]
    fn thinning_keeps_ends_active_and_matches() {
        let mut markers = users(500);
        let matches = [7, 8, 9, 251, 498];
        matches.iter().for_each(|&i| markers[i].kind = MarkerKind::Match);
        let ticks = layout(&markers, RAIL, |c| (300..304).contains(&c));
        assert_eq!(ticks.len(), MAX_TICKS);
        assert_fits(&ticks, RAIL);
        let has = |card: usize| ticks.iter().any(|t| t.marker.card == card);
        for card in [0, 499].into_iter().chain(matches).chain(300..304) {
            assert!(has(card), "card {card}");
        }
        // The rest is spread over the whole transcript.
        for start in (0..500).step_by(50) {
            assert!(ticks.iter().any(|t| (start..start + 50).contains(&t.marker.card)));
        }
    }

    #[test]
    fn matches_compress_past_the_tick_limit_then_thin_at_capacity() {
        let matching = |n: usize| {
            let mut m = users(n);
            m.iter_mut().for_each(|m| m.kind = MarkerKind::Match);
            m
        };
        let ticks = layout(&matching(90), RAIL, |_| false);
        assert_eq!(ticks.len(), 90);
        assert_fits(&ticks, RAIL);

        // 300 dp at 3 dp per gap leave room for 101 ticks.
        let ticks = layout(&matching(400), RAIL, |c| c == 123);
        assert_eq!(ticks.len(), 101);
        assert_fits(&ticks, RAIL);
        assert_eq!(ticks[0].marker.card, 0);
        assert_eq!(ticks[100].marker.card, 399);
        assert!(ticks.iter().any(|t| t.active && t.marker.card == 123));
    }

    #[test]
    fn hit_test_maps_to_the_nearest_tick() {
        let ticks = layout(&users(3), RAIL, |_| false);
        for (y, expected) in [
            (190.9, None),
            (191.1, Some(0)),
            (198.0, Some(0)),
            (204.9, Some(0)),
            (205.1, Some(1)),
            (218.9, Some(1)),
            (219.1, Some(2)),
            (232.9, Some(2)),
            (233.1, None),
        ] {
            assert_eq!(marker_at_y(&ticks, y), expected, "y={y}");
        }
        assert_eq!(marker_at_y(&[], 10.0), None);
        let dense = layout(&users(200), RAIL, |_| false);
        for (i, t) in dense.iter().enumerate() {
            assert_eq!(marker_at_y(&dense, t.y), Some(i));
        }
    }

    #[test]
    fn preview_stays_inside_the_body() {
        let body = Rect::new(10.0, 50.0, 400.0, 324.0);
        let rail = rail_rect(body).unwrap();
        for y in [body.y, 200.0, body.bottom()] {
            for w in [120.0, f32::INFINITY] {
                let r = preview_rect(body, rail, y, w, 46.0);
                assert!(r.x >= body.x && r.right() < rail.x);
                assert!(r.y >= body.y && r.bottom() <= body.bottom());
            }
        }
        assert!(rail_rect(Rect::new(0.0, 0.0, 400.0, 40.0)).is_none());
    }

    #[test]
    fn preview_text_is_one_clean_short_line() {
        let mut e = ev(42, "user");
        e.created_at = 3_723_000;
        e.content_text = Some(format!(
            "<USER_REQUEST>\n## Fix\tthe **rail** {}\n</USER_REQUEST>",
            "x".repeat(90)
        ));
        let (head, excerpt) = preview_lines(&e);
        assert_eq!(head, "#42 · USER · 01:02:03");
        assert!(excerpt.starts_with("Fix the rail xxx") && excerpt.ends_with('…'));
        assert_eq!(excerpt.chars().count(), 48);
        let empty = ("#1 · ERROR".to_string(), "(empty)".to_string());
        assert_eq!(preview_lines(&ev(1, "error")), empty);
    }
}
