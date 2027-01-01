use crate::client::{truncate_chars, EventItem};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenderBlock {
    Heading(String),
    Paragraph(String),
    Bullet(String),
    CodeBox { label: Option<String>, text: String },
    KeyValue { key: String, value: String },
    MutedNote(String),
}

#[derive(Debug, Clone)]
pub struct ParsedEvent {
    pub header: String,
    pub is_user: bool,
    pub is_error: bool,
    pub is_muted: bool,
    pub blocks: Vec<RenderBlock>,
}

/// Converts a raw transcript event into structured, readable UI blocks — or verbatim JSONL in Raw mode.
/// When `expanded` is false, large outputs are preview-clamped for fast scanning; when `expanded` is true,
/// the full content is returned (up to a generous 400-line safety cap) with zero premature "+N lines" cutoff.
pub fn parse_event(ev: &EventItem, raw_mode: bool, expanded: bool) -> ParsedEvent {
    let et = ev.event_type.as_str();
    let role_tag = et.to_uppercase();
    let header = match (&ev.tool_name, &ev.file_path) {
        (Some(t), Some(fp)) if !t.is_empty() && !fp.is_empty() => {
            format!("#{} {} · {} · {}", ev.seq, role_tag, t, truncate_chars(fp, 48))
        }
        (Some(t), _) if !t.is_empty() => format!("#{} {} · {}", ev.seq, role_tag, t),
        _ => format!("#{} {}", ev.seq, role_tag),
    };

    let raw = ev.content_text.as_deref().unwrap_or("");
    let is_user = et == "user";
    let is_error = et == "error";
    let is_muted = matches!(et, "thinking" | "reasoning");

    if raw_mode {
        let jsonl = serde_json::to_string(ev).unwrap_or_else(|_| raw.to_string());
        return ParsedEvent {
            header,
            is_user,
            is_error,
            is_muted,
            blocks: vec![RenderBlock::CodeBox {
                label: Some("JSONL".into()),
                text: jsonl,
            }],
        };
    }

    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ParsedEvent {
            header,
            is_user,
            is_error,
            is_muted,
            blocks: vec![RenderBlock::MutedNote("(empty)".into())],
        };
    }

    let blocks = match et {
        "user" => {
            let cleaned = strip_agent_xml_wrappers(trimmed);
            if cleaned.is_empty() {
                vec![RenderBlock::MutedNote("(metadata / system wrapper)".into())]
            } else {
                parse_markdown_blocks(&cleaned, if expanded { 80 } else { 12 }, expanded)
            }
        }
        "thinking" | "reasoning" => parse_thinking_blocks(trimmed, expanded),
        "tool_call" | "tool_use" => {
            parse_tool_call_blocks(ev.tool_name.as_deref(), trimmed, expanded)
        }
        "tool_result" => parse_tool_result_blocks(trimmed, expanded),
        _ => {
            if trimmed.starts_with('{') {
                if let Some(tool_blocks) = try_parse_jsonl_tool_calls(trimmed) {
                    tool_blocks
                } else {
                    parse_markdown_blocks(trimmed, if expanded { 80 } else { 14 }, expanded)
                }
            } else {
                parse_markdown_blocks(trimmed, if expanded { 80 } else { 14 }, expanded)
            }
        }
    };

    ParsedEvent {
        header,
        is_user,
        is_error,
        is_muted,
        blocks,
    }
}

pub fn strip_agent_xml_wrappers(raw: &str) -> String {
    // If <USER_REQUEST>...</USER_REQUEST> exists, extract its inner payload directly!
    if let (Some(start), Some(end)) = (raw.find("<USER_REQUEST>"), raw.find("</USER_REQUEST>")) {
        let inner = &raw[start + "<USER_REQUEST>".len()..end];
        let trimmed = inner.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }

    // Strip known XML metadata/settings blocks
    let mut s = raw.to_string();
    for tag in [
        "ADDITIONAL_METADATA",
        "USER_SETTINGS_CHANGE",
        "CONTEXT_SUMMARY",
        "SYSTEM_MESSAGE",
        "local-command-caveat",
    ] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(a) = s.find(&open) {
            if let Some(b_rel) = s[a..].find(&close) {
                let end = a + b_rel + close.len();
                s.replace_range(a..end, "");
            } else {
                s.truncate(a);
                break;
            }
        }
    }
    s.replace("<USER_REQUEST>", "")
        .replace("</USER_REQUEST>", "")
        .trim()
        .to_string()
}

fn parse_thinking_blocks(trimmed: &str, expanded: bool) -> Vec<RenderBlock> {
    let cap = if expanded { 4000 } else { 700 };
    if trimmed.starts_with('{') {
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if v.get("type").and_then(Value::as_str) == Some("reasoning") {
                let summary_text = v
                    .get("summary")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|x| {
                                x.as_str()
                                    .or_else(|| x.get("text").and_then(Value::as_str))
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    })
                    .unwrap_or_default();
                if summary_text.trim().is_empty() {
                    return vec![RenderBlock::MutedNote(
                        "Encrypted reasoning step (no plaintext summary)".into(),
                    )];
                }
                return vec![RenderBlock::Paragraph(truncate_chars(summary_text.trim(), cap))];
            }
        }
    }
    vec![RenderBlock::Paragraph(truncate_chars(trimmed, cap))]
}

fn unwrap_json_string(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    for _ in 0..3 {
        if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
            if let Ok(inner) = serde_json::from_str::<String>(&s) {
                s = inner.trim().to_string();
                continue;
            }
        }
        break;
    }
    s
}

fn extract_json_field_fallback(raw: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\":\"");
    let start = raw.find(&needle)? + needle.len();
    let rest = &raw[start..];
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            match ch {
                'n' => out.push('\n'),
                't' => out.push('\t'),
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                other => out.push(other),
            }
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            break;
        } else {
            out.push(ch);
        }
    }
    let clean = unwrap_json_string(&out);
    if clean.is_empty() { None } else { Some(clean) }
}

fn parse_tool_call_blocks(
    tool_name: Option<&str>,
    trimmed: &str,
    expanded: bool,
) -> Vec<RenderBlock> {
    let code_cap = if expanded { 400 } else { 6 };
    let val_cap = if expanded { 1200 } else { 160 };
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        if let Some(obj) = v.as_object() {
            let mut blocks = Vec::new();
            let args = obj
                .get("arguments")
                .and_then(Value::as_object)
                .unwrap_or(obj);

            if let Some(summary) = args
                .get("toolSummary")
                .or_else(|| args.get("title"))
                .and_then(Value::as_str)
                .map(unwrap_json_string)
                .filter(|s| !s.is_empty())
            {
                blocks.push(RenderBlock::MutedNote(summary));
            }
            if let Some(cmd) = args
                .get("CommandLine")
                .or_else(|| args.get("command"))
                .and_then(Value::as_str)
                .map(unwrap_json_string)
                .filter(|s| !s.is_empty())
            {
                blocks.push(RenderBlock::CodeBox {
                    label: Some("cmd".into()),
                    text: clamp_raw_text(&cmd, code_cap, expanded),
                });
            }
            if let Some(code) = args
                .get("code")
                .and_then(Value::as_str)
                .map(unwrap_json_string)
                .filter(|s| !s.is_empty())
            {
                blocks.push(RenderBlock::CodeBox {
                    label: Some(tool_name.unwrap_or("code").to_string()),
                    text: clamp_raw_text(&code, code_cap, expanded),
                });
            }
            if let Some(query) = args
                .get("query")
                .and_then(Value::as_str)
                .map(unwrap_json_string)
                .filter(|s| !s.is_empty())
            {
                blocks.push(RenderBlock::KeyValue {
                    key: "query".into(),
                    value: truncate_chars(&query, val_cap),
                });
            }
            if let Some(path) = args
                .get("Path")
                .or_else(|| args.get("path"))
                .and_then(Value::as_str)
                .map(unwrap_json_string)
                .filter(|s| !s.is_empty())
            {
                blocks.push(RenderBlock::KeyValue {
                    key: "path".into(),
                    value: truncate_chars(&path, 140),
                });
            }
            if let (Some(s), Some(e)) = (
                args.get("StartLine").and_then(Value::as_i64),
                args.get("EndLine").and_then(Value::as_i64),
            ) {
                blocks.push(RenderBlock::KeyValue {
                    key: "lines".into(),
                    value: format!("{s}..{e}"),
                });
            }
            if blocks.is_empty() {
                for (k, val) in args.iter().take(5) {
                    if matches!(
                        k.as_str(),
                        "WaitMsBeforeAsync"
                            | "NotificationTimeoutSeconds"
                            | "appContext"
                            | "environmentId"
                            | "readOnlyHint"
                            | "mcpAppUi"
                            | "pluginId"
                    ) || val.is_null()
                    {
                        continue;
                    }
                    let vs = match val {
                        Value::String(s) => truncate_chars(&unwrap_json_string(s), 140),
                        other => truncate_chars(&other.to_string(), 140),
                    };
                    if !vs.is_empty() {
                        blocks.push(RenderBlock::KeyValue {
                            key: k.clone(),
                            value: vs,
                        });
                    }
                }
            }
            if !blocks.is_empty() {
                return blocks;
            }
        }
    } else if trimmed.starts_with('{') {
        // Fallback for DB-truncated JSON blobs (e.g. Codex js tool_call cut with ...[truncated])
        let mut blocks = Vec::new();
        if let Some(title) = extract_json_field_fallback(trimmed, "title")
            .or_else(|| extract_json_field_fallback(trimmed, "toolSummary"))
        {
            blocks.push(RenderBlock::MutedNote(title));
        }
        if let Some(code) = extract_json_field_fallback(trimmed, "code")
            .or_else(|| extract_json_field_fallback(trimmed, "CommandLine"))
            .or_else(|| extract_json_field_fallback(trimmed, "command"))
        {
            blocks.push(RenderBlock::CodeBox {
                label: Some(tool_name.unwrap_or("code").to_string()),
                text: clamp_raw_text(&code, code_cap, expanded),
            });
        }
        if let Some(q) = extract_json_field_fallback(trimmed, "query") {
            blocks.push(RenderBlock::KeyValue {
                key: "query".into(),
                value: truncate_chars(&q, val_cap),
            });
        }
        if !blocks.is_empty() {
            return blocks;
        }
    }
    vec![RenderBlock::CodeBox {
        label: tool_name.map(ToString::to_string),
        text: clamp_raw_text(trimmed, if expanded { 400 } else { 8 }, expanded),
    }]
}

fn try_parse_jsonl_tool_calls(trimmed: &str) -> Option<Vec<RenderBlock>> {
    let mut blocks = Vec::new();
    let mut matched = false;
    for line in trimmed.lines() {
        let l = line.trim();
        if let Ok(v) = serde_json::from_str::<Value>(l) {
            if let Some(name) = v.get("name").and_then(Value::as_str) {
                matched = true;
                let preview = v
                    .get("arguments")
                    .map(|a| {
                        if let Some(obj) = a.as_object() {
                            if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
                                return format!("$ {}", truncate_chars(cmd, 140));
                            }
                            if let Some(p) = obj.get("path").and_then(Value::as_str) {
                                return p.to_string();
                            }
                        }
                        truncate_chars(&a.to_string(), 140)
                    })
                    .unwrap_or_default();
                blocks.push(RenderBlock::KeyValue {
                    key: name.to_string(),
                    value: preview,
                });
            }
        }
    }
    if matched {
        Some(blocks)
    } else {
        None
    }
}

fn parse_tool_result_blocks(trimmed: &str, expanded: bool) -> Vec<RenderBlock> {
    let mut blocks = Vec::new();
    let mut body_lines = Vec::new();
    let mut exit_note: Option<String> = None;

    for line in trimmed.lines() {
        let l = line.trim();
        if l.starts_with("Created At:") || l.starts_with("Completed At:") {
            continue;
        }
        if l.starts_with("Command exited with code ") {
            exit_note = Some(l.to_string());
            continue;
        }
        if l == "Command output:" {
            continue;
        }
        body_lines.push(line);
    }

    if let Some(note) = exit_note {
        blocks.push(RenderBlock::MutedNote(note));
    }

    let joined = body_lines.join("\n").trim().to_string();
    if !joined.is_empty() {
        // Check if output looks like prose vs command/code output
        if joined.starts_with("The search for ") || joined.contains("\n## ") {
            blocks.extend(parse_markdown_blocks(
                &joined,
                if expanded { 80 } else { 10 },
                expanded,
            ));
        } else {
            blocks.push(RenderBlock::CodeBox {
                label: Some("output".into()),
                text: clamp_raw_text(&joined, if expanded { 400 } else { 9 }, expanded),
            });
        }
    } else if blocks.is_empty() {
        blocks.push(RenderBlock::MutedNote("(no output)".into()));
    }
    blocks
}

fn parse_markdown_blocks(input: &str, max_blocks: usize, expanded: bool) -> Vec<RenderBlock> {
    let mut blocks = Vec::new();
    let mut in_code = false;
    let mut code_lang: Option<String> = None;
    let mut code_buf: Vec<String> = Vec::new();
    let mut para_buf: Vec<String> = Vec::new();
    let para_cap = if expanded { 4000 } else { 480 };
    let bullet_cap = if expanded { 1200 } else { 260 };
    let code_lines_cap = if expanded { 240 } else { 8 };

    let flush_para = |buf: &mut Vec<String>, out: &mut Vec<RenderBlock>| {
        if !buf.is_empty() {
            let text = clean_inline_md(&buf.join(" "));
            if !text.is_empty() {
                out.push(RenderBlock::Paragraph(truncate_chars(&text, para_cap)));
            }
            buf.clear();
        }
    };

    for line in input.lines() {
        if blocks.len() >= max_blocks {
            blocks.push(RenderBlock::MutedNote(if expanded {
                "… (80-block display cap — press V for full JSONL)".into()
            } else {
                "… (click block to expand)".into()
            }));
            break;
        }
        let trimmed = line.trim();
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if in_code {
                in_code = false;
                let code_txt = clamp_raw_text(&code_buf.join("\n"), code_lines_cap, expanded);
                if !code_txt.is_empty() {
                    blocks.push(RenderBlock::CodeBox {
                        label: code_lang.take().filter(|s| !s.is_empty()),
                        text: code_txt,
                    });
                }
                code_buf.clear();
            } else {
                flush_para(&mut para_buf, &mut blocks);
                in_code = true;
                code_lang = Some(fence_rest.trim().to_string());
                code_buf.clear();
            }
            continue;
        }

        if in_code {
            code_buf.push(line.to_string());
            continue;
        }

        if trimmed.is_empty() || trimmed == "---" {
            flush_para(&mut para_buf, &mut blocks);
            continue;
        }

        if trimmed.starts_with('#') {
            flush_para(&mut para_buf, &mut blocks);
            let h = clean_inline_md(trimmed.trim_start_matches('#').trim());
            if !h.is_empty() {
                blocks.push(RenderBlock::Heading(truncate_chars(&h, 140)));
            }
            continue;
        }

        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("• "))
        {
            flush_para(&mut para_buf, &mut blocks);
            let b = clean_inline_md(rest.trim());
            if !b.is_empty() {
                blocks.push(RenderBlock::Bullet(truncate_chars(&b, bullet_cap)));
            }
            continue;
        }

        para_buf.push(trimmed.to_string());
    }

    if in_code && !code_buf.is_empty() && blocks.len() < max_blocks {
        blocks.push(RenderBlock::CodeBox {
            label: code_lang.filter(|s| !s.is_empty()),
            text: clamp_raw_text(&code_buf.join("\n"), code_lines_cap, expanded),
        });
    }
    flush_para(&mut para_buf, &mut blocks);

    if blocks.is_empty() {
        blocks.push(RenderBlock::Paragraph(truncate_chars(input.trim(), para_cap)));
    }
    blocks
}

fn clean_inline_md(s: &str) -> String {
    s.replace("**", "").replace("__", "").trim().to_string()
}

fn clamp_raw_text(text: &str, max_lines: usize, expanded: bool) -> String {
    let line_char_cap = if expanded { 600 } else { 220 };
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() <= max_lines {
        return lines
            .into_iter()
            .map(|l| truncate_chars(l, line_char_cap))
            .collect::<Vec<_>>()
            .join("\n");
    }
    let mut out: Vec<String> = lines
        .into_iter()
        .take(max_lines)
        .map(|l| truncate_chars(l, line_char_cap))
        .collect();
    out.push(format!(
        "… (+{} lines)",
        text.lines().count().saturating_sub(max_lines)
    ));
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_user_request_xml_in_formatted_mode_and_preserves_in_raw_mode() {
        let ev = EventItem {
            seq: 1,
            event_type: "user".into(),
            tool_name: None,
            file_path: None,
            content_text: Some(
                "<USER_REQUEST>\nBuild kiroku desktop\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\n2026\n</ADDITIONAL_METADATA>"
                    .into(),
            ),
            created_at: 0,
        };
        let fmt = parse_event(&ev, false, false);
        assert_eq!(
            fmt.blocks,
            vec![RenderBlock::Paragraph("Build kiroku desktop".into())]
        );

        let raw = parse_event(&ev, true, false);
        match &raw.blocks[0] {
            RenderBlock::CodeBox { label, text } => {
                assert_eq!(label.as_deref(), Some("JSONL"));
                assert!(text.contains("<USER_REQUEST>"));
            }
            other => panic!("expected CodeBox in raw mode, got {other:?}"),
        }
    }

    #[test]
    fn collapses_empty_codex_reasoning_stub() {
        let ev = EventItem {
            seq: 2,
            event_type: "thinking".into(),
            tool_name: None,
            file_path: None,
            content_text: Some(
                r#"{"content":[],"id":"rs_123","summary":[],"type":"reasoning"}"#.into(),
            ),
            created_at: 0,
        };
        let fmt = parse_event(&ev, false, false);
        assert!(matches!(fmt.blocks[0], RenderBlock::MutedNote(_)));
    }

    #[test]
    fn parses_run_command_tool_call_into_structured_blocks() {
        let ev = EventItem {
            seq: 3,
            event_type: "tool_call".into(),
            tool_name: Some("run_command".into()),
            file_path: None,
            content_text: Some(
                r#"{"CommandLine":"ls -la /home/user","WaitMsBeforeAsync":5000,"toolSummary":"List home dir"}"#
                    .into(),
            ),
            created_at: 0,
        };
        let fmt = parse_event(&ev, false, false);
        assert_eq!(fmt.blocks.len(), 2);
        assert_eq!(fmt.blocks[0], RenderBlock::MutedNote("List home dir".into()));
        assert_eq!(
            fmt.blocks[1],
            RenderBlock::CodeBox {
                label: Some("cmd".into()),
                text: "ls -la /home/user".into()
            }
        );
    }

    #[test]
    fn expanded_tool_result_shows_full_output_without_nine_line_cutoff() {
        let big = (1..=120)
            .map(|i| format!("line-{i}: payload"))
            .collect::<Vec<_>>()
            .join("\n");
        let ev = EventItem {
            seq: 10,
            event_type: "tool_result".into(),
            tool_name: None,
            file_path: None,
            content_text: Some(big),
            created_at: 0,
        };
        let collapsed = parse_event(&ev, false, false);
        match &collapsed.blocks[0] {
            RenderBlock::CodeBox { text, .. } => assert!(text.contains("(+111 lines)")),
            other => panic!("expected CodeBox, got {other:?}"),
        }
        let expanded = parse_event(&ev, false, true);
        match &expanded.blocks[0] {
            RenderBlock::CodeBox { text, .. } => {
                assert!(!text.contains("(+"));
                assert!(text.contains("line-120: payload"));
            }
            other => panic!("expected CodeBox, got {other:?}"),
        }
    }
}
