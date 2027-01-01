use kiroku_search::{self as search, Doc, Domain, Field, ParsedQuery};
use reqwest::blocking::Client;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const LOCAL_ABI_URI: &str = "direct://local";

#[derive(Debug, Clone, Deserialize)]
pub struct PeerItem {
    pub name: String,
    pub url: String,
    #[serde(default)]
    pub is_self: bool,
    #[serde(default)]
    pub online: bool,
    pub latency_ms: Option<u64>,
    pub sessions_total: Option<usize>,
    pub memories_total: Option<usize>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionItem {
    pub session_id: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub agent_kind: String,
    #[serde(default)]
    pub status: String,
    pub node_hostname: Option<String>,
    #[serde(default)]
    pub node_id: String,
    pub node_cluster: Option<String>,
    pub repo_name: Option<String>,
    pub git_branch: Option<String>,
    pub model_primary: Option<String>,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub turn_count: i64,
    #[serde(default)]
    pub tool_call_count: i64,
    #[serde(default)]
    pub error_count: i64,
    #[serde(default)]
    pub tokens_input: i64,
    #[serde(default)]
    pub tokens_output: i64,
    #[serde(default)]
    pub tokens_cache_read: i64,
    #[serde(default)]
    pub cost_usd_micros: i64,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default, deserialize_with = "deserialize_tags")]
    pub tags: Vec<String>,
    #[serde(default)]
    pub match_snippet: Option<String>,
    #[serde(default)]
    pub match_count: usize,
}

/// Comma-separated session IDs that must never be nuked, whatever their status.
const ACTIVE_SESSION_ENV: &str = "KIROKU_ACTIVE_SESSION_ID";

fn parse_active_ids(raw: &str) -> HashSet<String> {
    raw.split(',')
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .map(ToString::to_string)
        .collect()
}

pub fn active_session_ids() -> HashSet<String> {
    parse_active_ids(&std::env::var(ACTIVE_SESSION_ENV).unwrap_or_default())
}

/// Statuses kirokud counts as active.
const ACTIVE_STATUSES: [&str; 3] = ["running", "waiting_input", "compacting"];

/// In-use sessions cannot be nuked: an active status, or listed in `active_ids`.
pub fn is_protected_session(session_id: &str, status: &str, active_ids: &HashSet<String>) -> bool {
    let status = status.trim();
    ACTIVE_STATUSES.iter().any(|s| status.eq_ignore_ascii_case(s))
        || active_ids.contains(session_id.trim())
}

pub fn is_session_protected(session: &SessionItem) -> bool {
    is_protected_session(&session.session_id, &session.status, &active_session_ids())
}

fn active_nuke_error(session_id: &str) -> String {
    format!("Cannot nuke active running session {session_id}")
}

fn nuke_summary(deleted: usize, skipped: usize) -> String {
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    let (d, s) = (plural(deleted), plural(skipped));
    match (deleted, skipped) {
        (_, 0) => format!("Nuked {deleted} session{d} with tombstones"),
        (0, _) => format!("Skipped {skipped} active running session{s} — nothing nuked"),
        _ => format!("Nuked {deleted} session{d} (skipped {skipped} active running session{s})"),
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScopeFacets {
    pub total_sessions: usize,
    pub agents: Vec<(String, usize)>,
    pub repos: Vec<(String, usize)>,
    pub collections: Vec<(String, usize)>,
    /// Session tags, most used first.
    pub tags: Vec<(String, usize)>,
    /// Memory tags, most used first.
    pub memory_tags: Vec<(String, usize)>,
}

impl ScopeFacets {
    /// Tags to suggest: the searched table's own tags with counts, then tags only the other has.
    pub fn known_tags(&self, domain: Domain) -> Vec<(String, usize)> {
        let (own, other) = match domain {
            Domain::Memories => (&self.memory_tags, &self.tags),
            _ => (&self.tags, &self.memory_tags),
        };
        let extra = other
            .iter()
            .filter(|(t, _)| !own.iter().any(|(o, _)| o == t))
            .map(|(t, _)| (t.clone(), 0));
        own.iter().cloned().chain(extra).collect()
    }
}

/// Accepts a JSON array of tags or a raw `tags_json` string; anything else yields no tags.
fn deserialize_tags<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
    Ok(match Value::deserialize(d)? {
        Value::String(raw) => search::parse_tags_json(&raw),
        other => search::tags_from_value(&other),
    })
}

impl SessionItem {
    /// Searchable metadata of this session (transcript events are evaluated separately).
    pub fn search_doc(&self) -> Doc<'_> {
        let title = self.title.as_deref().unwrap_or("");
        let repo = self.repo_name.as_deref().unwrap_or("");
        let model = self.model_primary.as_deref().unwrap_or("");
        let mut text = vec![title, repo, model, self.session_id.as_str()];
        let mut fields = vec![
            (Field::Agent, self.agent_kind.as_str()),
            (Field::Agent, self.short_agent_lower()),
            (Field::Repo, if repo.is_empty() { "local" } else { repo }),
            (Field::Model, model),
            (Field::Collection, self.collection.as_deref().unwrap_or("")),
            (Field::Branch, self.git_branch.as_deref().unwrap_or("")),
            (Field::Title, title),
            (Field::Status, self.status.as_str()),
            (Field::Id, self.session_id.as_str()),
        ];
        for t in &self.tags {
            text.push(t);
            fields.push((Field::Tag, t));
        }
        Doc {
            text,
            fields,
            pinned: Some(self.pinned),
            has_error: Some(self.error_count > 0 || self.status == "error"),
        }
    }

    pub fn clean_title(&self) -> String {
        let raw = self.title.as_deref().unwrap_or(&self.session_id);
        let cleaned = sanitize_single_line(raw, 120);
        if cleaned.is_empty() {
            self.session_id.clone()
        } else {
            cleaned
        }
    }

    pub fn host_label(&self) -> &str {
        self.node_hostname
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.node_id)
    }

    pub fn short_agent_lower(&self) -> &'static str {
        match self.agent_kind.as_str() {
            "codex" => "codex",
            "claude_code" => "claude",
            "antigravity" => "agy",
            "opencode" => "opencode",
            "pi" => "pi",
            _ => "agent",
        }
    }
}

pub const EVENTS_PAGE_SIZE: usize = 60;

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EventItem {
    #[serde(default)]
    pub seq: i64,
    #[serde(default)]
    pub event_type: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content_text: Option<String>,
    #[serde(default)]
    pub created_at: i64,
}

impl EventItem {
    pub fn search_doc(&self) -> Doc<'_> {
        let content = self.content_text.as_deref().unwrap_or("");
        let tool = self.tool_name.as_deref().unwrap_or("");
        let file = self.file_path.as_deref().unwrap_or("");
        Doc {
            text: vec![content, tool, file],
            fields: vec![
                (Field::Content, content),
                (Field::Tool, tool),
                (Field::File, file),
                (Field::Role, self.event_type.as_str()),
            ],
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct MemoryItem {
    pub memory_id: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub scope: String,
    pub repo_name: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub source_agent: String,
    #[serde(default)]
    pub collection: Option<String>,
    #[serde(default, deserialize_with = "deserialize_tags")]
    pub tags: Vec<String>,
}

impl MemoryItem {
    pub fn search_doc(&self) -> Doc<'_> {
        let repo = self.repo_name.as_deref().unwrap_or("");
        let mut text = vec![self.title.as_str(), self.content.as_str(), repo];
        let mut fields = vec![
            (Field::Title, self.title.as_str()),
            (Field::Repo, repo),
            (Field::Collection, self.collection.as_deref().unwrap_or("")),
            (Field::Kind, self.kind.as_str()),
            (Field::Scope, self.scope.as_str()),
            (Field::Agent, self.source_agent.as_str()),
        ];
        for t in &self.tags {
            text.push(t);
            fields.push((Field::Tag, t));
        }
        Doc {
            text,
            fields,
            pinned: Some(self.pinned),
            has_error: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BurnBucket {
    #[serde(default)]
    pub key: String,
    #[serde(default)]
    pub sessions: usize,
    #[serde(default)]
    pub tokens_input: i64,
    #[serde(default)]
    pub tokens_output: i64,
    #[serde(default)]
    pub cost_usd_micros: i64,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct BurnSummary {
    #[serde(default)]
    pub total_sessions: usize,
    #[serde(default)]
    pub total_tokens_input: i64,
    #[serde(default)]
    pub total_tokens_output: i64,
    #[serde(default)]
    pub total_tokens_cache_read: i64,
    #[serde(default)]
    pub total_cost_usd_micros: i64,
    #[serde(default)]
    pub cache_hit_ratio: f64,
    #[serde(default)]
    pub buckets: Vec<BurnBucket>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PricingInfo {
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub exists: bool,
    #[serde(default)]
    pub rules_count: usize,
    pub source: Option<String>,
}

#[derive(Debug)]
pub enum WorkerCmd {
    RefreshAll {
        hub: String,
        hub_name: String,
        query: String,
        agent: String,
        repo: String,
        collection: String,
        burn_window: String,
    },
    FetchSessions {
        hub: String,
        query: String,
        agent: String,
        repo: String,
        collection: String,
    },
    FetchDetail {
        hub: String,
        session_id: String,
        newest_first: bool,
    },
    /// Next page past `cursor`: newer events, or older ones when `newest_first`.
    FetchMoreEvents {
        hub: String,
        session_id: String,
        cursor: i64,
        newest_first: bool,
    },
    SearchSessionEvents {
        hub: String,
        session_id: String,
        query: String,
    },
    FetchMemories {
        hub: String,
        query: String,
    },
    FetchBurn {
        hub: String,
        window: String,
    },
    TogglePin {
        hub: String,
        session_id: String,
        pinned: bool,
        query: String,
        agent: String,
        repo: String,
        collection: String,
    },
    ToggleMemoryPin {
        hub: String,
        memory_id: String,
        pinned: bool,
        query: String,
    },
    CopyText {
        text: String,
        toast: String,
    },
    CopyHandoff {
        hub: String,
        session_id: String,
    },
    ForkSession {
        hub: String,
        session_id: String,
        query: String,
        agent: String,
        repo: String,
        collection: String,
    },
    NukeSession {
        hub: String,
        session_id: String,
        query: String,
        agent: String,
        repo: String,
        collection: String,
        burn_window: String,
    },
    NukeSessions {
        hub: String,
        session_ids: Vec<String>,
        /// In-use sessions the UI already left out, added to the reported skip count.
        skipped: usize,
        query: String,
        agent: String,
        repo: String,
        collection: String,
        burn_window: String,
    },
    DeleteMemory {
        hub: String,
        memory_id: String,
        query: String,
    },
    DownloadPricing {
        hub: String,
        source: String,
        query: String,
        agent: String,
        repo: String,
        collection: String,
        burn_window: String,
    },
    CombineSessions {
        hub: String,
        session_ids: Vec<String>,
        title: String,
        query: String,
        agent: String,
        repo: String,
        collection: String,
    },
    CleanupScratch {
        hub: String,
        execute: bool,
        query: String,
        agent: String,
        repo: String,
        collection: String,
        burn_window: String,
    },
    StartLocalServer {
        hub: String,
        query: String,
        agent: String,
        repo: String,
        collection: String,
    },
}

#[derive(Debug)]
pub enum WorkerEvent {
    /// A queued fetch was dropped in favour of a newer one.
    Superseded,
    PeersLoaded {
        cluster_name: String,
        peers: Vec<PeerItem>,
    },
    FacetsLoaded {
        facets: ScopeFacets,
    },
    PeerCountsUpdated {
        url: String,
        sessions_total: usize,
        memories_total: usize,
    },
    SessionsLoaded {
        connected: bool,
        sessions: Vec<SessionItem>,
        total_matching: usize,
        latency_us: u64,
        transport: String,
        error: Option<String>,
    },
    DetailLoaded {
        session_id: String,
        /// Always ascending by `seq`, whichever end the page was read from.
        events: Vec<EventItem>,
        total_events: usize,
        append: bool,
        /// The page was read from the end of the session, so `has_more` means older events.
        newest_first: bool,
        has_more: bool,
        latency_us: u64,
    },
    SessionSearchLoaded {
        session_id: String,
        query: String,
        events: Vec<EventItem>,
        total_matches: usize,
        latency_us: u64,
    },
    MemoriesLoaded {
        memories: Vec<MemoryItem>,
    },
    BurnLoaded {
        burn: BurnSummary,
    },
    PricingLoaded {
        pricing: PricingInfo,
    },
    Toast {
        message: String,
        is_error: bool,
    },
}

pub struct HubWorker {
    pub tx: Sender<WorkerCmd>,
    pub rx: Receiver<WorkerEvent>,
}

fn home_dir() -> PathBuf {
    std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir())
}

pub fn resolve_web_url(
    active_hub: &str,
    web_env: Option<&str>,
    hub_env: Option<&str>,
    listen_env: Option<&str>,
) -> Option<String> {
    if active_hub != LOCAL_ABI_URI {
        let trimmed = active_hub.trim().trim_end_matches('/');
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }
    if let Some(u) = web_env.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(u.trim_end_matches('/').to_string());
    }
    if let Some(u) = hub_env
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != LOCAL_ABI_URI)
    {
        return Some(u.trim_end_matches('/').to_string());
    }
    if let Some(addr) = listen_env.map(str::trim).filter(|s| !s.is_empty()) {
        if addr.starts_with("http://") || addr.starts_with("https://") {
            return Some(addr.trim_end_matches('/').to_string());
        }
        return Some(format!("http://{}", addr.trim_end_matches('/')));
    }
    None
}

pub fn web_ui_url(active_hub: &str) -> Option<String> {
    resolve_web_url(
        active_hub,
        std::env::var("KIROKU_WEB_URL").ok().as_deref(),
        std::env::var("KIROKU_HUB_URL").ok().as_deref(),
        std::env::var("KIROKU_LISTEN").ok().as_deref(),
    )
}

pub fn local_db_path() -> PathBuf {
    if let Ok(d) = std::env::var("KIROKU_DATA_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d).join("kiroku.db");
        }
    }
    home_dir().join(".local/share/kiroku/kiroku.db")
}

pub fn local_pricing_path() -> PathBuf {
    if let Ok(p) = std::env::var("KIROKU_PRICING_FILE") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    home_dir().join(".config/kiroku/pricing.toml")
}

pub fn local_cluster_name() -> String {
    if let Ok(n) = std::env::var("KIROKU_CLUSTER_NAME") {
        if !n.trim().is_empty() {
            return n.trim().to_string();
        }
    }
    let host = std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "local".into());
    format!("{host}-local")
}

pub fn configured_remote_peers() -> Vec<(String, String)> {
    let raw = std::env::var("KIROKU_PEERS")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_default();
    let mut out = Vec::new();
    for part in raw.split(',') {
        let item = part.trim();
        if item.is_empty() {
            continue;
        }
        if let Some((n, u)) = item.split_once('=') {
            out.push((
                n.trim().to_string(),
                u.trim().trim_end_matches('/').to_string(),
            ));
        } else {
            let u = item.trim_end_matches('/').to_string();
            let n = u
                .trim_start_matches("https://")
                .trim_start_matches("http://")
                .split(&[':', '/'][..])
                .next()
                .unwrap_or("peer")
                .to_string();
            out.push((n, u));
        }
    }
    out
}

pub fn open_local_db() -> Result<Connection, String> {
    let path = local_db_path();
    let conn = Connection::open(&path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(3000));
    Ok(conn)
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Synchronously loads a complete initial snapshot from local SQLite WAL ABI (used for offscreen audit/recording).
pub fn load_local_snapshot_sync(
    query: &str,
    agent: &str,
    burn_window: &str,
) -> (
    String,
    Vec<PeerItem>,
    ScopeFacets,
    Vec<SessionItem>,
    usize,
    Vec<EventItem>,
    Vec<MemoryItem>,
    BurnSummary,
    PricingInfo,
    u64,
) {
    let cluster = local_cluster_name();
    let (sc, mc) = direct_counts();
    let mut peers = vec![PeerItem {
        name: cluster.clone(),
        url: LOCAL_ABI_URI.into(),
        is_self: true,
        online: true,
        latency_ms: Some(0),
        sessions_total: Some(sc),
        memories_total: Some(mc),
        error: None,
    }];
    for (pname, purl) in configured_remote_peers() {
        peers.push(PeerItem {
            name: pname,
            url: purl,
            is_self: false,
            online: false,
            latency_ms: None,
            sessions_total: None,
            memories_total: None,
            error: Some("offline".into()),
        });
    }
    let start = Instant::now();
    let facets = query_local_facets_inner(None);
    let (sessions, total) =
        query_local_sessions_inner(None, query, agent, "", "").unwrap_or_default();
    let lat = start.elapsed().as_micros() as u64;
    let events = sessions
        .first()
        .map(|s| query_local_detail_inner(None, &s.session_id))
        .unwrap_or_default();
    let memories = query_local_memories_inner(None, query);
    let burn = query_local_burn_inner(None, burn_window);
    let pricing = read_local_pricing_info();
    (
        cluster, peers, facets, sessions, total, events, memories, burn, pricing, lat,
    )
}

fn is_coalescable(cmd: &WorkerCmd) -> bool {
    matches!(
        cmd,
        WorkerCmd::FetchSessions { .. }
            | WorkerCmd::FetchMemories { .. }
            | WorkerCmd::FetchDetail { .. }
            | WorkerCmd::SearchSessionEvents { .. }
    )
}

impl HubWorker {
    pub fn spawn() -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<WorkerCmd>();
        let (ev_tx, ev_rx) = mpsc::channel::<WorkerEvent>();

        let token = std::env::var("KIROKU_TOKEN").ok().filter(|s| !s.is_empty());

        thread::spawn(move || {
            let client = Client::builder()
                .connect_timeout(Duration::from_millis(1200))
                .timeout(Duration::from_secs(10))
                .build()
                .unwrap_or_else(|_| Client::new());

            // Persistent SQLite WAL connection inside the worker thread for ~150us reads!
            let mut local_conn = open_local_db().ok();

            let mut queue = VecDeque::new();
            loop {
                if queue.is_empty() {
                    match cmd_rx.recv() {
                        Ok(cmd) => queue.push_back(cmd),
                        Err(_) => break,
                    }
                }
                queue.extend(cmd_rx.try_iter());
                let Some(cmd) = queue.pop_front() else {
                    continue;
                };
                // Rapid keystrokes: a read is dropped when a newer one of the same kind is queued.
                if is_coalescable(&cmd)
                    && queue
                        .iter()
                        .any(|q| std::mem::discriminant(q) == std::mem::discriminant(&cmd))
                {
                    if !matches!(cmd, WorkerCmd::FetchMemories { .. }) {
                        let _ = ev_tx.send(WorkerEvent::Superseded);
                    }
                    continue;
                }
                dispatch_cmd(cmd, &client, &mut local_conn, token.as_deref(), &ev_tx);
            }
        });

        Self {
            tx: cmd_tx,
            rx: ev_rx,
        }
    }
}

fn dispatch_cmd(
    cmd: WorkerCmd,
    client: &Client,
    local_conn: &mut Option<Connection>,
    token: Option<&str>,
    ev_tx: &Sender<WorkerEvent>,
) {
    if local_conn.is_none() {
        *local_conn = open_local_db().ok();
    }

    match cmd {
        WorkerCmd::RefreshAll {
            hub,
            hub_name,
            query,
            agent,
            repo,
            collection,
            burn_window,
        } => {
            if hub == LOCAL_ABI_URI {
                let facets = query_local_facets_inner(local_conn.as_ref());
                let _ = ev_tx.send(WorkerEvent::FacetsLoaded { facets });
                let first_sid = direct_fetch_sessions(
                    local_conn.as_ref(),
                    &query,
                    &agent,
                    &repo,
                    &collection,
                    ev_tx,
                );
                if let Some(sid) = first_sid {
                    direct_fetch_detail(local_conn.as_ref(), &sid, None, false, ev_tx);
                }
                direct_fetch_memories(local_conn.as_ref(), &query, ev_tx);
                direct_fetch_burn(local_conn.as_ref(), &burn_window, ev_tx);
                direct_fetch_pricing(ev_tx);
                let (sess_cnt, mem_cnt) = direct_counts();
                let cluster = local_cluster_name();
                let remotes = configured_remote_peers();
                let mut initial_peers = vec![PeerItem {
                    name: cluster.clone(),
                    url: LOCAL_ABI_URI.into(),
                    is_self: true,
                    online: true,
                    latency_ms: Some(0),
                    sessions_total: Some(sess_cnt),
                    memories_total: Some(mem_cnt),
                    error: None,
                }];
                for (pname, purl) in &remotes {
                    initial_peers.push(PeerItem {
                        name: pname.clone(),
                        url: purl.clone(),
                        is_self: false,
                        online: false,
                        latency_ms: None,
                        sessions_total: None,
                        memories_total: None,
                        error: Some("probing…".into()),
                    });
                }
                let _ = ev_tx.send(WorkerEvent::PeersLoaded {
                    cluster_name: cluster.clone(),
                    peers: initial_peers,
                });
                spawn_remote_peer_probe(
                    cluster,
                    sess_cnt,
                    mem_cnt,
                    remotes,
                    token.map(ToString::to_string),
                    ev_tx.clone(),
                );
            } else {
                do_fetch_peers(client, token, &hub, &hub_name, ev_tx);
                do_fetch_facets(client, token, &hub, ev_tx);
                let first_sid = do_fetch_sessions(
                    client,
                    token,
                    &hub,
                    &query,
                    &agent,
                    &repo,
                    &collection,
                    ev_tx,
                );
                if let Some(sid) = first_sid {
                    do_fetch_detail(client, token, &hub, &sid, ev_tx);
                }
                do_fetch_memories(client, token, &hub, &query, ev_tx);
                do_fetch_burn(client, token, &hub, &burn_window, ev_tx);
                do_fetch_pricing(client, token, &hub, ev_tx);
            }
        }
        WorkerCmd::FetchSessions {
            hub,
            query,
            agent,
            repo,
            collection,
        } => {
            if hub == LOCAL_ABI_URI {
                let first = direct_fetch_sessions(
                    local_conn.as_ref(),
                    &query,
                    &agent,
                    &repo,
                    &collection,
                    ev_tx,
                );
                if let Some(sid) = first {
                    direct_fetch_detail(local_conn.as_ref(), &sid, None, false, ev_tx);
                }
            } else {
                let first = do_fetch_sessions(
                    client,
                    token,
                    &hub,
                    &query,
                    &agent,
                    &repo,
                    &collection,
                    ev_tx,
                );
                if let Some(sid) = first {
                    do_fetch_detail(client, token, &hub, &sid, ev_tx);
                }
            }
        }
        WorkerCmd::FetchDetail {
            hub,
            session_id,
            newest_first,
        } => {
            if hub == LOCAL_ABI_URI {
                direct_fetch_detail(local_conn.as_ref(), &session_id, None, newest_first, ev_tx);
            } else {
                do_fetch_detail(client, token, &hub, &session_id, ev_tx);
            }
        }
        WorkerCmd::FetchMoreEvents {
            hub,
            session_id,
            cursor,
            newest_first,
        } => {
            if hub == LOCAL_ABI_URI {
                direct_fetch_detail(
                    local_conn.as_ref(),
                    &session_id,
                    Some(cursor),
                    newest_first,
                    ev_tx,
                );
            }
        }
        WorkerCmd::SearchSessionEvents {
            hub,
            session_id,
            query,
        } => {
            if hub == LOCAL_ABI_URI {
                direct_search_session_events(local_conn.as_ref(), &session_id, &query, ev_tx);
            } else {
                do_search_session_events(client, token, &hub, &session_id, &query, ev_tx);
            }
        }
        WorkerCmd::FetchMemories { hub, query } => {
            if hub == LOCAL_ABI_URI {
                direct_fetch_memories(local_conn.as_ref(), &query, ev_tx);
            } else {
                do_fetch_memories(client, token, &hub, &query, ev_tx);
            }
        }
        WorkerCmd::FetchBurn { hub, window } => {
            if hub == LOCAL_ABI_URI {
                direct_fetch_burn(local_conn.as_ref(), &window, ev_tx);
            } else {
                do_fetch_burn(client, token, &hub, &window, ev_tx);
            }
        }
        WorkerCmd::CopyText { text, toast } => {
            let ok = copy_to_clipboard(&text);
            let _ = ev_tx.send(WorkerEvent::Toast {
                message: if ok {
                    toast
                } else {
                    "Clipboard helper (wl-copy) unavailable".into()
                },
                is_error: !ok,
            });
        }
        WorkerCmd::TogglePin {
            hub,
            session_id,
            pinned,
            query,
            agent,
            repo,
            collection,
        } => {
            if hub == LOCAL_ABI_URI {
                let res = open_local_db().and_then(|c| {
                    c.execute(
                        "UPDATE sessions SET pinned = ?1 WHERE session_id = ?2",
                        params![if pinned { 1 } else { 0 }, session_id],
                    )
                    .map_err(|e| e.to_string())
                });
                match res {
                    Ok(_) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: if pinned {
                                "Session pinned".into()
                            } else {
                                "Session unpinned".into()
                            },
                            is_error: false,
                        });
                        let _ = direct_fetch_sessions(
                            local_conn.as_ref(),
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Pin failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            } else {
                let url = format!("{}/v1/sessions/{}", hub, pct_encode(&session_id));
                let mut req = client.patch(&url).json(&json!({ "pinned": pinned }));
                if let Some(t) = token {
                    req = req.bearer_auth(t);
                }
                match req.send().and_then(|r| r.error_for_status()) {
                    Ok(_) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: if pinned {
                                "Session pinned".into()
                            } else {
                                "Session unpinned".into()
                            },
                            is_error: false,
                        });
                        let _ = do_fetch_sessions(
                            client,
                            token,
                            &hub,
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Pin failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            }
        }
        WorkerCmd::ToggleMemoryPin {
            hub,
            memory_id,
            pinned,
            query,
        } => {
            if hub == LOCAL_ABI_URI {
                let res = open_local_db().and_then(|c| {
                    c.execute(
                        "UPDATE memories SET pinned = ?1 WHERE memory_id = ?2",
                        params![if pinned { 1 } else { 0 }, memory_id],
                    )
                    .map_err(|e| e.to_string())
                });
                match res {
                    Ok(_) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: if pinned {
                                "Memory pinned".into()
                            } else {
                                "Memory unpinned".into()
                            },
                            is_error: false,
                        });
                        direct_fetch_memories(local_conn.as_ref(), &query, ev_tx);
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Pin memory failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            } else {
                let url = format!("{}/v1/memories/{}", hub, pct_encode(&memory_id));
                let mut req = client.patch(&url).json(&json!({ "pinned": pinned }));
                if let Some(t) = token {
                    req = req.bearer_auth(t);
                }
                if req.send().and_then(|r| r.error_for_status()).is_ok() {
                    do_fetch_memories(client, token, &hub, &query, ev_tx);
                }
            }
        }
        WorkerCmd::CopyHandoff { hub, session_id } => {
            if hub == LOCAL_ABI_URI {
                let md = direct_build_handoff(local_conn.as_ref(), &session_id);
                let ok = copy_to_clipboard(&md);
                let _ = ev_tx.send(WorkerEvent::Toast {
                    message: if ok {
                        "Handoff brief copied to clipboard".into()
                    } else {
                        "Handoff built (wl-copy unavailable)".into()
                    },
                    is_error: !ok,
                });
            } else {
                let url = format!("{}/v1/sessions/{}/handoff", hub, pct_encode(&session_id));
                let mut req = client.post(&url).json(&json!({
                    "target_agent": "claude",
                    "include_diff_stat": true
                }));
                if let Some(t) = token {
                    req = req.bearer_auth(t);
                }
                match req
                    .send()
                    .and_then(|r| r.error_for_status())
                    .and_then(|r| r.json::<Value>())
                {
                    Ok(v) => {
                        let md = v.get("markdown").and_then(Value::as_str).unwrap_or_default();
                        let ok = copy_to_clipboard(md);
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: if ok {
                                "Handoff brief copied to clipboard".into()
                            } else {
                                "Handoff generated".into()
                            },
                            is_error: false,
                        });
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Handoff failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            }
        }
        WorkerCmd::ForkSession {
            hub,
            session_id,
            query,
            agent,
            repo,
            collection,
        } => {
            if hub == LOCAL_ABI_URI {
                match direct_fork_session(&session_id) {
                    Ok(new_id) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Forked -> {new_id}"),
                            is_error: false,
                        });
                        emit_local_facets_and_counts(local_conn.as_ref(), ev_tx);
                        let _ = direct_fetch_sessions(
                            local_conn.as_ref(),
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Fork failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            } else {
                let url = format!("{}/v1/sessions/{}/fork", hub, pct_encode(&session_id));
                let mut req = client.post(&url).json(&json!({}));
                if let Some(t) = token {
                    req = req.bearer_auth(t);
                }
                match req.send().and_then(|r| r.error_for_status()) {
                    Ok(_) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: "Session forked".into(),
                            is_error: false,
                        });
                        do_fetch_facets(client, token, &hub, ev_tx);
                        let _ = do_fetch_sessions(
                            client,
                            token,
                            &hub,
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Fork failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            }
        }
        WorkerCmd::NukeSession {
            hub,
            session_id,
            query,
            agent,
            repo,
            collection,
            burn_window,
        } => {
            if hub == LOCAL_ABI_URI {
                match direct_nuke_session(&session_id) {
                    Ok(()) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: "Session nuked with tombstone".into(),
                            is_error: false,
                        });
                        emit_local_facets_and_counts(local_conn.as_ref(), ev_tx);
                        let first = direct_fetch_sessions(
                            local_conn.as_ref(),
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                        if let Some(sid) = first {
                            direct_fetch_detail(local_conn.as_ref(), &sid, None, false, ev_tx);
                        }
                        direct_fetch_burn(local_conn.as_ref(), &burn_window, ev_tx);
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Nuke failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            } else {
                let active = active_session_ids();
                match remote_nuke_session(client, token, &hub, &session_id, &active) {
                    Ok(false) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Nuke failed: {}", active_nuke_error(&session_id)),
                            is_error: true,
                        });
                    }
                    Ok(true) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: "Session nuked with tombstone".into(),
                            is_error: false,
                        });
                        do_fetch_facets(client, token, &hub, ev_tx);
                        let first = do_fetch_sessions(
                            client,
                            token,
                            &hub,
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                        if let Some(sid) = first {
                            do_fetch_detail(client, token, &hub, &sid, ev_tx);
                        }
                        do_fetch_burn(client, token, &hub, &burn_window, ev_tx);
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Nuke failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            }
        }
        WorkerCmd::NukeSessions {
            hub,
            session_ids,
            mut skipped,
            query,
            agent,
            repo,
            collection,
            burn_window,
        } => {
            if session_ids.is_empty() {
                return;
            }
            if hub == LOCAL_ABI_URI {
                match direct_nuke_sessions(&session_ids) {
                    Ok((deleted, newly_active)) => {
                        skipped += newly_active;
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: nuke_summary(deleted, skipped),
                            is_error: false,
                        });
                        emit_local_facets_and_counts(local_conn.as_ref(), ev_tx);
                        let first = direct_fetch_sessions(
                            local_conn.as_ref(),
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                        if let Some(sid) = first {
                            direct_fetch_detail(local_conn.as_ref(), &sid, None, false, ev_tx);
                        }
                        direct_fetch_burn(local_conn.as_ref(), &burn_window, ev_tx);
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Bulk nuke failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            } else {
                let mut deleted = 0usize;
                let mut last_err: Option<String> = None;
                let active = active_session_ids();
                for sid in &session_ids {
                    match remote_nuke_session(client, token, &hub, sid, &active) {
                        Ok(true) => deleted += 1,
                        Ok(false) => skipped += 1,
                        Err(e) => last_err = Some(e),
                    }
                }
                if let Some(err) = last_err {
                    let _ = ev_tx.send(WorkerEvent::Toast {
                        message: format!(
                            "{} (error: {err})",
                            nuke_summary(deleted, skipped)
                        ),
                        is_error: true,
                    });
                } else {
                    let _ = ev_tx.send(WorkerEvent::Toast {
                        message: nuke_summary(deleted, skipped),
                        is_error: false,
                    });
                }
                do_fetch_facets(client, token, &hub, ev_tx);
                let first = do_fetch_sessions(
                    client,
                    token,
                    &hub,
                    &query,
                    &agent,
                    &repo,
                    &collection,
                    ev_tx,
                );
                if let Some(sid) = first {
                    do_fetch_detail(client, token, &hub, &sid, ev_tx);
                }
                do_fetch_burn(client, token, &hub, &burn_window, ev_tx);
            }
        }
        WorkerCmd::DeleteMemory {
            hub,
            memory_id,
            query,
        } => {
            if hub == LOCAL_ABI_URI {
                match direct_delete_memory(&memory_id) {
                    Ok(()) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: "Memory deleted with tombstone".into(),
                            is_error: false,
                        });
                        emit_local_facets_and_counts(local_conn.as_ref(), ev_tx);
                        direct_fetch_memories(local_conn.as_ref(), &query, ev_tx);
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Delete failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            } else {
                let url = format!("{}/v1/memories/{}", hub, pct_encode(&memory_id));
                let mut req = client.delete(&url);
                if let Some(t) = token {
                    req = req.bearer_auth(t);
                }
                match req.send().and_then(|r| r.error_for_status()) {
                    Ok(_) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: "Memory deleted".into(),
                            is_error: false,
                        });
                        do_fetch_facets(client, token, &hub, ev_tx);
                        do_fetch_memories(client, token, &hub, &query, ev_tx);
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Delete failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            }
        }
        WorkerCmd::DownloadPricing {
            hub,
            source,
            query,
            agent,
            repo,
            collection,
            burn_window,
        } => {
            // Run on a detached thread so network download never blocks local ABI clicks!
            let tx = ev_tx.clone();
            let tok = token.map(ToString::to_string);
            thread::spawn(move || {
                let _ = tx.send(WorkerEvent::Toast {
                    message: format!("Downloading {source} pricing catalog…"),
                    is_error: false,
                });
                if hub == LOCAL_ABI_URI {
                    let bin = resolve_kiroku_cli();
                    let out = Command::new(&bin)
                        .args(["pricing", "download", "--source", &source])
                        .output();
                    match out {
                        Ok(o) if o.status.success() => {
                            // Also trigger local kirokud recalculate if running
                            let _ = Command::new(&bin)
                                .args(["pricing", "recalculate"])
                                .output();
                            let _ = tx.send(WorkerEvent::Toast {
                                message: format!("Scaffolded pricing.toml from {source}"),
                                is_error: false,
                            });
                            direct_fetch_pricing(&tx);
                            direct_fetch_burn(None, &burn_window, &tx);
                            let _ = direct_fetch_sessions(
                                None,
                                &query,
                                &agent,
                                &repo,
                                &collection,
                                &tx,
                            );
                        }
                        Ok(o) => {
                            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                            let _ = tx.send(WorkerEvent::Toast {
                                message: format!("Pricing download failed: {err}"),
                                is_error: true,
                            });
                        }
                        Err(e) => {
                            let _ = tx.send(WorkerEvent::Toast {
                                message: format!("Pricing download failed: {e}"),
                                is_error: true,
                            });
                        }
                    }
                } else {
                    let c = Client::builder()
                        .timeout(Duration::from_secs(20))
                        .build()
                        .unwrap_or_else(|_| Client::new());
                    let url = format!("{hub}/v1/pricing/download");
                    let mut req = c.post(&url).json(&json!({
                        "source": source,
                        "recalculate": true,
                        "force_recalculate": false
                    }));
                    if let Some(ref t) = tok {
                        req = req.bearer_auth(t);
                    }
                    match req.send().and_then(|r| r.error_for_status()) {
                        Ok(_) => {
                            let _ = tx.send(WorkerEvent::Toast {
                                message: "Remote pricing.toml updated & recalculated".into(),
                                is_error: false,
                            });
                            do_fetch_pricing(&c, tok.as_deref(), &hub, &tx);
                            do_fetch_burn(&c, tok.as_deref(), &hub, &burn_window, &tx);
                            let _ = do_fetch_sessions(
                                &c,
                                tok.as_deref(),
                                &hub,
                                &query,
                                &agent,
                                &repo,
                                &collection,
                                &tx,
                            );
                        }
                        Err(e) => {
                            let _ = tx.send(WorkerEvent::Toast {
                                message: format!("Pricing download failed: {e}"),
                                is_error: true,
                            });
                        }
                    }
                }
            });
        }
        WorkerCmd::CombineSessions {
            hub,
            session_ids,
            title,
            query,
            agent,
            repo,
            collection,
        } => {
            if hub == LOCAL_ABI_URI {
                match direct_combine_sessions(&session_ids, &title) {
                    Ok((new_id, ev_count)) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!(
                                "Combined {} sessions -> {} ({ev_count} events)",
                                session_ids.len(),
                                new_id
                            ),
                            is_error: false,
                        });
                        emit_local_facets_and_counts(local_conn.as_ref(), ev_tx);
                        let first = direct_fetch_sessions(
                            local_conn.as_ref(),
                            &query,
                            &agent,
                            &repo,
                            &collection,
                            ev_tx,
                        );
                        if let Some(sid) = first {
                            direct_fetch_detail(local_conn.as_ref(), &sid, None, false, ev_tx);
                        }
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Combine failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            }
        }
        WorkerCmd::CleanupScratch {
            hub,
            execute,
            query,
            agent,
            repo,
            collection,
            burn_window,
        } => {
            if hub == LOCAL_ABI_URI {
                match direct_cleanup_scratch(execute) {
                    Ok((matched, deleted)) => {
                        let msg = if execute {
                            format!("Cleaned {deleted} scratch/empty sessions with tombstones")
                        } else if matched == 0 {
                            "No scratch or empty sessions to clean".into()
                        } else {
                            format!("Found {matched} scratch/empty sessions — click Clean again to execute")
                        };
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: msg,
                            is_error: false,
                        });
                        if execute && deleted > 0 {
                            emit_local_facets_and_counts(local_conn.as_ref(), ev_tx);
                            let first = direct_fetch_sessions(
                                local_conn.as_ref(),
                                &query,
                                &agent,
                                &repo,
                                &collection,
                                ev_tx,
                            );
                            if let Some(sid) = first {
                                direct_fetch_detail(local_conn.as_ref(), &sid, None, false, ev_tx);
                            }
                            direct_fetch_burn(local_conn.as_ref(), &burn_window, ev_tx);
                        }
                    }
                    Err(e) => {
                        let _ = ev_tx.send(WorkerEvent::Toast {
                            message: format!("Cleanup failed: {e}"),
                            is_error: true,
                        });
                    }
                }
            }
        }
        WorkerCmd::StartLocalServer {
            hub,
            query,
            agent,
            repo,
            collection,
        } => {
            let status = Command::new("systemctl")
                .args(["--user", "start", "kirokud.service", "kiroku-ship.service"])
                .status();
            match status {
                Ok(s) if s.success() => {
                    let _ = ev_tx.send(WorkerEvent::Toast {
                        message: "Local kirokud + kiroku-ship services active".into(),
                        is_error: false,
                    });
                }
                Ok(s) => {
                    let _ = ev_tx.send(WorkerEvent::Toast {
                        message: format!("systemctl exited with {s}"),
                        is_error: true,
                    });
                }
                Err(e) => {
                    let _ = ev_tx.send(WorkerEvent::Toast {
                        message: format!("Failed to start local services: {e}"),
                        is_error: true,
                    });
                }
            }
            if hub == LOCAL_ABI_URI {
                let first = direct_fetch_sessions(
                    local_conn.as_ref(),
                    &query,
                    &agent,
                    &repo,
                    &collection,
                    ev_tx,
                );
                if let Some(sid) = first {
                    direct_fetch_detail(local_conn.as_ref(), &sid, None, false, ev_tx);
                }
            }
        }
    }
}

fn resolve_kiroku_cli() -> PathBuf {
    let local = home_dir().join(".local/bin/kiroku");
    if local.is_file() {
        local
    } else {
        PathBuf::from("kiroku")
    }
}

fn spawn_remote_peer_probe(
    cluster: String,
    local_sessions: usize,
    local_memories: usize,
    remotes: Vec<(String, String)>,
    token: Option<String>,
    tx: Sender<WorkerEvent>,
) {
    thread::spawn(move || {
        let client = Client::builder()
            .connect_timeout(Duration::from_millis(1200))
            .timeout(Duration::from_millis(2000))
            .build()
            .unwrap_or_else(|_| Client::new());

        let mut peers = vec![PeerItem {
            name: cluster.clone(),
            url: LOCAL_ABI_URI.into(),
            is_self: true,
            online: true,
            latency_ms: Some(0),
            sessions_total: Some(local_sessions),
            memories_total: Some(local_memories),
            error: None,
        }];

        for (name, url) in remotes {
            let start = Instant::now();
            let mut req = client.get(format!("{url}/v1/fleet/summary"));
            if let Some(ref t) = token {
                req = req.bearer_auth(t);
            }
            match req.send() {
                Ok(resp) if resp.status().is_success() => {
                    let lat = start.elapsed().as_millis() as u64;
                    if let Ok(v) = resp.json::<Value>() {
                        peers.push(PeerItem {
                            name,
                            url,
                            is_self: false,
                            online: true,
                            latency_ms: Some(lat),
                            sessions_total: v
                                .get("sessions_total")
                                .and_then(Value::as_u64)
                                .map(|n| n as usize),
                            memories_total: v
                                .get("memories_total")
                                .and_then(Value::as_u64)
                                .map(|n| n as usize),
                            error: None,
                        });
                    }
                }
                Ok(resp) => {
                    peers.push(PeerItem {
                        name,
                        url,
                        is_self: false,
                        online: false,
                        latency_ms: Some(start.elapsed().as_millis() as u64),
                        sessions_total: None,
                        memories_total: None,
                        error: Some(format!("HTTP {}", resp.status())),
                    });
                }
                Err(e) => {
                    peers.push(PeerItem {
                        name,
                        url,
                        is_self: false,
                        online: false,
                        latency_ms: None,
                        sessions_total: None,
                        memories_total: None,
                        error: Some(if e.is_timeout() {
                            "offline".into()
                        } else {
                            "unreachable".into()
                        }),
                    });
                }
            }
        }

        let _ = tx.send(WorkerEvent::PeersLoaded {
            cluster_name: cluster,
            peers,
        });
    });
}

// =========================================================================
// Direct In-Process Local SQLite WAL ABI (<0.5ms, FTS5 + Atomic Tombstones!)
// =========================================================================

fn direct_counts_on(conn_opt: Option<&Connection>) -> (usize, usize) {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => match open_local_db() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return (0, 0),
        },
    };
    let s: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sessions WHERE archived = 0",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let m: i64 = conn
        .query_row("SELECT COUNT(*) FROM memories", [], |r| r.get(0))
        .unwrap_or(0);
    (s.max(0) as usize, m.max(0) as usize)
}

fn direct_counts() -> (usize, usize) {
    direct_counts_on(None)
}

fn emit_local_facets_and_counts(conn_opt: Option<&Connection>, tx: &Sender<WorkerEvent>) {
    let facets = query_local_facets_inner(conn_opt);
    let (sessions_total, memories_total) = direct_counts_on(conn_opt);
    let _ = tx.send(WorkerEvent::FacetsLoaded { facets });
    let _ = tx.send(WorkerEvent::PeerCountsUpdated {
        url: LOCAL_ABI_URI.into(),
        sessions_total,
        memories_total,
    });
}

fn clean_snippet_text(raw: &str, max_chars: usize) -> String {
    let stripped = raw
        .replace("<USER_REQUEST>", "")
        .replace("</USER_REQUEST>", "")
        .replace("<ADDITIONAL_METADATA>", "")
        .replace("</ADDITIONAL_METADATA>", "")
        .replace("**", "")
        .replace("__", "")
        .replace('\r', " ")
        .replace('\n', " ");
    let collapsed = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

fn query_tag_counts(conn: &Connection, sql: &str) -> Vec<(String, usize)> {
    let mut tags: Vec<String> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(sql) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            tags = rows
                .flatten()
                .flat_map(|raw| search::parse_tags_json(&raw))
                .collect();
        }
    }
    search::count_tags(tags.iter())
}

fn query_local_facets_inner(conn_opt: Option<&Connection>) -> ScopeFacets {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => match open_local_db() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return ScopeFacets::default(),
        },
    };
    let mut facets = ScopeFacets::default();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT agent_kind, COUNT(*) FROM sessions WHERE archived = 0 GROUP BY agent_kind ORDER BY COUNT(*) DESC, agent_kind ASC",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))) {
            facets.agents = rows.filter_map(Result::ok).collect();
        }
    }
    facets.total_sessions = facets.agents.iter().map(|(_, n)| *n).sum();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT COALESCE(r.display_name, 'local'), COUNT(*)
         FROM sessions s LEFT JOIN repos r ON r.repo_id = s.repo_id
         WHERE s.archived = 0
         GROUP BY COALESCE(r.display_name, 'local')
         ORDER BY COUNT(*) DESC LIMIT 12",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))) {
            facets.repos = rows.filter_map(Result::ok).collect();
        }
    }
    if let Ok(mut stmt) = conn.prepare(
        "SELECT collection, COUNT(*) FROM sessions
         WHERE archived = 0 AND collection IS NOT NULL AND collection != ''
         GROUP BY collection ORDER BY COUNT(*) DESC LIMIT 12",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as usize))) {
            facets.collections = rows.filter_map(Result::ok).collect();
        }
    }
    facets.tags = query_tag_counts(
        conn,
        "SELECT tags_json FROM sessions WHERE archived = 0 AND tags_json != '[]'",
    );
    facets.memory_tags =
        query_tag_counts(conn, "SELECT tags_json FROM memories WHERE tags_json != '[]'");
    facets
}

fn direct_combine_sessions(session_ids: &[String], title: &str) -> Result<(String, usize), String> {
    if session_ids.len() < 2 {
        return Err("select at least 2 sessions to combine".into());
    }
    let mut conn = open_local_db()?;
    let new_id = format!("kiroku:combined-{}", now_ms());
    let now = now_ms();
    let tx = conn.transaction().map_err(|e| e.to_string())?;

    let first_sid = &session_ids[0];
    tx.execute(
        "INSERT INTO sessions (
            session_id, native_session_id, agent_kind, node_id, repo_id, title, cwd,
            git_origin_url, git_branch, git_head_sha, model_primary, model_provider,
            status, started_at, updated_at, turn_count, tool_call_count, error_count,
            tokens_input, tokens_output, tokens_cache_read, tokens_cache_write,
            cost_usd_micros, source_path, collection, tags_json, pinned, archived
         )
         SELECT ?1, ?1, 'kiroku', node_id, repo_id, ?2, cwd,
                git_origin_url, git_branch, git_head_sha, model_primary, model_provider,
                'completed', ?3, ?3, 0, 0, 0, 0, 0, 0, 0, 0, 'kiroku:combined',
                collection, '[\"combined\"]', 1, 0
         FROM sessions WHERE session_id = ?4",
        params![new_id, title, now, first_sid],
    )
    .map_err(|e| e.to_string())?;

    let mut next_seq: i64 = 1;
    let mut total_in: i64 = 0;
    let mut total_out: i64 = 0;
    let mut total_cache: i64 = 0;
    let mut total_cost: i64 = 0;
    let mut total_turns: i64 = 0;

    for sid in session_ids {
        if let Ok((ti, to, tc, cost, turns)) = tx.query_row(
            "SELECT tokens_input, tokens_output, tokens_cache_read, cost_usd_micros, turn_count
             FROM sessions WHERE session_id = ?1",
            params![sid],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, i64>(2)?, r.get::<_, i64>(3)?, r.get::<_, i64>(4)?)),
        ) {
            total_in += ti;
            total_out += to;
            total_cache += tc;
            total_cost += cost;
            total_turns += turns;
        }

        let ev_rows: Vec<(String, Option<String>, Option<String>, Option<String>, Option<String>, Option<String>, i64)> = {
            let mut stmt = tx
                .prepare(
                    "SELECT event_type, role, model, tool_name, file_path, content_text, created_at
                     FROM events WHERE session_id = ?1 ORDER BY seq ASC",
                )
                .map_err(|e| e.to_string())?;
            let mapped = stmt
                .query_map(params![sid], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                        r.get(6)?,
                    ))
                })
                .map_err(|e| e.to_string())?;
            mapped.filter_map(Result::ok).collect()
        };

        for (et, role, model, tool, fp, content, ts) in ev_rows {
            let eid = format!("{new_id}:{next_seq}");
            tx.execute(
                "INSERT INTO events (event_id, session_id, branch_id, seq, event_type, role, model, tool_name, file_path, content_text, created_at)
                 VALUES (?1, ?2, 'main', ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![eid, new_id, next_seq, et, role, model, tool, fp, content, ts],
            )
            .map_err(|e| e.to_string())?;
            tx.execute(
                "INSERT INTO events_fts (event_id, session_id, content_text, file_path, tool_name, session_title)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    eid,
                    new_id,
                    content.as_deref().unwrap_or(""),
                    fp.as_deref().unwrap_or(""),
                    tool.as_deref().unwrap_or(""),
                    title
                ],
            )
            .map_err(|e| e.to_string())?;
            next_seq += 1;
        }
    }

    tx.execute(
        "UPDATE sessions SET turn_count = ?1, tokens_input = ?2, tokens_output = ?3,
                tokens_cache_read = ?4, cost_usd_micros = ?5 WHERE session_id = ?6",
        params![total_turns, total_in, total_out, total_cache, total_cost, new_id],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok((new_id, (next_seq - 1) as usize))
}

fn direct_cleanup_scratch(execute: bool) -> Result<(usize, usize), String> {
    direct_cleanup_scratch_on(&mut open_local_db()?, execute, &active_session_ids())
}

/// Returns `(matched, deleted)`; in-use sessions never match.
fn direct_cleanup_scratch_on(
    conn: &mut Connection,
    execute: bool,
    active_ids: &HashSet<String>,
) -> Result<(usize, usize), String> {
    // Take the write lock before reading status, so no session can start running in between.
    let behavior = if execute {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = conn
        .transaction_with_behavior(behavior)
        .map_err(|e| e.to_string())?;
    let matched: Vec<String> = {
        let mut stmt = tx
            .prepare(
                "SELECT session_id, status FROM sessions
                 WHERE pinned = 0 AND archived = 0
                   AND (cwd LIKE '/tmp%' OR turn_count <= 0 OR (turn_count <= 1 AND tokens_input = 0 AND tokens_output = 0))",
            )
            .map_err(|e| e.to_string())?;
        let mapped = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?;
        mapped
            .filter_map(Result::ok)
            .filter(|(sid, status)| !is_protected_session(sid, status, active_ids))
            .map(|(sid, _)| sid)
            .collect()
    };
    if !execute || matched.is_empty() {
        return Ok((matched.len(), 0));
    }
    let now = now_ms();
    for sid in &matched {
        tx.execute(
            "INSERT OR REPLACE INTO session_tombstones (session_id, nuked_at, reason) VALUES (?1, ?2, 'cleanup')",
            params![sid, now],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM events_fts WHERE session_id = ?1", params![sid])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM events WHERE session_id = ?1", params![sid])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM sessions WHERE session_id = ?1", params![sid])
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((matched.len(), matched.len()))
}

fn query_local_sessions_inner(
    conn_opt: Option<&Connection>,
    query: &str,
    agent: &str,
    repo: &str,
    collection: &str,
) -> Result<(Vec<SessionItem>, usize), String> {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => {
            owned = open_local_db()?;
            &owned
        }
    };

    let parsed = ParsedQuery::parse(query, Domain::Sessions);
    if parsed.error.is_some() {
        return Ok((Vec::new(), 0));
    }

    let mut where_sql = String::from("WHERE s.archived = 0");
    let mut bind_vals: Vec<String> = Vec::new();
    if !agent.is_empty() {
        bind_vals.push(agent.to_string());
        where_sql.push_str(&format!(" AND s.agent_kind = ?{}", bind_vals.len()));
    }
    if !repo.is_empty() {
        bind_vals.push(repo.to_string());
        where_sql.push_str(&format!(
            " AND COALESCE(r.display_name, 'local') = ?{}",
            bind_vals.len()
        ));
    }
    if !collection.is_empty() {
        bind_vals.push(collection.to_string());
        where_sql.push_str(&format!(" AND COALESCE(s.collection, '') = ?{}", bind_vals.len()));
    }

    // Query rules are evaluated in Rust, so only the unfiltered listing may be capped in SQL.
    let limit_sql = if parsed.is_empty() { "LIMIT 500" } else { "" };
    let sql = format!(
        "SELECT s.session_id, s.title, s.agent_kind, s.status,
                n.hostname, s.node_id, n.cluster_name,
                r.display_name, s.git_branch, s.model_primary, s.updated_at,
                s.turn_count, s.tool_call_count, s.error_count,
                s.tokens_input, s.tokens_output, s.tokens_cache_read,
                s.cost_usd_micros, s.pinned, s.collection, s.tags_json
         FROM sessions s
         LEFT JOIN nodes n ON n.node_id = s.node_id
         LEFT JOIN repos r ON r.repo_id = s.repo_id
         {where_sql}
         ORDER BY s.pinned DESC, s.updated_at DESC
         {limit_sql}"
    );

    let mut sessions = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&sql) {
        let rows = stmt.query_map(rusqlite::params_from_iter(bind_vals.iter()), |r| {
            Ok(SessionItem {
                session_id: r.get(0)?,
                title: r.get(1)?,
                agent_kind: r.get(2)?,
                status: r.get(3)?,
                node_hostname: r.get(4)?,
                node_id: r.get(5)?,
                node_cluster: r.get(6)?,
                repo_name: r.get(7)?,
                git_branch: r.get(8)?,
                model_primary: r.get(9)?,
                updated_at: r.get(10)?,
                turn_count: r.get(11)?,
                tool_call_count: r.get(12)?,
                error_count: r.get(13)?,
                tokens_input: r.get(14)?,
                tokens_output: r.get(15)?,
                tokens_cache_read: r.get(16)?,
                cost_usd_micros: r.get(17)?,
                pinned: r.get::<_, i64>(18).unwrap_or(0) != 0,
                collection: r.get(19)?,
                tags: search::parse_tags_json(&r.get::<_, String>(20).unwrap_or_default()),
                match_snippet: None,
                match_count: 0,
            })
        });
        if let Ok(mapped) = rows {
            sessions = mapped.filter_map(Result::ok).collect();
        }
    }

    if parsed.is_empty() {
        let count_sql = format!(
            "SELECT COUNT(*) FROM sessions s LEFT JOIN repos r ON r.repo_id = s.repo_id {where_sql}"
        );
        let total = conn
            .query_row(
                &count_sql,
                rusqlite::params_from_iter(bind_vals.iter()),
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0)
            .max(0) as usize;
        return Ok((sessions, total));
    }

    // FTS5 narrows which sessions need their transcript read; the parsed query then decides.
    let prefilters: Vec<Option<HashSet<String>>> = parsed
        .fts_groups()
        .into_iter()
        .map(|fts| fts.and_then(|fq| fts_session_ids(conn, &fq)))
        .collect();
    let needs_events = parsed.needs_events();
    let wants_excerpt = parsed.has_positive_text();
    let mut matched_sessions = Vec::new();
    for mut s in sessions {
        let meta = s.search_doc();
        let possible = parsed.groups.iter().zip(&prefilters).all(|(group, ids)| {
            ids.as_ref().is_none_or(|ids| ids.contains(&s.session_id))
                || group.iter().any(|l| l.hits(&meta))
        });
        if !possible {
            continue;
        }
        let events = if needs_events {
            load_session_events(conn, &s.session_id)
        } else {
            Vec::new()
        };
        let docs: Vec<Doc<'_>> = events.iter().map(EventItem::search_doc).collect();
        let Some(hits) = parsed.match_session(&meta, &docs) else {
            continue;
        };
        if wants_excerpt {
            s.match_count = hits.len();
            s.match_snippet = excerpt_for_hits(&parsed, &events, &hits);
        }
        matched_sessions.push(s);
    }
    let total = matched_sessions.len();
    Ok((matched_sessions, total))
}

/// Sessions with an FTS5 hit, or `None` when the index cannot answer (caller scans instead).
fn fts_session_ids(conn: &Connection, fts_query: &str) -> Option<HashSet<String>> {
    let mut stmt = conn
        .prepare("SELECT DISTINCT session_id FROM events_fts WHERE events_fts MATCH ?1")
        .ok()?;
    let rows = stmt
        .query_map(params![fts_query], |r| r.get::<_, String>(0))
        .ok()?;
    rows.collect::<Result<_, _>>().ok()
}

fn load_session_events(conn: &Connection, session_id: &str) -> Vec<EventItem> {
    let Ok(mut stmt) = conn.prepare_cached(
        "SELECT seq, event_type, tool_name, file_path, content_text, created_at
         FROM events WHERE session_id = ?1 ORDER BY seq ASC",
    ) else {
        return Vec::new();
    };
    let rows = stmt.query_map(params![session_id], |r| {
        Ok(EventItem {
            seq: r.get(0)?,
            event_type: r.get(1)?,
            tool_name: r.get(2)?,
            file_path: r.get(3)?,
            content_text: r.get(4)?,
            created_at: r.get(5)?,
        })
    });
    rows.map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// One-line excerpt around the first match, preferring conversation over tool output.
fn excerpt_for_hits(parsed: &ParsedQuery, events: &[EventItem], hits: &[usize]) -> Option<String> {
    let is_chat = |i: &usize| matches!(events[*i].event_type.as_str(), "user" | "assistant");
    let ordered = hits
        .iter()
        .filter(|i| is_chat(i))
        .chain(hits.iter().filter(|i| !is_chat(i)));
    for &i in ordered {
        let ev = &events[i];
        if let Some(text) = ev.content_text.as_deref() {
            if let Some(m) = parsed.first_match(text) {
                let start = text[..m.start]
                    .char_indices()
                    .rev()
                    .nth(39)
                    .map_or(0, |(b, _)| b);
                let window: String = text[start..].chars().take(400).collect();
                let lead = if start > 0 { "…" } else { "" };
                return Some(format!("{lead}{}", clean_snippet_text(&window, 140)));
            }
        }
        for (label, value) in [("file", &ev.file_path), ("tool", &ev.tool_name)] {
            if let Some(v) = value.as_deref().filter(|v| parsed.first_match(v).is_some()) {
                return Some(format!("{label}: {}", truncate_chars(v, 120)));
            }
        }
    }
    None
}

fn direct_fetch_sessions(
    conn_opt: Option<&Connection>,
    query: &str,
    agent: &str,
    repo: &str,
    collection: &str,
    tx: &Sender<WorkerEvent>,
) -> Option<String> {
    let start = Instant::now();
    match query_local_sessions_inner(conn_opt, query, agent, repo, collection) {
        Ok((sessions, total_matching)) => {
            let first = sessions.first().map(|s| s.session_id.clone());
            let _ = tx.send(WorkerEvent::SessionsLoaded {
                connected: true,
                sessions,
                total_matching,
                latency_us: start.elapsed().as_micros() as u64,
                transport: "SQLite WAL ABI".into(),
                error: ParsedQuery::parse(query, Domain::Sessions).error,
            });
            first
        }
        Err(e) => {
            let _ = tx.send(WorkerEvent::SessionsLoaded {
                connected: false,
                sessions: vec![],
                total_matching: 0,
                latency_us: start.elapsed().as_micros() as u64,
                transport: "SQLite WAL ABI".into(),
                error: Some(e),
            });
            None
        }
    }
}

/// One page of events in ascending `seq` order: the events after `cursor` (or the first ones), or
/// with `newest_first` the events before `cursor` (or the last ones).
fn query_local_detail_page(
    conn_opt: Option<&Connection>,
    session_id: &str,
    cursor: Option<i64>,
    newest_first: bool,
    limit: usize,
) -> (Vec<EventItem>, usize, bool) {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => match open_local_db() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return (Vec::new(), 0, false),
        },
    };
    let total: usize = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE session_id = ?1",
            params![session_id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
        .max(0) as usize;

    let mut events = Vec::new();
    let lim_plus = (limit.max(1) + 1) as i64;
    let (cmp, dir, start) = if newest_first {
        ("<", "DESC", i64::MAX)
    } else {
        (">", "ASC", i64::MIN)
    };
    if let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT seq, event_type, tool_name, file_path, content_text, created_at
         FROM events
         WHERE session_id = ?1 AND seq {cmp} ?2
         ORDER BY seq {dir}
         LIMIT ?3"
    )) {
        if let Ok(rows) =
            stmt.query_map(params![session_id, cursor.unwrap_or(start), lim_plus], |r| {
                Ok(EventItem {
                    seq: r.get(0)?,
                    event_type: r.get(1)?,
                    tool_name: r.get(2)?,
                    file_path: r.get(3)?,
                    content_text: r.get(4)?,
                    created_at: r.get(5)?,
                })
            })
        {
            events = rows.filter_map(Result::ok).collect();
        }
    }

    let has_more = events.len() > limit;
    if has_more {
        events.truncate(limit);
    }
    if newest_first {
        events.reverse();
    }
    (events, total, has_more)
}

fn query_local_detail_inner(conn_opt: Option<&Connection>, session_id: &str) -> Vec<EventItem> {
    query_local_detail_page(conn_opt, session_id, None, false, EVENTS_PAGE_SIZE).0
}

fn direct_fetch_detail(
    conn_opt: Option<&Connection>,
    session_id: &str,
    cursor: Option<i64>,
    newest_first: bool,
    tx: &Sender<WorkerEvent>,
) {
    let start = Instant::now();
    let (events, total_events, has_more) =
        query_local_detail_page(conn_opt, session_id, cursor, newest_first, EVENTS_PAGE_SIZE);
    let _ = tx.send(WorkerEvent::DetailLoaded {
        session_id: session_id.to_string(),
        events,
        total_events,
        append: cursor.is_some(),
        newest_first,
        has_more,
        latency_us: start.elapsed().as_micros() as u64,
    });
}

/// Searches ALL events inside a single session directly via SQLite WAL ABI (same rules as global search).
pub fn search_local_session_events_sync(
    conn_opt: Option<&Connection>,
    session_id: &str,
    query: &str,
) -> (Vec<EventItem>, usize) {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => match open_local_db() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return (Vec::new(), 0),
        },
    };
    let parsed = ParsedQuery::parse(query, Domain::Events);
    if parsed.is_empty() {
        return (Vec::new(), 0);
    }
    let mut events = load_session_events(conn, session_id);
    events.retain(|ev| parsed.matches(&ev.search_doc()));
    let total = events.len();
    (events, total)
}

fn direct_search_session_events(
    conn_opt: Option<&Connection>,
    session_id: &str,
    query: &str,
    tx: &Sender<WorkerEvent>,
) {
    let start = Instant::now();
    let (events, total_matches) = search_local_session_events_sync(conn_opt, session_id, query);
    let _ = tx.send(WorkerEvent::SessionSearchLoaded {
        session_id: session_id.to_string(),
        query: query.to_string(),
        events,
        total_matches,
        latency_us: start.elapsed().as_micros() as u64,
    });
}

fn do_search_session_events(
    client: &Client,
    token: Option<&str>,
    hub: &str,
    session_id: &str,
    query: &str,
    tx: &Sender<WorkerEvent>,
) {
    let start = Instant::now();
    let parsed_q = ParsedQuery::parse(query, Domain::Events);
    let mut req = client.get(format!("{hub}/v1/sessions/{}", pct_encode(session_id)));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    #[derive(Deserialize)]
    struct Resp {
        events: Vec<EventItem>,
    }
    let mut events = if parsed_q.is_empty() {
        Vec::new()
    } else {
        req.send()
            .and_then(|r| r.error_for_status())
            .and_then(|r| r.json::<Resp>())
            .map(|r| r.events)
            .unwrap_or_default()
    };
    events.retain(|ev| parsed_q.matches(&ev.search_doc()));
    let _ = tx.send(WorkerEvent::SessionSearchLoaded {
        session_id: session_id.to_string(),
        query: query.to_string(),
        total_matches: events.len(),
        events,
        latency_us: start.elapsed().as_micros() as u64,
    });
}

fn query_local_memories_inner(conn_opt: Option<&Connection>, query: &str) -> Vec<MemoryItem> {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => match open_local_db() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return Vec::new(),
        },
    };
    let parsed = ParsedQuery::parse(query, Domain::Memories);
    let limit_sql = if parsed.is_empty() { "LIMIT 300" } else { "" };
    let sql = format!(
        "SELECT memory_id, title, content, scope, repo_name, pinned, updated_at,
                kind, source_agent, collection, tags_json
         FROM memories ORDER BY pinned DESC, updated_at DESC {limit_sql}"
    );
    let mut memories: Vec<MemoryItem> = Vec::new();
    if let Ok(mut stmt) = conn.prepare(&sql) {
        if let Ok(rows) = stmt.query_map([], |r| {
            Ok(MemoryItem {
                memory_id: r.get(0)?,
                title: r.get(1)?,
                content: r.get(2)?,
                scope: r.get(3)?,
                repo_name: r.get(4)?,
                pinned: r.get::<_, i64>(5).unwrap_or(0) != 0,
                updated_at: r.get(6)?,
                kind: r.get(7)?,
                source_agent: r.get(8)?,
                collection: r.get(9)?,
                tags: search::parse_tags_json(&r.get::<_, String>(10).unwrap_or_default()),
            })
        }) {
            // Memories are few and short, so an exact scan beats an index round trip.
            memories = rows
                .filter_map(Result::ok)
                .filter(|m| parsed.matches(&m.search_doc()))
                .collect();
        }
    }
    memories
}

fn direct_fetch_memories(conn_opt: Option<&Connection>, query: &str, tx: &Sender<WorkerEvent>) {
    let memories = query_local_memories_inner(conn_opt, query);
    let _ = tx.send(WorkerEvent::MemoriesLoaded { memories });
}

fn query_local_burn_inner(conn_opt: Option<&Connection>, window: &str) -> BurnSummary {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => match open_local_db() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return BurnSummary::default(),
        },
    };
    let cutoff = match window {
        "7d" => now_ms() - 7 * 86_400_000,
        "30d" => now_ms() - 30 * 86_400_000,
        _ => 0,
    };
    let mut burn = BurnSummary::default();
    if let Ok(mut stmt) = conn.prepare(
        "SELECT agent_kind, COUNT(*), COALESCE(SUM(tokens_input),0), COALESCE(SUM(tokens_output),0),
                COALESCE(SUM(tokens_cache_read),0), COALESCE(SUM(cost_usd_micros),0)
         FROM sessions
         WHERE archived = 0 AND updated_at >= ?1
         GROUP BY agent_kind
         ORDER BY SUM(cost_usd_micros) DESC, COUNT(*) DESC",
    ) {
        if let Ok(rows) = stmt.query_map(params![cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? as usize,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        }) {
            for (key, sess, ti, to, tcr, cost) in rows.flatten() {
                burn.total_sessions += sess;
                burn.total_tokens_input += ti;
                burn.total_tokens_output += to;
                burn.total_tokens_cache_read += tcr;
                burn.total_cost_usd_micros += cost;
                burn.buckets.push(BurnBucket {
                    key,
                    sessions: sess,
                    tokens_input: ti,
                    tokens_output: to,
                    cost_usd_micros: cost,
                });
            }
        }
    }
    let denom = (burn.total_tokens_input + burn.total_tokens_cache_read) as f64;
    if denom > 0.0 {
        burn.cache_hit_ratio = burn.total_tokens_cache_read as f64 / denom;
    }
    burn
}

fn direct_fetch_burn(conn_opt: Option<&Connection>, window: &str, tx: &Sender<WorkerEvent>) {
    let burn = query_local_burn_inner(conn_opt, window);
    let _ = tx.send(WorkerEvent::BurnLoaded { burn });
}

fn read_local_pricing_info() -> PricingInfo {
    let path = local_pricing_path();
    let mut info = PricingInfo {
        path: path.to_string_lossy().into_owned(),
        exists: false,
        rules_count: 0,
        source: None,
    };
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(val) = toml::from_str::<toml::Value>(&raw) {
            info.exists = true;
            info.source = val
                .get("source")
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            info.rules_count = val
                .get("models")
                .and_then(|v| v.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
        }
    }
    info
}

fn direct_fetch_pricing(tx: &Sender<WorkerEvent>) {
    let _ = tx.send(WorkerEvent::PricingLoaded {
        pricing: read_local_pricing_info(),
    });
}

/// Nukes every session not in use and returns `(deleted, skipped)`.
fn direct_nuke_sessions_on(
    conn: &mut Connection,
    session_ids: &[String],
    active_ids: &HashSet<String>,
) -> Result<(usize, usize), String> {
    if session_ids.is_empty() {
        return Ok((0, 0));
    }
    // Take the write lock before reading status, so no session can start running in between.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| e.to_string())?;
    let now = now_ms();
    let (mut deleted, mut skipped) = (0usize, 0usize);
    for session_id in session_ids {
        let status: Option<String> = tx
            .query_row(
                "SELECT status FROM sessions WHERE session_id = ?1",
                params![session_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| e.to_string())?;
        if is_protected_session(session_id, status.as_deref().unwrap_or(""), active_ids) {
            skipped += 1;
            continue;
        }
        tx.execute(
            "INSERT OR REPLACE INTO session_tombstones (session_id, nuked_at, reason) VALUES (?1, ?2, 'kiroku-app')",
            params![session_id, now],
        )
        .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM events_fts WHERE session_id = ?1", params![session_id])
            .map_err(|e| e.to_string())?;
        tx.execute("DELETE FROM events WHERE session_id = ?1", params![session_id])
            .map_err(|e| e.to_string())?;
        deleted += tx
            .execute("DELETE FROM sessions WHERE session_id = ?1", params![session_id])
            .map_err(|e| e.to_string())?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    Ok((deleted, skipped))
}

fn direct_nuke_sessions(session_ids: &[String]) -> Result<(usize, usize), String> {
    let mut conn = open_local_db()?;
    direct_nuke_sessions_on(&mut conn, session_ids, &active_session_ids())
}

fn direct_nuke_session_on(
    conn: &mut Connection,
    session_id: &str,
    active_ids: &HashSet<String>,
) -> Result<(), String> {
    match direct_nuke_sessions_on(conn, &[session_id.to_string()], active_ids)? {
        (_, 0) => Ok(()),
        _ => Err(active_nuke_error(session_id)),
    }
}

fn direct_nuke_session(session_id: &str) -> Result<(), String> {
    direct_nuke_session_on(&mut open_local_db()?, session_id, &active_session_ids())
}

/// Nukes a session on a remote hub; `Ok(false)` means it is in use and was left alone.
/// The hub's current status is read first, and the delete is not sent if that fails.
fn remote_nuke_session(
    client: &Client,
    token: Option<&str>,
    hub: &str,
    session_id: &str,
    active_ids: &HashSet<String>,
) -> Result<bool, String> {
    #[derive(Deserialize)]
    struct Row {
        status: String,
    }
    #[derive(Deserialize)]
    struct Resp {
        session: Row,
    }
    if is_protected_session(session_id, "", active_ids) {
        return Ok(false);
    }
    let url = format!("{hub}/v1/sessions/{}", pct_encode(session_id));
    let send = |mut req: reqwest::blocking::RequestBuilder| {
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        req.send().and_then(|r| r.error_for_status())
    };
    let current = send(client.get(&url))
        .and_then(|r| r.json::<Resp>())
        .map_err(|e| format!("could not check session status: {e}"))?;
    if is_protected_session(session_id, &current.session.status, active_ids) {
        return Ok(false);
    }
    send(client.delete(format!("{url}?tombstone=true")))
        .map(|_| true)
        .map_err(|e| e.to_string())
}

fn direct_delete_memory(memory_id: &str) -> Result<(), String> {
    let mut conn = open_local_db()?;
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    // Exact schema: memory_tombstones(memory_id, nuked_at)
    tx.execute(
        "INSERT OR REPLACE INTO memory_tombstones (memory_id, nuked_at) VALUES (?1, ?2)",
        params![memory_id, now_ms()],
    )
    .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM memories_fts WHERE memory_id = ?1", params![memory_id])
        .map_err(|e| e.to_string())?;
    tx.execute("DELETE FROM memories WHERE memory_id = ?1", params![memory_id])
        .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())
}

fn direct_fork_session(session_id: &str) -> Result<String, String> {
    let mut conn = open_local_db()?;
    let new_id = format!("kiroku:fork-{}", now_ms());
    let tx = conn.transaction().map_err(|e| e.to_string())?;
    let title: String = tx
        .query_row(
            "SELECT COALESCE(title, session_id) FROM sessions WHERE session_id = ?1",
            params![session_id],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| session_id.to_string());
    let forked_title = format!("{title} (fork)");
    tx.execute(
        "INSERT INTO sessions (
            session_id, native_session_id, agent_kind, node_id, repo_id, title, cwd,
            git_origin_url, git_branch, git_head_sha, model_primary, model_provider,
            status, started_at, updated_at, turn_count, tool_call_count, error_count,
            tokens_input, tokens_output, tokens_cache_read, tokens_cache_write,
            cost_usd_micros, source_path, collection, tags_json, pinned, archived
         )
         SELECT ?1, ?1, agent_kind, node_id, repo_id, ?2, cwd,
                git_origin_url, git_branch, git_head_sha, model_primary, model_provider,
                'completed', ?3, ?3, turn_count, tool_call_count, error_count,
                tokens_input, tokens_output, tokens_cache_read, tokens_cache_write,
                cost_usd_micros, source_path, collection, tags_json, 0, 0
         FROM sessions WHERE session_id = ?4",
        params![new_id, forked_title, now_ms(), session_id],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO events (
            event_id, session_id, branch_id, seq, event_type, role, model,
            tool_name, file_path, content_text, created_at
         )
         SELECT ?1 || ':' || seq, ?1, branch_id, seq, event_type, role, model,
                tool_name, file_path, content_text, created_at
         FROM events WHERE session_id = ?2 ORDER BY seq ASC",
        params![new_id, session_id],
    )
    .map_err(|e| e.to_string())?;
    tx.execute(
        "INSERT INTO events_fts (event_id, session_id, content_text, file_path, tool_name, session_title)
         SELECT event_id, session_id, COALESCE(content_text,''), COALESCE(file_path,''), COALESCE(tool_name,''), ?2
         FROM events WHERE session_id = ?1",
        params![new_id, forked_title],
    )
    .map_err(|e| e.to_string())?;
    tx.commit().map_err(|e| e.to_string())?;
    Ok(new_id)
}

fn direct_build_handoff(conn_opt: Option<&Connection>, session_id: &str) -> String {
    let owned;
    let conn = match conn_opt {
        Some(c) => c,
        None => match open_local_db() {
            Ok(c) => {
                owned = c;
                &owned
            }
            Err(_) => return format!("# Handoff: {session_id}\n"),
        },
    };
    let (title, agent, model, branch): (String, String, String, String) = conn
        .query_row(
            "SELECT COALESCE(title, session_id), agent_kind, COALESCE(model_primary,'-'), COALESCE(git_branch,'-')
             FROM sessions WHERE session_id = ?1",
            params![session_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap_or_else(|_| (session_id.into(), "agent".into(), "-".into(), "-".into()));

    let mut md = format!(
        "# Kiroku Handoff Brief\n\n- **Session**: `{session_id}`\n- **Title**: {}\n- **Agent / Model**: {agent} / {model}\n- **Branch**: `{branch}`\n\n## Recent Turns\n\n",
        sanitize_single_line(&title, 120)
    );
    if let Ok(mut stmt) = conn.prepare(
        "SELECT seq, event_type, content_text FROM events
         WHERE session_id = ?1 AND event_type IN ('user','assistant')
         ORDER BY seq DESC LIMIT 12",
    ) {
        let mut turns: Vec<(i64, String, String)> = stmt
            .query_map(params![session_id], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                ))
            })
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect();
        turns.reverse();
        for (seq, et, txt) in turns {
            md.push_str(&format!(
                "### #{seq} {}\n{}\n\n",
                et.to_uppercase(),
                truncate_chars(txt.trim(), 500)
            ));
        }
    }
    md
}

// =========================================================================
// Remote Cluster Peer RPC / HTTP (only used when switching to a remote peer)
// =========================================================================

fn do_fetch_peers(
    client: &Client,
    token: Option<&str>,
    hub: &str,
    hub_name: &str,
    tx: &Sender<WorkerEvent>,
) {
    let mut req = client.get(format!("{hub}/v1/cluster/peers"));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    let (ls, lm) = direct_counts();
    let local_self = PeerItem {
        name: local_cluster_name(),
        url: LOCAL_ABI_URI.into(),
        is_self: true,
        online: true,
        latency_ms: Some(0),
        sessions_total: Some(ls),
        memories_total: Some(lm),
        error: None,
    };
    if let Ok(resp) = req.send().and_then(|r| r.error_for_status()) {
        #[derive(Deserialize)]
        struct Resp {
            cluster_name: String,
            peers: Vec<PeerItem>,
        }
        if let Ok(parsed) = resp.json::<Resp>() {
            let mut merged = vec![local_self];
            for p in parsed.peers {
                if !merged.iter().any(|x| x.url == p.url) {
                    merged.push(p);
                }
            }
            let _ = tx.send(WorkerEvent::PeersLoaded {
                cluster_name: parsed.cluster_name,
                peers: merged,
            });
            return;
        }
    }
    // Preserve configured peer names (never overwrite them with generic "remote"!)
    let mut fallback = vec![local_self];
    let mut found_hub = false;
    for (pname, purl) in configured_remote_peers() {
        if purl == hub {
            found_hub = true;
        }
        fallback.push(PeerItem {
            name: pname,
            url: purl,
            is_self: false,
            online: false,
            latency_ms: None,
            sessions_total: None,
            memories_total: None,
            error: Some("offline".into()),
        });
    }
    if !found_hub {
        fallback.push(PeerItem {
            name: if hub_name.is_empty() {
                "peer".into()
            } else {
                hub_name.to_string()
            },
            url: hub.to_string(),
            is_self: false,
            online: false,
            latency_ms: None,
            sessions_total: None,
            memories_total: None,
            error: Some("offline".into()),
        });
    }
    let _ = tx.send(WorkerEvent::PeersLoaded {
        cluster_name: hub_name.to_string(),
        peers: fallback,
    });
}

fn do_fetch_facets(client: &Client, token: Option<&str>, hub: &str, tx: &Sender<WorkerEvent>) {
    let mut req = client.get(format!("{hub}/v1/fleet/summary"));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Ok(resp) = req.send().and_then(|r| r.error_for_status()) {
        #[derive(Deserialize)]
        struct SummaryResp {
            #[serde(default)]
            sessions_total: usize,
            #[serde(default)]
            memories_total: usize,
            #[serde(default)]
            agents: Vec<(String, usize)>,
            #[serde(default)]
            repos: Vec<(String, usize)>,
            #[serde(default)]
            collections: Vec<(String, usize)>,
            #[serde(default)]
            tags: Vec<(String, usize)>,
            #[serde(default)]
            memory_tags: Vec<(String, usize)>,
        }
        if let Ok(s) = resp.json::<SummaryResp>() {
            let total = if s.sessions_total > 0 {
                s.sessions_total
            } else {
                s.agents.iter().map(|(_, n)| *n).sum()
            };
            let _ = tx.send(WorkerEvent::FacetsLoaded {
                facets: ScopeFacets {
                    total_sessions: total,
                    agents: s.agents,
                    repos: s.repos,
                    collections: s.collections,
                    tags: s.tags,
                    memory_tags: s.memory_tags,
                },
            });
            let _ = tx.send(WorkerEvent::PeerCountsUpdated {
                url: hub.to_string(),
                sessions_total: total,
                memories_total: s.memories_total,
            });
        }
    }
}

fn do_fetch_sessions(
    client: &Client,
    token: Option<&str>,
    hub: &str,
    query: &str,
    agent: &str,
    repo: &str,
    collection: &str,
    tx: &Sender<WorkerEvent>,
) -> Option<String> {
    let start = Instant::now();
    let mut params: Vec<(&str, String)> = vec![("limit", "250".into())];
    // Older hubs only understand plain text, so richer rules are applied to the returned rows.
    let parsed_q = ParsedQuery::parse(query, Domain::Sessions);
    let remote_text = parsed_q.remote_text();
    if !remote_text.is_empty() {
        params.push(("q", remote_text));
    }
    if !agent.is_empty() {
        params.push(("agent", agent.to_string()));
    }
    if !repo.is_empty() {
        params.push(("repo", repo.to_string()));
    }
    if !collection.is_empty() {
        params.push(("collection", collection.to_string()));
    }
    let mut req = client.get(format!("{hub}/v1/sessions")).query(&params);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    match req.send().and_then(|r| r.error_for_status()) {
        Ok(resp) => {
            #[derive(Deserialize)]
            struct Resp {
                sessions: Vec<SessionItem>,
                #[serde(default)]
                total: Option<usize>,
            }
            match resp.json::<Resp>() {
                Ok(mut parsed) => {
                    let fetched = parsed.sessions.len();
                    parsed
                        .sessions
                        .retain(|s| parsed_q.matches_remote_meta(&s.search_doc()));
                    let first = parsed.sessions.first().map(|s| s.session_id.clone());
                    let count = match parsed.total {
                        Some(total) if parsed.sessions.len() == fetched => total,
                        _ => parsed.sessions.len(),
                    };
                    let _ = tx.send(WorkerEvent::SessionsLoaded {
                        connected: true,
                        sessions: parsed.sessions,
                        total_matching: count,
                        latency_us: start.elapsed().as_micros() as u64,
                        transport: if parsed_q.remote_is_partial() {
                            "Remote Peer · transcript rules checked on metadata only".into()
                        } else {
                            "Remote Peer".into()
                        },
                        error: parsed_q.error.clone(),
                    });
                    first
                }
                Err(e) => {
                    let _ = tx.send(WorkerEvent::SessionsLoaded {
                        connected: false,
                        sessions: vec![],
                        total_matching: 0,
                        latency_us: start.elapsed().as_micros() as u64,
                        transport: "Remote Peer".into(),
                        error: Some(format!("decode sessions failed: {e}")),
                    });
                    None
                }
            }
        }
        Err(e) => {
            let _ = tx.send(WorkerEvent::SessionsLoaded {
                connected: false,
                sessions: vec![],
                total_matching: 0,
                latency_us: start.elapsed().as_micros() as u64,
                transport: "Remote Peer".into(),
                error: Some(format!("Remote peer offline: {e}")),
            });
            None
        }
    }
}

fn do_fetch_detail(
    client: &Client,
    token: Option<&str>,
    hub: &str,
    session_id: &str,
    tx: &Sender<WorkerEvent>,
) {
    let start = Instant::now();
    let mut req = client.get(format!("{hub}/v1/sessions/{}", pct_encode(session_id)));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Ok(resp) = req.send().and_then(|r| r.error_for_status()) {
        #[derive(Deserialize)]
        struct Resp {
            events: Vec<EventItem>,
        }
        if let Ok(parsed) = resp.json::<Resp>() {
            let total = parsed.events.len();
            let _ = tx.send(WorkerEvent::DetailLoaded {
                session_id: session_id.to_string(),
                events: parsed.events,
                total_events: total,
                append: false,
                newest_first: false,
                has_more: false,
                latency_us: start.elapsed().as_micros() as u64,
            });
        }
    }
}

fn do_fetch_memories(
    client: &Client,
    token: Option<&str>,
    hub: &str,
    query: &str,
    tx: &Sender<WorkerEvent>,
) {
    let mut req = client.get(format!("{hub}/v1/memories"));
    let parsed_q = ParsedQuery::parse(query, Domain::Memories);
    let remote_text = parsed_q.remote_text();
    if !remote_text.is_empty() {
        req = req.query(&[("q", remote_text)]);
    }
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Ok(resp) = req.send().and_then(|r| r.error_for_status()) {
        #[derive(Deserialize)]
        struct Resp {
            memories: Vec<MemoryItem>,
        }
        if let Ok(mut parsed) = resp.json::<Resp>() {
            parsed
                .memories
                .retain(|m| parsed_q.matches(&m.search_doc()));
            let _ = tx.send(WorkerEvent::MemoriesLoaded {
                memories: parsed.memories,
            });
        }
    }
}

fn do_fetch_burn(
    client: &Client,
    token: Option<&str>,
    hub: &str,
    window: &str,
    tx: &Sender<WorkerEvent>,
) {
    let mut req = client
        .get(format!("{hub}/v1/burn"))
        .query(&[("window", window), ("group_by", "agent")]);
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Ok(resp) = req.send().and_then(|r| r.error_for_status()) {
        if let Ok(burn) = resp.json::<BurnSummary>() {
            let _ = tx.send(WorkerEvent::BurnLoaded { burn });
        }
    }
}

fn do_fetch_pricing(client: &Client, token: Option<&str>, hub: &str, tx: &Sender<WorkerEvent>) {
    let mut req = client.get(format!("{hub}/v1/pricing"));
    if let Some(t) = token {
        req = req.bearer_auth(t);
    }
    if let Ok(resp) = req.send().and_then(|r| r.error_for_status()) {
        if let Ok(pricing) = resp.json::<PricingInfo>() {
            let _ = tx.send(WorkerEvent::PricingLoaded { pricing });
        }
    }
}

pub fn copy_to_clipboard(text: &str) -> bool {
    if let Ok(mut child) = Command::new("wl-copy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(text.as_bytes());
        }
        return child.wait().map(|s| s.success()).unwrap_or(false);
    }
    false
}

pub fn read_from_clipboard() -> Option<String> {
    let out = Command::new("wl-paste").arg("--no-newline").output().ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

pub fn sanitize_single_line(raw: &str, max_chars: usize) -> String {
    for line in raw.lines() {
        let mut t = line.trim();
        while let Some(rest) = t
            .strip_prefix('#')
            .or_else(|| t.strip_prefix('-'))
            .or_else(|| t.strip_prefix('*'))
            .or_else(|| t.strip_prefix('>'))
        {
            t = rest.trim();
        }
        if t.is_empty()
            || t == "---"
            || t.starts_with("```")
            || t.starts_with("Here is the ready-to-paste")
            || t.starts_with("<USER_REQUEST>")
            || t.starts_with("<local-command-caveat>")
        {
            continue;
        }
        let cleaned = t.replace("**", "").replace("__", "");
        let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            continue;
        }
        return truncate_chars(&collapsed, max_chars);
    }
    let fallback = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&fallback, max_chars)
}

pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let cut: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", cut.trim_end())
}

pub fn format_micros_usd(micros: i64) -> String {
    let usd = micros as f64 / 1_000_000.0;
    if usd > 0.0 && usd < 0.01 {
        return format!("${usd:.4}");
    }
    let whole = usd.trunc() as i64;
    let frac = ((usd.fract().abs()) * 100.0).round() as i64;
    let (w, f) = if frac >= 100 {
        (whole + 1, 0)
    } else {
        (whole, frac)
    };
    let s = w.to_string();
    let mut with_commas = String::new();
    for (i, ch) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 && ch != '-' {
            with_commas.push(',');
        }
        with_commas.push(ch);
    }
    let formatted_whole: String = with_commas.chars().rev().collect();
    format!("${formatted_whole}.{f:02}")
}

pub fn format_compact_int(n: i64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub fn format_latency_us(us: u64) -> String {
    if us < 1000 {
        format!("{us}µs")
    } else {
        format!("{:.1}ms", us as f64 / 1000.0)
    }
}

pub fn format_relative_time(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return "-".into();
    }
    let diff_s = ((now_ms() - ts_ms) / 1000).max(0);
    if diff_s < 60 {
        format!("{diff_s}s")
    } else if diff_s < 3600 {
        format!("{}m", diff_s / 60)
    } else if diff_s < 86400 {
        format!("{}h", diff_s / 3600)
    } else {
        format!("{}d", diff_s / 86400)
    }
}

pub fn format_hms(ts_ms: i64) -> String {
    if ts_ms <= 0 {
        return String::new();
    }
    let secs = (ts_ms / 1000).rem_euclid(86400);
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    format!("{h:02}:{m:02}:{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_multiline_codex_prompt_titles() {
        let raw = "Here is the ready-to-paste prompt for Codex:\n\n# Task: **Clean** All Running AWS Instances\n- Step 1";
        let clean = sanitize_single_line(raw, 80);
        assert!(!clean.contains('\n'));
        assert_eq!(clean, "Task: Clean All Running AWS Instances");
    }

    #[test]
    fn formats_usd_and_billions() {
        assert_eq!(format_micros_usd(1_949_700_000), "$1,949.70");
        assert_eq!(format_micros_usd(4_500_000), "$4.50");
        assert_eq!(format_micros_usd(1_200), "$0.0012");
        assert_eq!(format_compact_int(1_766_947_463), "1.77B");
        assert_eq!(format_compact_int(3_100_000), "3.1M");
    }

    #[test]
    fn facets_and_counts_update_consistently_after_bulk_nuke() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE repos (repo_id TEXT PRIMARY KEY, display_name TEXT);
             CREATE TABLE sessions (
                 session_id TEXT PRIMARY KEY,
                 agent_kind TEXT NOT NULL,
                 repo_id TEXT,
                 collection TEXT,
                 archived INTEGER NOT NULL DEFAULT 0,
                 status TEXT NOT NULL DEFAULT 'idle'
             );
             CREATE TABLE events (event_id TEXT PRIMARY KEY, session_id TEXT NOT NULL);
             CREATE VIRTUAL TABLE events_fts USING fts5(event_id, session_id, content_text);
             CREATE TABLE session_tombstones (
                 session_id TEXT PRIMARY KEY,
                 nuked_at INTEGER NOT NULL,
                 reason TEXT
             );
             CREATE TABLE memories (memory_id TEXT PRIMARY KEY);
             INSERT INTO repos VALUES ('r1', 'Work'), ('r2', 'probe');
             INSERT INTO sessions VALUES
                 ('c1', 'codex', 'r1', NULL, 0, 'idle'),
                 ('c2', 'codex', 'r1', NULL, 0, 'completed'),
                 ('a1', 'antigravity', 'r1', NULL, 0, 'running'),
                 ('p1', 'pi', 'r2', NULL, 0, 'error');
             INSERT INTO events VALUES ('e1', 'c1'), ('e2', 'a1');
             INSERT INTO events_fts VALUES ('e1', 'c1', 'kiroku'), ('e2', 'a1', 'kiroku');
             INSERT INTO memories VALUES ('m1');",
        )
        .unwrap();

        let (tx, rx) = mpsc::channel();
        emit_local_facets_and_counts(Some(&conn), &tx);
        let before = match rx.recv().unwrap() {
            WorkerEvent::FacetsLoaded { facets } => facets,
            other => panic!("unexpected event: {other:?}"),
        };
        assert_eq!(before.total_sessions, 4);
        assert_eq!(before.agents, vec![("codex".into(), 2), ("antigravity".into(), 1), ("pi".into(), 1)]);
        match rx.recv().unwrap() {
            WorkerEvent::PeerCountsUpdated { sessions_total, memories_total, .. } => {
                assert_eq!(sessions_total, 4);
                assert_eq!(memories_total, 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }

        let ids = ["c1".into(), "a1".into(), "c2".into()];
        let counts = direct_nuke_sessions_on(&mut conn, &ids, &HashSet::new()).unwrap();
        assert_eq!(counts, (2, 1));

        emit_local_facets_and_counts(Some(&conn), &tx);
        let after = match rx.recv().unwrap() {
            WorkerEvent::FacetsLoaded { facets } => facets,
            other => panic!("unexpected event: {other:?}"),
        };
        assert_eq!(after.total_sessions, 2);
        assert_eq!(after.agents, vec![("antigravity".into(), 1), ("pi".into(), 1)]);
        match rx.recv().unwrap() {
            WorkerEvent::PeerCountsUpdated { sessions_total, memories_total, .. } => {
                assert_eq!(sessions_total, 2);
                assert_eq!(memories_total, 1);
            }
            other => panic!("unexpected event: {other:?}"),
        }
        let tombstones: i64 = conn
            .query_row("SELECT COUNT(*) FROM session_tombstones", [], |r| r.get(0))
            .unwrap();
        assert_eq!(tombstones, 2);
    }

    #[test]
    fn protects_running_and_listed_sessions() {
        let none = HashSet::new();
        for status in ["running", "RUNNING", " Running ", "waiting_input", "compacting"] {
            assert!(is_protected_session("s", status, &none), "{status:?}");
        }
        for status in ["idle", "completed", "error", ""] {
            assert!(!is_protected_session("s", status, &none), "{status:?}");
        }
        assert!(is_protected_session("pi:a", "idle", &parse_active_ids(" pi:a ")));
        let list = parse_active_ids("pi:a, pi:b,,");
        assert!(is_protected_session("pi:b", "completed", &list));
        assert!(!is_protected_session("pi:c", "idle", &list));
        assert!(!is_protected_session("", "idle", &list));
    }

    #[test]
    fn nuke_summary_reports_skipped_sessions() {
        assert_eq!(nuke_summary(2, 0), "Nuked 2 sessions with tombstones");
        assert_eq!(nuke_summary(3, 1), "Nuked 3 sessions (skipped 1 active running session)");
        assert_eq!(nuke_summary(0, 1), "Skipped 1 active running session — nothing nuked");
    }

    fn nuke_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE sessions (
                 session_id TEXT PRIMARY KEY, status TEXT NOT NULL, cwd TEXT DEFAULT '/tmp/x',
                 pinned INTEGER DEFAULT 0, archived INTEGER DEFAULT 0, turn_count INTEGER DEFAULT 0,
                 tokens_input INTEGER DEFAULT 0, tokens_output INTEGER DEFAULT 0
             );
             CREATE TABLE events (event_id TEXT PRIMARY KEY, session_id TEXT NOT NULL);
             CREATE VIRTUAL TABLE events_fts USING fts5(event_id, session_id, content_text);
             CREATE TABLE session_tombstones (
                 session_id TEXT PRIMARY KEY, nuked_at INTEGER NOT NULL, reason TEXT
             );
             INSERT INTO sessions (session_id, status)
                 VALUES ('live', 'running'), ('mine', 'idle'), ('old', 'completed');
             INSERT INTO events SELECT 'e-' || session_id, session_id FROM sessions;
             INSERT INTO events_fts SELECT 'e-' || session_id, session_id, 'x' FROM sessions;",
        )
        .unwrap();
        conn
    }

    fn ids_in(conn: &Connection, table: &str) -> Vec<String> {
        conn.prepare(&format!("SELECT session_id FROM {table} ORDER BY session_id"))
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn single_nuke_refuses_sessions_in_use() {
        let mut conn = nuke_db();
        let active = parse_active_ids("mine");
        let live = ["live".to_string()];
        assert_eq!(direct_nuke_sessions_on(&mut conn, &live, &active), Ok((0, 1)));
        for sid in ["live", "mine"] {
            let err = direct_nuke_session_on(&mut conn, sid, &active).unwrap_err();
            assert_eq!(err, format!("Cannot nuke active running session {sid}"));
        }
        for table in ["sessions", "events", "events_fts"] {
            assert_eq!(ids_in(&conn, table), ["live", "mine", "old"], "{table}");
        }
        assert!(ids_in(&conn, "session_tombstones").is_empty());
        direct_nuke_session_on(&mut conn, "old", &active).unwrap();
        assert_eq!(ids_in(&conn, "session_tombstones"), ["old"]);
    }

    #[test]
    fn bulk_nuke_and_cleanup_skip_sessions_in_use() {
        let active = parse_active_ids("mine");
        let all = ["live", "mine", "old"].map(String::from);
        let mut nuked = nuke_db();
        assert_eq!(direct_nuke_sessions_on(&mut nuked, &all, &active), Ok((1, 2)));
        let mut cleaned = nuke_db();
        assert_eq!(direct_cleanup_scratch_on(&mut cleaned, false, &active), Ok((1, 0)));
        assert_eq!(direct_cleanup_scratch_on(&mut cleaned, true, &active), Ok((1, 1)));
        for conn in [&nuked, &cleaned] {
            for table in ["sessions", "events", "events_fts"] {
                assert_eq!(ids_in(conn, table), ["live", "mine"], "{table}");
            }
            assert_eq!(ids_in(conn, "session_tombstones"), ["old"]);
        }
    }

    #[test]
    fn resolves_web_ui_url_without_hardcoded_default() {
        assert_eq!(resolve_web_url(LOCAL_ABI_URI, None, None, None), None);
        assert_eq!(
            resolve_web_url(LOCAL_ABI_URI, Some("https://ui.example.com/"), None, None),
            Some("https://ui.example.com".into())
        );
        assert_eq!(
            resolve_web_url(LOCAL_ABI_URI, None, Some("http://hub.example:9000/"), None),
            Some("http://hub.example:9000".into())
        );
        assert_eq!(
            resolve_web_url(LOCAL_ABI_URI, None, Some(LOCAL_ABI_URI), Some("0.0.0.0:9999")),
            Some("http://0.0.0.0:9999".into())
        );
        assert_eq!(
            resolve_web_url("https://peer.example:5443/", None, None, None),
            Some("https://peer.example:5443".into())
        );
    }

    fn search_db() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE nodes (node_id TEXT, hostname TEXT, cluster_name TEXT);
             CREATE TABLE repos (repo_id TEXT, display_name TEXT);
             CREATE TABLE sessions (
                 session_id TEXT PRIMARY KEY, title TEXT, agent_kind TEXT, status TEXT DEFAULT 'idle',
                 node_id TEXT DEFAULT 'n', repo_id TEXT, git_branch TEXT, model_primary TEXT,
                 updated_at INTEGER, turn_count INTEGER DEFAULT 0, tool_call_count INTEGER DEFAULT 0,
                 error_count INTEGER DEFAULT 0, tokens_input INTEGER DEFAULT 0,
                 tokens_output INTEGER DEFAULT 0, tokens_cache_read INTEGER DEFAULT 0,
                 cost_usd_micros INTEGER DEFAULT 0, pinned INTEGER DEFAULT 0, collection TEXT,
                 tags_json TEXT NOT NULL DEFAULT '[]', archived INTEGER DEFAULT 0);
             CREATE TABLE events (
                 session_id TEXT, seq INTEGER, event_type TEXT, tool_name TEXT, file_path TEXT,
                 content_text TEXT, created_at INTEGER DEFAULT 0);
             CREATE VIRTUAL TABLE events_fts USING fts5(
                 event_id UNINDEXED, session_id UNINDEXED, content_text, tool_name, file_path,
                 session_title, tokenize="porter unicode61 tokenchars '-_./:'");
             CREATE TABLE memories (
                 memory_id TEXT, title TEXT, content TEXT, kind TEXT DEFAULT 'memory',
                 scope TEXT DEFAULT 'global', source_agent TEXT DEFAULT 'kiroku', repo_name TEXT,
                 collection TEXT, tags_json TEXT DEFAULT '[]', pinned INTEGER DEFAULT 0,
                 updated_at INTEGER DEFAULT 0);
             INSERT INTO repos VALUES ('r', 'kuro-ui');
             INSERT INTO sessions (session_id, title, agent_kind, repo_id, updated_at, tags_json) VALUES
                 ('s1', 'Contrast work', 'pi', 'r', 3, '["ui","Foo Bar"]'),
                 ('s2', 'Deploy', 'codex', NULL, 2, 'broken'),
                 ('s3', 'Misc', 'pi', NULL, 1, '["ui"]');
             INSERT INTO events (session_id, seq, event_type, tool_name, file_path, content_text) VALUES
                 ('s1', 1, 'user', NULL, NULL, 'running the exact phrase here'),
                 ('s1', 2, 'tool_call', 'bash', 'src/main.rs', 'cargo test v42'),
                 ('s2', 1, 'user', NULL, NULL, 'phrase the exact'),
                 ('s2', 2, 'assistant', NULL, NULL, 'deployment done');
             INSERT INTO events_fts
                 SELECT seq, session_id, content_text, tool_name, file_path, '' FROM events;
             INSERT INTO memories (memory_id, title, content, tags_json) VALUES
                 ('m1', 'Theme', 'prefers sumi', '["ui"]'), ('m2', 'Port', 'uses 8080', '{}');"#,
        )
        .unwrap();
        conn
    }

    #[test]
    fn session_search_applies_every_rule_with_accurate_counts() {
        let conn = search_db();
        let ids = |q: &str| {
            let (rows, total) = query_local_sessions_inner(Some(&conn), q, "", "", "").unwrap();
            assert_eq!(rows.len(), total, "{q}");
            rows.into_iter().map(|s| s.session_id).collect::<Vec<_>>()
        };
        assert_eq!(ids(""), ["s1", "s2", "s3"]);
        assert_eq!(ids("exact phrase"), ["s1", "s2"]);
        assert_eq!(ids("\"exact phrase\""), ["s1"]);
        assert_eq!(ids("runni"), ["s1"]);
        assert_eq!(ids("phrase -deployment"), ["s1"]);
        assert_eq!(ids("/v\\d+/"), ["s1"]);
        assert_eq!(ids("depl* OR contrast"), ["s1", "s2"]);
        assert_eq!(ids("agent:pi -repo:kuro"), ["s3"]);
        assert_eq!(ids("file:*.rs tool:bash"), ["s1"]);
        assert_eq!(ids("#ui"), ["s1", "s3"]);
        assert_eq!(ids("tag:\"foo bar\""), ["s1"]);
        assert_eq!(ids("-tag:ui"), ["s2"]);
        assert!(ids("re:(").is_empty());

        let (rows, _) = query_local_sessions_inner(Some(&conn), "exact", "pi", "", "").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].match_count, 1);
        assert!(rows[0].match_snippet.as_deref().unwrap().contains("exact"));
    }

    #[test]
    fn filtered_results_are_not_cut_off_by_the_listing_limit() {
        let conn = search_db();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 600)
             INSERT INTO sessions (session_id, title, agent_kind, updated_at)
                 SELECT 'x' || i, 'bulk', 'pi', 100 + i FROM n;",
        )
        .unwrap();
        let run = |q: &str| query_local_sessions_inner(Some(&conn), q, "", "", "").unwrap();
        assert_eq!(run("title:bulk").1, 600);
        assert_eq!(run("#ui").0.len(), 2);
        let (rows, total) = run("");
        assert_eq!((rows.len(), total), (500, 603));
    }

    #[test]
    fn event_and_memory_search_share_the_rules() {
        let conn = search_db();
        let seqs = |q: &str| {
            let (rows, total) = search_local_session_events_sync(Some(&conn), "s1", q);
            assert_eq!(rows.len(), total);
            rows.into_iter().map(|e| e.seq).collect::<Vec<_>>()
        };
        assert_eq!(seqs("role:user"), [1]);
        assert_eq!(seqs("/v\\d+/ tool:bash"), [2]);
        assert_eq!(seqs("phrase OR cargo"), [1, 2]);
        assert_eq!(seqs("-phrase"), [2]);

        let mems = |q: &str| {
            let rows = query_local_memories_inner(Some(&conn), q);
            rows.into_iter().map(|m| m.memory_id).collect::<Vec<_>>()
        };
        assert_eq!(mems("#ui"), ["m1"]);
        assert_eq!(mems("kind:memory -#ui"), ["m2"]);
        assert_eq!(mems("/80+/"), ["m2"]);

        let facets = query_local_facets_inner(Some(&conn));
        assert_eq!(facets.tags, [("ui".to_string(), 2), ("Foo Bar".to_string(), 1)]);
        assert_eq!(facets.memory_tags, [("ui".to_string(), 1)]);
    }

    #[test]
    fn detail_pages_read_from_either_end_without_gaps() {
        let conn = search_db();
        conn.execute_batch(
            "WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 149)
             INSERT INTO events (session_id, seq, event_type, content_text)
                 SELECT 'long', i, 'user', 'event ' || i FROM n;",
        )
        .unwrap();
        for (newest_first, expected) in [
            (false, [(0, 59, true), (60, 119, true), (120, 149, false)]),
            (true, [(90, 149, true), (30, 89, true), (0, 29, false)]),
        ] {
            let mut cursor = None;
            for (first, last, more) in expected {
                let (events, total, has_more) = query_local_detail_page(
                    Some(&conn),
                    "long",
                    cursor,
                    newest_first,
                    EVENTS_PAGE_SIZE,
                );
                let seqs: Vec<i64> = events.iter().map(|e| e.seq).collect();
                assert_eq!(seqs, (first..=last).collect::<Vec<_>>());
                assert_eq!((total, has_more), (150, more));
                cursor = Some(if newest_first { first } else { last });
            }
        }
    }
}
