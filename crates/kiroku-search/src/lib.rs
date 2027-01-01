//! Shared query language for Sessions, Memories and In-Session Find.
//!
//! ```text
//! foo bar            every term must match (case-insensitive substring; the sessions list finds
//!                    transcripts through FTS5, where plain words match from a word start)
//! "exact phrase"     quoted text matched literally
//! foo OR bar, a | b  alternation; binds tighter than the implicit AND
//! -foo -"a b" -tag:x exclusion (also -/regex/)
//! depl*              word-prefix wildcard
//! agent:pi #ui       field qualifiers; a quoted value is an exact field match
//! /pat(tern)?/ism    regex; re:pattern and regex:pattern are shorthands
//! ```
//!
//! Regex rule: a slash literal needs BOTH an opening and a closing `/`, and the first unescaped
//! inner `/` must be that closer (optionally followed by `i`, `s`, `m` flags and a token boundary).
//! Paths such as `/home/shin` or `src/main.rs` therefore stay plain text. Syntax is the Rust
//! `regex` crate (as in ripgrep); `/pattern/flags` follows Vim, JS and Elasticsearch, and the
//! prefix form follows search tools with `re:`-style qualifiers. Matching is case-insensitive
//! unless the pattern opts out with `(?-i)`.

use regex::{Regex, RegexBuilder};
use std::ops::Range;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Domain {
    Sessions,
    Memories,
    Events,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Agent,
    Repo,
    Model,
    Collection,
    Branch,
    Title,
    Status,
    Id,
    File,
    Tool,
    Tag,
    Kind,
    Scope,
    Role,
    Content,
    Pinned,
    HasError,
}

impl Field {
    /// Short identifying values: quoted means equality, `*` globs the whole value.
    fn is_exact_valued(self) -> bool {
        !matches!(
            self,
            Field::Title | Field::File | Field::Tool | Field::Content
        )
    }
}

/// Field-like qualifiers that need more than a plain key -> field mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Key {
    Field(Field),
    Is,
    Has,
    Regex,
}

fn lookup_key(key: &str, domain: Domain) -> Option<Key> {
    use Domain::*;
    let k = key.to_ascii_lowercase();
    if k == "re" || k == "regex" {
        return Some(Key::Regex);
    }
    let field = match (domain, k.as_str()) {
        (Sessions | Memories, "agent") => Field::Agent,
        (Sessions | Memories, "repo") => Field::Repo,
        (Sessions | Memories, "collection") => Field::Collection,
        (Sessions | Memories, "title") => Field::Title,
        (Sessions | Memories, "tag") => Field::Tag,
        (Sessions | Memories, "pinned") => Field::Pinned,
        (Sessions | Memories, "is") => return Some(Key::Is),
        (Sessions, "has") => return Some(Key::Has),
        (Sessions, "model") => Field::Model,
        (Sessions, "branch") => Field::Branch,
        (Sessions, "status") => Field::Status,
        (Sessions, "id") => Field::Id,
        (Sessions | Events, "file") => Field::File,
        (Sessions | Events, "tool") => Field::Tool,
        (Memories, "kind") => Field::Kind,
        (Memories, "scope") => Field::Scope,
        (Events, "role" | "type") => Field::Role,
        (Events, "content" | "text") => Field::Content,
        _ => return None,
    };
    Some(Key::Field(field))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Style {
    Word,
    Phrase,
    Wildcard,
    Regex,
}

#[derive(Debug, Clone)]
pub struct Leaf {
    pub negated: bool,
    pub field: Option<Field>,
    pub style: Style,
    pub text: String,
    matcher: Option<Regex>,
    flag: bool,
    span: Range<usize>,
}

impl Leaf {
    /// True when the leaf can be satisfied by transcript events rather than only by metadata.
    pub fn is_event_level(&self) -> bool {
        matches!(
            self.field,
            None | Some(Field::File | Field::Tool | Field::Content | Field::Role)
        )
    }

    /// Whether the pattern occurs in `doc`, ignoring negation.
    pub fn hits(&self, doc: &Doc<'_>) -> bool {
        match (self.field, &self.matcher) {
            (Some(Field::Pinned), _) => doc.pinned == Some(self.flag),
            (Some(Field::HasError), _) => doc.has_error == Some(self.flag),
            (None, Some(re)) => doc.text.iter().any(|t| re.is_match(t)),
            (Some(f), Some(re)) => doc.fields.iter().any(|(k, v)| *k == f && re.is_match(v)),
            _ => false,
        }
    }
}

/// Searchable view over a row.
#[derive(Debug, Default)]
pub struct Doc<'a> {
    pub text: Vec<&'a str>,
    pub fields: Vec<(Field, &'a str)>,
    pub pinned: Option<bool>,
    pub has_error: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipKind {
    Tag,
    Regex,
    Field,
    Excluded,
    Text,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    pub label: String,
    pub kind: ChipKind,
    pub span: Range<usize>,
}

/// Conjunction of OR-groups, plus what the UI needs to describe and edit the query.
#[derive(Debug, Clone, Default)]
pub struct ParsedQuery {
    pub groups: Vec<Vec<Leaf>>,
    pub chips: Vec<Chip>,
    pub error: Option<String>,
    raw: String,
}

enum Value {
    Bare(String),
    Quoted(String),
    Regex { pattern: String, flags: String },
}

struct Term {
    negated: bool,
    key: Option<Key>,
    value: Value,
    /// Still being typed: no closing quote yet, or a bare value.
    open: bool,
    hash: bool,
}

struct Token {
    span: Range<usize>,
    /// `None` is an OR operator.
    term: Option<Term>,
}

fn read_regex(q: &str, start: usize) -> Option<(String, String, usize)> {
    let body = &q[start..];
    if !body.starts_with('/') {
        return None;
    }
    // The second pass ignores `[...]` so `/[a/` reports an unclosed class instead of being text.
    for honor_class in [true, false] {
        let (mut escaped, mut in_class) = (false, false);
        for (off, ch) in body.char_indices().skip(1) {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '[' if honor_class => in_class = true,
                ']' => in_class = false,
                '/' if !in_class => {
                    if off == 1 {
                        return None;
                    }
                    let rest = &body[off + 1..];
                    let flags: String = rest
                        .chars()
                        .take_while(|c| matches!(c, 'i' | 's' | 'm'))
                        .collect();
                    let boundary = rest[flags.len()..]
                        .chars()
                        .next()
                        .is_none_or(|c| c.is_whitespace() || c == '|');
                    let end = start + off + 1 + flags.len();
                    return boundary.then(|| (body[1..off].to_string(), flags, end));
                }
                _ => {}
            }
        }
    }
    None
}

/// Reads a quoted string at `start`; returns (content, end, closed).
fn read_quoted(q: &str, start: usize) -> (String, usize, bool) {
    let inner = &q[start + 1..];
    match inner.find('"') {
        Some(p) => (inner[..p].to_string(), start + p + 2, true),
        None => (inner.to_string(), q.len(), false),
    }
}

fn read_bare(q: &str, start: usize, split_pipe: bool) -> usize {
    q[start..]
        .find(|c: char| c.is_whitespace() || (split_pipe && c == '|'))
        .map_or(q.len(), |p| start + p)
}

fn read_value(q: &str, start: usize, split_pipe: bool) -> (Value, usize, bool) {
    if q[start..].starts_with('"') {
        let (s, end, closed) = read_quoted(q, start);
        return (Value::Quoted(s), end, !closed);
    }
    if let Some((pattern, flags, end)) = read_regex(q, start) {
        return (Value::Regex { pattern, flags }, end, false);
    }
    let end = read_bare(q, start, split_pipe);
    (Value::Bare(q[start..end].to_string()), end, true)
}

fn lex(q: &str, domain: Domain) -> Vec<Token> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(ch) = q[i..].chars().next() {
        if ch.is_whitespace() {
            i += ch.len_utf8();
            continue;
        }
        let start = i;
        if ch == '|' {
            i += 1;
            out.push(Token {
                span: start..i,
                term: None,
            });
            continue;
        }
        let word_end = read_bare(q, start, true);
        if &q[start..word_end] == "OR" {
            i = word_end;
            out.push(Token {
                span: start..i,
                term: None,
            });
            continue;
        }

        let mut at = start;
        // `--flag` stays literal; only a single leading dash excludes.
        let negated = ch == '-'
            && q[start + 1..]
                .chars()
                .next()
                .is_some_and(|c| !c.is_whitespace() && c != '-');
        if negated {
            at += 1;
        }
        let (mut key, mut hash) = (None, false);
        if q[at..].starts_with('#') && domain != Domain::Events {
            (key, hash) = (Some(Key::Field(Field::Tag)), true);
            at += 1;
        } else if let Some(colon) = q[at..].find(':') {
            let name = &q[at..at + colon];
            if !name.is_empty() && name.bytes().all(|b| b.is_ascii_alphabetic()) {
                if let Some(k) = lookup_key(name, domain) {
                    key = Some(k);
                    at += colon + 1;
                }
            }
        }
        // `re:a|b` keeps its pipe: alternation belongs to the pattern there.
        let (value, end, open) = read_value(q, at, key != Some(Key::Regex));
        i = end;
        out.push(Token {
            span: start..end,
            term: Some(Term {
                negated,
                key,
                value,
                open,
                hash,
            }),
        });
    }
    out
}

fn compile(pattern: &str, flags: &str) -> Result<Regex, String> {
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .dot_matches_new_line(flags.contains('s'))
        .multi_line(flags.contains('m'))
        .build()
        .map_err(|e| {
            let msg = e.to_string();
            let last = msg.lines().last().unwrap_or("").trim();
            format!("Invalid regex: {}", last.trim_start_matches("error: "))
        })
}

fn wildcard_pattern(value: &str, field: Option<Field>) -> String {
    let glob = |joiner: &str| {
        value
            .split('*')
            .map(regex::escape)
            .collect::<Vec<_>>()
            .join(joiner)
    };
    match field {
        Some(Field::File) => format!("(?:^|/){}$", glob(".*")),
        Some(f) if f == Field::Tool || f.is_exact_valued() => format!("^{}$", glob(".*")),
        _ => {
            let word_start = value
                .chars()
                .next()
                .is_some_and(|c| c.is_alphanumeric() || c == '_');
            format!("{}{}", if word_start { r"\b" } else { "" }, glob(r"\w*"))
        }
    }
}

/// `Ok(None)` means the token is incomplete (e.g. `tag:`) and does not constrain results yet.
fn build_leaf(term: &Term, span: Range<usize>, domain: Domain) -> Result<Option<Leaf>, String> {
    let flag_leaf = |field: Field, flag: bool, text: &str| {
        Ok(Some(Leaf {
            negated: term.negated,
            field: Some(field),
            style: Style::Word,
            text: text.to_string(),
            matcher: None,
            flag,
            span: span.clone(),
        }))
    };
    let plain = match &term.value {
        Value::Bare(s) | Value::Quoted(s) => s.trim(),
        Value::Regex { pattern, .. } => pattern.as_str(),
    };
    if plain.is_empty() {
        return Ok(None);
    }

    let field = match term.key {
        None | Some(Key::Regex) => None,
        Some(Key::Field(Field::Pinned)) => {
            return match plain.to_ascii_lowercase().as_str() {
                "true" | "yes" | "1" => flag_leaf(Field::Pinned, true, plain),
                "false" | "no" | "0" => flag_leaf(Field::Pinned, false, plain),
                _ => Err("pinned: expects true or false".into()),
            }
        }
        Some(Key::Has) => {
            return match plain.to_ascii_lowercase().as_str() {
                "error" | "errors" => flag_leaf(Field::HasError, true, plain),
                _ => Err("has: expects error".into()),
            }
        }
        Some(Key::Is) => match plain.to_ascii_lowercase().as_str() {
            "pinned" => return flag_leaf(Field::Pinned, true, plain),
            "error" if domain == Domain::Sessions => {
                return flag_leaf(Field::HasError, true, plain)
            }
            _ if domain == Domain::Sessions => Some(Field::Status),
            _ => return Err("is: expects pinned".into()),
        },
        Some(Key::Field(f)) => Some(f),
    };

    let force_regex = term.key == Some(Key::Regex);
    let (style, matcher) = match &term.value {
        Value::Regex { pattern, flags } => (Style::Regex, compile(pattern, flags)?),
        _ if force_regex => (Style::Regex, compile(plain, "")?),
        Value::Quoted(s) => {
            // Keep inner spacing: `"foo "` is a valid exact phrase.
            let lit = regex::escape(s);
            let pat = match field {
                Some(f) if f.is_exact_valued() => format!("^{lit}$"),
                _ => lit,
            };
            (Style::Phrase, compile(&pat, "")?)
        }
        Value::Bare(s) if s.contains('*') => {
            if !s.chars().any(|c| c != '*') {
                return Ok(None);
            }
            (Style::Wildcard, compile(&wildcard_pattern(s, field), "")?)
        }
        Value::Bare(s) => (Style::Word, compile(&regex::escape(s), "")?),
    };
    Ok(Some(Leaf {
        negated: term.negated,
        field,
        style,
        text: plain.to_string(),
        matcher: Some(matcher),
        flag: false,
        span,
    }))
}

impl ParsedQuery {
    pub fn parse(query: &str, domain: Domain) -> Self {
        let mut parsed = ParsedQuery {
            raw: query.to_string(),
            ..Default::default()
        };
        let mut join_next = false;
        for tok in lex(query, domain) {
            let Some(term) = &tok.term else {
                // A leading or dangling OR has nothing to join and is ignored.
                join_next = !parsed.groups.is_empty();
                continue;
            };
            match build_leaf(term, tok.span.clone(), domain) {
                Ok(None) => {}
                Ok(Some(leaf)) => match parsed.groups.last_mut() {
                    Some(g) if join_next => g.push(leaf),
                    _ => parsed.groups.push(vec![leaf]),
                },
                Err(e) => {
                    parsed.chips.push(Chip {
                        label: query[tok.span.clone()].to_string(),
                        kind: ChipKind::Error,
                        span: tok.span.clone(),
                    });
                    parsed.error.get_or_insert(e);
                }
            }
            join_next = false;
        }
        for group in &parsed.groups {
            for leaf in group {
                // Ordinary words are already visible in the box; only rules earn a chip.
                let plain =
                    leaf.field.is_none() && leaf.style == Style::Word && !leaf.negated;
                if plain && group.len() == 1 {
                    continue;
                }
                let raw = &query[leaf.span.clone()];
                let sign = if leaf.negated { "-" } else { "" };
                let (kind, label) = if leaf.field == Some(Field::Tag) {
                    (ChipKind::Tag, format!("{sign}#{}", leaf.text))
                } else if leaf.field.is_none() && leaf.style == Style::Regex {
                    (ChipKind::Regex, format!("{sign}regex: {}", leaf.text))
                } else if leaf.field.is_some() {
                    (ChipKind::Field, raw.to_string())
                } else {
                    (ChipKind::Text, raw.to_string())
                };
                parsed.chips.push(Chip {
                    label,
                    kind: if leaf.negated { ChipKind::Excluded } else { kind },
                    span: leaf.span.clone(),
                });
            }
        }
        parsed.chips.sort_by_key(|c| c.span.start);
        parsed
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// True when drawing text for this query can produce highlights.
    pub fn has_highlights(&self) -> bool {
        self.highlight_regexes(&[]).next().is_some()
    }

    /// No effective constraint (blank, or only incomplete tokens).
    pub fn is_empty(&self) -> bool {
        self.groups.is_empty() && self.error.is_none()
    }

    fn leaves(&self) -> impl Iterator<Item = &Leaf> {
        self.groups.iter().flatten()
    }

    /// True when answering the query requires looking at transcript events.
    pub fn needs_events(&self) -> bool {
        self.leaves().any(Leaf::is_event_level)
    }

    /// True when results can carry excerpts (some positive transcript-level leaf exists).
    pub fn has_positive_text(&self) -> bool {
        self.leaves().any(|l| l.is_event_level() && !l.negated)
    }

    /// Evaluates the whole query against one self-contained document. Invalid queries match nothing.
    pub fn matches(&self, doc: &Doc<'_>) -> bool {
        self.error.is_none()
            && self
                .groups
                .iter()
                .all(|g| g.iter().any(|l| l.hits(doc) != l.negated))
    }

    /// Evaluates a session made of metadata plus events. Positive terms must co-occur in one event
    /// (metadata counts toward every event); a negated term excludes the session if it occurs
    /// anywhere. Returns the indices of matching events, or `None` when the session does not match.
    pub fn match_session(&self, meta: &Doc<'_>, events: &[Doc<'_>]) -> Option<Vec<usize>> {
        if self.error.is_some() {
            return None;
        }
        // Per leaf: satisfied by metadata, or (negated) by absence from the whole session.
        let base: Vec<Vec<bool>> = self
            .groups
            .iter()
            .map(|g| {
                g.iter()
                    .map(|l| {
                        if l.negated {
                            !l.hits(meta)
                                && !(l.is_event_level() && events.iter().any(|e| l.hits(e)))
                        } else {
                            l.hits(meta)
                        }
                    })
                    .collect()
            })
            .collect();
        let mut matched = Vec::new();
        for (i, ev) in events.iter().enumerate() {
            let mut any_event_hit = false;
            let ok = self.groups.iter().zip(&base).all(|(g, b)| {
                let mut group_ok = false;
                for (l, met) in g.iter().zip(b) {
                    let hit = !l.negated && l.is_event_level() && l.hits(ev);
                    any_event_hit |= hit;
                    group_ok |= *met || hit;
                }
                group_ok
            });
            if ok && any_event_hit {
                matched.push(i);
            }
        }
        let meta_only = base.iter().all(|g| g.iter().any(|b| *b));
        (meta_only || !matched.is_empty()).then_some(matched)
    }

    /// Metadata-only check used for remote hubs, where `remote_text` was already applied server-side.
    pub fn matches_remote_meta(&self, meta: &Doc<'_>) -> bool {
        self.error.is_none()
            && self.groups.iter().all(|g| {
                is_remote_group(g) || g.iter().any(|l| l.hits(meta) != l.negated)
            })
    }

    /// True when a transcript-level rule could not be sent to the hub and only saw metadata.
    pub fn remote_is_partial(&self) -> bool {
        self.groups
            .iter()
            .any(|g| !is_remote_group(g) && g.iter().any(Leaf::is_event_level))
    }

    /// Plain terms a remote hub's simple `q` parameter understands.
    pub fn remote_text(&self) -> String {
        self.groups
            .iter()
            .filter(|g| is_remote_group(g))
            .map(|g| g[0].text.as_str())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// FTS5 expression per group, `None` where the index cannot answer it (regex, fields, negation,
    /// punctuation or non-ASCII text that the tokenizer splits differently).
    pub fn fts_groups(&self) -> Vec<Option<String>> {
        self.groups
            .iter()
            .map(|g| {
                let alts: Option<Vec<String>> = g.iter().map(fts_leaf).collect();
                alts.map(|a| a.join(" OR "))
            })
            .collect()
    }

    /// Distinct substrings of `text` matched by positive terms, for highlighting. `extra` adds
    /// field qualifiers relevant to what is being drawn (e.g. `title:` on a title).
    pub fn needles_for(&self, text: &str, extra: &[Field]) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for re in self.highlight_regexes(extra) {
            for m in re.find_iter(text).take(200) {
                // The canvas highlights within one line, so split multi-line matches.
                for part in m.as_str().lines().filter(|p| !p.trim().is_empty()) {
                    if out.len() < 64 && !out.iter().any(|o| o == part) {
                        out.push(part.to_string());
                    }
                }
            }
        }
        out
    }

    /// Byte range of the earliest highlighted match in `text`.
    pub fn first_match(&self, text: &str) -> Option<Range<usize>> {
        self.highlight_regexes(&[])
            .filter_map(|re| re.find_iter(text).find(|m| !m.is_empty()))
            .map(|m| m.range())
            .min_by_key(|r| r.start)
    }

    fn highlight_regexes<'a>(&'a self, extra: &'a [Field]) -> impl Iterator<Item = &'a Regex> {
        self.leaves()
            .filter(move |l| {
                !l.negated
                    && match l.field {
                        None | Some(Field::Content | Field::File | Field::Tool) => true,
                        Some(f) => extra.contains(&f),
                    }
            })
            .filter_map(|l| l.matcher.as_ref())
    }

    /// The part of a Sessions query that is meaningful inside one transcript. Groups that metadata
    /// could satisfy, and exclusions (already applied to the whole session), are dropped.
    pub fn event_seed(&self) -> String {
        self.groups
            .iter()
            .filter(|g| g.iter().all(|l| l.is_event_level() && !l.negated))
            .map(|g| {
                g.iter()
                    .map(|l| &self.raw[l.span.clone()])
                    .collect::<Vec<_>>()
                    .join(" OR ")
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        self.tag_leaf(tag).is_some()
    }

    fn tag_leaf(&self, tag: &str) -> Option<&Leaf> {
        self.leaves().find(|l| {
            l.field == Some(Field::Tag)
                && !l.negated
                && l.style != Style::Regex
                && l.text.to_lowercase() == tag.to_lowercase()
        })
    }
}

fn is_remote_group(g: &[Leaf]) -> bool {
    matches!(g, [l] if l.field.is_none() && !l.negated
        && matches!(l.style, Style::Word | Style::Phrase))
}

fn fts_leaf(l: &Leaf) -> Option<String> {
    if l.negated || l.field.is_some() || l.style == Style::Regex {
        return None;
    }
    let text = match l.style {
        Style::Wildcard => l.text.strip_suffix('*')?,
        _ => l.text.as_str(),
    };
    let simple = |c: char| c.is_ascii_alphanumeric() || (l.style == Style::Phrase && c == ' ');
    if text.is_empty() || !text.chars().all(simple) {
        return None;
    }
    let words: Vec<String> = text
        .split_whitespace()
        .map(|w| {
            // The index stores porter stems, so a half-typed suffix ("runni") can miss its own word
            // ("running" -> "run"). Also probe a shorter prefix; rows are re-checked exactly later.
            let mut cut = w.len().saturating_sub(3).max(3).min(w.len());
            if cut > 2 && w[..cut].to_ascii_lowercase().ends_with('y') {
                cut -= 1;
            }
            format!("(\"{w}\"* OR \"{}\"*)", &w[..cut])
        })
        .collect();
    (!words.is_empty()).then(|| format!("({})", words.join(" AND ")))
}

/// Removes the token covering `span`, together with the OR that would be left dangling.
pub fn remove_token(query: &str, span: &Range<usize>, domain: Domain) -> String {
    let toks = lex(query, domain);
    let Some(idx) = toks.iter().position(|t| t.span == *span) else {
        return query.to_string();
    };
    let is_or = |i: usize| toks.get(i).is_some_and(|t| t.term.is_none());
    let dangling = if idx > 0 && is_or(idx - 1) {
        Some(idx - 1)
    } else if is_or(idx + 1) {
        Some(idx + 1)
    } else {
        None
    };
    toks.iter()
        .enumerate()
        .filter(|(i, _)| *i != idx && Some(*i) != dangling)
        .map(|(_, t)| &query[t.span.clone()])
        .collect::<Vec<_>>()
        .join(" ")
}

fn tag_value(tag: &str) -> String {
    let bare = tag
        .chars()
        .all(|c| !c.is_whitespace() && !matches!(c, '|' | '*' | '/' | '"'));
    if bare {
        tag.to_string()
    } else {
        format!("\"{}\"", tag.replace('"', ""))
    }
}

/// Adds `tag:<name>`, or removes it when the query already filters by that tag.
pub fn toggle_tag(query: &str, tag: &str, domain: Domain) -> String {
    let parsed = ParsedQuery::parse(query, domain);
    if let Some(leaf) = parsed.tag_leaf(tag) {
        return remove_token(query, &leaf.span.clone(), domain);
    }
    format!("{} tag:{}", query.trim_end(), tag_value(tag))
        .trim_start()
        .to_string()
}

/// An unfinished `tag:` / `#` token under the text cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagInput {
    pub prefix: String,
    span: Range<usize>,
    negated: bool,
    hash: bool,
}

pub fn tag_input_at(query: &str, cursor: usize, domain: Domain) -> Option<TagInput> {
    let at = byte_index(query, cursor);
    lex(query, domain).into_iter().find_map(|t| {
        let term = t.term?;
        let prefix = match term.value {
            Value::Bare(s) | Value::Quoted(s) => s,
            Value::Regex { .. } => return None,
        };
        let here = t.span.start < at && at <= t.span.end;
        (here && term.open && term.key == Some(Key::Field(Field::Tag))).then_some(TagInput {
            prefix,
            span: t.span,
            negated: term.negated,
            hash: term.hash,
        })
    })
}

/// Completes the token with `tag`; returns the new query and cursor (after a trailing space).
pub fn accept_tag(query: &str, input: &TagInput, tag: &str) -> (String, usize) {
    let head = format!(
        "{}{}{}{} ",
        &query[..input.span.start],
        if input.negated { "-" } else { "" },
        if input.hash { "#" } else { "tag:" },
        tag_value(tag)
    );
    let cursor = head.chars().count();
    (head + query[input.span.end..].trim_start(), cursor)
}

/// Known tags matching the typed text: prefix matches first, then substring matches.
pub fn suggest_tags(known: &[(String, usize)], typed: &str, max: usize) -> Vec<(String, usize)> {
    let typed = typed.to_lowercase();
    let (mut starts, mut inner) = (Vec::new(), Vec::new());
    for (tag, n) in known {
        let low = tag.to_lowercase();
        if low.starts_with(&typed) {
            starts.push((tag.clone(), *n));
        } else if low.contains(&typed) {
            inner.push((tag.clone(), *n));
        }
    }
    starts.append(&mut inner);
    starts.truncate(max);
    starts
}

/// Parses a `tags_json` column; anything that is not an array of strings yields no tags.
pub fn parse_tags_json(raw: &str) -> Vec<String> {
    serde_json::from_str::<serde_json::Value>(raw)
        .map(|v| tags_from_value(&v))
        .unwrap_or_default()
}

pub fn tags_from_value(v: &serde_json::Value) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in v.as_array().into_iter().flatten().filter_map(|t| t.as_str()) {
        let t = t.trim().trim_start_matches('#');
        if !t.is_empty() && !out.iter().any(|o| o == t) {
            out.push(t.to_string());
        }
    }
    out
}

/// Counts tags, most used first and then alphabetically.
pub fn count_tags<'a>(tags: impl Iterator<Item = &'a String>) -> Vec<(String, usize)> {
    let mut counts = std::collections::BTreeMap::<&str, usize>::new();
    for t in tags {
        *counts.entry(t).or_default() += 1;
    }
    let mut out: Vec<(String, usize)> = counts
        .into_iter()
        .map(|(t, n)| (t.to_string(), n))
        .collect();
    out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    out
}

// ---- Cursor-based text editing (cursor is a char index) ----

const MAX_QUERY_CHARS: usize = 2000;

pub fn byte_index(s: &str, cursor: usize) -> usize {
    s.char_indices().nth(cursor).map_or(s.len(), |(i, _)| i)
}

pub fn insert_text(s: &mut String, cursor: &mut usize, text: &str) {
    let len = s.chars().count();
    *cursor = (*cursor).min(len);
    let add: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_QUERY_CHARS.saturating_sub(len))
        .collect();
    s.insert_str(byte_index(s, *cursor), &add);
    *cursor += add.chars().count();
}

pub fn backspace(s: &mut String, cursor: &mut usize) -> bool {
    *cursor = (*cursor).min(s.chars().count());
    if *cursor == 0 {
        return false;
    }
    *cursor -= 1;
    s.remove(byte_index(s, *cursor));
    true
}

pub fn delete_forward(s: &mut String, cursor: &mut usize) -> bool {
    let len = s.chars().count();
    *cursor = (*cursor).min(len);
    if *cursor == len {
        return false;
    }
    s.remove(byte_index(s, *cursor));
    true
}

pub fn move_cursor(s: &str, cursor: &mut usize, delta: isize) {
    *cursor = (*cursor)
        .min(s.chars().count())
        .saturating_add_signed(delta)
        .min(s.chars().count());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(q: &str, text: &str) -> bool {
        let p = ParsedQuery::parse(q, Domain::Sessions);
        assert_eq!(p.error, None, "{q}");
        p.matches(&Doc {
            text: vec![text],
            ..Default::default()
        })
    }

    fn field_hit(q: &str, fields: &[(Field, &str)]) -> bool {
        ParsedQuery::parse(q, Domain::Sessions).matches(&Doc {
            fields: fields.to_vec(),
            pinned: Some(true),
            has_error: Some(false),
            ..Default::default()
        })
    }

    #[test]
    fn words_phrases_negation_or_and_wildcards() {
        assert!(hit("foo BAR", "a Bar and a Foo"));
        assert!(!hit("foo bar", "only foo"));
        assert!(hit("\"foo bar\"", "x foo bar y"));
        assert!(!hit("\"foo bar\"", "foo x bar"));
        assert!(!hit("foo -bar", "foo bar"));
        assert!(!hit("-\"foo bar\"", "a foo bar"));
        assert!(!hit("-/ba./", "bar"));
        assert!(hit("--flag", "run --flag"));
        // a AND (b OR c)
        assert!(hit("a1 b1 OR c1", "a1 c1"));
        assert!(!hit("a1 b1 OR c1", "c1"));
        assert!(hit("b1|c1", "c1"));
        assert!(hit("foo or", "foo or"));
        assert!(hit("OR foo OR", "foo"));
        assert!(hit("depl*", "the deployment"));
        assert!(!hit("depl*", "redeployment"));
    }

    #[test]
    fn regex_literals_need_both_slashes() {
        let style = |q: &str| ParsedQuery::parse(q, Domain::Sessions).groups[0][0].style;
        for q in ["/fo+/", "/a b/i", "/a\\/b/ism", "/[/]x/", "re:fo+", "REGEX:a|b", "re:/x/s"] {
            assert_eq!(style(q), Style::Regex, "{q}");
        }
        for q in ["/home/shin", "src/main.rs", "/home/shin/", "//", "/tmp", "/"] {
            assert_eq!(style(q), Style::Word, "{q}");
        }
        assert!(hit("/FO+/", "xfoo"));
        assert!(!hit("/(?-i)FO+/", "xfoo"));
        assert!(hit("re:a|b", "b"));
        assert!(!hit("/a.b/", "a\nb"));
        assert!(hit("/a.b/s", "a\nb"));
        assert!(!hit("/^b/", "a\nb"));
        assert!(hit("/^b/m", "a\nb"));
        assert!(hit("foo /ba[rz]/", "foo baz"));
    }

    #[test]
    fn invalid_regex_reports_error_and_matches_nothing() {
        for q in ["re:(", "/a(/", "/[a/", "foo re:*"] {
            let p = ParsedQuery::parse(q, Domain::Sessions);
            assert!(p.error.as_deref().unwrap().starts_with("Invalid regex: "), "{q}");
            assert!(p.chips.iter().any(|c| c.kind == ChipKind::Error));
            assert!(!p.matches(&Doc {
                text: vec!["foo ("],
                ..Default::default()
            }));
        }
    }

    #[test]
    fn field_qualifiers() {
        assert!(field_hit("AGENT:clau", &[(Field::Agent, "claude_code")]));
        assert!(!field_hit("agent:\"clau\"", &[(Field::Agent, "claude_code")]));
        assert!(!field_hit("-agent:pi", &[(Field::Agent, "pi")]));
        assert!(field_hit("repo:/^kuro/", &[(Field::Repo, "kuro-ui")]));
        assert!(field_hit("file:*.rs", &[(Field::File, "src/main.rs")]));
        assert!(!field_hit("file:main.*s file:x*", &[(Field::File, "src/main.rs")]));
        assert!(field_hit("is:pinned pinned:true -has:error", &[]));
        assert!(!field_hit("pinned:false", &[]));
        assert!(!field_hit("is:error", &[]));
        assert!(field_hit("is:running", &[(Field::Status, "running")]));
        assert!(ParsedQuery::parse("pinned:maybe", Domain::Memories).error.is_some());
        // Unknown qualifiers and incomplete ones.
        assert!(hit("http://x", "see http://x"));
        assert!(ParsedQuery::parse("agent: tag: # re:", Domain::Sessions).is_empty());
        // Qualifiers are per domain.
        let ev = ParsedQuery::parse("role:user tag:x", Domain::Events);
        assert_eq!(ev.groups[0][0].field, Some(Field::Role));
        assert_eq!(ev.groups[1][0].field, None);
    }

    #[test]
    fn tags_match_by_substring_or_exactly_when_quoted() {
        let t = [(Field::Tag, "Foo Bar"), (Field::Tag, "wip")];
        assert!(field_hit("#WI", &t));
        assert!(field_hit("tag:ip", &t));
        assert!(field_hit("tag:\"foo bar\"", &t));
        assert!(!field_hit("tag:\"foo\"", &t));
        assert!(!field_hit("-#wip", &t));
        assert!(!field_hit("-tag:wip", &t));
        assert!(field_hit("-tag:other", &t));
    }

    #[test]
    fn session_matching_counts_events_and_excludes_whole_session() {
        let doc = |t: &'static str| Doc {
            text: vec![t],
            ..Default::default()
        };
        let meta = Doc {
            text: vec!["release title"],
            fields: vec![(Field::Agent, "pi")],
            ..Default::default()
        };
        let evs = [doc("alpha beta"), doc("alpha"), doc("gamma")];
        let run = |q: &str| ParsedQuery::parse(q, Domain::Sessions).match_session(&meta, &evs);
        assert_eq!(run("alpha"), Some(vec![0, 1]));
        assert_eq!(run("alpha beta agent:pi"), Some(vec![0]));
        assert_eq!(run("alpha release"), Some(vec![0, 1]));
        assert_eq!(run("beta gamma"), None);
        assert_eq!(run("alpha -gamma"), None);
        assert_eq!(run("release"), Some(vec![]));
        assert_eq!(run("agent:codex OR /gam+a/"), Some(vec![2]));
        assert_eq!(run("-zeta"), Some(vec![]));
    }

    #[test]
    fn chips_describe_rules_and_removal_edits_the_query() {
        let q = "foo #ui /a b/ -bar agent:pi x OR y";
        let p = ParsedQuery::parse(q, Domain::Sessions);
        let labels: Vec<&str> = p.chips.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["#ui", "regex: a b", "-bar", "agent:pi", "x", "y"]);
        let rm = |i: usize| remove_token(q, &p.chips[i].span, Domain::Sessions);
        assert_eq!(rm(0), "foo /a b/ -bar agent:pi x OR y");
        assert_eq!(rm(1), "foo #ui -bar agent:pi x OR y");
        assert_eq!(rm(4), "foo #ui /a b/ -bar agent:pi y");
        assert_eq!(rm(5), "foo #ui /a b/ -bar agent:pi x");
        assert!(ParsedQuery::parse("just words", Domain::Sessions).chips.is_empty());
    }

    #[test]
    fn tag_toggle_suggest_and_accept() {
        let d = Domain::Sessions;
        assert_eq!(toggle_tag("foo", "ui", d), "foo tag:ui");
        assert_eq!(toggle_tag("foo tag:ui", "UI", d), "foo");
        assert_eq!(toggle_tag("", "a b", d), "tag:\"a b\"");
        assert_eq!(toggle_tag("tag:\"a b\"", "a b", d), "");

        let known = vec![("build-ui".to_string(), 5), ("ui".to_string(), 2)];
        assert_eq!(suggest_tags(&known, "UI", 6)[0].0, "ui");
        assert_eq!(suggest_tags(&known, "", 6).len(), 2);
        assert!(suggest_tags(&known, "zz", 6).is_empty());

        let t = tag_input_at("é -#u bar", 5, d).unwrap();
        assert_eq!(t.prefix, "u");
        assert_eq!(accept_tag("é -#u bar", &t, "ui"), ("é -#ui bar".into(), 7));
        let t = tag_input_at("tag:", 4, d).unwrap();
        assert_eq!(accept_tag("tag:", &t, "a b"), ("tag:\"a b\" ".into(), 10));
        assert!(tag_input_at("tag:ui ", 7, d).is_none());
        assert!(tag_input_at("foo", 3, d).is_none());
        assert!(tag_input_at("#ui", 3, Domain::Events).is_none());
    }

    #[test]
    fn tags_json_is_parsed_defensively_and_counted() {
        assert_eq!(parse_tags_json(r##"["a","#b","a"," ",3]"##), ["a", "b"]);
        for bad in ["", "nope", "{}", "null", "\"x\""] {
            assert!(parse_tags_json(bad).is_empty(), "{bad}");
        }
        let tags: Vec<String> = ["b", "a", "c", "c"].map(String::from).to_vec();
        assert_eq!(
            count_tags(tags.iter()),
            [("c".to_string(), 2), ("a".to_string(), 1), ("b".to_string(), 1)]
        );
    }

    #[test]
    fn needles_come_from_actual_matches() {
        let p = ParsedQuery::parse("/v\\d+/ Foo -bar agent:pi title:re", Domain::Sessions);
        assert_eq!(p.needles_for("v1 foo v22 bar pi re", &[]), ["v1", "v22", "foo"]);
        assert_eq!(p.needles_for("re", &[Field::Title]), ["re"]);
        assert_eq!(p.first_match("xx foo v1"), Some(3..6));
        // Patterns that can match the empty string never produce empty needles.
        assert!(ParsedQuery::parse("/z*/", Domain::Events).needles_for("abc", &[]).is_empty());
    }

    #[test]
    fn event_seed_and_remote_text() {
        let p = ParsedQuery::parse("foo agent:pi #x -bar a OR /b/ c OR repo:z \"q r\"", Domain::Sessions);
        assert_eq!(p.event_seed(), "foo a OR /b/ \"q r\"");
        assert_eq!(p.remote_text(), "foo q r");
    }

    #[test]
    fn fts_only_for_indexable_groups() {
        let g = ParsedQuery::parse("deploy /x/ a-b -foo dep* \"a b\" 日本", Domain::Sessions)
            .fts_groups();
        let some: Vec<bool> = g.iter().map(Option::is_some).collect();
        assert_eq!(some, [true, false, false, false, true, true, false]);
    }

    #[test]
    fn cursor_editing_is_char_based_and_clamped() {
        let (mut s, mut c) = ("héo".to_string(), 2);
        insert_text(&mut s, &mut c, "l\nl");
        assert_eq!((s.as_str(), c), ("hél lo", 5));
        move_cursor(&s, &mut c, -3);
        assert!(delete_forward(&mut s, &mut c));
        assert_eq!((s.as_str(), c), ("hé lo", 2));
        assert!(backspace(&mut s, &mut c));
        assert_eq!((s.as_str(), c), ("h lo", 1));
        move_cursor(&s, &mut c, -9);
        assert!(!backspace(&mut s, &mut c));
        move_cursor(&s, &mut c, 99);
        assert_eq!(c, 4);
        assert!(!delete_forward(&mut s, &mut c));
        // A stale cursor after the text shrank must not panic.
        let (mut s, mut c) = ("ab".to_string(), 50);
        insert_text(&mut s, &mut c, "c");
        assert_eq!((s.as_str(), c), ("abc", 3));
    }
}
