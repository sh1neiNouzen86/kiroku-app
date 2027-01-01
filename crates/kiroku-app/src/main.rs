mod blocks;
mod client;
mod searchbox;
mod timeline;
mod updater;

use blocks::{parse_event, ParsedEvent, RenderBlock};
use client::{
    active_session_ids, format_compact_int, format_hms, format_latency_us, format_micros_usd,
    format_relative_time, is_protected_session, is_session_protected, load_local_snapshot_sync,
    local_cluster_name, read_from_clipboard, sanitize_single_line,
    search_local_session_events_sync, truncate_chars, web_ui_url,
    BurnSummary, EventItem, HubWorker, MemoryItem, PeerItem, PricingInfo, ScopeFacets, SessionItem,
    WorkerCmd, WorkerEvent, LOCAL_ABI_URI,
};
use kiroku_search::{self as search, Domain, Field, ParsedQuery, TagInput};
use searchbox::{
    badges_width, chip_row, nav_button, search_box, tag_badges, SearchPalette, CHIP_H,
};
use kuro_ui::{
    anim_id, run, Breakpoint, ButtonVariant, Canvas, ChromeStyle, Color, FrameInfo, IconKind,
    InputState, KuroApp, NavItem, Rect, TextAlign, TextStyle, Theme, ThemePreset, Tone, Ui,
    WindowCommand,
};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::rc::Rc;

const NAV_ITEMS: &[NavItem<'static>] = &[
    NavItem {
        label: "Sessions",
        icon: IconKind::Layers,
    },
    NavItem {
        label: "Memories",
        icon: IconKind::Sparkle,
    },
    NavItem {
        label: "Burn & Pricing",
        icon: IconKind::Sliders,
    },
    NavItem {
        label: "Cluster & Themes",
        icon: IconKind::Cloud,
    },
];

const BURN_WINDOWS: &[(&str, &str)] = &[("7d", "7d"), ("30d", "30d"), ("all", "All")];

fn agent_display_name(kind: &str) -> &str {
    match kind {
        "" => "All",
        "codex" => "Codex",
        "claude_code" => "Claude",
        "antigravity" => "AGY",
        "pi" => "Pi",
        "opencode" => "OpenCode",
        "kiroku" => "Kiroku",
        other => other,
    }
}

const THEME_PRESETS: &[ThemePreset] = &[
    ThemePreset::OmatsuriSumi,
    ThemePreset::OmatsuriWashi,
    ThemePreset::ZedDark,
    ThemePreset::Win10FluentDark,
    ThemePreset::Win10FluentLight,
    ThemePreset::System,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DetailOpenMode {
    Side,
    Popup,
    Focus,
}

impl DetailOpenMode {
    fn label(self) -> &'static str {
        match self {
            DetailOpenMode::Side => "Side",
            DetailOpenMode::Popup => "Popup",
            DetailOpenMode::Focus => "Focus",
        }
    }
}

struct PreparedBlock {
    block: RenderBlock,
    height: f32,
}

struct PreparedCard {
    seq: i64,
    header: String,
    timestamp: String,
    is_user: bool,
    is_error: bool,
    is_muted: bool,
    blocks: Vec<PreparedBlock>,
    total_height: f32,
    can_expand: bool,
    is_expanded: bool,
}

struct KirokuDesktop {
    worker: HubWorker,
    active_tab: usize,
    nav_expanded: bool,
    theme_preset: ThemePreset,

    active_hub_url: String,
    active_hub_name: String,
    connected: bool,
    peers: Vec<PeerItem>,
    hub_dropdown_open: bool,

    search_query: String,
    /// Char index of the text cursor in `search_query`.
    search_cursor: usize,
    search_focused: bool,
    /// Arrow keys moved the list selection since the query was last edited.
    search_navigated: bool,
    /// The next session results start at the top instead of keeping the selection.
    reset_selection: bool,
    tag_suggest_idx: usize,
    /// `search_query` parsed for each list, and `session_search_query` parsed for the transcript.
    sessions_rules: Rc<ParsedQuery>,
    memories_rules: Rc<ParsedQuery>,
    find_rules: Rc<ParsedQuery>,
    agent_filter: String,
    repo_filter: String,
    collection_filter: String,
    facets: ScopeFacets,
    agent_dropdown_open: bool,
    repo_dropdown_open: bool,
    confirm_clean: bool,

    sessions: Vec<SessionItem>,
    total_matching_sessions: usize,
    selected_session: usize,
    multi_selected: HashSet<String>,
    selection_anchor: Option<usize>,
    drag_select_anchor: Option<usize>,
    drag_select_base: HashSet<String>,
    drag_select_add: bool,
    suppress_row_open: bool,
    confirm_bulk_nuke: bool,
    sessions_scroll: f32,
    last_sessions_vp_h: f32,
    sessions_row_pitch: f32,

    detail_open: bool,
    detail_mode: DetailOpenMode,
    detail_session_id: String,
    events: Vec<EventItem>,
    total_session_events: usize,
    has_more_events: bool,
    loading_more_events: bool,
    events_scroll: f32,
    raw_mode: bool,
    /// Shows the latest event at the top. `events` itself always stays ascending by `seq`.
    transcript_newest_first: bool,
    expanded_events: HashSet<i64>,
    cached_cards: Vec<Option<PreparedCard>>,
    cached_card_width: f32,
    cards_dirty: bool,
    confirm_nuke_sid: Option<String>,

    // In-session transcript search + highlighting
    session_search_query: String,
    session_search_cursor: usize,
    session_search_focused: bool,
    session_search_events: Vec<EventItem>,
    session_search_total: usize,
    /// Display position among `session_search_events` (never `events`): 0 is the topmost match.
    session_search_idx: usize,
    session_search_only_matches: bool,
    /// Scroll to the active match once its card can be laid out.
    scroll_to_match: bool,
    /// Marker rail of the transcript as last drawn.
    timeline: timeline::Timeline,
    pending_fetches: usize,

    memories: Vec<MemoryItem>,
    selected_memory: usize,
    memories_scroll: f32,
    last_memories_vp_h: f32,
    memory_body_scroll: f32,
    confirm_delete_mid: Option<String>,

    burn_window: String,
    burn: BurnSummary,
    burn_scroll: f32,
    pricing: PricingInfo,

    cluster_scroll: f32,
    updater: updater::UpdaterState,

    transport_label: String,
    last_latency_us: u64,
    status_msg: String,
    status_is_err: bool,
}

impl KirokuDesktop {
    fn new(auto_fetch: bool) -> Self {
        let hub = std::env::var("KIROKU_HUB_URL")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| LOCAL_ABI_URI.into())
            .trim_end_matches('/')
            .to_string();

        Self::with_worker(HubWorker::spawn(), hub, auto_fetch)
    }

    fn with_worker(worker: HubWorker, hub: String, auto_fetch: bool) -> Self {
        if auto_fetch {
            let _ = worker.tx.send(WorkerCmd::RefreshAll {
                hub: hub.clone(),
                hub_name: "local".into(),
                query: String::new(),
                agent: String::new(),
                repo: String::new(),
                collection: String::new(),
                burn_window: "30d".into(),
            });
        }

        Self {
            worker,
            active_tab: 0,
            nav_expanded: true,
            theme_preset: ThemePreset::OmatsuriSumi,
            active_hub_url: hub,
            active_hub_name: local_cluster_name(),
            connected: false,
            peers: Vec::new(),
            hub_dropdown_open: false,
            search_query: String::new(),
            search_cursor: 0,
            search_focused: false,
            search_navigated: false,
            reset_selection: false,
            tag_suggest_idx: 0,
            sessions_rules: Rc::default(),
            memories_rules: Rc::default(),
            find_rules: Rc::default(),
            agent_filter: String::new(),
            repo_filter: String::new(),
            collection_filter: String::new(),
            facets: ScopeFacets::default(),
            agent_dropdown_open: false,
            repo_dropdown_open: false,
            confirm_clean: false,
            sessions: Vec::new(),
            total_matching_sessions: 0,
            selected_session: 0,
            multi_selected: HashSet::new(),
            selection_anchor: None,
            drag_select_anchor: None,
            drag_select_base: HashSet::new(),
            drag_select_add: true,
            suppress_row_open: false,
            confirm_bulk_nuke: false,
            sessions_scroll: 0.0,
            last_sessions_vp_h: 600.0,
            sessions_row_pitch: 59.0,
            detail_open: false,
            detail_mode: DetailOpenMode::Side,
            detail_session_id: String::new(),
            events: Vec::new(),
            total_session_events: 0,
            has_more_events: false,
            loading_more_events: false,
            events_scroll: 0.0,
            raw_mode: false,
            transcript_newest_first: false,
            expanded_events: HashSet::new(),
            cached_cards: Vec::new(),
            cached_card_width: 0.0,
            cards_dirty: true,
            confirm_nuke_sid: None,
            session_search_query: String::new(),
            session_search_cursor: 0,
            session_search_focused: false,
            session_search_events: Vec::new(),
            session_search_total: 0,
            session_search_idx: 0,
            session_search_only_matches: true,
            scroll_to_match: false,
            timeline: timeline::Timeline::default(),
            pending_fetches: if auto_fetch { 1 } else { 0 },
            memories: Vec::new(),
            selected_memory: 0,
            memories_scroll: 0.0,
            last_memories_vp_h: 600.0,
            memory_body_scroll: 0.0,
            confirm_delete_mid: None,
            burn_window: "30d".into(),
            burn: BurnSummary::default(),
            burn_scroll: 0.0,
            pricing: PricingInfo::default(),
            cluster_scroll: 0.0,
            updater: updater::UpdaterState::new(auto_fetch),
            transport_label: "Direct ABI".into(),
            last_latency_us: 0,
            status_msg: "Opening local SQLite WAL store…".into(),
            status_is_err: false,
        }
    }

    fn load_sync_for_offscreen(&mut self, agent: &str) {
        self.agent_filter = agent.to_string();
        let (cluster, peers, facets, sessions, total, events, memories, burn, pricing, lat) =
            load_local_snapshot_sync(&self.search_query, &self.agent_filter, &self.burn_window);
        self.active_hub_name = cluster;
        self.peers = peers;
        self.facets = facets;
        self.connected = true;
        self.sessions = sessions;
        self.total_matching_sessions = total;
        self.selected_session = 0;
        self.detail_session_id = self
            .sessions
            .first()
            .map(|s| s.session_id.clone())
            .unwrap_or_default();
        self.total_session_events = events.len();
        self.has_more_events = false;
        self.loading_more_events = false;
        self.events = events;
        self.memories = memories;
        self.selected_memory = 0;
        self.burn = burn;
        self.pricing = pricing;
        self.last_latency_us = lat;
        self.transport_label = "Direct ABI".into();
        self.cards_dirty = true;
        self.status_msg = format!(
            "{} · {} sessions · Direct ABI ({})",
            self.active_hub_name,
            self.total_matching_sessions,
            format_latency_us(lat)
        );
        self.status_is_err = false;
    }

    fn drain_worker(&mut self) {
        if let Some((message, is_error)) = self.updater.drain() {
            self.status_msg = message;
            self.status_is_err = is_error;
        }
        while let Ok(ev) = self.worker.rx.try_recv() {
            match ev {
                WorkerEvent::Superseded => {
                    self.pending_fetches = self.pending_fetches.saturating_sub(1);
                }
                WorkerEvent::PeersLoaded {
                    cluster_name,
                    peers,
                } => {
                    if !cluster_name.is_empty() && self.active_hub_url == LOCAL_ABI_URI {
                        self.active_hub_name = cluster_name;
                    }
                    self.peers = peers;
                }
                WorkerEvent::FacetsLoaded { facets } => {
                    self.facets = facets;
                }
                WorkerEvent::PeerCountsUpdated {
                    url,
                    sessions_total,
                    memories_total,
                } => {
                    for p in &mut self.peers {
                        if p.url == url || (url == LOCAL_ABI_URI && p.is_self) {
                            p.sessions_total = Some(sessions_total);
                            p.memories_total = Some(memories_total);
                        }
                    }
                }
                WorkerEvent::SessionsLoaded {
                    connected,
                    sessions,
                    total_matching,
                    latency_us,
                    transport,
                    error,
                } => {
                    self.pending_fetches = self.pending_fetches.saturating_sub(1);
                    self.connected = connected;
                    self.last_latency_us = latency_us;
                    self.transport_label = transport;
                    self.total_matching_sessions = total_matching;
                    let prev_sid = self
                        .sessions
                        .get(self.selected_session)
                        .map(|s| s.session_id.clone());
                    self.sessions = sessions;
                    let position =
                        |id: &str| self.sessions.iter().position(|s| s.session_id == id);
                    // An open transcript keeps its session selected so header and events agree.
                    let keep = if self.detail_open {
                        position(&self.detail_session_id)
                    } else if self.reset_selection {
                        None
                    } else {
                        prev_sid.as_deref().and_then(position)
                    };
                    self.selected_session = keep.unwrap_or(0);
                    self.reset_selection = false;
                    if self.sessions.is_empty() {
                        self.detail_session_id.clear();
                        self.events.clear();
                        self.total_session_events = 0;
                        self.has_more_events = false;
                        self.loading_more_events = false;
                        self.session_search_events.clear();
                        self.session_search_total = 0;
                        self.session_search_idx = 0;
                        self.cached_cards.clear();
                        self.cards_dirty = true;
                    }
                    if let Some(err) = error {
                        self.status_msg = err;
                        self.status_is_err = true;
                    } else {
                        let count_str = if self.sessions.len() < self.total_matching_sessions {
                            format!(
                                "showing {} of {} sessions",
                                self.sessions.len(),
                                self.total_matching_sessions
                            )
                        } else {
                            format!("{} sessions", self.sessions.len())
                        };
                        self.status_msg = format!(
                            "{} · {} · {} ({})",
                            self.active_hub_name,
                            count_str,
                            self.transport_label,
                            format_latency_us(self.last_latency_us)
                        );
                        self.status_is_err = false;
                    }
                }
                WorkerEvent::DetailLoaded {
                    session_id,
                    events,
                    total_events,
                    append,
                    newest_first,
                    has_more,
                    latency_us,
                } => {
                    self.pending_fetches = self.pending_fetches.saturating_sub(1);
                    if self
                        .sessions
                        .get(self.selected_session)
                        .is_some_and(|s| s.session_id == session_id)
                        || self.detail_session_id.is_empty()
                    {
                        let wrong_end = newest_first != self.transcript_newest_first;
                        if append && (wrong_end || !self.loading_more_events) {
                            // Requested before the transcript was reloaded; it no longer adjoins it.
                            continue;
                        }
                        if wrong_end && has_more {
                            // A partial page from the other end must not pass as the newest/oldest.
                            self.fetch_detail(session_id);
                            continue;
                        }
                        let switched = self.detail_session_id != session_id;
                        self.detail_session_id = session_id;
                        self.total_session_events = total_events;
                        self.has_more_events = has_more;
                        self.loading_more_events = false;
                        if append {
                            // Either way the new cards go below the ones already displayed.
                            let mut page = events;
                            if newest_first {
                                let first = self.events.first().map_or(i64::MAX, |e| e.seq);
                                page.retain(|e| e.seq < first);
                                page.append(&mut self.events);
                                self.events = page;
                            } else {
                                let last = self.events.last().map_or(-1, |e| e.seq);
                                page.retain(|e| e.seq > last);
                                self.events.append(&mut page);
                            }
                            self.cached_cards.resize_with(self.events.len(), || None);
                        } else {
                            self.events = events;
                            self.events_scroll = 0.0;
                            self.expanded_events.clear();
                            self.cached_cards.clear();
                            self.cards_dirty = true;
                            if switched {
                                self.trigger_session_search();
                            } else {
                                self.scroll_to_match = !self.session_search_events.is_empty();
                            }
                        }
                        self.last_latency_us = latency_us;
                    }
                }
                WorkerEvent::SessionSearchLoaded {
                    session_id,
                    query,
                    events,
                    total_matches,
                    latency_us,
                } => {
                    self.pending_fetches = self.pending_fetches.saturating_sub(1);
                    if session_id == self.detail_session_id && query == self.session_search_query {
                        self.session_search_events = events;
                        self.session_search_total = total_matches;
                        self.session_search_idx = 0;
                        self.events_scroll = 0.0;
                        self.scroll_to_match = total_matches > 0;
                        self.cached_cards.clear();
                        self.cards_dirty = true;
                        self.last_latency_us = latency_us;
                    }
                }
                WorkerEvent::MemoriesLoaded { memories } => {
                    self.memories = memories;
                    if self.selected_memory >= self.memories.len() {
                        self.selected_memory = 0;
                    }
                }
                WorkerEvent::BurnLoaded { burn } => {
                    self.burn = burn;
                }
                WorkerEvent::PricingLoaded { pricing } => {
                    self.pricing = pricing;
                }
                WorkerEvent::Toast { message, is_error } => {
                    self.status_msg = message;
                    self.status_is_err = is_error;
                }
            }
        }
    }

    fn trigger_refresh(&mut self) {
        self.confirm_nuke_sid = None;
        self.confirm_delete_mid = None;
        self.confirm_clean = false;
        let _ = self.worker.tx.send(WorkerCmd::RefreshAll {
            hub: self.active_hub_url.clone(),
            hub_name: self.active_hub_name.clone(),
            query: self.search_query.clone(),
            agent: self.agent_filter.clone(),
            repo: self.repo_filter.clone(),
            collection: self.collection_filter.clone(),
            burn_window: self.burn_window.clone(),
        });
    }

    fn select_hub(&mut self, url: String, name: String) {
        let trimmed = url.trim_end_matches('/').to_string();
        if trimmed.is_empty() {
            return;
        }
        self.active_hub_url = trimmed;
        if !name.is_empty() {
            self.active_hub_name = name;
        }
        self.hub_dropdown_open = false;
        self.agent_dropdown_open = false;
        self.repo_dropdown_open = false;
        self.repo_filter.clear();
        self.collection_filter.clear();
        self.confirm_clean = false;
        self.sessions_scroll = 0.0;
        self.events_scroll = 0.0;
        self.selected_session = 0;
        self.events.clear();
        self.total_session_events = 0;
        self.has_more_events = false;
        self.loading_more_events = false;
        self.cached_cards.clear();
        self.cards_dirty = true;
        self.detail_open = false;
        self.multi_selected.clear();
        self.confirm_bulk_nuke = false;
        self.confirm_nuke_sid = None;
        self.status_msg = format!("Switching hub -> {}…", self.active_hub_name);
        self.status_is_err = false;
        self.trigger_refresh();
    }

    /// Header Nuke click: refuses in-use sessions, otherwise arms and then confirms.
    fn press_nuke(&mut self, session: &SessionItem) {
        if is_session_protected(session) {
            self.confirm_nuke_sid = None;
            self.status_msg = "Cannot nuke active running session".into();
            self.status_is_err = true;
        } else if self.confirm_nuke_sid.as_deref() == Some(session.session_id.as_str()) {
            self.confirm_nuke_sid = None;
            self.detail_open = false;
            self.multi_selected.remove(&session.session_id);
            let _ = self.worker.tx.send(WorkerCmd::NukeSession {
                hub: self.active_hub_url.clone(),
                session_id: session.session_id.clone(),
                query: self.search_query.clone(),
                agent: self.agent_filter.clone(),
                repo: self.repo_filter.clone(),
                collection: self.collection_filter.clone(),
                burn_window: self.burn_window.clone(),
            });
        } else {
            self.confirm_nuke_sid = Some(session.session_id.clone());
            self.status_msg = "Click Confirm to nuke session with tombstone".into();
            self.status_is_err = false;
        }
    }

    /// Selected session IDs that may be nuked, and how many selected ones are in use.
    /// Rows outside the loaded list have no known status here; the worker checks those.
    fn split_selected_for_nuke(&self) -> (Vec<String>, usize) {
        let active = active_session_ids();
        let status: HashMap<&str, &str> = self
            .sessions
            .iter()
            .map(|s| (s.session_id.as_str(), s.status.as_str()))
            .collect();
        let nukable: Vec<String> = self
            .multi_selected
            .iter()
            .filter(|id| {
                let st = status.get(id.as_str()).copied().unwrap_or("");
                !is_protected_session(id, st, &active)
            })
            .cloned()
            .collect();
        let protected = self.multi_selected.len() - nukable.len();
        (nukable, protected)
    }

    /// Bulk Nuke click: blocks when everything is in use, otherwise arms and then confirms.
    fn press_bulk_nuke(&mut self) {
        let (ids, protected) = self.split_selected_for_nuke();
        let n = ids.len();
        let skip_note = if protected > 0 {
            format!(" (skipping {protected} active)")
        } else {
            String::new()
        };
        if ids.is_empty() {
            self.confirm_bulk_nuke = false;
            self.status_msg = "Selected session(s) are currently running — cannot nuke".into();
            self.status_is_err = true;
        } else if self.confirm_bulk_nuke {
            self.multi_selected.clear();
            self.confirm_bulk_nuke = false;
            self.detail_open = false;
            let _ = self.worker.tx.send(WorkerCmd::NukeSessions {
                hub: self.active_hub_url.clone(),
                session_ids: ids,
                skipped: protected,
                query: self.search_query.clone(),
                agent: self.agent_filter.clone(),
                repo: self.repo_filter.clone(),
                collection: self.collection_filter.clone(),
                burn_window: self.burn_window.clone(),
            });
            self.status_msg = format!("Nuking {n} sessions with tombstones{skip_note}…");
            self.status_is_err = false;
        } else {
            self.confirm_bulk_nuke = true;
            self.status_msg = format!("Click Confirm to nuke {n} selected sessions{skip_note}");
            self.status_is_err = false;
        }
    }

    fn select_session(&mut self, idx: usize) {
        if idx >= self.sessions.len() {
            return;
        }
        self.selected_session = idx;
        self.confirm_nuke_sid = None;
        // Scroll into view
        let row_pitch = self.sessions_row_pitch;
        let item_top = idx as f32 * row_pitch;
        let item_bot = item_top + row_pitch;
        if item_top < self.sessions_scroll {
            self.sessions_scroll = item_top;
        } else if item_bot > self.sessions_scroll + self.last_sessions_vp_h - 12.0 {
            self.sessions_scroll = (item_bot - self.last_sessions_vp_h + 16.0).max(0.0);
        }

        let sid = self.sessions[idx].session_id.clone();
        if sid != self.detail_session_id {
            self.detail_session_id = sid.clone();
            self.events.clear();
            self.total_session_events = 0;
            self.has_more_events = false;
            self.loading_more_events = false;
            self.cached_cards.clear();
            self.cards_dirty = true;
            self.events_scroll = 0.0;
            self.session_search_events.clear();
            self.session_search_total = 0;
            self.session_search_idx = 0;
            self.fetch_detail(sid);
            // Seed in-session find with the transcript part of the global query so hits show at once.
            let seed = self.find_seed();
            if !seed.is_empty() {
                self.set_find_query(seed);
                self.session_search_only_matches = true;
            }
            self.trigger_session_search();
        } else if self.session_search_query.trim().is_empty() {
            let seed = self.find_seed();
            if !seed.is_empty() {
                self.set_find_query(seed);
                self.session_search_only_matches = true;
                self.trigger_session_search();
            }
        }
    }

    /// Loads the first page of a transcript from the end that is displayed at the top.
    fn fetch_detail(&mut self, session_id: String) {
        self.pending_fetches += 1;
        let _ = self.worker.tx.send(WorkerCmd::FetchDetail {
            hub: self.active_hub_url.clone(),
            session_id,
            newest_first: self.transcript_newest_first,
        });
    }

    fn set_transcript_order(&mut self, newest_first: bool) {
        if self.transcript_newest_first == newest_first {
            return;
        }
        self.transcript_newest_first = newest_first;
        self.events_scroll = 0.0;
        self.session_search_idx = 0;
        self.scroll_to_match = !self.session_search_events.is_empty();
        self.cached_cards.clear();
        self.cards_dirty = true;
        if self.has_more_events {
            // Only one end of the session is loaded, and it is the wrong one now.
            self.events.clear();
            self.has_more_events = false;
            self.loading_more_events = false;
            self.fetch_detail(self.detail_session_id.clone());
        }
        self.status_msg = format!(
            "Transcript order -> {} first",
            if newest_first { "Newest" } else { "Oldest" }
        );
        self.status_is_err = false;
    }

    fn find_seed(&self) -> String {
        ParsedQuery::parse(&self.search_query, Domain::Sessions).event_seed()
    }

    fn set_find_query(&mut self, query: String) {
        self.session_search_cursor = query.chars().count();
        self.session_search_query = query;
    }

    fn set_search_query(&mut self, query: String) {
        self.search_cursor = query.chars().count();
        self.search_query = query;
        self.trigger_search();
    }

    /// Re-parses the queries whose text changed.
    fn sync_rules(&mut self) {
        if self.sessions_rules.raw() != self.search_query {
            let parse = |d| Rc::new(ParsedQuery::parse(&self.search_query, d));
            self.sessions_rules = parse(Domain::Sessions);
            self.memories_rules = parse(Domain::Memories);
        }
        if self.find_rules.raw() != self.session_search_query {
            self.find_rules = Rc::new(ParsedQuery::parse(
                &self.session_search_query,
                Domain::Events,
            ));
        }
    }

    /// Domain of the list that the shared search box currently filters.
    fn search_domain(&self) -> Domain {
        if self.active_tab == 1 {
            Domain::Memories
        } else {
            Domain::Sessions
        }
    }

    /// Edits whichever search box has focus and re-runs its search if the text changed.
    fn edit_focused_query(&mut self, edit: impl FnOnce(&mut String, &mut usize)) {
        let in_session = self.session_search_focused;
        let (query, cursor) = if in_session {
            (&mut self.session_search_query, &mut self.session_search_cursor)
        } else {
            (&mut self.search_query, &mut self.search_cursor)
        };
        let before = query.clone();
        edit(query, cursor);
        if *query == before {
            return;
        }
        if in_session {
            self.trigger_session_search();
        } else {
            self.trigger_search();
        }
    }

    /// The tag token under the cursor with its completions; `None` when nothing is left to complete.
    fn tag_suggestions(&self) -> Option<(TagInput, Vec<(String, usize)>)> {
        if !self.search_focused || self.active_tab > 1 {
            return None;
        }
        let domain = self.search_domain();
        let input = search::tag_input_at(&self.search_query, self.search_cursor, domain)?;
        let items = search::suggest_tags(&self.facets.known_tags(domain), &input.prefix, 5);
        let complete = matches!(&items[..], [(t, _)] if t.eq_ignore_ascii_case(&input.prefix));
        (!complete).then_some((input, items))
    }

    fn accept_tag_suggestion(&mut self, input: &TagInput, tag: &str) {
        let (query, cursor) = search::accept_tag(&self.search_query, input, tag);
        self.search_query = query;
        self.search_cursor = cursor;
        self.trigger_search();
    }

    fn toggle_tag_filter(&mut self, tag: &str) {
        let query = search::toggle_tag(&self.search_query, tag, self.search_domain());
        self.set_search_query(query);
    }

    fn move_list_selection(&mut self, down: bool) {
        let step = |cur: usize, len: usize| {
            if down {
                (cur + 1 < len).then_some(cur + 1)
            } else {
                cur.checked_sub(1)
            }
        };
        if self.active_tab == 0 {
            if let Some(i) = step(self.selected_session, self.sessions.len()) {
                self.select_session(i);
            }
        } else if self.active_tab == 1 {
            if let Some(i) = step(self.selected_memory, self.memories.len()) {
                self.select_memory(i);
            }
        }
    }

    fn trigger_session_search(&mut self) {
        self.events_scroll = 0.0;
        self.session_search_idx = 0;
        self.scroll_to_match = false;
        self.cached_cards.clear();
        self.cards_dirty = true;
        self.sync_rules();
        if self.find_rules.is_empty() {
            self.session_search_events.clear();
            self.session_search_total = 0;
            return;
        }
        if !self.detail_session_id.is_empty() {
            self.pending_fetches += 1;
            let _ = self.worker.tx.send(WorkerCmd::SearchSessionEvents {
                hub: self.active_hub_url.clone(),
                session_id: self.detail_session_id.clone(),
                query: self.session_search_query.clone(),
            });
        }
    }

    /// Moves to another matching event, wrapping around, in both `Matches` and `All` modes.
    fn jump_session_match(&mut self, delta: isize) {
        let n = self.session_search_events.len();
        if n == 0 {
            return;
        }
        let cur = self.session_search_idx.min(n - 1) as isize;
        self.session_search_idx = (cur + delta).rem_euclid(n as isize) as usize;
        self.scroll_to_match = true;
    }

    /// Maps a display position to its index in a `len`-long ascending slice, or back: the mapping
    /// is its own inverse. Everything that relates cards to events goes through here.
    fn display_index(&self, i: usize, len: usize) -> usize {
        if self.transcript_newest_first && i < len {
            len - 1 - i
        } else {
            i
        }
    }

    /// Position of the active match among the displayed cards, if its event is loaded.
    fn active_match_card(&self) -> Option<usize> {
        let hits = &self.session_search_events;
        let hit = self.display_index(self.session_search_idx, hits.len());
        let seq = hits.get(hit)?.seq;
        if self.using_session_search_filter() {
            Some(self.session_search_idx)
        } else {
            let i = self.events.iter().position(|e| e.seq == seq)?;
            Some(self.display_index(i, self.events.len()))
        }
    }

    fn request_more_events(&mut self) {
        if !self.has_more_events || self.loading_more_events {
            return;
        }
        let newest_first = self.transcript_newest_first;
        let edge = if newest_first {
            self.events.first()
        } else {
            self.events.last()
        };
        if let Some(cursor) = edge.map(|e| e.seq) {
            self.loading_more_events = true;
            self.pending_fetches += 1;
            let _ = self.worker.tx.send(WorkerCmd::FetchMoreEvents {
                hub: self.active_hub_url.clone(),
                session_id: self.detail_session_id.clone(),
                cursor,
                newest_first,
            });
        }
    }

    /// Applies a pending jump with the real card width, so the offset is exact. In `All` mode a match
    /// beyond the loaded pages keeps the jump pending while further pages are fetched.
    fn apply_match_scroll(&mut self, card_w: f32, viewport_h: f32) {
        if !self.scroll_to_match {
            return;
        }
        let Some(idx) = self.active_match_card() else {
            self.scroll_to_match = self.has_more_events && !self.session_search_events.is_empty();
            self.request_more_events();
            return;
        };
        self.scroll_to_card(idx, card_w, viewport_h);
    }

    /// Scrolls card `idx` to the top of the viewport, replacing any pending match jump.
    fn scroll_to_card(&mut self, idx: usize, card_w: f32, viewport_h: f32) {
        self.scroll_to_match = false;
        self.prepare_card_slots(card_w);
        let mut y = 0.0f32;
        let mut below = 0.0f32;
        for i in 0..self.cached_cards.len() {
            // Cards after the target are laid out too, so the scroll range is not underestimated.
            if i >= idx && below > viewport_h {
                break;
            }
            self.materialize_card(i, card_w);
            let h = self.cached_cards[i]
                .as_ref()
                .map_or(108.0, |c| c.total_height)
                + 10.0;
            if i < idx {
                y += h;
            } else {
                below += h;
            }
        }
        self.events_scroll = y;
    }

    fn using_session_search_filter(&self) -> bool {
        !self.find_rules.is_empty() && self.session_search_only_matches
    }

    fn active_display_events_len(&self) -> usize {
        if self.using_session_search_filter() {
            self.session_search_events.len()
        } else {
            self.events.len()
        }
    }

    fn active_display_event(&self, idx: usize) -> Option<&EventItem> {
        let shown = if self.using_session_search_filter() {
            &self.session_search_events
        } else {
            &self.events
        };
        shown.get(self.display_index(idx, shown.len()))
    }

    /// Timeline markers of the displayed cards, top to bottom.
    fn timeline_markers(&self) -> Vec<timeline::Marker> {
        let matches: HashSet<i64> = if self.find_rules.is_empty() {
            HashSet::new()
        } else {
            self.session_search_events.iter().map(|e| e.seq).collect()
        };
        let shown = (0..self.active_display_events_len()).filter_map(|i| self.active_display_event(i));
        timeline::collect(shown, |seq| matches.contains(&seq))
    }

    fn select_memory(&mut self, idx: usize) {
        if idx >= self.memories.len() {
            return;
        }
        self.selected_memory = idx;
        self.memory_body_scroll = 0.0;
        self.confirm_delete_mid = None;
        let row_pitch = 54.0;
        let item_top = idx as f32 * row_pitch;
        let item_bot = item_top + row_pitch;
        if item_top < self.memories_scroll {
            self.memories_scroll = item_top;
        } else if item_bot > self.memories_scroll + self.last_memories_vp_h - 12.0 {
            self.memories_scroll = (item_bot - self.last_memories_vp_h + 16.0).max(0.0);
        }
    }

    fn set_agent_filter(&mut self, agent: &str) {
        self.agent_dropdown_open = false;
        if self.agent_filter == agent {
            return;
        }
        self.agent_filter = agent.to_string();
        self.sessions_scroll = 0.0;
        self.selected_session = 0;
        let _ = self.worker.tx.send(WorkerCmd::FetchSessions {
            hub: self.active_hub_url.clone(),
            query: self.search_query.clone(),
            agent: self.agent_filter.clone(),
            repo: self.repo_filter.clone(),
            collection: self.collection_filter.clone(),
        });
    }

    fn set_repo_filter(&mut self, repo: &str) {
        self.repo_dropdown_open = false;
        if self.repo_filter == repo {
            return;
        }
        self.repo_filter = repo.to_string();
        self.sessions_scroll = 0.0;
        self.selected_session = 0;
        let _ = self.worker.tx.send(WorkerCmd::FetchSessions {
            hub: self.active_hub_url.clone(),
            query: self.search_query.clone(),
            agent: self.agent_filter.clone(),
            repo: self.repo_filter.clone(),
            collection: self.collection_filter.clone(),
        });
    }

    fn trigger_search(&mut self) {
        self.sync_rules();
        self.search_navigated = false;
        self.reset_selection = true;
        self.tag_suggest_idx = 0;
        self.memories_scroll = 0.0;
        self.selected_memory = 0;
        self.sessions_scroll = 0.0;
        self.selected_session = 0;
        self.pending_fetches += 1;
        let _ = self.worker.tx.send(WorkerCmd::FetchSessions {
            hub: self.active_hub_url.clone(),
            query: self.search_query.clone(),
            agent: self.agent_filter.clone(),
            repo: self.repo_filter.clone(),
            collection: self.collection_filter.clone(),
        });
        let _ = self.worker.tx.send(WorkerCmd::FetchMemories {
            hub: self.active_hub_url.clone(),
            query: self.search_query.clone(),
        });
    }

    /// Search box plus, only when needed, tag completions, rule chips and the parse error.
    /// Returns the height used (38 when idle).
    fn render_search_header(
        &mut self,
        ui: &mut Ui<'_>,
        (x, y, w): (f32, f32, f32),
        placeholder: &str,
        enabled: bool,
    ) -> f32 {
        let p = SearchPalette::new(&ui.theme);
        let resp = search_box(
            ui,
            Rect::new(x, y, w, 30.0),
            &mut self.search_query,
            &mut self.search_cursor,
            placeholder,
            self.search_focused && enabled,
            enabled,
        );
        if resp.pressed {
            self.search_focused = true;
            self.session_search_focused = false;
        }
        if resp.cleared {
            self.trigger_search();
        }

        let mut bottom = y + 30.0;
        let mut accepted = None;
        if let Some((input, items)) = self.tag_suggestions().filter(|_| enabled) {
            bottom += 4.0;
            if items.is_empty() {
                ui.canvas.draw_text(
                    "No matching tags yet — type tag:<name> or #tag",
                    Rect::new(x + 4.0, bottom, w - 8.0, 18.0),
                    TextStyle::Caption,
                    TextAlign::Left,
                    true,
                    p.muted,
                );
                bottom += 18.0;
            }
            let active = self.tag_suggest_idx.min(items.len().saturating_sub(1));
            for (i, (tag, count)) in items.iter().enumerate() {
                let row = Rect::new(x, bottom, w, 24.0);
                let hov = ui.is_hovered(row);
                if i == active || hov {
                    ui.canvas.fill_rect(row, p.bg_selected);
                }
                if i == active {
                    ui.canvas
                        .fill_rect(Rect::new(row.x, row.y, 3.0, row.h), p.focus);
                }
                let (label_r, count_r) = row.inset_xy(12.0, 0.0).split_right(40.0, 6.0);
                ui.canvas.draw_text(
                    &format!("#{tag}"),
                    label_r,
                    TextStyle::BodySingleLine,
                    TextAlign::Left,
                    true,
                    p.text,
                );
                ui.canvas.draw_text(
                    &count.to_string(),
                    count_r,
                    TextStyle::Mono,
                    TextAlign::Right,
                    true,
                    p.muted,
                );
                if ui.clicked(row) {
                    accepted = Some((input.clone(), tag.clone()));
                }
                bottom += 24.0;
            }
        }

        let domain = self.search_domain();
        let rules = match domain {
            Domain::Memories => self.memories_rules.clone(),
            _ => self.sessions_rules.clone(),
        };
        let mut removed = None;
        // Skipped for the one frame in which the box was just cleared.
        if rules.raw() == self.search_query {
            if !rules.chips.is_empty() {
                bottom += 6.0;
                removed = chip_row(ui, Rect::new(x, bottom, w, CHIP_H), &rules.chips, enabled);
                bottom += CHIP_H;
            }
            if let Some(err) = &rules.error {
                bottom += 2.0;
                ui.canvas.draw_text(
                    err,
                    Rect::new(x + 4.0, bottom, w - 8.0, 18.0),
                    TextStyle::Caption,
                    TextAlign::Left,
                    true,
                    p.error,
                );
                bottom += 18.0;
            }
        }

        // Pressing anywhere else drops focus; completions and chips belong to the box.
        if ui.input.mouse_just_pressed
            && !Rect::new(x, y, w, bottom - y).contains(ui.input.mouse_x, ui.input.mouse_y)
        {
            self.search_focused = false;
        }
        if let Some((input, tag)) = accepted {
            self.accept_tag_suggestion(&input, &tag);
        } else if let Some(i) = removed {
            let query = search::remove_token(&self.search_query, &rules.chips[i].span, domain);
            self.set_search_query(query);
        }
        bottom + 8.0 - y
    }

    fn prepare_card_slots(&mut self, card_w: f32) {
        let len = self.active_display_events_len();
        if self.cards_dirty || (self.cached_card_width - card_w).abs() >= 2.0 {
            self.cached_card_width = card_w;
            self.cards_dirty = false;
            self.cached_cards.clear();
            self.cached_cards.resize_with(len, || None);
        } else if self.cached_cards.len() != len {
            self.cached_cards.resize_with(len, || None);
        }
    }

    fn materialize_card(&mut self, idx: usize, card_w: f32) {
        let len = self.active_display_events_len();
        if idx >= len
            || self
                .cached_cards
                .get(idx)
                .and_then(|c| c.as_ref())
                .is_some()
        {
            return;
        }
        let inner_w = (card_w - 30.0).max(120.0);
        let body_cols = (inner_w / 6.45).max(24.0) as usize;
        let mono_cols = ((inner_w - 18.0) / 7.05).max(20.0) as usize;

        let Some(ev) = self.active_display_event(idx).cloned() else {
            return;
        };
        let is_expanded = self.expanded_events.contains(&ev.seq);
        let rules = self.find_rules.clone();
        let focus_hit = !is_expanded && rules.has_highlights();
        // When expanded OR when centering a collapsed preview on a search hit, parse un-clamped!
        let parsed: ParsedEvent = parse_event(&ev, self.raw_mode, is_expanded || focus_hit);
        let raw_txt = ev.content_text.as_deref().unwrap_or("");
        let raw_len = raw_txt.len();
        let raw_lines = raw_txt.lines().count();
        let can_expand = if self.raw_mode {
            raw_len > 220
        } else {
            raw_len > 280 || raw_lines > 8 || parsed.blocks.len() > 3
        };

        let mut measured_blocks = Vec::with_capacity(parsed.blocks.len());
        let mut body_h = 0.0f32;
        let max_blocks = if is_expanded { 80 } else { 6 };

        for mut b in parsed.blocks.into_iter().take(max_blocks) {
            if focus_hit {
                b = focus_block_on_match(b, &rules);
            }
            let h = measure_block_height(&b, body_cols, mono_cols, is_expanded);
            body_h += h + 6.0;
            measured_blocks.push(PreparedBlock { block: b, height: h });
        }
        if body_h > 0.0 {
            body_h -= 6.0;
        }
        let footer_h = if can_expand { 24.0 } else { 0.0 };
        let total_height = 30.0 + body_h + 12.0 + footer_h;
        self.cached_cards[idx] = Some(PreparedCard {
            seq: ev.seq,
            header: parsed.header,
            timestamp: format_hms(ev.created_at),
            is_user: parsed.is_user,
            is_error: parsed.is_error,
            is_muted: parsed.is_muted,
            blocks: measured_blocks,
            total_height,
            can_expand,
            is_expanded,
        });
    }

    fn render_session_telemetry_bar(&mut self, ui: &mut Ui<'_>, bar: Rect, s: &SessionItem) {
        let c = ui.theme.colors;
        ui.canvas.fill_rect(bar, c.bg_surface);
        ui.hairline_h(bar.x, bar.right(), bar.y + 0.5);

        let inner = bar.inset_xy(16.0, 6.0);
        let (row1, row2) = inner.split_top(20.0, 4.0);

        // Row 1: status dot + agent + model + node/cluster + age   |   Copy ID · Refresh · Web
        let (r1_left, r1_btns) = row1.split_right(216.0, 10.0);
        let st_col = if s.status == "running" {
            c.success
        } else if s.error_count > 0 {
            c.warning
        } else {
            c.text_muted
        };
        ui.canvas
            .fill_circle(r1_left.x + 4.0, r1_left.y + r1_left.h * 0.5, 3.5, st_col);
        let cluster_lbl = s
            .node_cluster
            .as_deref()
            .unwrap_or(&self.active_hub_name);
        let r1_txt = format!(
            "{}  ·  {}  ·  {}  ·  {} ({})  ·  {} ago",
            s.status,
            s.agent_kind,
            s.model_primary.as_deref().unwrap_or("-"),
            s.host_label(),
            cluster_lbl,
            format_relative_time(s.updated_at),
        );
        ui.canvas.draw_text(
            &r1_txt,
            Rect::new(r1_left.x + 14.0, r1_left.y, (r1_left.w - 14.0).max(20.0), r1_left.h),
            TextStyle::Mono,
            TextAlign::Left,
            true,
            c.text_primary,
        );

        let b3 = r1_btns.hsplit_equal(3, 5.0);
        if ui.button(b3[0], "Copy ID", ButtonVariant::Secondary) {
            let _ = self.worker.tx.send(WorkerCmd::CopyText {
                text: s.session_id.clone(),
                toast: format!("Copied {}", truncate_chars(&s.session_id, 36)),
            });
        }
        if ui.button(b3[1], "Refresh", ButtonVariant::Secondary) {
            self.trigger_refresh();
        }
        if ui.button(b3[2], "Web UI", ButtonVariant::Ghost) {
            if let Some(web_url) = web_ui_url(&self.active_hub_url) {
                let _ = Command::new("xdg-open").arg(&web_url).spawn();
            } else {
                self.status_msg =
                    "Set KIROKU_WEB_URL, KIROKU_HUB_URL, or KIROKU_LISTEN to open Web UI".into();
                self.status_is_err = false;
            }
        }

        // Row 2: Turns · Tools · Errors · Tokens In · Tokens Out · Cache Read · Est. Cost   |   Transport · Latency
        let (r2_left, r2_right) = row2.split_right(170.0, 10.0);
        let r2_txt = format!(
            "{} turns  ·  {} tools  ·  {} err  ·  In {}  ·  Out {}  ·  Cache {}  ·  Est. {}",
            s.turn_count,
            s.tool_call_count,
            s.error_count,
            format_compact_int(s.tokens_input),
            format_compact_int(s.tokens_output),
            format_compact_int(s.tokens_cache_read),
            format_micros_usd(s.cost_usd_micros),
        );
        ui.canvas.draw_text(
            &r2_txt,
            r2_left,
            TextStyle::Mono,
            TextAlign::Left,
            true,
            c.text_secondary,
        );
        let hub_meta = format!(
            "{} · {}",
            if self.active_hub_url == LOCAL_ABI_URI {
                "Direct ABI"
            } else {
                "Peer"
            },
            format_latency_us(self.last_latency_us),
        );
        ui.canvas.draw_text(
            &hub_meta,
            r2_right,
            TextStyle::Mono,
            TextAlign::Right,
            true,
            c.text_muted,
        );
    }

    fn render_transcript_panel(
        &mut self,
        ui: &mut Ui<'_>,
        pane: Rect,
        is_popup: bool,
        is_focus: bool,
    ) {
        let c = ui.theme.colors;
        if is_popup {
            ui.canvas
                .draw_soft_shadow(pane, ui.theme.radius.lg, ui.theme.is_dark);
            ui.canvas
                .fill_rounded_rect(pane, ui.theme.radius.lg, c.bg_canvas);
            ui.canvas
                .stroke_rounded_rect(pane, ui.theme.radius.lg, 1.0, c.border_strong);
        } else {
            ui.canvas.fill_rect(pane, c.bg_canvas);
        }

        let Some(sel_session) = self.sessions.get(self.selected_session).cloned() else {
            ui.canvas.draw_text(
                "Select a session to inspect its transcript",
                pane.inset_xy(24.0, 24.0),
                TextStyle::BodySingleLine,
                TextAlign::Center,
                true,
                c.text_muted,
            );
            return;
        };

        // Top Header (auto-stacks cleanly on narrow half-screen panes so title & Handoff never clip!)
        let compact_hdr = pane.w < 820.0;
        let hdr_h = if compact_hdr { 92.0 } else { 68.0 };
        let (hdr, rest_after_hdr) = pane.split_top(hdr_h, 0.0);
        let find_err = self.find_rules.error.clone();
        let find_h = if find_err.is_some() { 60.0 } else { 40.0 };
        let (find_bar, rest_after_find) = rest_after_hdr.split_top(find_h, 0.0);
        let (body, telemetry_bar) = rest_after_find.split_bottom(56.0, 0.0);
        ui.hairline_h(hdr.x, hdr.right(), hdr.bottom() - 0.5);

        let h_in = hdr.inset_xy(16.0, 9.0);
        let (title_col, right_ctrl) = if compact_hdr {
            let (top_row, bot_row) = h_in.split_top(38.0, 6.0);
            let (back_r, tcol) = if is_focus {
                top_row.split_left(92.0, 10.0)
            } else {
                (Rect::default(), top_row)
            };
            if is_focus {
                if ui.button(
                    Rect::new(back_r.x, back_r.y + 4.0, back_r.w, 28.0),
                    "← Sessions",
                    ButtonVariant::Secondary,
                ) {
                    self.detail_open = false;
                }
            }
            (tcol, Rect::new(bot_row.x, bot_row.y - 8.0, bot_row.w, 40.0))
        } else {
            let (back_r, rest_hdr) = if is_focus {
                h_in.split_left(92.0, 10.0)
            } else {
                (Rect::default(), h_in)
            };
            if is_focus {
                if ui.button(
                    Rect::new(back_r.x, back_r.y + 10.0, back_r.w, 28.0),
                    "← Sessions",
                    ButtonVariant::Secondary,
                ) {
                    self.detail_open = false;
                }
            }
            let close_w: f32 = if is_focus { 0.0 } else { 32.0 };
            let ctrl_w: f32 = (410.0 + close_w).min((rest_hdr.w * 0.68).max(260.0));
            rest_hdr.split_right(ctrl_w, 12.0)
        };
        let (t1, t2) = title_col.split_top(22.0, 2.0);
        ui.canvas.draw_text(
            &sel_session.clean_title(),
            t1,
            TextStyle::Title,
            TextAlign::Left,
            true,
            c.text_primary,
        );
        // The order switch sits on the subtitle row, which has room left at every pane width.
        let (t2, order_r) = t2.split_right(112.0, 8.0);
        let order_y = order_r.y + ((order_r.h - 20.0) * 0.5).max(-1.0);
        let order_rects = Rect::new(order_r.x, order_y, order_r.w, 20.0).hsplit_equal(2, 2.0);
        for (r, label, newest) in [
            (order_rects[0], "Oldest", false),
            (order_rects[1], "Newest", true),
        ] {
            if quiet_tab_chip(ui, r, label, self.transcript_newest_first == newest) {
                self.set_transcript_order(newest);
            }
        }
        let (t2, tags_r) = if sel_session.tags.is_empty() {
            (t2, Rect::default())
        } else {
            t2.split_left((t2.w * 0.5).min(150.0), 8.0)
        };
        let rules = self.sessions_rules.clone();
        if let Some(tag) = tag_badges(ui, tags_r, &sel_session.tags, 6, &rules, true).clicked {
            self.toggle_tag_filter(&tag);
        }
        let ev_count_str = if self.total_session_events > 0 {
            format!(
                "{} / {}{}",
                self.events.len(),
                self.total_session_events,
                if t2.w < 130.0 { "" } else { " events loaded" }
            )
        } else {
            format!("{} turns", sel_session.turn_count)
        };
        ui.canvas.draw_text(
            &ev_count_str,
            t2,
            TextStyle::Caption,
            TextAlign::Left,
            true,
            c.text_muted,
        );

        let (ctrl_main, close_slot) = if is_focus {
            (right_ctrl, Rect::default())
        } else {
            right_ctrl.split_right(28.0, 6.0)
        };
        if !is_focus {
            if ui.button(
                Rect::new(close_slot.x, close_slot.y + 10.0, 28.0, 28.0),
                "×",
                ButtonVariant::Ghost,
            ) {
                self.detail_open = false;
            }
        }

        // Generous untruncated right-most actions next to Blocks | JSONL!
        let (mode_box, actions_box) = ctrl_main.split_left(112.0, 10.0);
        let mode_rects =
            Rect::new(mode_box.x, mode_box.y + 10.0, mode_box.w, 28.0).hsplit_equal(2, 2.0);
        if quiet_tab_chip(ui, mode_rects[0], "Blocks", !self.raw_mode) && self.raw_mode {
            self.raw_mode = false;
            self.cards_dirty = true;
            self.events_scroll = 0.0;
        }
        if quiet_tab_chip(ui, mode_rects[1], "JSONL", self.raw_mode) && !self.raw_mode {
            self.raw_mode = true;
            self.cards_dirty = true;
            self.events_scroll = 0.0;
        }

        // Explicit proportional widths so "Handoff" NEVER truncates to "Han..."
        let ay = actions_box.y + 10.0;
        let gap = 5.0;
        let aw = (actions_box.w - gap * 3.0).max(120.0);
        let w_pin = aw * 0.21;
        let w_han = aw * 0.31;
        let w_frk = aw * 0.22;
        let w_nuk = (aw - w_pin - w_han - w_frk).max(42.0);
        let r_pin = Rect::new(actions_box.x, ay, w_pin, 28.0);
        let r_han = Rect::new(r_pin.right() + gap, ay, w_han, 28.0);
        let r_frk = Rect::new(r_han.right() + gap, ay, w_frk, 28.0);
        let r_nuk = Rect::new(r_frk.right() + gap, ay, w_nuk, 28.0);

        if ui.button(
            r_pin,
            if sel_session.pinned { "Unpin" } else { "Pin" },
            ButtonVariant::Secondary,
        ) {
            let _ = self.worker.tx.send(WorkerCmd::TogglePin {
                hub: self.active_hub_url.clone(),
                session_id: sel_session.session_id.clone(),
                pinned: !sel_session.pinned,
                query: self.search_query.clone(),
                agent: self.agent_filter.clone(),
                repo: self.repo_filter.clone(),
                collection: self.collection_filter.clone(),
            });
        }
        if ui.button(r_han, "Handoff", ButtonVariant::Secondary) {
            let _ = self.worker.tx.send(WorkerCmd::CopyHandoff {
                hub: self.active_hub_url.clone(),
                session_id: sel_session.session_id.clone(),
            });
        }
        if ui.button(r_frk, "Fork", ButtonVariant::Secondary) {
            let _ = self.worker.tx.send(WorkerCmd::ForkSession {
                hub: self.active_hub_url.clone(),
                session_id: sel_session.session_id.clone(),
                query: self.search_query.clone(),
                agent: self.agent_filter.clone(),
                repo: self.repo_filter.clone(),
                collection: self.collection_filter.clone(),
            });
        }
        let nuke_clicked = if is_session_protected(&sel_session) {
            self.confirm_nuke_sid = None;
            protected_button(ui, r_nuk, "In Use")
        } else {
            let confirming =
                self.confirm_nuke_sid.as_deref() == Some(sel_session.session_id.as_str());
            ui.button(
                r_nuk,
                if confirming { "Confirm" } else { "Nuke" },
                ButtonVariant::Danger,
            )
        };
        if nuke_clicked {
            self.press_nuke(&sel_session);
        }

        // In-Session Find Bar (searches ALL events in this session via direct SQLite WAL ABI!)
        ui.canvas.fill_rect(find_bar, c.bg_surface);
        ui.hairline_h(find_bar.x, find_bar.right(), find_bar.bottom() - 0.5);
        let pal = SearchPalette::new(&ui.theme);
        let (fb_in, err_r) = find_bar.inset_xy(16.0, 5.0).split_top(30.0, 2.0);
        if let Some(err) = &find_err {
            ui.canvas.draw_text(
                err,
                err_r,
                TextStyle::Caption,
                TextAlign::Left,
                true,
                pal.error,
            );
        }
        let has_sq = !self.find_rules.is_empty();
        // Counter + arrows always stay; the Matches | All switch needs a wider pane.
        let show_filter = fb_in.w > 400.0;
        let (sfind_r, sfind_ctrl) = if has_sq {
            fb_in.split_right(if show_filter { 272.0 } else { 142.0 }, 8.0)
        } else {
            (fb_in, Rect::default())
        };
        let resp = search_box(
            ui,
            sfind_r,
            &mut self.session_search_query,
            &mut self.session_search_cursor,
            "Find in session · /regex/ · role:user · -not (Ctrl+F)",
            self.session_search_focused,
            true,
        );
        if resp.pressed {
            self.session_search_focused = true;
            self.search_focused = false;
        } else if ui.input.mouse_just_pressed
            && !fb_in.contains(ui.input.mouse_x, ui.input.mouse_y)
            && self.timeline.hit(ui.input.mouse_x, ui.input.mouse_y).is_none()
        {
            self.session_search_focused = false;
        }
        if resp.cleared {
            self.trigger_session_search();
        }

        if has_sq {
            let (cnt_r, nav_r) = sfind_ctrl.split_left(66.0, 8.0);
            let hits = self.session_search_events.len();
            let cnt_txt = if find_err.is_some() {
                "error".to_string()
            } else if hits == 0 {
                "0 hits".to_string()
            } else {
                format!("{}/{}", self.session_search_idx + 1, self.session_search_total)
            };
            ui.canvas.draw_text(
                &cnt_txt,
                cnt_r,
                TextStyle::Mono,
                TextAlign::Right,
                true,
                if find_err.is_some() {
                    pal.error
                } else if hits > 0 {
                    pal.accent_text
                } else {
                    pal.muted
                },
            );
            let (arrows_r, filt_r) = nav_r.split_left(68.0, 8.0);
            let ab = arrows_r.hsplit_equal(2, 4.0);
            if nav_button(ui, ab[0], "↑", hits > 0) {
                self.jump_session_match(-1);
            }
            if nav_button(ui, ab[1], "↓", hits > 0) {
                self.jump_session_match(1);
            }
            if show_filter {
                let mf = filt_r.hsplit_equal(2, 2.0);
                if quiet_tab_chip(ui, mf[0], "Matches", self.session_search_only_matches)
                    && !self.session_search_only_matches
                {
                    self.session_search_only_matches = true;
                    self.events_scroll = 0.0;
                    self.scroll_to_match = true;
                    self.cached_cards.clear();
                    self.cards_dirty = true;
                }
                if quiet_tab_chip(ui, mf[1], "All", !self.session_search_only_matches)
                    && self.session_search_only_matches
                {
                    self.session_search_only_matches = false;
                    self.events_scroll = 0.0;
                    self.scroll_to_match = true;
                    self.cached_cards.clear();
                    self.cards_dirty = true;
                }
            }
        }

        // Virtual Lazy-Loaded Blocks (or matching blocks when In-Session Find is active!)
        let display_len = self.active_display_events_len();
        let using_match_filter = self.using_session_search_filter();
        let rules = self.find_rules.clone();
        let hi_bg = c.accent.with_alpha(if ui.theme.is_dark { 0.34 } else { 0.24 });
        let markers = self.timeline_markers();
        let rail = timeline::rail_rect(body).filter(|_| !markers.is_empty());
        let pad_x = 18.0;
        let rail_w = if rail.is_some() { timeline::RAIL_W } else { 0.0 };
        let card_w = (body.w - pad_x * 2.0 - 10.0 - rail_w).max(160.0);
        self.prepare_card_slots(card_w);
        self.apply_match_scroll(card_w, body.h);
        let active_card = self.active_match_card();

        const EST_CARD_H: f32 = 108.0;
        let footer_extra = if !using_match_filter && (self.has_more_events || self.loading_more_events) {
            44.0
        } else {
            24.0
        };

        // Pass 1: Materialize ONLY cards intersecting viewport + 420dp overscan (true virtual lazy-loading!)
        let mut probe_y = body.y + 12.0 - self.events_scroll;
        let overscan = 420.0;
        for i in 0..display_len {
            let h = self.cached_cards[i]
                .as_ref()
                .map(|c| c.total_height)
                .unwrap_or(EST_CARD_H);
            if probe_y + h >= body.y - overscan && probe_y <= body.bottom() + overscan {
                self.materialize_card(i, card_w);
            }
            let actual_h = self.cached_cards[i]
                .as_ref()
                .map(|c| c.total_height)
                .unwrap_or(EST_CARD_H);
            probe_y += actual_h + 10.0;
        }

        let total_h: f32 = self
            .cached_cards
            .iter()
            .map(|slot| slot.as_ref().map(|c| c.total_height).unwrap_or(EST_CARD_H) + 10.0)
            .sum::<f32>()
            + footer_extra;

        let ev_scroll =
            ui.apply_scroll(anim_id("events_scroll"), body, &mut self.events_scroll, total_h);

        // Auto-fetch next 60-event SQLite page when scrolled within 320dp of the bottom (only in All mode)
        if !using_match_filter
            && ev_scroll + body.h >= total_h - 320.0
        {
            self.request_more_events();
        }

        let mut toggled_expand_idx: Option<(usize, i64)> = None;
        let mut visible_cards = 0..0;
        ui.canvas.push_clip(body);
        if display_len == 0 {
            let empty_msg = if let Some(err) = &find_err {
                err.clone()
            } else if using_match_filter {
                format!("No events in this session match \"{}\"", self.session_search_query.trim())
            } else if self.total_session_events > 0 {
                "Loading transcript…".into()
            } else {
                "No transcript events recorded".into()
            };
            ui.canvas.draw_text(
                &empty_msg,
                body.inset_xy(24.0, 24.0),
                TextStyle::BodySingleLine,
                TextAlign::Left,
                false,
                c.text_muted,
            );
        } else {
            let mut cy = body.y + 12.0 - ev_scroll;
            for i in 0..display_len {
                let h = self.cached_cards[i]
                    .as_ref()
                    .map(|card| card.total_height)
                    .unwrap_or(EST_CARD_H);
                let cr = Rect::new(body.x + pad_x, cy, card_w, h);
                if cr.bottom() >= body.y - 10.0 && cr.y <= body.bottom() + 10.0 {
                    if self.cached_cards[i].is_none() {
                        self.materialize_card(i, card_w);
                    }
                    if let Some(card) = &self.cached_cards[i] {
                        let cr = Rect::new(body.x + pad_x, cy, card_w, card.total_height);
                        let card_hov = card.can_expand
                            && ui.is_hovered(cr)
                            && body.contains(ui.input.mouse_x, ui.input.mouse_y);
                        let is_active_match = active_card == Some(i);

                        let stripe_col = if is_active_match || card.is_user {
                            c.accent
                        } else if card.is_error {
                            c.danger
                        } else if card_hov {
                            c.accent
                        } else if card.is_muted {
                            c.border
                        } else {
                            c.border_strong
                        };
                        let hdr_col = if is_active_match || card.is_user {
                            c.accent
                        } else if card.is_error {
                            c.danger
                        } else if card.is_muted {
                            c.text_muted
                        } else {
                            c.text_secondary
                        };

                        ui.canvas.push_clip(cr);
                        ui.canvas.fill_rounded_rect(
                            cr,
                            ui.theme.radius.sm,
                            if card_hov { c.bg_hover } else { c.bg_surface },
                        );
                        ui.canvas.stroke_rounded_rect(
                            cr,
                            ui.theme.radius.sm,
                            if is_active_match { 1.5 } else { 1.0 },
                            if is_active_match {
                                c.accent
                            } else if card_hov {
                                c.border_strong
                            } else {
                                c.border
                            },
                        );
                        ui.canvas
                            .fill_rect(Rect::new(cr.x, cr.y, 2.5, cr.h), stripe_col);

                        // Clean card header: #seq ROLE · tool  |  HH:MM:SS (highlighted when matching!)
                        let inner_x = cr.x + 14.0;
                        let inner_w = (cr.w - 26.0).max(0.0);
                        let hdr_r = Rect::new(inner_x, cr.y + 7.0, inner_w, 18.0);
                        let (hl, hr) = hdr_r.split_right(64.0, 8.0);
                        ui.canvas.draw_text_highlighted(
                            &card.header,
                            hl,
                            TextStyle::Mono,
                            TextAlign::Left,
                            true,
                            hdr_col,
                            &rules.needles_for(&card.header, &[Field::Role]),
                            hi_bg,
                        );
                        if !card.timestamp.is_empty() {
                            ui.canvas.draw_text(
                                &card.timestamp,
                                hr,
                                TextStyle::Mono,
                                TextAlign::Right,
                                true,
                                c.text_muted,
                            );
                        }

                        let mut by = cr.y + 30.0;
                        for pb in &card.blocks {
                            let br = Rect::new(inner_x, by, inner_w, pb.height);
                            paint_block(
                                ui,
                                br,
                                &pb.block,
                                card.is_muted,
                                &rules,
                                hi_bg,
                            );
                            by += pb.height + 6.0;
                        }

                        // Click-whole-card expand/collapse quiet bottom affordance bar
                        if card.can_expand {
                            let foot_r =
                                Rect::new(cr.x + 3.0, cr.bottom() - 22.0, cr.w - 4.0, 21.0);
                            ui.hairline_h(cr.x + 10.0, cr.right() - 10.0, foot_r.y);
                            let cue = if card.is_expanded {
                                "− Click block to collapse"
                            } else if self.raw_mode {
                                "+ Click block for full JSONL"
                            } else {
                                "+ Click block to expand"
                            };
                            ui.canvas.draw_text(
                                cue,
                                foot_r,
                                TextStyle::Caption,
                                TextAlign::Center,
                                true,
                                if card_hov {
                                    c.text_primary
                                } else {
                                    c.text_muted
                                },
                            );
                            if ui.clicked(cr) && body.contains(ui.input.mouse_x, ui.input.mouse_y) {
                                toggled_expand_idx = Some((i, card.seq));
                            }
                        }
                        ui.canvas.pop_clip();
                    }
                }
                let step_h = self.cached_cards[i]
                    .as_ref()
                    .map(|card| card.total_height)
                    .unwrap_or(EST_CARD_H);
                if cy < body.bottom() && cy + step_h > body.y {
                    if visible_cards.is_empty() {
                        visible_cards.start = i;
                    }
                    visible_cards.end = i + 1;
                }
                cy += step_h + 10.0;
            }

            if !using_match_filter && (self.has_more_events || self.loading_more_events) {
                let foot_msg = if self.loading_more_events {
                    format!(
                        "Loading next chunk… ({} / {} events)",
                        self.events.len(),
                        self.total_session_events.max(self.events.len())
                    )
                } else {
                    format!(
                        "Showing {} of {} events · scroll to load more",
                        self.events.len(),
                        self.total_session_events.max(self.events.len())
                    )
                };
                ui.canvas.draw_text(
                    &foot_msg,
                    Rect::new(body.x + pad_x, cy + 4.0, card_w, 24.0),
                    TextStyle::Caption,
                    TextAlign::Center,
                    true,
                    c.text_muted,
                );
            }
        }

        // Conversation timeline rail, above the cards so its preview covers them
        self.timeline = rail.map_or_else(Default::default, |rail| timeline::Timeline {
            rail,
            ticks: timeline::layout(&markers, rail, |card| {
                visible_cards.contains(&card) || active_card == Some(card)
            }),
        });
        let popover_open =
            self.hub_dropdown_open || self.agent_dropdown_open || self.repo_dropdown_open;
        let hovered = if ui.input.mouse_inside && !popover_open {
            self.timeline.hit(ui.input.mouse_x, ui.input.mouse_y)
        } else {
            None
        };
        timeline::draw_ticks(ui, &self.timeline, hovered);
        let hovered_tick = hovered.map(|i| self.timeline.ticks[i]);
        if let Some(tick) = hovered_tick {
            if let Some(ev) = self.active_display_event(tick.marker.card) {
                timeline::draw_preview(ui, body, self.timeline.rail, tick.y, ev);
            }
        }
        ui.canvas.pop_clip();

        if let Some(tick) = hovered_tick.filter(|_| ui.input.mouse_just_released) {
            self.scroll_to_card(tick.marker.card, card_w, body.h);
            *ui.needs_anim_frame = true;
        }

        if let Some((idx, seq)) = toggled_expand_idx {
            if !self.expanded_events.remove(&seq) {
                self.expanded_events.insert(seq);
            }
            if idx < self.cached_cards.len() {
                self.cached_cards[idx] = None;
            }
        }

        self.render_session_telemetry_bar(ui, telemetry_bar, &sel_session);
    }

    fn render_sessions(&mut self, ui: &mut Ui<'_>, area: Rect, _info: &FrameInfo, _slide_y: f32) {
        let c = ui.theme.colors;

        // Focus mode (or Side mode on narrow tiled windows <760dp): full-canvas transcript with `← Sessions`
        let effective_focus = self.detail_open
            && (self.detail_mode == DetailOpenMode::Focus
                || (self.detail_mode == DetailOpenMode::Side && area.w < 760.0));
        if effective_focus {
            self.render_transcript_panel(ui, area, false, true);
            return;
        }

        // Main view = Sessions list! In `Side` mode when wide enough and a session is open, split left + right.
        let show_side = self.detail_open && self.detail_mode == DetailOpenMode::Side;
        let show_popup = self.detail_open && self.detail_mode == DetailOpenMode::Popup;
        let any_dropdown =
            self.hub_dropdown_open || self.agent_dropdown_open || self.repo_dropdown_open;
        let (list_pane, side_pane) = if show_side {
            let lw = (area.w * 0.30).clamp(300.0, 360.0);
            area.split_left(lw, 0.0)
        } else {
            (area, Rect::default())
        };

        // 1. MAIN SESSIONS LIST PANE
        ui.canvas.fill_rect(list_pane, c.bg_surface);
        if show_side {
            ui.hairline_v(list_pane.right() - 0.5, list_pane.y, list_pane.bottom());
        }

        let wide_main = !show_side && list_pane.w >= 540.0;
        let pad = if wide_main { 18.0 } else { 10.0 };
        let inner_w = (list_pane.w - pad * 2.0).max(0.0);
        let mut y = list_pane.y + 12.0;

        // 1a. Top Row: Cluster Dropdown + Open Mode switcher (`Side | Popup | Focus`)
        let (dd_r, mode_r) = if inner_w >= 420.0 {
            Rect::new(list_pane.x + pad, y, inner_w, 30.0).split_right(168.0, 10.0)
        } else {
            (Rect::new(list_pane.x + pad, y, inner_w, 30.0), Rect::default())
        };

        let dd_hov = !show_popup && ui.is_hovered(dd_r);
        ui.canvas.fill_rounded_rect(
            dd_r,
            ui.theme.radius.sm,
            if self.hub_dropdown_open {
                c.bg_active
            } else if dd_hov {
                c.bg_hover
            } else {
                c.bg_subtle
            },
        );
        ui.canvas.stroke_rounded_rect(
            dd_r,
            ui.theme.radius.sm,
            1.0,
            if self.hub_dropdown_open {
                c.border_strong
            } else {
                c.border
            },
        );
        let dot_col = if self.connected {
            c.text_primary
        } else {
            c.danger
        };
        ui.canvas
            .fill_circle(dd_r.x + 12.0, dd_r.y + dd_r.h * 0.5, 3.0, dot_col);
        let right_meta = format!(
            "{} · {} ▾",
            self.total_matching_sessions,
            self.peers.len().max(1)
        );
        let meta_w = (right_meta.len() as f32 * 6.8 + 10.0).clamp(64.0, 114.0);
        let name_r = Rect::new(
            dd_r.x + 22.0,
            dd_r.y,
            (dd_r.w - 22.0 - meta_w - 8.0).max(24.0),
            dd_r.h,
        );
        let meta_r = Rect::new(dd_r.right() - meta_w - 8.0, dd_r.y, meta_w, dd_r.h);
        ui.canvas.draw_text(
            &self.active_hub_name,
            name_r,
            TextStyle::BodyStrong,
            TextAlign::Left,
            true,
            c.text_primary,
        );
        ui.canvas.draw_text(
            &right_meta,
            meta_r,
            TextStyle::Mono,
            TextAlign::Right,
            true,
            c.text_muted,
        );
        if !show_popup && ui.clicked(dd_r) {
            self.hub_dropdown_open = !self.hub_dropdown_open;
            self.agent_dropdown_open = false;
            self.repo_dropdown_open = false;
            self.search_focused = false;
        }

        if mode_r.w > 10.0 {
            let mrects = Rect::new(mode_r.x, mode_r.y + 3.0, mode_r.w, 24.0).hsplit_equal(3, 3.0);
            for (idx, m) in [
                DetailOpenMode::Side,
                DetailOpenMode::Popup,
                DetailOpenMode::Focus,
            ]
            .into_iter()
            .enumerate()
            {
                if quiet_tab_chip(ui, mrects[idx], m.label(), self.detail_mode == m) && !show_popup
                {
                    self.detail_mode = m;
                    self.status_msg = format!("Session open style -> {}", m.label());
                    self.status_is_err = false;
                }
            }
        }
        y += 38.0;

        // 1b. Search box with its rule chips and tag completions
        y += self.render_search_header(
            ui,
            (list_pane.x + pad, y, inner_w),
            "Search sessions · /regex/ · #tag · agent:pi · -not",
            !any_dropdown && !show_popup,
        );

        // 1c. Scalable Dropdown Filter Bar (scales cleanly to N agents & N repos — zero horizontal chip overflow!)
        let filter_h = 26.0;
        let filter_row = Rect::new(list_pane.x + pad, y, inner_w, filter_h);
        let (left_dds, right_tools) = if wide_main {
            filter_row.split_right(166.0, 8.0)
        } else {
            (filter_row, Rect::default())
        };
        let dd_pair = left_dds.hsplit_equal(2, 6.0);
        let agent_dd_r = dd_pair[0];
        let repo_dd_r = dd_pair[1];

        let agent_lbl = if self.agent_filter.is_empty() {
            format!("Agent: All ({}) ▾", self.facets.agents.len())
        } else {
            format!("Agent: {} ▾", agent_display_name(&self.agent_filter))
        };
        if quiet_dropdown_trigger(
            ui,
            agent_dd_r,
            &agent_lbl,
            !self.agent_filter.is_empty(),
            self.agent_dropdown_open,
        ) && !show_popup
        {
            self.agent_dropdown_open = !self.agent_dropdown_open;
            self.hub_dropdown_open = false;
            self.repo_dropdown_open = false;
            self.search_focused = false;
        }

        let repo_lbl = if self.repo_filter.is_empty() {
            format!("Repo: All ({}) ▾", self.facets.repos.len())
        } else {
            format!("Repo: {} ▾", truncate_chars(&self.repo_filter, 16))
        };
        if quiet_dropdown_trigger(
            ui,
            repo_dd_r,
            &repo_lbl,
            !self.repo_filter.is_empty(),
            self.repo_dropdown_open,
        ) && !show_popup
        {
            self.repo_dropdown_open = !self.repo_dropdown_open;
            self.hub_dropdown_open = false;
            self.agent_dropdown_open = false;
            self.search_focused = false;
        }

        if wide_main {
            let tpair = right_tools.hsplit_equal(2, 6.0);
            let clean_lbl = if self.confirm_clean {
                "Confirm"
            } else {
                "Clean"
            };
            if ui.button(
                tpair[0],
                clean_lbl,
                if self.confirm_clean {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Secondary
                },
            ) && !show_popup
                && !any_dropdown
            {
                let execute = self.confirm_clean;
                self.confirm_clean = !execute;
                let _ = self.worker.tx.send(WorkerCmd::CleanupScratch {
                    hub: self.active_hub_url.clone(),
                    execute,
                    query: self.search_query.clone(),
                    agent: self.agent_filter.clone(),
                    repo: self.repo_filter.clone(),
                    collection: self.collection_filter.clone(),
                    burn_window: self.burn_window.clone(),
                });
            }

            if !self.sessions.is_empty() {
                let all_selected = self.multi_selected.len() == self.sessions.len();
                if quiet_tab_chip(
                    ui,
                    tpair[1],
                    if all_selected { "Clear" } else { "Select All" },
                    !self.multi_selected.is_empty(),
                ) && !show_popup
                    && !any_dropdown
                {
                    if all_selected {
                        self.multi_selected.clear();
                        self.confirm_bulk_nuke = false;
                    } else {
                        for s in &self.sessions {
                            self.multi_selected.insert(s.session_id.clone());
                        }
                    }
                }
            }
        }

        if mode_r.w <= 10.0 {
            y += filter_h + 6.0;
            let mrects = Rect::new(list_pane.x + pad, y, inner_w, 22.0).hsplit_equal(3, 3.0);
            for (idx, m) in [
                DetailOpenMode::Side,
                DetailOpenMode::Popup,
                DetailOpenMode::Focus,
            ]
            .into_iter()
            .enumerate()
            {
                if quiet_tab_chip(ui, mrects[idx], m.label(), self.detail_mode == m)
                    && !show_popup
                    && !any_dropdown
                {
                    self.detail_mode = m;
                }
            }
            y += 28.0;
        } else {
            y += filter_h + 10.0;
        }

        // 1d. Bulk Actions Bar (appears automatically whenever 1+ sessions are multi-selected!)
        if !self.multi_selected.is_empty() {
            let bar_r = Rect::new(list_pane.x + pad, y, inner_w, 34.0);
            ui.canvas
                .fill_rounded_rect(bar_r, ui.theme.radius.sm, c.bg_active);
            ui.canvas
                .stroke_rounded_rect(bar_r, ui.theme.radius.sm, 1.0, c.accent);

            let count = self.multi_selected.len();
            let bar_in = bar_r.inset_xy(10.0, 4.0);
            let (lbl_r, acts_r) = bar_in.split_left(86.0, 8.0);
            ui.canvas.draw_text(
                &format!("{count} selected"),
                lbl_r,
                TextStyle::BodyStrong,
                TextAlign::Left,
                true,
                c.accent,
            );
            let can_combine = count >= 2 && self.active_hub_url == LOCAL_ABI_URI;
            let btn_count = if can_combine { 6 } else { 5 };
            let (nukable, protected) = self.split_selected_for_nuke();
            let nukable = nukable.len();
            // A mixed selection needs the longer "Nuke 3 (1 live)" label, so Nuke spans two cells.
            let mixed = nukable > 0 && protected > 0;
            let mut bbtns = acts_r.hsplit_equal(btn_count + usize::from(mixed), 5.0);
            if mixed {
                let extra = bbtns.remove(btn_count - 1);
                let nuke = &mut bbtns[btn_count - 2];
                nuke.w = extra.right() - nuke.x;
            }
            let mut bi = 0;

            if can_combine {
                if ui.button(bbtns[bi], "Combine", ButtonVariant::Primary)
                    && !show_popup
                    && !any_dropdown
                {
                    let ordered_ids: Vec<String> = self
                        .sessions
                        .iter()
                        .filter(|s| self.multi_selected.contains(&s.session_id))
                        .map(|s| s.session_id.clone())
                        .collect();
                    let first_title = self
                        .sessions
                        .iter()
                        .find(|s| self.multi_selected.contains(&s.session_id))
                        .map(|s| s.clean_title())
                        .unwrap_or_else(|| "Combined Session".into());
                    let title = format!("Combined ({}): {}", ordered_ids.len(), first_title);
                    self.multi_selected.clear();
                    self.confirm_bulk_nuke = false;
                    let _ = self.worker.tx.send(WorkerCmd::CombineSessions {
                        hub: self.active_hub_url.clone(),
                        session_ids: ordered_ids,
                        title,
                        query: self.search_query.clone(),
                        agent: self.agent_filter.clone(),
                        repo: self.repo_filter.clone(),
                        collection: self.collection_filter.clone(),
                    });
                }
                bi += 1;
            }
            if ui.button(bbtns[bi], "Pin", ButtonVariant::Secondary)
                && !show_popup
                && !any_dropdown
            {
                let ids: Vec<String> = self.multi_selected.iter().cloned().collect();
                for sid in &ids {
                    let _ = self.worker.tx.send(WorkerCmd::TogglePin {
                        hub: self.active_hub_url.clone(),
                        session_id: sid.clone(),
                        pinned: true,
                        query: self.search_query.clone(),
                        agent: self.agent_filter.clone(),
                        repo: self.repo_filter.clone(),
                        collection: self.collection_filter.clone(),
                    });
                }
                self.status_msg = format!("Pinned {} sessions", ids.len());
                self.status_is_err = false;
                self.confirm_bulk_nuke = false;
            }
            bi += 1;
            if ui.button(bbtns[bi], "Unpin", ButtonVariant::Secondary)
                && !show_popup
                && !any_dropdown
            {
                let ids: Vec<String> = self.multi_selected.iter().cloned().collect();
                for sid in &ids {
                    let _ = self.worker.tx.send(WorkerCmd::TogglePin {
                        hub: self.active_hub_url.clone(),
                        session_id: sid.clone(),
                        pinned: false,
                        query: self.search_query.clone(),
                        agent: self.agent_filter.clone(),
                        repo: self.repo_filter.clone(),
                        collection: self.collection_filter.clone(),
                    });
                }
                self.status_msg = format!("Unpinned {} sessions", ids.len());
                self.status_is_err = false;
                self.confirm_bulk_nuke = false;
            }
            bi += 1;
            if ui.button(bbtns[bi], "Copy IDs", ButtonVariant::Secondary)
                && !show_popup
                && !any_dropdown
            {
                let mut ids: Vec<String> = self.multi_selected.iter().cloned().collect();
                ids.sort();
                let _ = self.worker.tx.send(WorkerCmd::CopyText {
                    text: ids.join("\n"),
                    toast: format!("Copied {} session IDs", ids.len()),
                });
            }
            bi += 1;
            let nuke_clicked = if nukable == 0 {
                self.confirm_bulk_nuke = false;
                protected_button(ui, bbtns[bi], "In Use")
            } else {
                let nuke_lbl = match (self.confirm_bulk_nuke, mixed) {
                    (true, true) => format!("Confirm Nuke {nukable}"),
                    (true, false) => format!("Confirm ({nukable})"),
                    (false, true) => format!("Nuke {nukable} ({protected} live)"),
                    (false, false) => format!("Nuke ({nukable})"),
                };
                ui.button(bbtns[bi], &nuke_lbl, ButtonVariant::Danger)
            };
            if nuke_clicked && !show_popup && !any_dropdown {
                self.press_bulk_nuke();
            }
            bi += 1;
            if ui.button(bbtns[bi], "Clear", ButtonVariant::Ghost) && !show_popup && !any_dropdown {
                self.multi_selected.clear();
                self.selection_anchor = None;
                self.confirm_bulk_nuke = false;
            }
            y += 42.0;
        }

        ui.hairline_h(list_pane.x, list_pane.right(), y - 1.0);

        // 1e. Scrollable Main Session List with Multi-Select Checkboxes + Highlighted Search Snippets!
        let list_vp = Rect::new(
            list_pane.x,
            y,
            list_pane.w - 1.0,
            (list_pane.bottom() - y).max(0.0),
        );
        self.last_sessions_vp_h = list_vp.h;
        let rules = self.sessions_rules.clone();
        let searching = rules.has_positive_text();
        let hi_bg = c.accent.with_alpha(if ui.theme.is_dark { 0.34 } else { 0.24 });
        let row_h = if searching { 78.0 } else { 56.0 };
        let row_gap = 3.0;
        self.sessions_row_pitch = row_h + row_gap;
        let content_h = self.sessions.len() as f32 * (row_h + row_gap) + 16.0;
        let scroll = if any_dropdown || show_popup {
            self.sessions_scroll
        } else {
            ui.apply_scroll(
                anim_id("sessions_scroll"),
                list_vp,
                &mut self.sessions_scroll,
                content_h,
            )
        };

        ui.canvas.push_clip(list_vp);
        if !self.connected && self.sessions.is_empty() {
            let empty_r = list_vp.inset_xy(18.0, 24.0);
            let is_local = self.active_hub_url == LOCAL_ABI_URI;
            ui.canvas.draw_text(
                if is_local {
                    "Local SQLite store unavailable"
                } else {
                    "Remote cluster peer offline"
                },
                Rect::new(empty_r.x, empty_r.y, empty_r.w, 22.0),
                TextStyle::Heading,
                TextAlign::Left,
                true,
                c.text_primary,
            );
            ui.canvas.draw_text(
                &self.active_hub_name,
                Rect::new(empty_r.x, empty_r.y + 24.0, empty_r.w, 18.0),
                TextStyle::Mono,
                TextAlign::Left,
                true,
                c.text_muted,
            );
            if is_local {
                let btn_r = Rect::new(empty_r.x, empty_r.y + 52.0, 172.0, 30.0);
                if ui.button(btn_r, "Start local services", ButtonVariant::Primary) {
                    let _ = self.worker.tx.send(WorkerCmd::StartLocalServer {
                        hub: self.active_hub_url.clone(),
                        query: self.search_query.clone(),
                        agent: self.agent_filter.clone(),
                        repo: self.repo_filter.clone(),
                        collection: self.collection_filter.clone(),
                    });
                }
            } else {
                let row_btns = Rect::new(empty_r.x, empty_r.y + 52.0, empty_r.w.min(260.0), 30.0)
                    .hsplit_equal(2, 8.0);
                if ui.button(row_btns[0], "Back to Local", ButtonVariant::Primary) {
                    self.select_hub(LOCAL_ABI_URI.into(), client::local_cluster_name());
                }
                if ui.button(row_btns[1], "Retry", ButtonVariant::Secondary) {
                    self.trigger_refresh();
                }
            }
        } else if self.sessions.is_empty() {
            let pal = SearchPalette::new(&ui.theme);
            ui.canvas.draw_text(
                rules.error.as_deref().unwrap_or("No sessions match filter"),
                list_vp.inset_xy(16.0, 24.0),
                TextStyle::BodySingleLine,
                TextAlign::Center,
                false,
                if rules.error.is_some() { pal.error } else { pal.muted },
            );
        } else {
            let mut next_opened = None;
            let mut clicked_tag: Option<String> = None;
            let mut toggle_check_idx: Option<usize> = None;
            let mut start_drag_info: Option<(usize, bool, bool)> = None;
            let mut hovered_row_idx: Option<usize> = None;
            let row_x = list_vp.x + pad;
            let row_w = (list_vp.w - pad * 2.0 - 8.0).max(0.0);
            let show_agent_in_sub = self.agent_filter.is_empty();
            let in_list_vp = list_vp.contains(ui.input.mouse_x, ui.input.mouse_y);

            // Auto-scroll smoothly when Shift+Dragging near top/bottom edge of session list!
            if self.drag_select_anchor.is_some() && ui.input.mouse_down {
                let edge = 36.0;
                let max_scroll = (content_h - list_vp.h).max(0.0);
                if ui.input.mouse_y < list_vp.y + edge && self.sessions_scroll > 0.0 {
                    self.sessions_scroll = (self.sessions_scroll - 10.0).max(0.0);
                    *ui.needs_anim_frame = true;
                } else if ui.input.mouse_y > list_vp.bottom() - edge
                    && self.sessions_scroll < max_scroll
                {
                    self.sessions_scroll = (self.sessions_scroll + 10.0).min(max_scroll);
                    *ui.needs_anim_frame = true;
                }
            }

            for (i, s) in self.sessions.iter().enumerate() {
                let ry = list_vp.y + 8.0 + (i as f32) * (row_h + row_gap) - scroll;
                if ry + row_h < list_vp.y - 4.0 || ry > list_vp.bottom() + 4.0 {
                    continue;
                }
                let rr = Rect::new(row_x, ry, row_w, row_h);
                let checked = self.multi_selected.contains(&s.session_id);
                let sel = i == self.selected_session;
                let hov = !any_dropdown && !show_popup && ui.is_hovered(rr) && in_list_vp;
                if hov {
                    hovered_row_idx = Some(i);
                }

                ui.canvas.push_clip(rr);
                if (sel && self.detail_open) || checked {
                    ui.canvas.fill_rounded_rect(rr, ui.theme.radius.sm, c.bg_active);
                    ui.canvas.fill_rounded_rect(
                        Rect::new(rr.x, rr.y + 8.0, 2.5, rr.h - 16.0),
                        1.0,
                        c.accent,
                    );
                } else if sel {
                    ui.canvas
                        .fill_rounded_rect(rr, ui.theme.radius.sm, c.bg_hover.with_alpha(0.6));
                    ui.canvas.fill_rounded_rect(
                        Rect::new(rr.x, rr.y + 12.0, 2.0, rr.h - 24.0),
                        1.0,
                        c.border_strong,
                    );
                } else if hov {
                    ui.canvas
                        .fill_rounded_rect(rr, ui.theme.radius.sm, c.bg_hover.with_alpha(0.75));
                }

                // Multi-select checkbox on the left of every session row
                let cb_hit = Rect::new(rr.x + 4.0, rr.y + 4.0, 30.0, rr.h - 8.0);
                let cb_box = Rect::new(rr.x + 12.0, rr.y + (rr.h - 16.0) * 0.5, 16.0, 16.0);
                let cb_hov = !show_popup && !any_dropdown && ui.is_hovered(cb_hit);
                ui.canvas.fill_rounded_rect(
                    cb_box,
                    3.0,
                    if checked { c.accent } else { c.bg_canvas },
                );
                ui.canvas.stroke_rounded_rect(
                    cb_box,
                    3.0,
                    1.0,
                    if checked {
                        c.accent
                    } else if cb_hov {
                        c.border_strong
                    } else {
                        c.border
                    },
                );
                if checked {
                    ui.canvas.draw_icon(IconKind::Check, cb_box, c.accent_fg);
                }

                let inner = Rect::new(
                    cb_hit.right() + 4.0,
                    rr.y + 7.0,
                    (rr.right() - cb_hit.right() - 16.0).max(40.0),
                    rr.h - 14.0,
                );
                let (top_r, rest_r) = inner.split_top(21.0, 3.0);
                let max_badges = if wide_main { 4 } else { 1 };
                let badges_w = badges_width(&s.tags, top_r.w * 0.45, max_badges);
                let (top_r, badges_r) = top_r.split_right(badges_w, 6.0);
                let on_list = !any_dropdown && !show_popup && in_list_vp;
                let badges = tag_badges(ui, badges_r, &s.tags, max_badges, &rules, on_list);
                if badges.clicked.is_some() {
                    clicked_tag = badges.clicked;
                }
                let (snip_r, bot_r) = if searching {
                    rest_r.split_top(20.0, 3.0)
                } else {
                    (Rect::default(), rest_r)
                };

                let title_str = if s.pinned {
                    format!("★ {}", s.clean_title())
                } else {
                    s.clean_title()
                };
                ui.canvas.draw_text_highlighted(
                    &title_str,
                    top_r,
                    if sel || hov || checked {
                        TextStyle::BodyStrong
                    } else {
                        TextStyle::BodySingleLine
                    },
                    TextAlign::Left,
                    true,
                    if sel || hov || checked {
                        c.text_primary
                    } else {
                        c.text_secondary
                    },
                    &rules.needles_for(&title_str, &[Field::Title]),
                    hi_bg,
                );

                // Highlighted important matching excerpt when searching!
                if searching {
                    ui.canvas.fill_rounded_rect(
                        Rect::new(snip_r.x, snip_r.y + 3.0, 2.0, (snip_r.h - 6.0).max(4.0)),
                        1.0,
                        c.accent.with_alpha(0.75),
                    );
                    let snip_inner = Rect::new(
                        snip_r.x + 8.0,
                        snip_r.y,
                        (snip_r.w - 8.0).max(20.0),
                        snip_r.h,
                    );
                    let (badge_r, excerpt_r) = if s.match_count > 0 {
                        let bw = if s.match_count >= 100 { 66.0 } else { 56.0 };
                        snip_inner.split_left(bw, 6.0)
                    } else {
                        (Rect::default(), snip_inner)
                    };
                    if s.match_count > 0 {
                        let hit_lbl = if s.match_count == 1 {
                            "1 hit".to_string()
                        } else {
                            format!("{} hits", s.match_count)
                        };
                        ui.canvas.draw_text(
                            &hit_lbl,
                            badge_r,
                            TextStyle::Mono,
                            TextAlign::Left,
                            true,
                            c.accent,
                        );
                    }
                    let excerpt_txt = s
                        .match_snippet
                        .as_deref()
                        .filter(|t| !t.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| {
                            format!(
                                "Matched in metadata ({} · {})",
                                s.repo_name.as_deref().unwrap_or(s.host_label()),
                                s.model_primary.as_deref().unwrap_or(s.short_agent_lower())
                            )
                        });
                    ui.canvas.draw_text_highlighted(
                        &excerpt_txt,
                        excerpt_r,
                        TextStyle::Caption,
                        TextAlign::Left,
                        true,
                        c.text_primary,
                        &rules.needles_for(&excerpt_txt, &[]),
                        hi_bg,
                    );
                }

                let cost_str = format_micros_usd(s.cost_usd_micros);
                let right_meta_w = if wide_main { 188.0 } else { 66.0 };
                let (meta_r, cost_r) = bot_r.split_right(right_meta_w, 8.0);
                let repo = s
                    .repo_name
                    .as_deref()
                    .filter(|v| !v.is_empty())
                    .unwrap_or_else(|| s.host_label());
                let rel = format_relative_time(s.updated_at);
                let mut parts: Vec<String> = Vec::with_capacity(6);
                if show_agent_in_sub {
                    parts.push(s.short_agent_lower().to_string());
                }
                parts.push(sanitize_single_line(repo, if wide_main { 36 } else { 20 }));
                if let Some(br) = s
                    .git_branch
                    .as_deref()
                    .filter(|b| !b.is_empty() && *b != "HEAD")
                {
                    parts.push(sanitize_single_line(br, 18));
                }
                if let Some(col) = s.collection.as_deref().filter(|v| !v.is_empty()) {
                    parts.push(format!("in {}", sanitize_single_line(col, 16)));
                }
                if wide_main {
                    if let Some(m) = s.model_primary.as_deref().filter(|v| !v.is_empty()) {
                        parts.push(sanitize_single_line(m, 26));
                    }
                }
                parts.push(rel);
                let meta_str = parts.join(" · ");
                ui.canvas.draw_text_highlighted(
                    &meta_str,
                    meta_r,
                    TextStyle::Caption,
                    TextAlign::Left,
                    true,
                    c.text_muted,
                    &rules.needles_for(
                        &meta_str,
                        &[
                            Field::Agent,
                            Field::Repo,
                            Field::Branch,
                            Field::Model,
                            Field::Collection,
                        ],
                    ),
                    hi_bg,
                );

                let right_str = if wide_main {
                    format!(
                        "{} turns · {} · {}",
                        s.turn_count,
                        format_compact_int(
                            s.tokens_input + s.tokens_output + s.tokens_cache_read
                        ),
                        cost_str
                    )
                } else {
                    cost_str
                };
                ui.canvas.draw_text(
                    &right_str,
                    cost_r,
                    TextStyle::Mono,
                    TextAlign::Right,
                    true,
                    if s.cost_usd_micros > 0 {
                        c.text_secondary
                    } else {
                        c.text_muted
                    },
                );
                ui.canvas.pop_clip();

                if on_list && !badges.hovered {
                    // Shift+Press (anywhere on row) OR press directly on checkbox starts Shift+Drag / Checkbox-Drag series pick!
                    if ui.input.mouse_just_pressed {
                        if ui.input.shift_down && rr.contains(ui.input.mouse_x, ui.input.mouse_y) {
                            start_drag_info = Some((i, true, !checked));
                        } else if cb_hit.contains(ui.input.mouse_x, ui.input.mouse_y) {
                            start_drag_info = Some((i, false, !checked));
                        } else if ui.input.ctrl_down && rr.contains(ui.input.mouse_x, ui.input.mouse_y)
                        {
                            toggle_check_idx = Some(i);
                            self.suppress_row_open = true;
                        }
                    } else if ui.clicked(rr) && !self.suppress_row_open {
                        if ui.clicked(cb_hit) {
                            toggle_check_idx = Some(i);
                        } else if !ui.input.shift_down && !ui.input.ctrl_down {
                            next_opened = Some(i);
                        }
                    }
                }
            }

            // Apply Shift+Drag / Shift+Click / Checkbox-Drag series selection!
            if let Some((pressed_idx, is_shift, want_add)) = start_drag_info {
                self.confirm_bulk_nuke = false;
                self.suppress_row_open = true;
                if is_shift {
                    let anchor = if !self.multi_selected.is_empty() {
                        self.selection_anchor.unwrap_or(pressed_idx)
                    } else {
                        pressed_idx
                    };
                    self.drag_select_anchor = Some(anchor);
                    self.drag_select_base = self.multi_selected.clone();
                    self.drag_select_add = true;
                    let lo = anchor.min(pressed_idx);
                    let hi = anchor.max(pressed_idx);
                    for s in &self.sessions[lo..=hi] {
                        self.multi_selected.insert(s.session_id.clone());
                    }
                    self.selection_anchor = Some(anchor);
                    self.selected_session = pressed_idx;
                } else {
                    self.drag_select_anchor = Some(pressed_idx);
                    self.drag_select_base = self.multi_selected.clone();
                    self.drag_select_add = want_add;
                    let sid = self.sessions[pressed_idx].session_id.clone();
                    if want_add {
                        self.multi_selected.insert(sid);
                    } else {
                        self.multi_selected.remove(&sid);
                    }
                    self.selection_anchor = Some(pressed_idx);
                    self.selected_session = pressed_idx;
                }
            } else if let Some(anchor) = self.drag_select_anchor {
                if ui.input.mouse_down {
                    // Map mouse_y to exact row index (even if cursor slides slightly past edge!)
                    let target_idx = hovered_row_idx.unwrap_or_else(|| {
                        let rel_y = ui.input.mouse_y - (list_vp.y + 8.0) + scroll;
                        let pitch = row_h + row_gap;
                        if rel_y <= 0.0 {
                            0
                        } else {
                            ((rel_y / pitch) as usize).min(self.sessions.len().saturating_sub(1))
                        }
                    });
                    let lo = anchor.min(target_idx);
                    let hi = anchor.max(target_idx);
                    self.multi_selected = self.drag_select_base.clone();
                    for s in &self.sessions[lo..=hi] {
                        if self.drag_select_add {
                            self.multi_selected.insert(s.session_id.clone());
                        } else {
                            self.multi_selected.remove(&s.session_id);
                        }
                    }
                    self.selected_session = target_idx;
                }
            }

            if let Some(idx) = toggle_check_idx {
                self.confirm_bulk_nuke = false;
                let sid = self.sessions[idx].session_id.clone();
                if !self.multi_selected.remove(&sid) {
                    self.multi_selected.insert(sid);
                }
                self.selection_anchor = Some(idx);
                self.selected_session = idx;
            }

            if !ui.input.mouse_down {
                if self.drag_select_anchor.is_some() {
                    self.drag_select_anchor = None;
                    self.drag_select_base.clear();
                }
                if ui.input.mouse_just_released {
                    self.suppress_row_open = false;
                }
            }

            if let Some(idx) = next_opened {
                self.selection_anchor = Some(idx);
                self.detail_open = true;
                self.select_session(idx);
            }
            if let Some(tag) = clicked_tag {
                self.toggle_tag_filter(&tag);
            }
        }
        ui.canvas.pop_clip();

        // 2. OPENED TRANSCRIPT (Side Drawer OR Centered Modal Popup!)
        if show_side {
            self.render_transcript_panel(ui, side_pane, false, false);
        } else if show_popup {
            ui.canvas.fill_rect(area, Color::rgba(0, 0, 0, 138));
            let mw = (area.w * 0.90).clamp(620.0, 1180.0);
            let mh = (area.h * 0.90).clamp(440.0, 860.0);
            let modal_r = Rect::new(
                area.x + (area.w - mw) * 0.5,
                area.y + (area.h - mh) * 0.5,
                mw,
                mh,
            );
            if ui.input.mouse_just_released
                && area.contains(ui.input.mouse_x, ui.input.mouse_y)
                && !modal_r.contains(ui.input.mouse_x, ui.input.mouse_y)
            {
                self.detail_open = false;
            } else {
                self.render_transcript_panel(ui, modal_r, true, false);
            }
        }

        // 3. FLOATING DROPDOWN POPOVERS (painted LAST so they sit cleanly above the list!)
        if self.agent_dropdown_open {
            let mut items: Vec<(String, String, usize)> = vec![(
                String::new(),
                "All Agents".into(),
                self.facets.total_sessions,
            )];
            for (k, n) in &self.facets.agents {
                items.push((k.clone(), agent_display_name(k).to_string(), *n));
            }
            if !self.agent_filter.is_empty()
                && !self.facets.agents.iter().any(|(k, _)| k == &self.agent_filter)
            {
                items.push((
                    self.agent_filter.clone(),
                    agent_display_name(&self.agent_filter).to_string(),
                    0,
                ));
            }
            let row_h = 30.0;
            let visible = items.len().clamp(1, 10);
            let pop_w = agent_dd_r.w.max(200.0);
            let pop_r = Rect::new(agent_dd_r.x, agent_dd_r.bottom() + 4.0, pop_w, visible as f32 * row_h + 10.0);
            ui.canvas.draw_soft_shadow(pop_r, ui.theme.radius.md, ui.theme.is_dark);
            ui.canvas.fill_rounded_rect(pop_r, ui.theme.radius.md, c.bg_surface);
            ui.canvas.stroke_rounded_rect(pop_r, ui.theme.radius.md, 1.0, c.border_strong);

            let mut chosen: Option<String> = None;
            for (i, (key, label, cnt)) in items.iter().take(10).enumerate() {
                let pr = Rect::new(pop_r.x + 4.0, pop_r.y + 5.0 + i as f32 * row_h, pop_r.w - 8.0, row_h - 2.0);
                let active = self.agent_filter == *key;
                let hov = ui.is_hovered(pr);
                if active {
                    ui.canvas.fill_rounded_rect(pr, ui.theme.radius.sm, c.bg_active);
                } else if hov {
                    ui.canvas.fill_rounded_rect(pr, ui.theme.radius.sm, c.bg_hover);
                }
                let pi = pr.inset_xy(10.0, 2.0);
                let (l, r) = pi.split_right(46.0, 6.0);
                ui.canvas.draw_text(
                    label,
                    l,
                    if active { TextStyle::BodyStrong } else { TextStyle::BodySingleLine },
                    TextAlign::Left,
                    true,
                    if active { c.text_primary } else { c.text_secondary },
                );
                ui.canvas.draw_text(
                    &cnt.to_string(),
                    r,
                    TextStyle::Mono,
                    TextAlign::Right,
                    true,
                    c.text_muted,
                );
                if ui.clicked(pr) {
                    chosen = Some(key.clone());
                }
            }
            if let Some(k) = chosen {
                self.set_agent_filter(&k);
            } else if ui.input.mouse_just_pressed
                && !pop_r.contains(ui.input.mouse_x, ui.input.mouse_y)
                && !agent_dd_r.contains(ui.input.mouse_x, ui.input.mouse_y)
            {
                self.agent_dropdown_open = false;
            }
        }

        if self.repo_dropdown_open {
            let mut items: Vec<(String, String, usize)> = vec![(
                String::new(),
                "All Repos".into(),
                self.facets.total_sessions,
            )];
            for (k, n) in &self.facets.repos {
                items.push((k.clone(), k.clone(), *n));
            }
            if !self.repo_filter.is_empty()
                && !self.facets.repos.iter().any(|(k, _)| k == &self.repo_filter)
            {
                items.push((self.repo_filter.clone(), self.repo_filter.clone(), 0));
            }
            let row_h = 30.0;
            let visible = items.len().clamp(1, 10);
            let pop_w = repo_dd_r.w.max(220.0);
            let pop_r = Rect::new(repo_dd_r.x, repo_dd_r.bottom() + 4.0, pop_w, visible as f32 * row_h + 10.0);
            ui.canvas.draw_soft_shadow(pop_r, ui.theme.radius.md, ui.theme.is_dark);
            ui.canvas.fill_rounded_rect(pop_r, ui.theme.radius.md, c.bg_surface);
            ui.canvas.stroke_rounded_rect(pop_r, ui.theme.radius.md, 1.0, c.border_strong);

            let mut chosen: Option<String> = None;
            for (i, (key, label, cnt)) in items.iter().take(10).enumerate() {
                let pr = Rect::new(pop_r.x + 4.0, pop_r.y + 5.0 + i as f32 * row_h, pop_r.w - 8.0, row_h - 2.0);
                let active = self.repo_filter == *key;
                let hov = ui.is_hovered(pr);
                if active {
                    ui.canvas.fill_rounded_rect(pr, ui.theme.radius.sm, c.bg_active);
                } else if hov {
                    ui.canvas.fill_rounded_rect(pr, ui.theme.radius.sm, c.bg_hover);
                }
                let pi = pr.inset_xy(10.0, 2.0);
                let (l, r) = pi.split_right(46.0, 6.0);
                ui.canvas.draw_text(
                    label,
                    l,
                    if active { TextStyle::BodyStrong } else { TextStyle::BodySingleLine },
                    TextAlign::Left,
                    true,
                    if active { c.text_primary } else { c.text_secondary },
                );
                ui.canvas.draw_text(
                    &cnt.to_string(),
                    r,
                    TextStyle::Mono,
                    TextAlign::Right,
                    true,
                    c.text_muted,
                );
                if ui.clicked(pr) {
                    chosen = Some(key.clone());
                }
            }
            if let Some(k) = chosen {
                self.set_repo_filter(&k);
            } else if ui.input.mouse_just_pressed
                && !pop_r.contains(ui.input.mouse_x, ui.input.mouse_y)
                && !repo_dd_r.contains(ui.input.mouse_x, ui.input.mouse_y)
            {
                self.repo_dropdown_open = false;
            }
        }

        if self.hub_dropdown_open {
            let peers = self.peers.clone();
            let row_h = 44.0;
            let visible_rows = peers.len().clamp(1, 6);
            let pop_h = visible_rows as f32 * row_h + 12.0;
            let pop_r = Rect::new(dd_r.x, dd_r.bottom() + 4.0, dd_r.w, pop_h);

            ui.canvas.draw_soft_shadow(pop_r, ui.theme.radius.md, ui.theme.is_dark);
            ui.canvas.fill_rounded_rect(pop_r, ui.theme.radius.md, c.bg_surface);
            ui.canvas
                .stroke_rounded_rect(pop_r, ui.theme.radius.md, 1.0, c.border_strong);

            ui.canvas.push_clip(pop_r);
            let mut chosen: Option<(String, String)> = None;
            for (i, p) in peers.iter().take(6).enumerate() {
                let pr = Rect::new(pop_r.x + 4.0, pop_r.y + 6.0 + i as f32 * row_h, pop_r.w - 8.0, row_h - 2.0);
                let active = p.url == self.active_hub_url;
                let hov = ui.is_hovered(pr);
                if active {
                    ui.canvas.fill_rounded_rect(pr, ui.theme.radius.sm, c.bg_active);
                } else if hov {
                    ui.canvas.fill_rounded_rect(pr, ui.theme.radius.sm, c.bg_hover);
                }
                let dcol = if p.online { c.text_primary } else { c.text_muted };
                ui.canvas.fill_circle(pr.x + 12.0, pr.y + pr.h * 0.5, 3.0, dcol);

                let inner = Rect::new(pr.x + 22.0, pr.y + 5.0, (pr.w - 30.0).max(0.0), pr.h - 10.0);
                let (pt1, pt2) = inner.split_top(17.0, 2.0);
                let right_badge = if p.online {
                    format!("{} · {}ms", p.sessions_total.unwrap_or(0), p.latency_ms.unwrap_or(0))
                } else {
                    p.error.clone().unwrap_or_else(|| "offline".into())
                };
                let (name_slot, cnt_slot) = pt1.split_right(86.0, 6.0);
                ui.canvas.draw_text(
                    &p.name,
                    name_slot,
                    if active { TextStyle::BodyStrong } else { TextStyle::BodySingleLine },
                    TextAlign::Left,
                    true,
                    if p.online { c.text_primary } else { c.text_muted },
                );
                ui.canvas.draw_text(
                    &right_badge,
                    cnt_slot,
                    TextStyle::Mono,
                    TextAlign::Right,
                    true,
                    c.text_muted,
                );
                ui.canvas.draw_text(
                    if p.url == LOCAL_ABI_URI {
                        "direct SQLite WAL ABI"
                    } else {
                        &p.url
                    },
                    pt2,
                    TextStyle::Caption,
                    TextAlign::Left,
                    true,
                    c.text_muted,
                );

                if ui.clicked(pr) {
                    chosen = Some((p.url.clone(), p.name.clone()));
                }
            }
            ui.canvas.pop_clip();

            if let Some((u, n)) = chosen {
                self.select_hub(u, n);
            } else if ui.input.mouse_just_pressed
                && !pop_r.contains(ui.input.mouse_x, ui.input.mouse_y)
                && !dd_r.contains(ui.input.mouse_x, ui.input.mouse_y)
            {
                self.hub_dropdown_open = false;
            }
        }
    }

    fn render_memories(&mut self, ui: &mut Ui<'_>, area: Rect, slide_y: f32) {
        let c = ui.theme.colors;
        let (left_pane, right_pane) = area.split_left(320.0, 0.0);

        // Left list (anchored)
        ui.canvas.fill_rect(left_pane, c.bg_surface);
        ui.hairline_v(left_pane.right() - 0.5, left_pane.y, left_pane.bottom());

        let pad = 10.0;
        let inner_w = (left_pane.w - pad * 2.0).max(0.0);
        let mut y = left_pane.y + 10.0;

        ui.pane_label(
            Rect::new(left_pane.x + pad + 2.0, y, inner_w, 18.0),
            &format!("UNIFIED MEMORIES ({})", self.memories.len()),
        );
        y += 24.0;

        y += self.render_search_header(
            ui,
            (left_pane.x + pad, y, inner_w),
            "Search memories · /regex/ · #tag · -not",
            true,
        );
        let rules = self.memories_rules.clone();
        ui.hairline_h(left_pane.x, left_pane.right(), y - 1.0);

        let list_vp = Rect::new(
            left_pane.x,
            y,
            left_pane.w - 1.0,
            (left_pane.bottom() - y).max(0.0),
        );
        self.last_memories_vp_h = list_vp.h;
        let row_h = 52.0;
        let total_h = self.memories.len() as f32 * (row_h + 2.0) + 12.0;
        let scroll = ui.apply_scroll(
            anim_id("memories_scroll"),
            list_vp,
            &mut self.memories_scroll,
            total_h,
        );

        ui.canvas.push_clip(list_vp);
        if self.memories.is_empty() {
            let pal = SearchPalette::new(&ui.theme);
            ui.canvas.draw_text(
                rules.error.as_deref().unwrap_or("No memories found"),
                list_vp.inset_xy(16.0, 24.0),
                TextStyle::BodySingleLine,
                TextAlign::Center,
                false,
                if rules.error.is_some() { pal.error } else { pal.muted },
            );
        } else {
            let mut next_mem = None;
            let mut clicked_tag: Option<String> = None;
            for (i, m) in self.memories.iter().enumerate() {
                let ry = list_vp.y + 6.0 + (i as f32) * (row_h + 2.0) - scroll;
                if ry + row_h < list_vp.y || ry > list_vp.bottom() {
                    continue;
                }
                let rr = Rect::new(list_vp.x + 8.0, ry, (list_vp.w - 20.0).max(0.0), row_h);
                let sel = i == self.selected_memory;
                let hov = ui.is_hovered(rr) && list_vp.contains(ui.input.mouse_x, ui.input.mouse_y);

                ui.canvas.push_clip(rr);
                if sel {
                    ui.canvas.fill_rounded_rect(rr, ui.theme.radius.sm, c.bg_active);
                    ui.canvas.fill_rounded_rect(
                        Rect::new(rr.x, rr.y + 8.0, 2.5, rr.h - 16.0),
                        1.0,
                        c.accent,
                    );
                } else if hov {
                    ui.canvas
                        .fill_rounded_rect(rr, ui.theme.radius.sm, c.bg_hover.with_alpha(0.65));
                }
                let inner = rr.inset_xy(10.0, 7.0);
                let (t1, t2) = inner.split_top(19.0, 3.0);
                let m_title = if m.pinned {
                    format!("★ {}", sanitize_single_line(&m.title, 70))
                } else {
                    sanitize_single_line(&m.title, 70)
                };
                ui.canvas.draw_text(
                    &m_title,
                    t1,
                    if sel {
                        TextStyle::BodyStrong
                    } else {
                        TextStyle::BodySingleLine
                    },
                    TextAlign::Left,
                    true,
                    if sel { c.text_primary } else { c.text_secondary },
                );
                let sub = match m.repo_name.as_deref().filter(|s| !s.is_empty()) {
                    Some(r) => format!(
                        "{} · {} · {}",
                        m.scope,
                        sanitize_single_line(r, 22),
                        format_relative_time(m.updated_at)
                    ),
                    None => format!("{} · {}", m.scope, format_relative_time(m.updated_at)),
                };
                let badges_w = badges_width(&m.tags, t2.w * 0.5, 2);
                let (t2, badges_r) = t2.split_right(badges_w, 6.0);
                let on_list = list_vp.contains(ui.input.mouse_x, ui.input.mouse_y);
                let badges = tag_badges(ui, badges_r, &m.tags, 2, &rules, on_list);
                if badges.clicked.is_some() {
                    clicked_tag = badges.clicked;
                }
                ui.canvas
                    .draw_text(&sub, t2, TextStyle::Caption, TextAlign::Left, true, c.text_muted);
                ui.canvas.pop_clip();

                if ui.clicked(rr) && on_list && !badges.hovered {
                    next_mem = Some(i);
                }
            }
            if let Some(idx) = next_mem {
                self.select_memory(idx);
            }
            if let Some(tag) = clicked_tag {
                self.toggle_tag_filter(&tag);
            }
        }
        ui.canvas.pop_clip();

        // Right detail
        let right_body = Rect::new(
            right_pane.x,
            right_pane.y + slide_y,
            right_pane.w,
            (right_pane.h - slide_y).max(0.0),
        );
        ui.canvas.fill_rect(right_pane, c.bg_canvas);
        if let Some(m) = self.memories.get(self.selected_memory).cloned() {
            let (rhdr, rbody) = right_body.split_top(70.0, 0.0);
            ui.hairline_h(rhdr.x, rhdr.right(), rhdr.bottom() - 0.5);
            let hi = rhdr.inset_xy(22.0, 10.0);
            let (tcol, bcol) = hi.split_right(234.0, 12.0);
            let (mt, ms) = tcol.split_top(26.0, 4.0);
            ui.canvas.draw_text(
                &sanitize_single_line(&m.title, 100),
                mt,
                TextStyle::Title,
                TextAlign::Left,
                true,
                c.text_primary,
            );
            let mem_sub = match m.repo_name.as_deref().filter(|r| !r.is_empty()) {
                Some(repo) => format!(
                    "scope: {} · repo: {} · updated {} ago",
                    m.scope,
                    repo,
                    format_relative_time(m.updated_at)
                ),
                None => format!(
                    "scope: {} · updated {} ago",
                    m.scope,
                    format_relative_time(m.updated_at)
                ),
            };
            let badges_w = badges_width(&m.tags, ms.w * 0.5, 6);
            let (ms, badges_r) = ms.split_right(badges_w, 8.0);
            if let Some(tag) = tag_badges(ui, badges_r, &m.tags, 6, &rules, true).clicked {
                self.toggle_tag_filter(&tag);
            }
            ui.canvas.draw_text(
                &mem_sub,
                ms,
                TextStyle::Mono,
                TextAlign::Left,
                true,
                c.text_secondary,
            );
            let mem_btns =
                Rect::new(bcol.x, bcol.y + 10.0, bcol.w, 28.0).hsplit_equal(3, 6.0);
            if ui.button(
                mem_btns[0],
                if m.pinned { "Unpin" } else { "Pin" },
                ButtonVariant::Secondary,
            ) {
                let _ = self.worker.tx.send(WorkerCmd::ToggleMemoryPin {
                    hub: self.active_hub_url.clone(),
                    memory_id: m.memory_id.clone(),
                    pinned: !m.pinned,
                    query: self.search_query.clone(),
                });
            }
            if ui.button(mem_btns[1], "Copy", ButtonVariant::Secondary) {
                let _ = self.worker.tx.send(WorkerCmd::CopyText {
                    text: m.content.clone(),
                    toast: "Memory copied to clipboard".into(),
                });
            }
            let confirming = self.confirm_delete_mid.as_deref() == Some(m.memory_id.as_str());
            if ui.button(
                mem_btns[2],
                if confirming { "Confirm" } else { "Delete" },
                if confirming {
                    ButtonVariant::Danger
                } else {
                    ButtonVariant::Ghost
                },
            ) {
                if confirming {
                    self.confirm_delete_mid = None;
                    let _ = self.worker.tx.send(WorkerCmd::DeleteMemory {
                        hub: self.active_hub_url.clone(),
                        memory_id: m.memory_id,
                        query: self.search_query.clone(),
                    });
                } else {
                    self.confirm_delete_mid = Some(m.memory_id);
                    self.status_msg = "Click Confirm to delete memory with tombstone".into();
                    self.status_is_err = false;
                }
            }

            let content_w = (rbody.w - 56.0).max(160.0);
            let body_cols = (content_w / 6.5).max(30.0) as usize;
            let mono_cols = ((content_w - 18.0) / 7.05).max(24.0) as usize;
            let fake_ev = EventItem {
                seq: 0,
                event_type: "assistant".into(),
                tool_name: None,
                file_path: None,
                content_text: Some(m.content.clone()),
                created_at: m.updated_at,
            };
            let parsed = parse_event(&fake_ev, self.raw_mode, true);
            let measured: Vec<(RenderBlock, f32)> = parsed
                .blocks
                .into_iter()
                .map(|b| {
                    let h = measure_block_height(&b, body_cols, mono_cols, true);
                    (b, h)
                })
                .collect();
            let body_h: f32 = measured.iter().map(|(_, h)| *h + 8.0).sum::<f32>() + 48.0;
            let mscroll = ui.apply_scroll(
                anim_id("memory_body_scroll"),
                rbody,
                &mut self.memory_body_scroll,
                body_h,
            );
            let mem_hi_bg = c.accent.with_alpha(if ui.theme.is_dark { 0.34 } else { 0.24 });
            ui.canvas.push_clip(rbody);
            let mut my = rbody.y + 18.0 - mscroll;
            for (b, h) in &measured {
                paint_block(
                    ui,
                    Rect::new(rbody.x + 22.0, my, content_w, *h),
                    b,
                    false,
                    &rules,
                    mem_hi_bg,
                );
                my += *h + 8.0;
            }
            ui.canvas.pop_clip();
        }
    }

    fn render_burn(&mut self, ui: &mut Ui<'_>, area: Rect, slide_y: f32) {
        let c = ui.theme.colors;
        let vp = Rect::new(area.x, area.y + slide_y, area.w, (area.h - slide_y).max(0.0));
        let content_h = 260.0 + self.burn.buckets.len() as f32 * 54.0 + 48.0;
        let scroll = ui.apply_scroll(anim_id("burn_scroll"), vp, &mut self.burn_scroll, content_h);

        ui.canvas.push_clip(vp);
        let inner = Rect::new(vp.x + 24.0, vp.y + 18.0 - scroll, (vp.w - 56.0).max(200.0), content_h);
        let mut y = inner.y;

        // Header + 7d / 30d / All window selector
        let (lbl_r, win_r) = Rect::new(inner.x, y, inner.w, 26.0).split_right(168.0, 12.0);
        ui.pane_label(lbl_r, "BURN & SOFT PRICING");
        let win_rects = win_r.hsplit_equal(BURN_WINDOWS.len(), 4.0);
        let mut next_win: Option<&'static str> = None;
        for (i, (id, lbl)) in BURN_WINDOWS.iter().enumerate() {
            if quiet_tab_chip(ui, win_rects[i], lbl, self.burn_window == *id) {
                next_win = Some(*id);
            }
        }
        if let Some(w) = next_win {
            if self.burn_window != w {
                self.burn_window = w.to_string();
                let _ = self.worker.tx.send(WorkerCmd::FetchBurn {
                    hub: self.active_hub_url.clone(),
                    window: self.burn_window.clone(),
                });
            }
        }
        y += 34.0;

        // 5 KPI metric tiles (restrained theme typography — only Est. Cost uses accent!)
        let kpis = [
            ("Sessions", self.burn.total_sessions.to_string(), c.text_primary),
            ("Input Tokens", format_compact_int(self.burn.total_tokens_input), c.text_primary),
            ("Output Tokens", format_compact_int(self.burn.total_tokens_output), c.text_primary),
            ("Cache Hit", format!("{:.1}%", self.burn.cache_hit_ratio * 100.0), c.text_primary),
            ("Est. Soft Cost", format_micros_usd(self.burn.total_cost_usd_micros), c.accent),
        ];
        let tile_rects = Rect::new(inner.x, y, inner.w, 78.0).hsplit_equal(kpis.len(), 10.0);
        for (i, (label, value, col)) in kpis.iter().enumerate() {
            let r = tile_rects[i];
            ui.canvas.fill_rounded_rect(r, ui.theme.radius.md, c.bg_surface);
            ui.canvas.stroke_rounded_rect(r, ui.theme.radius.md, 1.0, c.border);
            let ti = r.inset_xy(14.0, 10.0);
            let (l1, l2) = ti.split_top(18.0, 6.0);
            ui.canvas
                .draw_text(label, l1, TextStyle::Caption, TextAlign::Left, true, c.text_muted);
            ui.canvas
                .draw_text(value, l2, TextStyle::Display, TextAlign::Left, true, *col);
        }
        y += 94.0;

        // Soft Pricing Catalog Card (untracked pricing.toml scaffolded via download)
        let pr_card = Rect::new(inner.x, y, inner.w, 74.0);
        ui.canvas.fill_rounded_rect(pr_card, ui.theme.radius.md, c.bg_surface);
        ui.canvas.stroke_rounded_rect(pr_card, ui.theme.radius.md, 1.0, c.border);
        let pi = pr_card.inset_xy(16.0, 12.0);
        let (p_left, p_right) = pi.split_right(260.0, 14.0);
        let (pl1, pl2) = p_left.split_top(22.0, 4.0);
        ui.canvas.draw_text(
            "Soft Pricing Catalog (untracked pricing.toml)",
            pl1,
            TextStyle::Heading,
            TextAlign::Left,
            true,
            c.text_primary,
        );
        let p_desc = if self.pricing.exists {
            format!(
                "{} rules from {} · {}",
                self.pricing.rules_count,
                self.pricing.source.as_deref().unwrap_or("toml"),
                self.pricing.path
            )
        } else {
            "No pricing.toml scaffolded yet — download from LiteLLM or OpenRouter".into()
        };
        ui.canvas
            .draw_text(&p_desc, pl2, TextStyle::Mono, TextAlign::Left, true, c.text_muted);

        let p_btns = Rect::new(p_right.x, p_right.y + 9.0, p_right.w, 30.0).hsplit_equal(2, 8.0);
        if ui.button(p_btns[0], "LiteLLM", ButtonVariant::Primary) {
            let _ = self.worker.tx.send(WorkerCmd::DownloadPricing {
                hub: self.active_hub_url.clone(),
                source: "litellm".into(),
                query: self.search_query.clone(),
                agent: self.agent_filter.clone(),
                repo: self.repo_filter.clone(),
                collection: self.collection_filter.clone(),
                burn_window: self.burn_window.clone(),
            });
        }
        if ui.button(p_btns[1], "OpenRouter", ButtonVariant::Secondary) {
            let _ = self.worker.tx.send(WorkerCmd::DownloadPricing {
                hub: self.active_hub_url.clone(),
                source: "openrouter".into(),
                query: self.search_query.clone(),
                agent: self.agent_filter.clone(),
                repo: self.repo_filter.clone(),
                collection: self.collection_filter.clone(),
                burn_window: self.burn_window.clone(),
            });
        }
        y += 92.0;

        // Per-Agent Cost Breakdown (restrained monochrome bars; accent only on top spender)
        ui.pane_label(Rect::new(inner.x, y, inner.w, 18.0), "BY AGENT");
        y += 24.0;
        let max_cost = self
            .burn
            .buckets
            .iter()
            .map(|b| b.cost_usd_micros)
            .max()
            .unwrap_or(1)
            .max(1);
        for (idx, b) in self.burn.buckets.iter().enumerate() {
            let rr = Rect::new(inner.x, y, inner.w, 48.0);
            ui.canvas.fill_rounded_rect(rr, ui.theme.radius.sm, c.bg_surface);
            ui.canvas.stroke_rounded_rect(rr, ui.theme.radius.sm, 1.0, c.border);
            let ri = rr.inset_xy(14.0, 8.0);
            let (col_a, rest) = ri.split_left(130.0, 12.0);
            let (col_mid, col_cost) = rest.split_right(112.0, 12.0);
            let (mid_top, mid_bar) = col_mid.split_top(18.0, 6.0);

            ui.canvas.draw_text(
                &b.key,
                col_a,
                TextStyle::BodyStrong,
                TextAlign::Left,
                true,
                c.text_primary,
            );
            let sess_word = if b.sessions == 1 { "session" } else { "sessions" };
            ui.canvas.draw_text(
                &format!(
                    "{} {sess_word} · {} tokens",
                    b.sessions,
                    format_compact_int(b.tokens_input + b.tokens_output)
                ),
                mid_top,
                TextStyle::Caption,
                TextAlign::Left,
                true,
                c.text_secondary,
            );
            let bar_bg = Rect::new(mid_bar.x, mid_bar.y + 1.0, mid_bar.w, 4.0);
            ui.canvas.fill_rounded_rect(bar_bg, 2.0, c.bg_subtle);
            if b.cost_usd_micros > 0 {
                let frac = (b.cost_usd_micros as f32 / max_cost as f32).clamp(0.015, 1.0);
                let bar_col = if idx == 0 {
                    c.accent
                } else {
                    c.text_secondary.with_alpha(0.45)
                };
                ui.canvas.fill_rounded_rect(
                    Rect::new(bar_bg.x, bar_bg.y, bar_bg.w * frac, bar_bg.h),
                    2.0,
                    bar_col,
                );
            }
            ui.canvas.draw_text(
                &format_micros_usd(b.cost_usd_micros),
                col_cost,
                TextStyle::Mono,
                TextAlign::Right,
                true,
                c.text_primary,
            );
            y += 54.0;
        }
        ui.canvas.pop_clip();
    }

    fn render_cluster_and_themes(&mut self, ui: &mut Ui<'_>, area: Rect, slide_y: f32) {
        let c = ui.theme.colors;
        let vp = Rect::new(area.x, area.y + slide_y, area.w, (area.h - slide_y).max(0.0));
        let peers = self.peers.clone();
        let content_h = 260.0 + peers.len() as f32 * 68.0 + 96.0 + 132.0;
        let scroll = ui.apply_scroll(
            anim_id("cluster_scroll"),
            vp,
            &mut self.cluster_scroll,
            content_h,
        );

        ui.canvas.push_clip(vp);
        let inner = Rect::new(vp.x + 24.0, vp.y + 18.0 - scroll, (vp.w - 56.0).max(200.0), content_h);
        let mut y = inner.y;

        ui.pane_label(
            Rect::new(inner.x, y, inner.w, 18.0),
            "INDEPENDENT CLUSTERED HUBS",
        );
        y += 24.0;

        for p in &peers {
            let rr = Rect::new(inner.x, y, inner.w, 60.0);
            let is_active = p.url == self.active_hub_url;
            ui.canvas.fill_rounded_rect(rr, ui.theme.radius.md, c.bg_surface);
            ui.canvas.stroke_rounded_rect(
                rr,
                ui.theme.radius.md,
                if is_active { 1.5 } else { 1.0 },
                if is_active { c.border_strong } else { c.border },
            );
            if is_active {
                ui.canvas
                    .fill_rect(Rect::new(rr.x, rr.y + 8.0, 2.5, rr.h - 16.0), c.accent);
            }
            let ri = rr.inset_xy(16.0, 10.0);
            let (left, right) = ri.split_right(134.0, 12.0);
            let (t1, t2) = left.split_top(21.0, 4.0);
            let role = if p.is_self { "LOCAL ABI" } else { "PEER" };
            let status_txt = if p.online {
                format!(
                    "online · {}ms · {} sessions · {} memories",
                    p.latency_ms.unwrap_or(0),
                    p.sessions_total.unwrap_or(0),
                    p.memories_total.unwrap_or(0)
                )
            } else {
                match p.error.as_deref() {
                    Some(err) if !err.is_empty() && err != "offline" => format!("offline ({err})"),
                    _ => "offline".into(),
                }
            };
            ui.canvas.draw_text(
                &format!("{}  ·  {}  ·  {}", p.name, role, status_txt),
                t1,
                TextStyle::BodyStrong,
                TextAlign::Left,
                true,
                if p.online { c.text_primary } else { c.text_secondary },
            );
            ui.canvas.draw_text(
                if p.url == LOCAL_ABI_URI {
                    "In-process SQLite WAL ABI (zero loopback HTTP)"
                } else {
                    &p.url
                },
                t2,
                TextStyle::Mono,
                TextAlign::Left,
                true,
                c.text_muted,
            );

            let btn_r = Rect::new(right.x, right.y + 5.0, right.w, 30.0);
            if is_active {
                ui.canvas.fill_rounded_rect(btn_r, ui.theme.radius.sm, c.bg_subtle);
                ui.canvas
                    .stroke_rounded_rect(btn_r, ui.theme.radius.sm, 1.0, c.border_strong);
                ui.canvas.draw_text(
                    "Active",
                    btn_r,
                    TextStyle::Caption,
                    TextAlign::Center,
                    true,
                    c.text_primary,
                );
            } else {
                let lbl = if p.online { "Switch Hub" } else { "Retry Peer" };
                if ui.button(btn_r, lbl, ButtonVariant::Secondary) {
                    self.select_hub(p.url.clone(), p.name.clone());
                }
            }
            y += 68.0;
        }

        let ctrl_row = Rect::new(inner.x, y + 4.0, 340.0, 30.0).hsplit_equal(2, 10.0);
        if ui.button(ctrl_row[0], "Ensure Local Services", ButtonVariant::Secondary) {
            let _ = self.worker.tx.send(WorkerCmd::StartLocalServer {
                hub: self.active_hub_url.clone(),
                query: self.search_query.clone(),
                agent: self.agent_filter.clone(),
                repo: self.repo_filter.clone(),
                collection: self.collection_filter.clone(),
            });
        }
        if ui.button(ctrl_row[1], "Refresh Peers", ButtonVariant::Ghost) {
            self.trigger_refresh();
        }
        y += 54.0;

        ui.pane_label(
            Rect::new(inner.x, y, inner.w, 18.0),
            "KURO-UI THEMES (Ctrl+T cycles live)",
        );
        y += 24.0;
        let theme_rects =
            Rect::new(inner.x, y, inner.w, 78.0).hsplit_equal(THEME_PRESETS.len(), 8.0);
        for (i, &preset) in THEME_PRESETS.iter().enumerate() {
            let r = theme_rects[i];
            let active = self.theme_preset == preset;
            let hov = ui.is_hovered(r);
            let resolved = Theme::resolve(preset);
            ui.canvas
                .fill_rounded_rect(r, ui.theme.radius.md, resolved.colors.bg_surface);
            ui.canvas.stroke_rounded_rect(
                r,
                ui.theme.radius.md,
                if active { 2.0 } else { 1.0 },
                if active {
                    c.accent
                } else if hov {
                    c.border_strong
                } else {
                    resolved.colors.border
                },
            );
            let ri = r.inset_xy(10.0, 10.0);
            let (l1, l2) = ri.split_top(20.0, 8.0);
            ui.canvas.draw_text(
                preset.label(),
                l1,
                TextStyle::BodyStrong,
                TextAlign::Left,
                true,
                resolved.colors.text_primary,
            );
            // 3 compact color swatches (canvas / surface / accent)
            let sw_y = l2.y + 4.0;
            for (si, sw_col) in [
                resolved.colors.bg_canvas,
                resolved.colors.text_secondary,
                resolved.colors.accent,
            ]
            .iter()
            .enumerate()
            {
                let sr = Rect::new(l2.x + si as f32 * 22.0, sw_y, 16.0, 10.0);
                ui.canvas.fill_rounded_rect(sr, 2.0, *sw_col);
                ui.canvas
                    .stroke_rounded_rect(sr, 2.0, 1.0, resolved.colors.border);
            }
            if active {
                ui.canvas.draw_text(
                    "Active",
                    Rect::new(l2.right() - 48.0, sw_y - 2.0, 48.0, 14.0),
                    TextStyle::Caption,
                    TextAlign::Right,
                    true,
                    resolved.colors.accent,
                );
            }
            if ui.clicked(r) {
                self.theme_preset = preset;
                self.status_msg = format!("Theme -> {}", preset.label());
                self.status_is_err = false;
            }
        }
        y += 98.0;

        ui.pane_label(
            Rect::new(inner.x, y, inner.w, 18.0),
            "APP UPDATES (kuro-update · minisign verified)",
        );
        y += 24.0;
        let upd_r = Rect::new(inner.x, y, inner.w, 72.0);
        ui.canvas.fill_rounded_rect(upd_r, ui.theme.radius.md, c.bg_surface);
        ui.canvas
            .stroke_rounded_rect(upd_r, ui.theme.radius.md, 1.0, c.border);
        let upd_in = upd_r.inset_xy(16.0, 12.0);
        let (u_left, u_right) = upd_in.split_right(390.0, 12.0);
        let (u_t1, u_t2) = u_left.split_top(22.0, 4.0);
        let kind_lbl = updater::install_kind_label(self.updater.install_kind());
        let key_lbl = if updater::is_configured() {
            "minisign key embedded"
        } else {
            "no release key"
        };
        ui.canvas.draw_text(
            &format!("Kiroku v{}  ·  {}  ·  {}", env!("CARGO_PKG_VERSION"), kind_lbl, key_lbl),
            u_t1,
            TextStyle::BodyStrong,
            TextAlign::Left,
            true,
            c.text_primary,
        );
        let status_fg = if self.updater.is_error {
            searchbox::ensure_contrast(c.danger, &[c.bg_surface], 4.5)
        } else {
            searchbox::ensure_contrast(c.text_secondary, &[c.bg_surface], 4.5)
        };
        ui.canvas.draw_text(
            &self.updater.status,
            u_t2,
            TextStyle::Mono,
            TextAlign::Left,
            true,
            status_fg,
        );
        let u_btns = Rect::new(u_right.x, u_right.y + 8.0, u_right.w, 30.0).hsplit_equal(3, 8.0);
        let check_lbl = if self.updater.checking {
            "Checking…"
        } else {
            "Check for Updates"
        };
        if ui.button(u_btns[0], check_lbl, ButtonVariant::Secondary) {
            self.updater.check_async();
        }
        let has_update = self.updater.available.is_some();
        let install_lbl = if self.updater.installing {
            "Installing…"
        } else if has_update {
            "Install Update"
        } else {
            "Up to Date"
        };
        if ui.button(
            u_btns[1],
            install_lbl,
            if has_update {
                ButtonVariant::Primary
            } else {
                ButtonVariant::Ghost
            },
        ) && has_update
        {
            self.updater.install_async();
        }
        let auto_lbl = if self.updater.auto_enabled {
            "Auto-Update: On"
        } else {
            "Auto-Update: Off"
        };
        if ui.button(u_btns[2], auto_lbl, ButtonVariant::Secondary) {
            self.updater.toggle_auto();
        }
        if self.updater.checking || self.updater.installing {
            *ui.needs_anim_frame = true;
        }
        ui.canvas.pop_clip();
    }
}

/// Muted stand-in for a Nuke button whose target is in use; clicks only explain why.
fn protected_button(ui: &mut Ui<'_>, r: Rect, label: &str) -> bool {
    let c = ui.theme.colors;
    ui.canvas
        .fill_rounded_rect(r, ui.theme.radius.sm, c.bg_subtle);
    ui.canvas
        .stroke_rounded_rect(r, ui.theme.radius.sm, 1.0, c.border);
    ui.canvas.draw_text(
        label,
        r,
        TextStyle::Body,
        TextAlign::Center,
        true,
        searchbox::ensure_contrast(c.text_muted, &[c.bg_subtle], 4.5),
    );
    ui.clicked(r)
}

fn quiet_tab_chip(ui: &mut Ui<'_>, r: Rect, label: &str, active: bool) -> bool {
    let c = ui.theme.colors;
    let hov = ui.is_hovered(r);
    let bg = if active {
        c.bg_active
    } else if hov {
        c.bg_hover
    } else {
        c.bg_subtle
    };
    let border = if active { c.border_strong } else { c.border };
    let fg = if active {
        c.text_primary
    } else if hov {
        c.text_primary
    } else {
        c.text_secondary
    };
    let fg = searchbox::ensure_contrast(fg, &[bg], 4.5);
    ui.canvas.fill_rounded_rect(r, ui.theme.radius.sm, bg);
    ui.canvas
        .stroke_rounded_rect(r, ui.theme.radius.sm, 1.0, border);
    if active {
        ui.canvas.fill_rect(
            Rect::new(r.x + 6.0, r.bottom() - 2.0, (r.w - 12.0).max(0.0), 2.0),
            c.accent,
        );
    }
    ui.canvas
        .draw_text(label, r, TextStyle::Caption, TextAlign::Center, true, fg);
    ui.clicked(r)
}

fn quiet_dropdown_trigger(
    ui: &mut Ui<'_>,
    r: Rect,
    label: &str,
    filtered: bool,
    open: bool,
) -> bool {
    let c = ui.theme.colors;
    let hov = ui.is_hovered(r);
    let bg = if open || filtered {
        c.bg_active
    } else if hov {
        c.bg_hover
    } else {
        c.bg_subtle
    };
    let border = if open || filtered {
        c.border_strong
    } else {
        c.border
    };
    ui.canvas.fill_rounded_rect(r, ui.theme.radius.sm, bg);
    ui.canvas
        .stroke_rounded_rect(r, ui.theme.radius.sm, 1.0, border);
    if filtered {
        ui.canvas.fill_rect(
            Rect::new(r.x + 6.0, r.bottom() - 2.0, (r.w - 12.0).max(0.0), 2.0),
            c.accent,
        );
    }
    ui.canvas.draw_text(
        label,
        r.inset_xy(10.0, 0.0),
        TextStyle::Caption,
        TextAlign::Left,
        true,
        if open || filtered || hov {
            c.text_primary
        } else {
            c.text_secondary
        },
    );
    ui.clicked(r)
}

fn focus_block_on_match(block: RenderBlock, rules: &ParsedQuery) -> RenderBlock {
    match block {
        RenderBlock::CodeBox { label, text } => {
            let lines: Vec<&str> = text.lines().collect();
            if lines.len() <= 7 {
                return RenderBlock::CodeBox { label, text };
            }
            if let Some(hit) = rules.first_match(&text) {
                let hit_idx = text[..hit.start].matches('\n').count().min(lines.len() - 1);
                if hit_idx >= 5 {
                    let start = hit_idx.saturating_sub(2);
                    let end = (start + 8).min(lines.len());
                    let mut excerpt = String::from("…\n");
                    excerpt.push_str(&lines[start..end].join("\n"));
                    if end < lines.len() {
                        excerpt.push_str("\n…");
                    }
                    return RenderBlock::CodeBox {
                        label,
                        text: excerpt,
                    };
                }
            }
            RenderBlock::CodeBox { label, text }
        }
        RenderBlock::Paragraph(text) => {
            if text.len() <= 260 {
                return RenderBlock::Paragraph(text);
            }
            if let Some(byte_pos) = rules.first_match(&text).map(|m| m.start) {
                if byte_pos > 160 {
                    // Find safe UTF-8 char boundary ~80 chars before match
                    let char_idx = text[..byte_pos].chars().count();
                    let start_ch = char_idx.saturating_sub(60);
                    let excerpt: String = text.chars().skip(start_ch).take(320).collect();
                    return RenderBlock::Paragraph(format!("…{}", excerpt.trim_start()));
                }
            }
            RenderBlock::Paragraph(text)
        }
        other => other,
    }
}

fn measure_block_height(
    block: &RenderBlock,
    body_cols: usize,
    mono_cols: usize,
    expanded: bool,
) -> f32 {
    match block {
        RenderBlock::Heading(s) => {
            let lines = count_wrapped_lines(s, body_cols.saturating_sub(4)).clamp(1, 2);
            lines as f32 * 20.0 + 2.0
        }
        RenderBlock::Paragraph(s) => {
            let cap = if expanded { 140 } else { 7 };
            let lines = count_wrapped_lines(s, body_cols).clamp(1, cap);
            lines as f32 * 18.0 + 2.0
        }
        RenderBlock::Bullet(s) => {
            let cap = if expanded { 30 } else { 3 };
            let lines = count_wrapped_lines(s, body_cols.saturating_sub(4)).clamp(1, cap);
            lines as f32 * 18.0 + 1.0
        }
        RenderBlock::CodeBox { label, text } => {
            let cap = if expanded { 420 } else { 9 };
            let lines = count_wrapped_lines(text, mono_cols).clamp(1, cap);
            let label_h = if label.is_some() { 16.0 } else { 0.0 };
            label_h + lines as f32 * 15.8 + 14.0
        }
        RenderBlock::KeyValue { value, .. } => {
            let lines = count_wrapped_lines(value, mono_cols.saturating_sub(12)).clamp(1, 2);
            (lines as f32 * 16.5 + 4.0).max(20.0)
        }
        RenderBlock::MutedNote(_) => 17.0,
    }
}

fn paint_block(
    ui: &Ui<'_>,
    r: Rect,
    block: &RenderBlock,
    muted_card: bool,
    rules: &ParsedQuery,
    hi_bg: Color,
) {
    let c = ui.theme.colors;
    let body_fg = if muted_card {
        c.text_secondary
    } else {
        c.text_primary
    };
    ui.canvas.push_clip(r);
    match block {
        RenderBlock::Heading(s) => {
            ui.canvas.draw_text_highlighted(
                s,
                r,
                TextStyle::Heading,
                TextAlign::Left,
                false,
                c.text_primary,
                &rules.needles_for(s, &[]),
                hi_bg,
            );
        }
        RenderBlock::Paragraph(s) => {
            ui.canvas.draw_text_highlighted(
                s,
                r,
                TextStyle::Body,
                TextAlign::Left,
                false,
                body_fg,
                &rules.needles_for(s, &[]),
                hi_bg,
            );
        }
        RenderBlock::Bullet(s) => {
            let dot_r = Rect::new(r.x + 2.0, r.y, 12.0, 18.0);
            let txt_r = Rect::new(r.x + 14.0, r.y, (r.w - 14.0).max(0.0), r.h);
            ui.canvas
                .draw_text("•", dot_r, TextStyle::BodySingleLine, TextAlign::Left, false, c.text_muted);
            ui.canvas.draw_text_highlighted(
                s,
                txt_r,
                TextStyle::Body,
                TextAlign::Left,
                false,
                body_fg,
                &rules.needles_for(s, &[]),
                hi_bg,
            );
        }
        RenderBlock::CodeBox { label, text } => {
            ui.canvas.fill_rounded_rect(r, ui.theme.radius.sm, c.bg_subtle);
            ui.canvas
                .stroke_rounded_rect(r, ui.theme.radius.sm, 1.0, c.border);
            let mut inner = r.inset_xy(9.0, 6.0);
            if let Some(lbl) = label {
                let (lr, rest) = inner.split_top(14.0, 3.0);
                ui.canvas
                    .draw_text(lbl, lr, TextStyle::Caption, TextAlign::Left, true, c.text_muted);
                inner = rest;
            }
            // Render line-by-line in crisp Mono with exact glyph highlighting!
            let mono_cols = (inner.w / 7.05).max(20.0) as usize;
            let needles = rules.needles_for(text, &[]);
            let mut ly = inner.y;
            for line in wrap_mono_lines(text, mono_cols) {
                if ly + 15.0 > inner.bottom() + 2.0 {
                    break;
                }
                ui.canvas.draw_text_highlighted(
                    &line,
                    Rect::new(inner.x, ly, inner.w, 16.0),
                    TextStyle::Mono,
                    TextAlign::Left,
                    false,
                    c.text_primary,
                    &needles,
                    hi_bg,
                );
                ly += 15.8;
            }
        }
        RenderBlock::KeyValue { key, value } => {
            let (kr, vr) = r.split_left(92.0, 8.0);
            ui.canvas.draw_text_highlighted(
                key,
                kr,
                TextStyle::Mono,
                TextAlign::Left,
                false,
                c.text_muted,
                &rules.needles_for(key, &[]),
                hi_bg,
            );
            ui.canvas.draw_text_highlighted(
                value,
                vr,
                TextStyle::Body,
                TextAlign::Left,
                false,
                body_fg,
                &rules.needles_for(value, &[]),
                hi_bg,
            );
        }
        RenderBlock::MutedNote(s) => {
            ui.canvas.draw_text_highlighted(
                s,
                r,
                TextStyle::Caption,
                TextAlign::Left,
                true,
                c.text_muted,
                &rules.needles_for(s, &[]),
                hi_bg,
            );
        }
    }
    ui.canvas.pop_clip();
}

fn wrap_mono_lines(text: &str, max_cols: usize) -> Vec<String> {
    let cols = max_cols.max(16);
    let mut out = Vec::new();
    for raw_line in text.lines() {
        let chars: Vec<char> = raw_line.chars().collect();
        if chars.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut i = 0;
        while i < chars.len() {
            let max_end = (i + cols).min(chars.len());
            let mut end = max_end;
            if max_end < chars.len() {
                let lookback = (max_end.saturating_sub(18)).max(i + 8);
                if let Some(sp) = (lookback..max_end).rev().find(|&k| chars[k].is_whitespace()) {
                    end = sp;
                }
            }
            out.push(chars[i..end].iter().collect::<String>().trim_end().to_string());
            i = end;
            while i < chars.len() && chars[i].is_whitespace() && end < max_end {
                i += 1;
            }
        }
    }
    out
}

fn count_wrapped_lines(text: &str, max_cols: usize) -> usize {
    let cols = max_cols.max(16);
    let mut total = 0usize;
    for line in text.lines() {
        let len = line.chars().count();
        total += (len.max(1) + cols - 1) / cols;
    }
    total.max(1)
}

impl KuroApp for KirokuDesktop {
    fn title(&self) -> &str {
        "Kiroku — Local & Clustered Agent Chronicle"
    }

    fn window_class(&self) -> &str {
        "kiroku-app"
    }

    fn initial_size(&self) -> (u32, u32) {
        (1320, 800)
    }

    fn poll_interval_ms(&self) -> Option<u32> {
        Some(400)
    }

    fn theme_preset(&self) -> ThemePreset {
        self.theme_preset
    }

    /// Force the collapsible vertical left sidetab (`FluentNavView`) across ALL themes in kiroku-app only!
    fn custom_theme(&self) -> Option<Theme> {
        let mut t = Theme::resolve(self.theme_preset);
        t.layout.chrome = ChromeStyle::FluentNavView;
        Some(t)
    }

    fn on_key_down(&mut self, vk: u32, ctrl: bool) {
        // A search box that is no longer on screen must not swallow keys.
        self.session_search_focused &= self.active_tab == 0 && self.detail_open;
        self.search_focused &= self.active_tab <= 1;
        if ctrl {
            match vk {
                0x31 => {
                    self.active_tab = 0;
                    self.search_focused = false;
                    self.session_search_focused = false;
                }
                0x32 => {
                    self.active_tab = 1;
                    self.search_focused = false;
                    self.session_search_focused = false;
                }
                0x33 => {
                    self.active_tab = 2;
                    self.search_focused = false;
                    self.session_search_focused = false;
                }
                0x34 => {
                    self.active_tab = 3;
                    self.search_focused = false;
                    self.session_search_focused = false;
                }
                0x42 => self.nav_expanded = !self.nav_expanded,
                0x46 => {
                    // Ctrl+F: when a session transcript is open, focuses In-Session Find! Otherwise global search.
                    if self.active_tab == 0 && self.detail_open {
                        self.session_search_focused = true;
                        self.search_focused = false;
                    } else {
                        if self.active_tab > 1 {
                            self.active_tab = 0;
                        }
                        self.search_focused = true;
                        self.session_search_focused = false;
                    }
                }
                0x55 if self.session_search_focused || self.search_focused => {
                    // Ctrl+U clears the focused search
                    self.edit_focused_query(|q, c| {
                        q.clear();
                        *c = 0;
                    });
                }
                0x56 if self.session_search_focused || self.search_focused => {
                    // Ctrl+V pastes at the cursor
                    if let Some(clip) = read_from_clipboard() {
                        let clip: String = clip.trim().chars().take(500).collect();
                        self.edit_focused_query(|q, c| search::insert_text(q, c, &clip));
                    }
                }
                0x52 => self.trigger_refresh(),
                0x54 => {
                    self.theme_preset = self.theme_preset.next();
                    self.status_msg = format!("Theme -> {}", self.theme_preset.label());
                    self.status_is_err = false;
                }
                _ => {}
            }
            return;
        }

        if (self.hub_dropdown_open || self.agent_dropdown_open || self.repo_dropdown_open)
            && vk == 0x1B
        {
            self.hub_dropdown_open = false;
            self.agent_dropdown_open = false;
            self.repo_dropdown_open = false;
            return;
        }

        if self.session_search_focused || self.search_focused {
            match vk {
                0x08 => {
                    return self.edit_focused_query(|q, c| {
                        search::backspace(q, c);
                    })
                }
                0x2E => {
                    return self.edit_focused_query(|q, c| {
                        search::delete_forward(q, c);
                    })
                }
                0x25 => return self.edit_focused_query(|q, c| search::move_cursor(q, c, -1)),
                0x27 => return self.edit_focused_query(|q, c| search::move_cursor(q, c, 1)),
                _ => {}
            }
        }

        if self.session_search_focused {
            match vk {
                0x1B => self.session_search_focused = false,
                0x26 => self.jump_session_match(-1),
                0x28 | 0x0D => self.jump_session_match(1),
                _ => {}
            }
            return;
        }

        if self.detail_open && vk == 0x1B && !self.search_focused {
            if !self.session_search_query.is_empty() {
                self.session_search_query.clear();
                self.trigger_session_search();
            } else {
                self.detail_open = false;
            }
            return;
        }

        if self.search_focused {
            if let Some((input, items)) = self.tag_suggestions().filter(|(_, i)| !i.is_empty()) {
                let active = self.tag_suggest_idx.min(items.len() - 1);
                match vk {
                    0x26 => {
                        self.tag_suggest_idx = (active + items.len() - 1) % items.len();
                        return;
                    }
                    0x28 => {
                        self.tag_suggest_idx = (active + 1) % items.len();
                        return;
                    }
                    0x09 | 0x0D => {
                        self.accept_tag_suggestion(&input, &items[active].0);
                        return;
                    }
                    _ => {}
                }
            }
            match vk {
                0x1B => self.search_focused = false,
                0x26 | 0x28 => {
                    self.move_list_selection(vk == 0x28);
                    self.search_navigated = true;
                }
                0x0D => {
                    // Results are already live; Enter opens the row picked with the arrows.
                    self.search_focused = false;
                    if self.search_navigated && self.active_tab == 0 && !self.sessions.is_empty() {
                        self.detail_open = true;
                        self.select_session(self.selected_session);
                    }
                }
                _ => {}
            }
            return;
        }

        match vk {
            0x31 => self.active_tab = 0,
            0x32 => self.active_tab = 1,
            0x33 => self.active_tab = 2,
            0x34 => self.active_tab = 3,
            0x28 | 0x4A => self.move_list_selection(true),
            0x26 | 0x4B => self.move_list_selection(false),
            0x0D if self.active_tab == 0 && !self.sessions.is_empty() => {
                self.detail_open = true;
                self.select_session(self.selected_session);
            }
            0x20 if self.active_tab == 0 => {
                if let Some(sid) = self
                    .sessions
                    .get(self.selected_session)
                    .map(|s| s.session_id.clone())
                {
                    self.confirm_bulk_nuke = false;
                    if !self.multi_selected.remove(&sid) {
                        self.multi_selected.insert(sid);
                    }
                }
            }
            0x56 => {
                // V toggles Formatted Blocks vs Raw JSONL!
                self.raw_mode = !self.raw_mode;
                self.cards_dirty = true;
                self.events_scroll = 0.0;
                self.status_msg = if self.raw_mode {
                    "Transcript view -> Raw JSONL (V)".into()
                } else {
                    "Transcript view -> Rendered blocks (V)".into()
                };
                self.status_is_err = false;
            }
            0x44 if self.active_tab == 0 && self.detail_open => {
                // D flips the transcript direction
                self.set_transcript_order(!self.transcript_newest_first);
            }
            0x52 => self.trigger_refresh(),
            0x41 if self.active_tab == 0 => self.set_agent_filter(""),
            0x43 if self.active_tab == 0 => self.set_agent_filter("codex"),
            0x4C if self.active_tab == 0 => self.set_agent_filter("claude_code"),
            0x47 if self.active_tab == 0 => self.set_agent_filter("antigravity"),
            0x50 if self.active_tab == 0 => self.set_agent_filter("pi"),
            0x4F if self.active_tab == 0 => self.set_agent_filter("opencode"),
            0x54 => {
                self.theme_preset = self.theme_preset.next();
                self.status_msg = format!("Theme -> {}", self.theme_preset.label());
                self.status_is_err = false;
            }
            _ => {}
        }
    }

    fn on_char(&mut self, ch: char) {
        if self.session_search_focused || self.search_focused {
            if !ch.is_control() {
                let text = ch.to_string();
                self.edit_focused_query(|q, c| search::insert_text(q, c, &text));
            }
        } else if ch == '/' {
            if self.active_tab == 0 && self.detail_open {
                self.session_search_focused = true;
            } else {
                if self.active_tab > 1 {
                    self.active_tab = 0;
                }
                self.search_focused = true;
            }
        }
    }

    fn render(&mut self, ui: &mut Ui<'_>, info: &FrameInfo) {
        self.drain_worker();
        self.sync_rules();
        if self.pending_fetches > 0 {
            *ui.needs_anim_frame = true;
        }

        let shell = ui.app_shell(
            info.viewport,
            "Kiroku",
            NAV_ITEMS,
            &mut self.active_tab,
            &mut self.nav_expanded,
            self.theme_preset.label(),
            info.breakpoint,
            info.is_maximized,
            info.is_focused,
        );

        if shell.theme_cycled {
            self.theme_preset = self.theme_preset.next();
            self.status_msg = format!("Theme -> {}", self.theme_preset.label());
            self.status_is_err = false;
        }

        let slide_y = ui.page_entrance_offset();
        ui.canvas.push_clip(shell.content);
        match self.active_tab {
            0 => self.render_sessions(ui, shell.content, info, slide_y),
            1 => self.render_memories(ui, shell.content, slide_y),
            2 => self.render_burn(ui, shell.content, slide_y),
            _ => self.render_cluster_and_themes(ui, shell.content, slide_y),
        }
        ui.canvas.pop_clip();

        let right_hint = format!(
            "/ Search · Shift+Drag Pick · Esc Close · V {} · Ctrl+T",
            if self.raw_mode { "Blocks" } else { "JSONL" }
        );
        ui.status_bar(
            shell.status_bar,
            &self.status_msg,
            &right_hint,
            if self.status_is_err || !self.connected {
                Tone::Danger
            } else {
                Tone::Neutral
            },
        );
    }
}

// =========================================================================
// Non-intrusive In-Process kuro-ui Canvas Audit & 30fps MP4 Showcase Mode
// (Zero workspace hijacking, zero wtype, exact real Canvas rendering!)
// =========================================================================

#[cfg(target_os = "linux")]
fn render_one_frame(
    app: &mut KirokuDesktop,
    canvas: &Canvas,
    anims: &mut HashMap<u64, f32>,
    w_dip: u32,
    h_dip: u32,
    scale: f32,
    input: InputState,
) -> Vec<u8> {
    let px_w = (w_dip as f32 * scale).round() as u32;
    let px_h = (h_dip as f32 * scale).round() as u32;
    canvas.set_scale(scale);
    canvas.ensure_size(px_w, px_h);

    let theme = app
        .custom_theme()
        .unwrap_or_else(|| Theme::resolve(app.theme_preset));
    let info = FrameInfo {
        viewport: Rect::new(0.0, 0.0, w_dip as f32, h_dip as f32),
        dpi: 96.0 * scale,
        scale,
        dt: 0.033,
        breakpoint: Breakpoint::from_width(w_dip as f32),
        os_dark: theme.is_dark,
        os_accent: None,
        is_maximized: true,
        is_focused: true,
    };

    let mut active_slider = None;
    let mut needs_anim = false;
    let mut tb_hits = Vec::new();
    let mut wcmd = WindowCommand::None;

    canvas.begin_draw(theme.colors.bg_canvas);
    {
        let mut ui = Ui {
            canvas,
            theme,
            input,
            dt: 0.033,
            active_slider_id: &mut active_slider,
            anims,
            needs_anim_frame: &mut needs_anim,
            titlebar_interactive: &mut tb_hits,
            window_cmd: &mut wcmd,
        };
        app.render(&mut ui, &info);
    }

    let mut xrgb = vec![0u32; (px_w * px_h) as usize];
    canvas.present_to_xrgb(&mut xrgb);
    let mut rgb = Vec::with_capacity((px_w * px_h * 3) as usize);
    for px in xrgb {
        rgb.push(((px >> 16) & 0xFF) as u8);
        rgb.push(((px >> 8) & 0xFF) as u8);
        rgb.push((px & 0xFF) as u8);
    }
    rgb
}

#[cfg(target_os = "linux")]
fn write_rgb_png(path: &Path, px_w: u32, px_h: u32, rgb: &[u8]) -> Result<(), String> {
    let mut child = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &format!("{px_w}x{px_h}"),
            "-i",
            "-",
            "-frames:v",
            "1",
            &path.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn ffmpeg: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(rgb)
            .map_err(|e| format!("write ffmpeg png: {e}"))?;
    }
    let st = child.wait().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!("ffmpeg png exited {st}"));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn run_offscreen_audit(out_dir: &str) -> Result<(), String> {
    std::fs::create_dir_all(out_dir).map_err(|e| e.to_string())?;
    let mut app = KirokuDesktop::new(false);
    let canvas = Canvas::new(1.25);
    let mut anims = HashMap::new();

    let snap_input = |app: &mut KirokuDesktop,
                      anims: &mut HashMap<u64, f32>,
                      name: &str,
                      w: u32,
                      h: u32,
                      scale: f32,
                      input: InputState|
     -> Result<(), String> {
        let px_w = (w as f32 * scale).round() as u32;
        let px_h = (h as f32 * scale).round() as u32;
        let mut rgb = Vec::new();
        for _ in 0..4 {
            rgb = render_one_frame(app, &canvas, anims, w, h, scale, input);
        }
        let p = Path::new(out_dir).join(name);
        write_rgb_png(&p, px_w, px_h, &rgb)?;
        println!("rendered {}", p.display());
        Ok(())
    };
    let snap_sized = |app: &mut KirokuDesktop,
                      anims: &mut HashMap<u64, f32>,
                      name: &str,
                      w: u32,
                      h: u32,
                      scale: f32| {
        snap_input(app, anims, name, w, h, scale, InputState::default())
    };
    let settle = |app: &mut KirokuDesktop| {
        for _ in 0..400 {
            app.drain_worker();
            if app.pending_fetches == 0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    };

    // 0a. Half-screen tiled Hyprland geometry (1005x1230 @ 1.25x -> 804x984 DIP) Main Sessions View
    app.load_sync_for_offscreen("");
    app.detail_open = false;
    snap_sized(&mut app, &mut anims, "00a-halfscreen-main.png", 804, 984, 1.25)?;

    // 0b. Half-screen tiled Hyprland Focus transcript auto-adaptation
    app.detail_open = true;
    app.detail_mode = DetailOpenMode::Side;
    snap_sized(&mut app, &mut anims, "00b-halfscreen-focus.png", 804, 984, 1.25)?;
    app.detail_open = false;

    // 1. Main Sessions List + Multi-select Bulk Bar (with Combine!)
    for s in app.sessions.iter().take(2) {
        app.multi_selected.insert(s.session_id.clone());
    }
    snap_sized(&mut app, &mut anims, "01-sessions-main-bulk.png", 1440, 900, 1.25)?;
    app.multi_selected.clear();

    // 1b. Global Search Results with Highlighted Important Excerpts & Hit Counts!
    app.search_query = "omaphone".into();
    app.load_sync_for_offscreen("");
    app.detail_open = false;
    snap_sized(&mut app, &mut anims, "01b-search-highlights.png", 1440, 900, 1.25)?;

    // 2b. In-Session Search with Highlighted Matching Transcript Blocks!
    if let Some(first) = app.sessions.first().cloned() {
        app.detail_open = true;
        app.detail_mode = DetailOpenMode::Side;
        app.detail_session_id = first.session_id.clone();
        app.session_search_query = "omaphone".into();
        app.session_search_only_matches = true;
        let (evs, tot) = search_local_session_events_sync(None, &first.session_id, "omaphone");
        app.session_search_events = evs;
        app.session_search_total = tot;
        app.cards_dirty = true;
        snap_sized(&mut app, &mut anims, "02b-in-session-search.png", 1440, 900, 1.25)?;
    }
    app.search_query.clear();
    app.session_search_query.clear();
    app.session_search_events.clear();
    app.session_search_total = 0;
    app.load_sync_for_offscreen("");

    // 2. Side Drawer Open + Rendered Blocks + Bottom Telemetry Bar
    app.detail_open = true;
    app.detail_mode = DetailOpenMode::Side;
    snap_sized(&mut app, &mut anims, "02-sessions-side-blocks.png", 1440, 900, 1.25)?;

    // 3. Popup Modal + Raw JSONL Mode
    app.detail_mode = DetailOpenMode::Popup;
    app.raw_mode = true;
    app.cards_dirty = true;
    snap_sized(&mut app, &mut anims, "03-popup-raw-jsonl.png", 1440, 900, 1.25)?;
    app.raw_mode = false;
    app.detail_open = false;
    app.detail_mode = DetailOpenMode::Side;
    app.cards_dirty = true;

    // 4. Scalable Agent Dropdown Popover on Main View
    app.agent_dropdown_open = true;
    snap_sized(&mut app, &mut anims, "04-agent-dropdown.png", 1440, 900, 1.25)?;
    app.agent_dropdown_open = false;

    // 5. Cluster Dropdown Popover on Main View
    app.hub_dropdown_open = true;
    snap_sized(&mut app, &mut anims, "05-cluster-dropdown.png", 1440, 900, 1.25)?;
    app.hub_dropdown_open = false;

    // 6. Codex Filter + Focus Mode
    app.load_sync_for_offscreen("codex");
    app.detail_open = true;
    app.detail_mode = DetailOpenMode::Focus;
    snap_sized(&mut app, &mut anims, "06-codex-focus-blocks.png", 1440, 900, 1.25)?;
    app.detail_open = false;
    app.detail_mode = DetailOpenMode::Side;

    // 7. Memories tab
    app.load_sync_for_offscreen("");
    app.active_tab = 1;
    snap_sized(&mut app, &mut anims, "07-memories.png", 1440, 900, 1.25)?;

    // 8. Burn & Soft Pricing tab
    app.active_tab = 2;
    snap_sized(&mut app, &mut anims, "08-burn-pricing.png", 1440, 900, 1.25)?;

    // 9. Cluster & Themes tab
    app.active_tab = 3;
    snap_sized(&mut app, &mut anims, "09-cluster-themes.png", 1440, 900, 1.25)?;

    // 10. Omatsuri Washi (Light theme) on Main Sessions View
    app.active_tab = 0;
    app.detail_open = false;
    app.theme_preset = ThemePreset::OmatsuriWashi;
    snap_sized(&mut app, &mut anims, "10-washi-light.png", 1440, 900, 1.25)?;

    // 11. Zed Dark theme on Main Sessions View
    app.theme_preset = ThemePreset::ZedDark;
    snap_sized(&mut app, &mut anims, "11-zed-dark.png", 1440, 900, 1.25)?;

    // 12. Search rules: chips + cursor inside the text, half-screen
    app.search_query = "kuro* /wcag|contrast/ -#wip agent:claude".into();
    app.search_cursor = 5;
    app.search_focused = true;
    app.load_sync_for_offscreen("");
    snap_sized(&mut app, &mut anims, "12-search-rules.png", 804, 984, 1.25)?;

    // 13. Tag completions and badges
    app.search_query = "#".into();
    app.search_cursor = 1;
    app.load_sync_for_offscreen("");
    snap_sized(&mut app, &mut anims, "13-tag-suggestions.png", 804, 984, 1.25)?;

    // 14. Invalid regex, light theme
    app.theme_preset = ThemePreset::Win10FluentLight;
    app.search_query = "/(unclosed/".into();
    app.search_cursor = 11;
    app.load_sync_for_offscreen("");
    snap_sized(&mut app, &mut anims, "14-invalid-regex.png", 804, 984, 1.25)?;

    // 15. Newest-first transcript in a narrow Side pane, paged in through the real worker
    app.theme_preset = ThemePreset::OmatsuriSumi;
    app.search_query.clear();
    app.search_cursor = 0;
    app.search_focused = false;
    app.load_sync_for_offscreen("");
    app.detail_open = true;
    app.detail_mode = DetailOpenMode::Side;
    app.has_more_events = true;
    app.set_transcript_order(true);
    settle(&mut app);
    snap_sized(&mut app, &mut anims, "15-transcript-newest.png", 1000, 900, 1.25)?;

    // 16. Timeline rail with a hovered tick: the longest session with errors, find in `All` mode
    app.set_transcript_order(false);
    let longest = (0..app.sessions.len())
        .max_by_key(|&i| (app.sessions[i].error_count > 0, app.sessions[i].turn_count));
    if let Some(idx) = longest {
        app.select_session(idx);
        settle(&mut app);
        for _ in 0..4 {
            app.request_more_events();
            settle(&mut app);
        }
        app.set_find_query("error".into());
        app.session_search_only_matches = false;
        app.trigger_session_search();
        settle(&mut app);
        snap_sized(&mut app, &mut anims, "16-timeline-rail.png", 1440, 900, 1.25)?;
        let rail = app.timeline.rail;
        if let Some(tick) = app.timeline.ticks.get(app.timeline.ticks.len() / 3) {
            let input = InputState {
                mouse_x: rail.x + rail.w * 0.5,
                mouse_y: tick.y,
                mouse_inside: true,
                ..InputState::default()
            };
            snap_input(&mut app, &mut anims, "16-timeline-rail.png", 1440, 900, 1.25, input)?;
        }
    }

    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run_offscreen_audit(_out_dir: &str) -> Result<(), String> {
    Err("--render-audit is only supported on the Linux software canvas backend".into())
}

#[cfg(target_os = "linux")]
fn run_showcase_recorder(out_mp4: &str) -> Result<(), String> {
    if let Some(parent) = Path::new(out_mp4).parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let (w, h, scale) = (1440u32, 900u32, 1.0f32);
    let mut child = Command::new("ffmpeg")
        .args([
            "-y",
            "-loglevel",
            "error",
            "-f",
            "rawvideo",
            "-pixel_format",
            "rgb24",
            "-video_size",
            &format!("{w}x{h}"),
            "-framerate",
            "24",
            "-i",
            "-",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-crf",
            "18",
            "-preset",
            "fast",
            "-movflags",
            "+faststart",
            out_mp4,
        ])
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("spawn ffmpeg mp4: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("ffmpeg stdin missing")?;

    let mut app = KirokuDesktop::new(false);
    let canvas = Canvas::new(scale);
    let mut anims = HashMap::new();

    let mut hold = |app: &mut KirokuDesktop, frames: usize| -> Result<(), String> {
        for _ in 0..frames {
            let rgb = render_one_frame(app, &canvas, &mut anims, w, h, scale, InputState::default());
            stdin.write_all(&rgb).map_err(|e| e.to_string())?;
        }
        Ok(())
    };

    // Scene 1: Main Sessions View + Multi-select Bulk Bar (Combine / Pin / Nuke)
    app.load_sync_for_offscreen("");
    app.detail_open = false;
    hold(&mut app, 36)?;
    for s in app.sessions.iter().take(2) {
        app.multi_selected.insert(s.session_id.clone());
    }
    hold(&mut app, 36)?;
    app.multi_selected.clear();

    // Scene 1b: Global Search with Highlighted Excerpts + In-Session Find Highlights
    app.search_query = "omaphone".into();
    app.load_sync_for_offscreen("");
    app.detail_open = false;
    hold(&mut app, 42)?;
    if let Some(first) = app.sessions.first().cloned() {
        app.detail_open = true;
        app.detail_mode = DetailOpenMode::Side;
        app.detail_session_id = first.session_id.clone();
        app.session_search_query = "omaphone".into();
        app.session_search_only_matches = true;
        let (evs, tot) = search_local_session_events_sync(None, &first.session_id, "omaphone");
        app.session_search_events = evs;
        app.session_search_total = tot;
        app.cards_dirty = true;
        hold(&mut app, 42)?;
    }
    app.search_query.clear();
    app.session_search_query.clear();
    app.session_search_events.clear();
    app.session_search_total = 0;
    app.load_sync_for_offscreen("");

    // Scene 2: Open Side Drawer + Smooth Scroll through Rendered Blocks
    app.detail_open = true;
    app.detail_mode = DetailOpenMode::Side;
    hold(&mut app, 36)?;
    for step in 0..24 {
        app.events_scroll = (step as f32) * 26.0;
        hold(&mut app, 1)?;
    }
    hold(&mut app, 24)?;
    app.events_scroll = 0.0;

    // Scene 3: Popup Modal + Raw JSONL Mode (V)
    app.detail_mode = DetailOpenMode::Popup;
    app.raw_mode = true;
    app.cards_dirty = true;
    hold(&mut app, 48)?;
    app.raw_mode = false;
    app.detail_open = false;
    app.detail_mode = DetailOpenMode::Side;
    app.cards_dirty = true;

    // Scene 4: Scalable Agent Dropdown & Cluster Dropdown Popovers
    app.agent_dropdown_open = true;
    hold(&mut app, 32)?;
    app.agent_dropdown_open = false;
    app.hub_dropdown_open = true;
    hold(&mut app, 36)?;
    app.hub_dropdown_open = false;

    // Scene 5: Codex Filter + Focus Mode
    app.load_sync_for_offscreen("codex");
    hold(&mut app, 30)?;
    if app.sessions.len() > 2 {
        app.selected_session = 2;
        let sid = app.sessions[2].session_id.clone();
        app.detail_session_id = sid.clone();
        app.detail_open = true;
        app.detail_mode = DetailOpenMode::Focus;
        if let Ok(conn) = client::open_local_db() {
            if let Ok(mut stmt) = conn.prepare(
                "SELECT seq, event_type, tool_name, file_path, content_text, created_at
                 FROM events WHERE session_id = ?1 ORDER BY seq ASC LIMIT 120",
            ) {
                if let Ok(rows) = stmt.query_map([sid], |r| {
                    Ok(EventItem {
                        seq: r.get(0)?,
                        event_type: r.get(1)?,
                        tool_name: r.get(2)?,
                        file_path: r.get(3)?,
                        content_text: r.get(4)?,
                        created_at: r.get(5)?,
                    })
                }) {
                    app.events = rows.filter_map(Result::ok).collect();
                    app.cards_dirty = true;
                }
            }
        }
        hold(&mut app, 42)?;
        app.detail_open = false;
        app.detail_mode = DetailOpenMode::Side;
    }

    // Scene 6: Memories Tab
    app.load_sync_for_offscreen("");
    app.active_tab = 1;
    hold(&mut app, 48)?;

    // Scene 7: Burn & Soft Pricing Tab (untracked pricing.toml)
    app.active_tab = 2;
    hold(&mut app, 54)?;

    // Scene 8: Cluster & Themes Tab
    app.active_tab = 3;
    hold(&mut app, 48)?;

    // Scene 9: Live Theme Cycling (Omatsuri Washi Light -> Zed Dark -> Win10 Fluent Dark)
    app.active_tab = 0;
    app.theme_preset = ThemePreset::OmatsuriWashi;
    hold(&mut app, 42)?;
    app.theme_preset = ThemePreset::ZedDark;
    hold(&mut app, 36)?;
    app.theme_preset = ThemePreset::Win10FluentDark;
    hold(&mut app, 42)?;
    app.theme_preset = ThemePreset::OmatsuriSumi;
    hold(&mut app, 36)?;

    drop(stdin);
    let st = child.wait().map_err(|e| e.to_string())?;
    if !st.success() {
        return Err(format!("ffmpeg mp4 exited {st}"));
    }
    println!("recorded {out_mp4}");
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn run_showcase_recorder(_out_mp4: &str) -> Result<(), String> {
    Err("--record-showcase is only supported on the Linux software canvas backend".into())
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 3 && args[1] == "--render-audit" {
        if let Err(e) = run_offscreen_audit(&args[2]) {
            eprintln!("audit failed: {e}");
            std::process::exit(1);
        }
        return;
    }
    if args.len() >= 3 && args[1] == "--record-showcase" {
        if let Err(e) = run_showcase_recorder(&args[2]) {
            eprintln!("record failed: {e}");
            std::process::exit(1);
        }
        return;
    }

    if let Err(e) = run(KirokuDesktop::new(true)) {
        eprintln!("kiroku-app error: {e}");
        std::process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc::{channel, Receiver, Sender};

    const UP: u32 = 0x26;
    const DOWN: u32 = 0x28;
    const LEFT: u32 = 0x25;
    const ENTER: u32 = 0x0D;
    const TAB: u32 = 0x09;

    /// App wired to plain channels, so no test touches the real database.
    fn app() -> (KirokuDesktop, Receiver<WorkerCmd>, Sender<WorkerEvent>) {
        let (tx, cmds) = channel();
        let (events, rx) = channel();
        let app = KirokuDesktop::with_worker(HubWorker { tx, rx }, LOCAL_ABI_URI.into(), false);
        (app, cmds, events)
    }

    fn session(id: &str, tags: &[&str]) -> SessionItem {
        serde_json::from_value(serde_json::json!({ "session_id": id, "tags": tags })).unwrap()
    }

    fn event(seq: i64, text: &str) -> EventItem {
        serde_json::from_value(serde_json::json!({
            "seq": seq, "event_type": "user", "content_text": text
        }))
        .unwrap()
    }

    fn type_text(app: &mut KirokuDesktop, text: &str) {
        text.chars().for_each(|c| app.on_char(c));
    }

    #[cfg(target_os = "linux")]
    fn draw(app: &mut KirokuDesktop) {
        draw_with(app, InputState::default());
    }

    #[cfg(target_os = "linux")]
    fn draw_with(app: &mut KirokuDesktop, input: InputState) {
        let canvas = Canvas::new(1.0);
        render_one_frame(app, &canvas, &mut HashMap::new(), 804, 600, 1.0, input);
    }

    fn session_with_status(id: &str, status: &str) -> SessionItem {
        SessionItem {
            status: status.into(),
            ..session(id, &[])
        }
    }

    #[test]
    fn header_nuke_refuses_a_running_session_even_when_armed() {
        let (mut app, cmds, _ev) = app();
        let live = session_with_status("live", "running");
        app.press_nuke(&live);
        assert_eq!(app.confirm_nuke_sid, None);
        assert_eq!(app.status_msg, "Cannot nuke active running session");
        // Armed while idle, then the session started running again.
        app.confirm_nuke_sid = Some("live".into());
        app.press_nuke(&live);
        assert_eq!(app.confirm_nuke_sid, None);
        assert!(cmds.try_recv().is_err());

        let idle = session_with_status("idle", "idle");
        app.press_nuke(&idle);
        app.press_nuke(&idle);
        assert!(matches!(cmds.try_recv(), Ok(WorkerCmd::NukeSession { session_id, .. }) if session_id == "idle"));
    }

    #[test]
    fn bulk_nuke_dispatches_only_sessions_not_in_use() {
        let (mut app, cmds, _ev) = app();
        app.sessions = vec![
            session_with_status("live", "running"),
            session_with_status("a", "idle"),
            session_with_status("b", "completed"),
        ];
        app.multi_selected = HashSet::from(["live".to_string()]);
        app.press_bulk_nuke();
        assert!(!app.confirm_bulk_nuke);
        assert_eq!(
            app.status_msg,
            "Selected session(s) are currently running — cannot nuke"
        );

        app.multi_selected.extend(["a".to_string(), "b".to_string()]);
        app.press_bulk_nuke();
        assert!(app.confirm_bulk_nuke);
        assert!(cmds.try_recv().is_err());
        app.press_bulk_nuke();
        match cmds.try_recv() {
            Ok(WorkerCmd::NukeSessions { mut session_ids, skipped, .. }) => {
                session_ids.sort();
                assert_eq!((session_ids, skipped), (vec!["a".into(), "b".into()], 1));
            }
            _ => panic!("expected a bulk nuke command"),
        }
        assert!(app.multi_selected.is_empty() && !app.confirm_bulk_nuke);
    }

    #[test]
    fn keys_edit_at_the_cursor_in_both_boxes() {
        for in_session in [false, true] {
            let (mut app, _cmds, _ev) = app();
            app.detail_open = in_session;
            app.session_search_focused = in_session;
            app.search_focused = !in_session;
            type_text(&mut app, "held");
            app.on_key_down(LEFT, false);
            type_text(&mut app, "lo wor");
            app.on_key_down(0x08, false);
            app.on_key_down(0x2E, false);
            let (q, c) = if in_session {
                (&app.session_search_query, app.session_search_cursor)
            } else {
                (&app.search_query, app.search_cursor)
            };
            assert_eq!((q.as_str(), c), ("hello wo", 8));
            app.on_key_down(0x55, true);
            assert_eq!(app.search_cursor + app.session_search_cursor, 0);
        }
    }

    #[test]
    fn arrows_move_the_list_while_searching_and_enter_opens_the_pick() {
        let (mut app, _cmds, _ev) = app();
        app.sessions = vec![session("a", &[]), session("b", &[]), session("c", &[])];
        app.search_focused = true;
        app.on_key_down(DOWN, false);
        app.on_key_down(DOWN, false);
        app.on_key_down(DOWN, false);
        app.on_key_down(UP, false);
        assert_eq!(app.selected_session, 1);
        assert!(app.search_focused);
        app.on_key_down(ENTER, false);
        assert!(app.detail_open);
        assert_eq!(app.detail_session_id, "b");
    }

    #[test]
    fn tag_suggestions_take_arrows_and_tab_before_the_list() {
        let (mut app, _cmds, _ev) = app();
        app.sessions = vec![session("a", &[]), session("b", &[])];
        app.facets.tags = vec![("ui".into(), 3), ("urgent".into(), 1)];
        app.search_focused = true;
        type_text(&mut app, "#u");
        app.on_key_down(DOWN, false);
        assert_eq!((app.tag_suggest_idx, app.selected_session), (1, 0));
        app.on_key_down(TAB, false);
        assert_eq!(app.search_query, "#urgent ");
        assert!(app.tag_suggestions().is_none());
        assert!(app.sessions_rules.has_tag("urgent"));
        app.toggle_tag_filter("urgent");
        assert_eq!(app.search_query, "");
        assert!(app.sessions_rules.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn match_navigation_visits_only_matches_in_both_modes() {
        for only_matches in [true, false] {
            let (mut app, _cmds, ev) = app();
            app.sessions = vec![session("s", &[])];
            app.detail_session_id = "s".into();
            app.detail_open = true;
            app.session_search_focused = true;
            app.events = (0..40).map(|i| event(i, &format!("event {i}"))).collect();
            app.total_session_events = 40;
            type_text(&mut app, "hit");
            app.session_search_only_matches = only_matches;
            ev.send(WorkerEvent::SessionSearchLoaded {
                session_id: "s".into(),
                query: "hit".into(),
                events: [5, 17, 30].map(|i| event(i, "hit")).to_vec(),
                total_matches: 3,
                latency_us: 0,
            })
            .unwrap();
            draw(&mut app);

            let mut seen = Vec::new();
            for key in [DOWN, DOWN, ENTER, UP] {
                app.on_key_down(key, false);
                draw(&mut app);
                let card = app.active_match_card().unwrap();
                seen.push(app.active_display_event(card).unwrap().seq);
                if !only_matches {
                    let above: f32 = app.cached_cards[..card]
                        .iter()
                        .map(|c| c.as_ref().unwrap().total_height + 10.0)
                        .sum();
                    assert!((app.events_scroll - above).abs() < 1.0, "card {card}");
                }
            }
            assert_eq!(seen, [17, 30, 5, 30], "only_matches={only_matches}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_match_beyond_the_loaded_page_fetches_until_it_is_reachable() {
        let (mut app, cmds, ev) = app();
        app.sessions = vec![session("s", &[])];
        app.detail_session_id = "s".into();
        app.detail_open = true;
        app.events = vec![event(0, "x")];
        app.has_more_events = true;
        app.session_search_query = "hit".into();
        app.sync_rules();
        app.session_search_only_matches = false;
        app.session_search_events = vec![event(0, "hit"), event(1, "hit")];
        app.session_search_total = 2;
        app.jump_session_match(1);
        draw(&mut app);
        assert!(app.scroll_to_match);
        assert!(cmds
            .try_iter()
            .any(|c| matches!(c, WorkerCmd::FetchMoreEvents { cursor: 0, .. })));
        ev.send(WorkerEvent::DetailLoaded {
            session_id: "s".into(),
            events: vec![event(1, "hit")],
            total_events: 2,
            append: true,
            newest_first: false,
            has_more: false,
            latency_us: 0,
        })
        .unwrap();
        draw(&mut app);
        assert!(!app.scroll_to_match);
        assert_eq!(app.active_match_card(), Some(1));
    }

    const KEY_D: u32 = 0x44;

    fn open_transcript(app: &mut KirokuDesktop, seqs: std::ops::Range<i64>, total: usize) {
        app.sessions = vec![session("s", &[])];
        app.detail_session_id = "s".into();
        app.detail_open = true;
        app.has_more_events = seqs.end - seqs.start < total as i64;
        app.events = seqs.map(|i| event(i, &format!("event {i}"))).collect();
        app.total_session_events = total;
    }

    fn page(seqs: std::ops::Range<i64>, append: bool, newest_first: bool) -> WorkerEvent {
        WorkerEvent::DetailLoaded {
            session_id: "s".into(),
            has_more: if newest_first { seqs.start > 0 } else { seqs.end < 150 },
            events: seqs.map(|i| event(i, &format!("event {i}"))).collect(),
            total_events: 150,
            append,
            newest_first,
            latency_us: 0,
        }
    }

    fn shown_seqs(app: &KirokuDesktop) -> Vec<i64> {
        (0..app.active_display_events_len())
            .map(|i| app.active_display_event(i).unwrap().seq)
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn transcript_order_flips_the_cards_in_blocks_and_jsonl() {
        for raw in [false, true] {
            let (mut app, cmds, _ev) = app();
            open_transcript(&mut app, 0..4, 4);
            app.events[3] = event(3, &"long line\n".repeat(60));
            app.expanded_events.insert(3);
            app.raw_mode = raw;
            let cards = |app: &KirokuDesktop| -> Vec<(i64, bool)> {
                let cards = app.cached_cards.iter().flatten();
                cards.map(|c| (c.seq, c.is_expanded)).collect()
            };
            draw(&mut app);
            let oldest = [(0, false), (1, false), (2, false), (3, true)];
            assert_eq!(cards(&app), oldest, "raw={raw}");

            app.events_scroll = 50.0;
            app.on_key_down(KEY_D, false);
            assert_eq!(app.events_scroll, 0.0);
            assert_eq!(app.status_msg, "Transcript order -> Newest first");
            // The expanded card fills the viewport, so lay the rest out explicitly.
            draw(&mut app);
            (0..4).for_each(|i| app.materialize_card(i, app.cached_card_width));
            let mut newest = oldest;
            newest.reverse();
            assert_eq!(cards(&app), newest, "raw={raw}");

            app.on_key_down(KEY_D, false);
            assert_eq!(shown_seqs(&app), [0, 1, 2, 3]);
            assert_eq!(app.status_msg, "Transcript order -> Oldest first");
            // A fully loaded transcript is reordered in place.
            assert_eq!(cmds.try_iter().count(), 0);
        }
    }

    #[test]
    fn the_order_key_is_typed_into_a_focused_search_box() {
        let (mut app, _cmds, _ev) = app();
        open_transcript(&mut app, 0..4, 4);
        app.session_search_focused = true;
        app.on_key_down(KEY_D, false);
        assert!(!app.transcript_newest_first);
        app.session_search_focused = false;
        app.detail_open = false;
        app.on_key_down(KEY_D, false);
        assert!(!app.transcript_newest_first);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn match_navigation_runs_top_down_when_newest_first() {
        for only_matches in [true, false] {
            let (mut app, _cmds, ev) = app();
            open_transcript(&mut app, 0..40, 40);
            app.set_transcript_order(true);
            app.session_search_focused = true;
            type_text(&mut app, "hit");
            app.session_search_only_matches = only_matches;
            ev.send(WorkerEvent::SessionSearchLoaded {
                session_id: "s".into(),
                query: "hit".into(),
                events: [5, 17, 30].map(|i| event(i, "hit")).to_vec(),
                total_matches: 3,
                latency_us: 0,
            })
            .unwrap();
            draw(&mut app);

            let active = |app: &KirokuDesktop| {
                let card = app.active_match_card().unwrap();
                let seq = app.active_display_event(card).unwrap().seq;
                assert_eq!(app.cached_cards[card].as_ref().unwrap().seq, seq);
                if !only_matches {
                    let above: f32 = app.cached_cards[..card]
                        .iter()
                        .map(|c| c.as_ref().unwrap().total_height + 10.0)
                        .sum();
                    assert!((app.events_scroll - above).abs() < 1.0, "card {card}");
                }
                (app.session_search_idx, seq)
            };
            let mut seen = vec![active(&app)];
            for key in [DOWN, DOWN, ENTER, UP] {
                app.on_key_down(key, false);
                draw(&mut app);
                seen.push(active(&app));
            }
            let expected = [(0, 30), (1, 17), (2, 5), (0, 30), (2, 5)];
            assert_eq!(seen, expected, "only_matches={only_matches}");
        }
    }

    #[test]
    fn newest_first_loads_the_true_latest_page_then_older_ones() {
        let (mut app, cmds, ev) = app();
        open_transcript(&mut app, 0..60, 150);
        app.request_more_events();
        app.set_transcript_order(true);
        // Event 59 is not the newest, so nothing is shown until the real last page is here.
        assert!(app.events.is_empty());
        assert!(matches!(
            cmds.try_iter().last(),
            Some(WorkerCmd::FetchDetail { newest_first: true, .. })
        ));
        ev.send(page(60..120, true, false)).unwrap();
        app.drain_worker();
        assert!(app.events.is_empty(), "stale page from the other end");

        ev.send(page(90..150, false, true)).unwrap();
        app.drain_worker();
        assert_eq!(shown_seqs(&app), (90..150).rev().collect::<Vec<_>>());

        app.request_more_events();
        assert!(matches!(
            cmds.try_iter().last(),
            Some(WorkerCmd::FetchMoreEvents { cursor: 90, newest_first: true, .. })
        ));
        ev.send(page(30..90, true, true)).unwrap();
        app.drain_worker();
        assert_eq!(shown_seqs(&app), (30..150).rev().collect::<Vec<_>>());

        // A refresh answers with the oldest page: keep the view and ask for the right end.
        ev.send(page(0..60, false, false)).unwrap();
        app.drain_worker();
        assert_eq!(shown_seqs(&app)[0], 149);
        assert!(matches!(
            cmds.try_iter().last(),
            Some(WorkerCmd::FetchDetail { newest_first: true, .. })
        ));
    }

    #[test]
    fn timeline_markers_follow_the_displayed_order_and_filter() {
        use timeline::MarkerKind::{Error, Match, User};
        let (mut app, _cmds, _ev) = app();
        open_transcript(&mut app, 10..15, 5);
        app.events[1].event_type = "assistant".into();
        app.events[2].event_type = "tool_error".into();
        app.events[3].event_type = "error".into();
        app.session_search_query = "hit".into();
        app.sync_rules();
        app.session_search_events = vec![event(13, "hit"), event(14, "hit")];
        let markers = |app: &KirokuDesktop| -> Vec<_> {
            let markers = app.timeline_markers().into_iter();
            markers.map(|m| (m.card, m.seq, m.kind)).collect()
        };

        app.session_search_only_matches = false;
        let oldest = [(0, 10, User), (2, 12, Error), (3, 13, Match), (4, 14, Match)];
        assert_eq!(markers(&app), oldest);
        app.set_transcript_order(true);
        let newest = [(0, 14, Match), (1, 13, Match), (2, 12, Error), (4, 10, User)];
        assert_eq!(markers(&app), newest);

        app.session_search_only_matches = true;
        assert_eq!(markers(&app), [(0, 14, Match), (1, 13, Match)]);
        app.set_transcript_order(false);
        assert_eq!(markers(&app), [(0, 13, Match), (1, 14, Match)]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn clicking_a_tick_jumps_to_its_card_and_nothing_else() {
        let modes = [DetailOpenMode::Side, DetailOpenMode::Popup, DetailOpenMode::Focus];
        for (mode, raw, newest) in modes
            .into_iter()
            .flat_map(|m| [false, true].map(|raw| (m, raw)))
            .flat_map(|(m, raw)| [false, true].map(|newest| (m, raw, newest)))
        {
            let case = format!("{mode:?} raw={raw} newest={newest}");
            let (mut app, _cmds, _ev) = app();
            open_transcript(&mut app, 0..40, 40);
            app.events.iter_mut().for_each(|e| {
                e.content_text = Some("a long expandable line\n".repeat(20));
            });
            app.detail_mode = mode;
            app.raw_mode = raw;
            app.transcript_newest_first = newest;
            app.session_search_focused = true;
            draw(&mut app);

            let tick = app.timeline.ticks[20];
            let mut input = InputState {
                mouse_x: app.timeline.rail.x + 2.0,
                mouse_y: tick.y,
                mouse_inside: true,
                mouse_down: true,
                mouse_just_pressed: true,
                ..InputState::default()
            };
            draw_with(&mut app, input);
            assert_eq!(app.events_scroll, 0.0, "{case}");
            input.mouse_down = false;
            input.mouse_just_pressed = false;
            input.mouse_just_released = true;
            draw_with(&mut app, input);
            let target = app.events_scroll;
            draw(&mut app);

            let above: f32 = app.cached_cards[..tick.marker.card]
                .iter()
                .map(|c| c.as_ref().unwrap().total_height + 10.0)
                .sum();
            assert!((target - above).abs() < 1.0, "{case}");
            assert_eq!(app.events_scroll, target, "{case}");
            assert!(app.timeline.ticks[20].active, "{case}");
            assert!(!app.timeline.ticks[0].active, "{case}");
            assert!(app.expanded_events.is_empty(), "{case}");
            assert!(app.session_search_focused && app.detail_open, "{case}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_rail_takes_no_space_without_markers() {
        let (mut app, _cmds, _ev) = app();
        open_transcript(&mut app, 0..3, 3);
        draw(&mut app);
        let with_rail = app.cached_card_width;
        app.events.iter_mut().for_each(|e| e.event_type = "assistant".into());
        draw(&mut app);
        assert!(app.timeline.ticks.is_empty());
        assert_eq!(app.cached_card_width, with_rail + timeline::RAIL_W);
    }
}
