//! The switch in place, through Claude Code's hooks module (`hooks/inproc.ts`).
//!
//! Claude Code raises `session.compact` before it compacts. The module answers with a twin, and
//! Claude Code installs it in the running process: same session id, same transcript file, nothing
//! restarted. This file turns a twin into the rows that answer takes (`SessionMessage`: role, text,
//! tool uses, tool results, and for a row the engine already holds, its `handle`).
//!
//! Measured on Claude Code 2.1.341 (docs/INPROC.md has the runs):
//!   - a row's `handle` is the transcript record's uuid, so a twin record that is a verbatim copy
//!     of its source maps to a handle with no lookup;
//!   - a row kept by handle is written again after the compact boundary with every field it had;
//!   - a tool_result row kept by handle keeps its old parent, so `--resume` walks back into the
//!     history from before the compaction. An assistant row kept by handle shares its message id
//!     with the copy before the boundary, and `--resume` then loads its content twice. So only
//!     user rows without tool results go by handle; every other row is built from its text.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use crate::{
    calibrate_lineage, content, continue_file, continue_opts_from, lineage_remove, load_jsonl,
    parse_opts, rec_type, rec_uuid, select_active, tool_result_text, truthy, DEFAULT_THRESHOLD,
};

/// What the twin became on its way to the engine.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct InprocStats {
    /// Rows the engine keeps as it has them.
    pub by_handle: usize,
    /// Rows built from text and tool blocks (summaries, masked results, the verbatim tail's agent work).
    pub built: usize,
    /// Twin records with nothing a built row can carry (thinking alone, an empty row).
    pub dropped_empty: usize,
    /// Twin records that are not messages (attachments, system rows): the engine re-creates its own.
    pub skipped_non_message: usize,
    /// Image and document blocks on built rows; a built row is text only.
    pub lost_media_blocks: usize,
    /// Thinking blocks on built rows.
    pub lost_thinking_blocks: usize,
}

fn blocks_of(r: &Value) -> Vec<Value> {
    match content(r) {
        Some(Value::String(s)) => vec![json!({"type": "text", "text": s})],
        Some(Value::Array(a)) => a.clone(),
        _ => Vec::new(),
    }
}

fn block_type(b: &Value) -> &str {
    b.get("type").and_then(|v| v.as_str()).unwrap_or("")
}

const BRIEF_HEAD: &str = "This transcript was compacted by segment_recompact";

/// The text without an earlier compaction's orientation brief. A twin's brief record carries
/// `recompactPreamble`, but once the engine holds it, it is a plain assistant row (joined to the
/// reply before it), and the next compaction would carry it beside its own new brief.
fn without_old_brief(text: &str) -> &str {
    if text.starts_with(BRIEF_HEAD) {
        return "";
    }
    match text.find(&format!("\n\n{BRIEF_HEAD}")) {
        Some(i) => &text[..i],
        None => text,
    }
}

/// Turn a twin's records into the rows a `session.compact` hook hands back.
///
/// `source` is the live transcript's active path, `twin` the assembled twin, `handles` the handles
/// the engine gave the hook (None: trust every source uuid). Consecutive built assistant records
/// become one row, as do consecutive tool-result records, so parallel tool calls stay one
/// assistant message followed by one message of results.
pub fn twin_messages(
    source: &[Value],
    twin: &[Value],
    handles: Option<&HashSet<String>>,
) -> (Vec<Value>, InprocStats) {
    let src: HashMap<&str, &Value> = source
        .iter()
        .filter_map(|r| rec_uuid(r).map(|u| (u, r)))
        .collect();
    let mut stats = InprocStats::default();
    let mut out: Vec<Value> = Vec::new();
    // What the last pushed row is, so the next record can join it: "a" a built assistant row,
    // "r" a built row of tool results alone.
    let mut last_kind = "";
    for r in twin {
        let kind = rec_type(r);
        if kind != "user" && kind != "assistant" {
            if rec_uuid(r).is_some() {
                stats.skipped_non_message += 1;
            }
            continue;
        }
        if truthy(r, "isSidechain") {
            continue;
        }
        let Some(uuid) = rec_uuid(r) else { continue };
        let blocks = blocks_of(r);
        let has_result = blocks.iter().any(|b| block_type(b) == "tool_result");
        let verbatim = src.get(uuid).is_some_and(|s| content(s) == content(r));
        let known = handles.is_none_or(|h| h.contains(uuid));
        if kind == "user" && !has_result && verbatim && known {
            out.push(json!({"role": "user", "text": "", "toolUses": [], "handle": uuid}));
            stats.by_handle += 1;
            last_kind = "";
            continue;
        }
        let mut text: Vec<String> = Vec::new();
        let mut uses: Vec<Value> = Vec::new();
        let mut results: Vec<Value> = Vec::new();
        let old_brief = kind == "assistant" && !truthy(r, "recompactPreamble");
        for b in &blocks {
            match block_type(b) {
                "text" => {
                    let t = b.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let t = if old_brief { without_old_brief(t).trim_end() } else { t };
                    if !t.is_empty() {
                        text.push(t.to_string());
                    }
                }
                "tool_use" => uses.push(json!({
                    "tool_use_id": b.get("id").cloned().unwrap_or(Value::Null),
                    "tool": b.get("name").cloned().unwrap_or(Value::Null),
                    "input": b.get("input").cloned().unwrap_or_else(|| json!({})),
                })),
                "tool_result" => {
                    if let Some(Value::Array(inner)) = b.get("content") {
                        stats.lost_media_blocks +=
                            inner.iter().filter(|x| matches!(block_type(x), "image" | "document")).count();
                    }
                    results.push(json!({
                        "tool_use_id": b.get("tool_use_id").cloned().unwrap_or(Value::Null),
                        "text": tool_result_text(b),
                        "isError": b.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false),
                    }));
                }
                "thinking" | "redacted_thinking" => stats.lost_thinking_blocks += 1,
                "image" | "document" => stats.lost_media_blocks += 1,
                _ => {}
            }
        }
        if text.is_empty() && uses.is_empty() && results.is_empty() {
            stats.dropped_empty += 1;
            continue;
        }
        let text = text.join("\n");
        if kind == "assistant" {
            if last_kind == "a" {
                let prev = out.last_mut().expect("a built assistant row");
                let joined = [prev["text"].as_str().unwrap_or(""), text.as_str()]
                    .iter()
                    .filter(|t| !t.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join("\n\n");
                prev["text"] = Value::String(joined);
                prev["toolUses"].as_array_mut().expect("toolUses").extend(uses);
            } else {
                out.push(json!({"role": "assistant", "text": text, "toolUses": uses}));
                last_kind = "a";
            }
        } else if text.is_empty() && last_kind == "r" {
            let prev = out.last_mut().expect("a built results row");
            prev["toolResults"].as_array_mut().expect("toolResults").extend(results);
        } else {
            let only_results = text.is_empty();
            let mut row = json!({"role": "user", "text": text, "toolUses": []});
            if !results.is_empty() {
                row["toolResults"] = Value::Array(results);
            }
            out.push(row);
            last_kind = if only_results { "r" } else { "" };
        }
        stats.built += 1;
    }
    (out, stats)
}

/// The engine compacts inside a turn too (`auto`), between a tool's result and the request that
/// shows it to the model. The results in the last row are ones the model has not read yet, so
/// they go back whole, whatever the twin made of them.
pub fn restore_unseen_results(source: &[Value], messages: &mut [Value]) {
    let Some(last) = messages.last_mut() else { return };
    let Some(results) = last.get_mut("toolResults").and_then(|v| v.as_array_mut()) else { return };
    let mut original: HashMap<String, String> = HashMap::new();
    for r in source {
        for b in blocks_of(r).iter().filter(|b| block_type(b) == "tool_result") {
            if let Some(id) = b.get("tool_use_id").and_then(|v| v.as_str()) {
                original.insert(id.to_string(), tool_result_text(b));
            }
        }
    }
    for res in results.iter_mut() {
        let id = res.get("tool_use_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if let Some(text) = original.get(&id) {
            res["text"] = Value::String(text.clone());
        }
    }
}

/// Check the answer before the engine does: every tool use has its result in the next row, every
/// result answers a use in the row before, and the engine's own user turns are all still there,
/// in order.
pub fn check_messages(messages: &[Value], user_handles_in_order: &[String]) -> Result<(), String> {
    for (i, m) in messages.iter().enumerate() {
        let uses: Vec<&str> = m["toolUses"]
            .as_array()
            .map(|a| a.iter().filter_map(|u| u["tool_use_id"].as_str()).collect())
            .unwrap_or_default();
        if !uses.is_empty() {
            let next: HashSet<&str> = messages
                .get(i + 1)
                .and_then(|n| n["toolResults"].as_array())
                .map(|a| a.iter().filter_map(|u| u["tool_use_id"].as_str()).collect())
                .unwrap_or_default();
            if let Some(missing) = uses.iter().find(|u| !next.contains(*u)) {
                return Err(format!("tool use {missing} in row {i} has no result in row {}", i + 1));
            }
        }
        if let Some(results) = m["toolResults"].as_array() {
            let prev: HashSet<&str> = i
                .checked_sub(1)
                .and_then(|p| messages[p]["toolUses"].as_array())
                .map(|a| a.iter().filter_map(|u| u["tool_use_id"].as_str()).collect())
                .unwrap_or_default();
            if let Some(orphan) = results.iter().filter_map(|r| r["tool_use_id"].as_str()).find(|r| !prev.contains(r)) {
                return Err(format!("tool result {orphan} in row {i} answers no tool use in the row before"));
            }
        }
    }
    let kept: Vec<&str> = messages.iter().filter_map(|m| m["handle"].as_str()).collect();
    let mut it = kept.iter();
    for h in user_handles_in_order {
        if !it.any(|k| k == h) {
            return Err(format!("user turn {h} is missing or out of order"));
        }
    }
    Ok(())
}

/// Serialized JSON with every non-ASCII character escaped. The hooks module reads the file in
/// byte ranges (one read answers 4 MiB at most), and a range must not cut a character.
pub fn ascii_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut units = [0u16; 2];
    for c in s.chars() {
        if c.is_ascii() {
            out.push(c);
        } else {
            for u in c.encode_utf16(&mut units) {
                out.push_str(&format!("\\u{u:04x}"));
            }
        }
    }
    out
}

fn fail(out: Option<&Path>, reason: &str) -> i32 {
    let body = json!({"skip": reason}).to_string();
    match out {
        Some(p) => {
            let _ = fs::write(p, body);
        }
        None => println!("{body}"),
    }
    eprintln!("inproc-twin: {reason}");
    0
}

/// `recompact inproc-twin <session.jsonl | sessionId> [--handles <file>] [--out <file>]
/// [--summarize-with M] [--target T] [--keep K] [--tail-budget T]`
///
/// Builds the twin of the live transcript the way `continue` does, and prints
/// `{"messages": [...], "twin": id, "twinPath": path, "stats": {...}}` for the hooks module, or
/// `{"skip": reason}` when there is nothing to hand over. `--handles` names a JSON file with the
/// rows the engine gave the hook (`[{role, handle, hasToolResults}]`); a transcript that does
/// not hold them all yet is behind the engine, and the answer is a skip.
pub fn cmd_inproc_twin(args: &[String]) -> i32 {
    let (pos, mut opts) = parse_opts(args);
    let Some(arg) = pos.first() else {
        eprintln!("usage: recompact inproc-twin <session.jsonl | sessionId> [--handles <file>] [--out <file>]");
        return 2;
    };
    let out_path = opts.get("out").and_then(|v| v.as_str()).map(PathBuf::from);
    let out = out_path.as_deref();
    let given = PathBuf::from(arg);
    if !given.exists() {
        return fail(out, &format!("no transcript at {arg}"));
    }
    let dir = given.parent().unwrap_or(Path::new(".")).to_path_buf();
    let id = given.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();

    let engine_rows: Option<Vec<Value>> = opts
        .get("handles")
        .and_then(|v| v.as_str())
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok());
    let handles: Option<HashSet<String>> = engine_rows.as_ref().map(|rows| {
        rows.iter().filter_map(|r| r["handle"].as_str().map(String::from)).collect()
    });
    let user_handles: Vec<String> = engine_rows
        .as_ref()
        .map(|rows| {
            rows.iter()
                .filter(|r| r["role"] == "user" && r["hasToolResults"] != true)
                .filter_map(|r| r["handle"].as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();

    // Claude Code writes the transcript a moment after it holds a row (a `/compact` typed right
    // after a turn ends finds the last rows unwritten), so wait for the file to catch up.
    let wait_ms: u64 = opts
        .get("wait-ms")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse().ok())
        .unwrap_or(5000);
    let started = std::time::Instant::now();
    let source = loop {
        let (source, _) = select_active(load_jsonl(&given));
        let Some(h) = &handles else { break source };
        let have: HashSet<&str> = source.iter().filter_map(rec_uuid).collect();
        let mut missing: Vec<&str> = h.iter().filter(|x| !have.contains(x.as_str())).map(String::as_str).collect();
        if missing.is_empty() {
            break source;
        }
        if started.elapsed().as_millis() as u64 >= wait_ms {
            missing.sort();
            return fail(
                out,
                &format!(
                    "the transcript file is behind the engine by {} row(s) ({})",
                    missing.len(),
                    missing.iter().take(3).map(|m| &m[..8.min(m.len())]).collect::<Vec<_>>().join(", ")
                ),
            );
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    };

    // The engine asked for a compaction now: its trigger is the threshold. Without a target the
    // twin aims at half the conversation (the system prompt and tools stay), capped at
    // recompact's own threshold, so a `/compact` below that threshold still makes it smaller.
    // The engine also compacts in the middle of a long turn (`auto`), where keeping the last
    // turn whole would keep nearly everything, so the verbatim tail gets a quarter.
    opts.insert("force".into(), Value::Bool(true));
    let live: Vec<Value> = source.iter().filter(|r| !truthy(r, "recompactPreamble")).cloned().collect();
    let calib = calibrate_lineage(&live);
    let now = calib.current_tokens(&live);
    let conversation = now.saturating_sub(calib.overhead);
    if !opts.contains_key("target") {
        let target = (calib.overhead + conversation / 2).min(DEFAULT_THRESHOLD).max(1);
        opts.insert("target".into(), Value::String(target.to_string()));
    }
    if !opts.contains_key("tail-budget") {
        opts.insert("tail-budget".into(), Value::String((conversation / 4).max(2000).to_string()));
    }
    let o = continue_opts_from(&opts);
    let (twin_id, rc) = continue_file(&dir, &id, &o);
    if rc != 0 || twin_id == id {
        return fail(out, "recompact made no smaller twin of this session");
    }
    // The session keeps its id and its file, so the twin is a record of this compaction (recall
    // reads its provenance), not the session's successor.
    lineage_remove(&dir, &twin_id);
    let twin_path = dir.join(format!("{twin_id}.jsonl"));
    let twin: Vec<Value> = load_jsonl(&twin_path)
        .into_iter()
        .filter(|r| rec_uuid(r).is_some())
        .collect();
    let (mut messages, stats) = twin_messages(&source, &twin, handles.as_ref());
    restore_unseen_results(&source, &mut messages);
    // A user turn whose images the twin elided is built, not kept: only the turns the twin left
    // whole are owed by handle.
    let whole: HashSet<&str> = messages.iter().filter_map(|m| m["handle"].as_str()).collect();
    let owed: Vec<String> = user_handles.into_iter().filter(|h| whole.contains(h.as_str())).collect();
    if let Err(e) = check_messages(&messages, &owed) {
        let _ = fs::remove_file(&twin_path);
        return fail(out, &format!("the twin does not map to engine rows: {e}"));
    }
    let body = json!({
        "messages": messages,
        "twin": twin_id,
        "twinPath": twin_path,
        "stats": {
            "byHandle": stats.by_handle,
            "built": stats.built,
            "droppedEmpty": stats.dropped_empty,
            "skippedNonMessage": stats.skipped_non_message,
            "lostMediaBlocks": stats.lost_media_blocks,
            "lostThinkingBlocks": stats.lost_thinking_blocks,
        }
    })
    .to_string();
    let body = ascii_json(&body);
    match out {
        Some(p) => {
            if let Err(e) = fs::write(p, body) {
                eprintln!("inproc-twin: cannot write {}: {e}", p.display());
                return 1;
            }
        }
        None => println!("{body}"),
    }
    0
}
