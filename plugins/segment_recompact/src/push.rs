//! Push recall: deliver what compaction removed at the moment it is named.
//!
//! A resumed twin rarely pulls from recall. In 182 real resumed twins, an exact id the twin no
//! longer showed came back through recall 2 times of 123, and by running a tool again 51 times.
//! So the lookup moves to the harness: each twin is written with an index of the identifiers its
//! source held and it no longer shows, and two hooks read that index. When the human's message
//! (UserPromptSubmit) or a tool call's input (PreToolUse) names an indexed identifier, the hook adds
//! the verbatim excerpt around it and the recall id of the removed record.
//!
//! The index is a sidecar next to the twin (`.recompact-push-<twin id>.json`). It holds:
//! - `ids`: identifier -> class, weight, mention count, and up to two hits (the first and the
//!   latest removed record that names it), each with its recall id, kind, time and an excerpt;
//! - `alias`: other spellings of a path (its last two components, its file name) -> identifier;
//! - `errs`: error lines of removed error results;
//! - `calls`: tool calls whose result was removed, by a key of the tool and its input;
//! - `files`: files the removed records read or changed, with counts and the latest record.
//!
//! Nothing here blocks a tool call, and nothing is delivered twice in one session.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::anchor::{identifiers, tokens, voiced};
use crate::{
    content, is_genuine_user, is_human_queued, rec_type, rec_uuid, relative_to, truthy,
    MASK_ERROR_BUDGET, MASK_RESULT_MIN,
};

/// Opens every pushed context, so a later compaction knows its own copies.
pub const PUSH_MARKER: &str = "[recompact push]";
/// Most characters one hook call adds to the context.
pub const PUSH_EVENT_CHARS: usize = 1500;
/// Most identifiers one index holds.
pub const PUSH_MAX_IDS: usize = 5000;
const PUSH_MAX_CALLS: usize = 2500;
const PUSH_MAX_ERRS: usize = 300;
const PUSH_MAX_ITEMS: usize = 6;
const SNIPPET_CHARS: usize = 220;
/// How much of the transcript written since the twin was built the hook reads.
const TAIL_MAX_BYTES: u64 = 16 * 1024 * 1024;
const INDEX_VERSION: u64 = 1;

// ------------------------------------------------------------------------------ identifier shapes

fn is_uuid(t: &str) -> bool {
    let b = t.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

fn is_sha(t: &str) -> bool {
    (7..=40).contains(&t.len())
        && t.chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        && t.chars().any(|c| c.is_ascii_digit())
        && t.chars().any(|c| c.is_ascii_alphabetic())
}

fn is_ref(t: &str) -> bool {
    (4..=8).contains(&t.len()) && t.starts_with('#') && t[1..].chars().all(|c| c.is_ascii_digit())
}

/// A long number that is not a round one (round numbers are sizes and timeouts).
fn is_long_number(t: &str) -> bool {
    (6..=20).contains(&t.len()) && t.chars().all(|c| c.is_ascii_digit()) && !t.ends_with("000")
}

/// A machine-made name: letters and digits mixed (`toolu_01Rjv9FNf`, `agent-a98286db3afc7437d`,
/// `crosspost-worker-00011-ch4`).
fn is_idlike(t: &str) -> bool {
    (8..=64).contains(&t.len())
        && t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        && t.chars().filter(|c| c.is_ascii_digit()).count() >= 3
        && t.chars().filter(|c| c.is_ascii_alphabetic()).count() >= 2
}

/// An error code: capital letters, then digits (`E0308`, `TS2345`, `PGRST116`).
fn is_code(t: &str) -> bool {
    let letters = t.chars().take_while(|c| c.is_ascii_uppercase()).count();
    (5..=12).contains(&t.len())
        && (1..=8).contains(&letters)
        && t.len() - letters >= 3
        && t[letters..].chars().all(|c| c.is_ascii_digit())
}

fn is_figure(t: &str) -> bool {
    let digits = t.chars().filter(|c| c.is_ascii_digit()).count();
    digits >= 2
        && (t.starts_with('$') || t.ends_with('%') || t.contains(','))
        && t.chars().all(|c| c.is_ascii_digit() || matches!(c, '$' | '%' | ',' | '.'))
}

/// What kind of identifier this is, from its shape.
pub fn class_of(id: &str) -> &'static str {
    if id.starts_with("http://") || id.starts_with("https://") {
        "url"
    } else if is_ref(id) {
        "ref"
    } else if is_uuid(id) {
        "uuid"
    } else if is_sha(id) {
        "sha"
    } else if is_figure(id) {
        "figure"
    } else if is_code(id) {
        "code"
    } else if id.contains(' ') {
        "span"
    } else if is_long_number(id) || is_idlike(id) {
        "id"
    } else if id.contains('/') {
        "path"
    } else {
        "name"
    }
}

/// Exact values: the classes a resumed session cannot guess and must look up.
pub fn is_specific(class: &str) -> bool {
    matches!(class, "ref" | "uuid" | "sha" | "figure" | "code" | "id")
}

fn class_weight(class: &str) -> u32 {
    match class {
        "ref" | "uuid" | "sha" | "figure" | "code" | "id" => 3,
        "url" | "path" => 2,
        _ => 1,
    }
}

/// Amounts and measured figures: `$41.65`, `95.2%`, `7,829`.
fn figures(text: &str, out: &mut Vec<String>) {
    let b = text.as_bytes();
    let glue = |c: u8| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'/' | b':' | b'#' | b'.');
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let dollar = b[i] == b'$' && i + 1 < b.len() && b[i + 1].is_ascii_digit();
        if dollar {
            i += 1;
        } else if !(b[i].is_ascii_digit() && (i == 0 || !glue(b[i - 1]))) {
            i += 1;
            continue;
        }
        let (mut j, mut commas, mut dot) = (i, 0usize, false);
        while j < b.len() {
            if b[j].is_ascii_digit() {
                j += 1;
            } else if b[j] == b','
                && j + 3 < b.len()
                && b[j + 1..j + 4].iter().all(u8::is_ascii_digit)
                && !(j + 4 < b.len() && b[j + 4].is_ascii_digit())
            {
                commas += 1;
                j += 4;
            } else if b[j] == b'.' && !dot && j + 1 < b.len() && b[j + 1].is_ascii_digit() {
                dot = true;
                j += 1;
            } else {
                break;
            }
        }
        let mut end = j;
        let pct = end < b.len() && b[end] == b'%';
        if pct {
            end += 1;
        }
        let glued = end < b.len()
            && (b[end].is_ascii_alphanumeric()
                || matches!(b[end], b'_' | b'-' | b'/' | b':')
                || (b[end] == b'.' && end + 1 < b.len() && b[end + 1].is_ascii_digit()));
        let digits = b[start..end].iter().filter(|c| c.is_ascii_digit()).count();
        if !glued && ((dollar && digits >= 2) || (pct && dot) || (commas >= 1 && digits >= 4)) {
            out.push(text[start..end].to_string());
        }
        i = end.max(start + 1);
    }
}

/// Identifiers the base extractor does not take: uuids, machine-made names, long numbers, error
/// codes and figures.
fn extra_identifiers(text: &str, out: &mut Vec<String>) {
    for t in tokens(text) {
        if is_uuid(t) || is_idlike(t) || is_long_number(t) || is_code(t) {
            out.push(t.to_string());
        }
    }
    figures(text, out);
}

/// Every identifier in a text: the base extractor's, the extra shapes, and plain-text mentions
/// of words in `vocab`.
fn all_identifiers(text: &str, vocab: Option<&HashSet<String>>, out: &mut Vec<String>) {
    identifiers(text, out);
    extra_identifiers(text, out);
    if let Some(vocab) = vocab {
        for t in tokens(text) {
            if vocab.contains(t) {
                out.push(t.to_string());
            }
        }
    }
}

fn tail2(path: &str) -> Option<&str> {
    let trimmed = path.trim_end_matches('/');
    let last = trimmed.rfind('/')?;
    let prev = trimmed[..last].rfind('/')?;
    let t = &trimmed[prev + 1..];
    (t.len() >= 6 && t.len() < trimmed.len()).then_some(t)
}

fn basename(path: &str) -> Option<&str> {
    let b = path.trim_end_matches('/').rsplit('/').next()?;
    (b.len() >= 6 && b.len() < path.len() && b.contains('.')).then_some(b)
}

fn alnum_runs(s: &str) -> impl Iterator<Item = &str> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|r| !r.is_empty())
}

// --------------------------------------------------------------------------- what a twin shows

/// The model-visible text of a record set, prepared for "does it still show this?" checks.
pub struct Visible {
    text: String,
    tokens: HashSet<String>,
    runs: HashSet<String>,
}

/// A marker's list of the names its result held (`; names a, b, c; rehydrate …`) shows that a
/// name exists, not what the result said about it. For "does the twin show this?" the list does
/// not count: the excerpt is what a push adds.
fn without_marker_names(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("[recompact: elided ") {
        let marker = &rest[at..];
        let names = marker.find("; names ");
        let end = marker.find("; rehydrate ");
        match (names, end) {
            (Some(n), Some(e)) if n < e && !marker[..n].contains('\n') => {
                out.push_str(&rest[..at + n]);
                rest = &rest[at + e..];
            }
            _ => {
                out.push_str(&rest[..at + 1]);
                rest = &rest[at + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

impl Visible {
    pub fn of(records: &[Value]) -> Visible {
        let mut text = String::new();
        for r in records {
            for (_, t) in voiced(r) {
                text.push_str(&without_marker_names(&t));
                text.push('\n');
            }
        }
        let mut toks: HashSet<String> = tokens(&text).map(str::to_string).collect();
        let mut ids = Vec::new();
        identifiers(&text, &mut ids);
        toks.extend(ids);
        let runs = alnum_runs(&text).map(str::to_string).collect();
        Visible { text, tokens: toks, runs }
    }

    /// Exact substring, after a cheap necessary condition: every run of letters and digits in
    /// `s` occurs in the text as a run.
    fn contains(&self, s: &str) -> bool {
        alnum_runs(s).all(|r| self.runs.contains(r)) && self.text.contains(s)
    }

    /// Does the text show this identifier? A path counts when any of its usual spellings is
    /// shown (absolute, relative to the session's root, or its last two components), and a
    /// commit hash when its first seven characters are.
    pub fn shows(&self, id: &str, root: Option<&str>) -> bool {
        if self.tokens.contains(id) || self.contains(id) {
            return true;
        }
        match class_of(id) {
            "path" => {
                let rel = relative_to(id, root);
                (rel != id && rel.len() >= 6 && self.contains(&rel))
                    || tail2(id).is_some_and(|t| self.contains(t))
            }
            "sha" => id.len() > 7 && self.contains(&id[..7]),
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------- building an index

#[derive(Clone, Copy)]
struct Occ {
    rec: usize,
    block: usize,
}

struct Agg {
    weight: u32,
    count: u32,
    first: Occ,
    last: Occ,
}

fn short(uuid: &str) -> &str {
    uuid.get(..8).unwrap_or(uuid)
}

fn ts16(r: &Value) -> String {
    r.get("timestamp")
        .and_then(|v| v.as_str())
        .map(|t| t.get(..16).unwrap_or(t).replace('T', " "))
        .unwrap_or_default()
}

fn floor_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_boundary(s: &str, mut i: usize) -> usize {
    i = i.min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

/// The text around the first mention of `id`, verbatim but for collapsed whitespace. It starts
/// at the line's start when that is near, so a figure keeps its label.
fn excerpt(text: &str, id: &str, width: usize) -> String {
    let at = text.find(id).unwrap_or(0);
    let line_start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let lead = width / 3;
    let start = if at - line_start <= lead { line_start } else { floor_boundary(text, at - lead) };
    let end = ceil_boundary(text, (start + width + width / 2).max(at + id.len()));
    let body: String = text[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = body.chars().take(width.max(id.chars().count() + 8)).collect();
    let more = end < text.len() || cut.len() < body.len();
    format!("{}{}{}", if start > 0 { "…" } else { "" }, cut, if more { "…" } else { "" })
}

fn fnv64(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// A tool call as a key: the tool and what it asked for. Two calls with one key asked for the
/// same thing. None for calls that are not lookups (edits, messages, delegation, recall itself).
pub fn call_key(name: &str, input: &Value) -> Option<String> {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("");
    let key = match name {
        "Read" => {
            if s("file_path").is_empty() {
                return None;
            }
            let part = |k: &str| input.get(k).filter(|v| !v.is_null()).map(|v| v.to_string()).unwrap_or_default();
            format!("Read\t{}\t{}\t{}\t{}", s("file_path"), part("offset"), part("limit"), part("pages"))
        }
        "Bash" => {
            let c = s("command").trim();
            if c.is_empty() {
                return None;
            }
            format!("Bash\t{c}")
        }
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" | "TodoWrite" | "Agent" | "Task" | "Workflow"
        | "SendMessage" | "Skill" | "AskUserQuestion" | "ExitPlanMode" | "EnterWorktree" | "ExitWorktree"
        | "CronCreate" | "CronDelete" | "TaskStop" | "Monitor" | "Artifact" => return None,
        n if n.ends_with("recall") || n.starts_with("Task") => return None,
        _ => {
            let mut i = input.clone();
            if let Some(o) = i.as_object_mut() {
                o.remove("description");
            }
            format!("{name}\t{i}")
        }
    };
    Some(if key.len() > 240 {
        format!("{}\t#{:016x}", &key[..floor_boundary(&key, 120)], fnv64(&key))
    } else {
        key
    })
}

fn result_text(block: &Value) -> String {
    match block.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn blocks(r: &Value) -> impl Iterator<Item = &Value> {
    content(r).and_then(|c| c.as_array()).into_iter().flatten()
}

fn block_type(b: &Value) -> &str {
    b.get("type").and_then(|v| v.as_str()).unwrap_or("")
}

/// The line of an error result that says what failed.
fn error_line(text: &str) -> Option<&str> {
    const SIGNS: &[&str] = &["rror", "ERROR", "FAIL", "panic", "xception", "denied", "not found", "fatal"];
    let lines = || text.lines().map(str::trim).filter(|l| l.chars().count() >= 20);
    lines().find(|l| SIGNS.iter().any(|s| l.contains(s))).or_else(|| lines().next())
}

/// What an index is built from.
pub struct PushSource<'a> {
    /// The records the twin was built from (the source's active path, without its old preamble).
    pub source: &'a [Value],
    /// The twin's records.
    pub twin: &'a [Value],
    /// Words that count as identifiers in plain text (`Mentions::vocab` of the source).
    pub vocab: &'a HashSet<String>,
    /// Background identifiers never worth carrying (`anchor_skip_set`).
    pub skip: &'a HashSet<String>,
    /// The directory the session's paths share.
    pub root: Option<&'a str>,
    /// The source's own index, when the source is a twin: what it had already lost.
    pub parent: Option<&'a Value>,
}

/// Build the push index of a twin: everything the source held that the twin no longer shows.
pub fn build_push_index(p: &PushSource) -> Value {
    let visible = Visible::of(p.twin);
    // How each source record fared: absent from the twin, or present in a reduced copy.
    let in_twin: HashMap<&str, bool> = p
        .twin
        .iter()
        .filter_map(|r| rec_uuid(r).map(|u| (u, truthy(r, "recompactMasked"))))
        .collect();
    let removed = |r: &Value| -> Option<bool> {
        let u = rec_uuid(r)?;
        match in_twin.get(u) {
            None => Some(true),
            Some(true) => Some(false),
            Some(false) => None,
        }
    };

    // Pass 1: who names what, among the records the twin does not show whole.
    let mut aggs: HashMap<String, Agg> = HashMap::new();
    let mut ids: Vec<String> = Vec::new();
    let mut elided = 0usize;
    for (i, r) in p.source.iter().enumerate() {
        if removed(r).is_none() || truthy(r, "recompactPreamble") {
            continue;
        }
        elided += 1;
        for (block, (weight, text)) in voiced(r).into_iter().enumerate() {
            ids.clear();
            all_identifiers(&text, Some(p.vocab), &mut ids);
            ids.sort();
            ids.dedup();
            for id in ids.drain(..) {
                if id.len() < 4 || id.len() > 200 {
                    continue;
                }
                let occ = Occ { rec: i, block };
                let a = aggs.entry(id).or_insert(Agg { weight: 0, count: 0, first: occ, last: occ });
                a.weight += weight as u32;
                a.count += 1;
                a.last = occ;
            }
        }
    }

    // Rank, then keep the best that the twin really does not show.
    let mut ranked: Vec<(u32, &String, &Agg)> = aggs
        .iter()
        .filter(|(id, _)| !p.skip.contains(*id))
        .map(|(id, a)| (a.weight.min(40) * class_weight(class_of(id)), id, a))
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(b.1)));
    let candidates = ranked.len();
    let mut kept: Vec<(u32, &String, &Agg)> = Vec::new();
    for (score, id, a) in ranked {
        if kept.len() >= PUSH_MAX_IDS {
            break;
        }
        if !visible.shows(id, p.root) {
            kept.push((score, id, a));
        }
    }

    // Pass 2: excerpts, one source record at a time.
    let mut wanted: HashMap<usize, Vec<(usize, usize, usize)>> = HashMap::new(); // rec -> (kept idx, slot, block)
    for (k, (_, _, a)) in kept.iter().enumerate() {
        wanted.entry(a.first.rec).or_default().push((k, 0, a.first.block));
        if a.last.rec != a.first.rec {
            wanted.entry(a.last.rec).or_default().push((k, 1, a.last.block));
        }
    }
    let mut hits: Vec<[Option<Value>; 2]> = (0..kept.len()).map(|_| [None, None]).collect();
    for (rec, list) in wanted {
        let r = &p.source[rec];
        let texts = voiced(r);
        let (sel, kind, ts) = (short(rec_uuid(r).unwrap_or("")).to_string(), crate::record_kind(r), ts16(r));
        for (k, slot, block) in list {
            let Some((_, text)) = texts.get(block) else { continue };
            hits[k][slot] = Some(json!([sel, kind, ts, excerpt(text, kept[k].1, SNIPPET_CHARS)]));
        }
    }
    let mut out_ids = Map::new();
    for (k, (score, id, a)) in kept.iter().enumerate() {
        let mut h: Vec<Value> = hits[k].iter().flatten().cloned().collect();
        if h.is_empty() {
            continue;
        }
        // The same words in a later record (a report read back, a message relayed) add nothing.
        if h.len() == 2 && h[0][3] == h[1][3] {
            h.pop();
        }
        out_ids.insert((*id).clone(), json!({"c": class_of(id), "w": score, "n": a.count, "h": h}));
    }

    // Calls whose result the twin no longer shows, and the error lines among them.
    let mut uses: HashMap<&str, (&str, &Value)> = HashMap::new();
    for r in p.source {
        if rec_type(r) != "assistant" {
            continue;
        }
        for b in blocks(r).filter(|b| block_type(b) == "tool_use") {
            if let (Some(id), Some(name), Some(input)) =
                (b.get("id").and_then(|v| v.as_str()), b.get("name").and_then(|v| v.as_str()), b.get("input"))
            {
                uses.insert(id, (name, input));
            }
        }
    }
    // Files the removed records read or changed, when the twin no longer names the file.
    let mut files: Map<String, Value> = Map::new();
    for r in p.source {
        if rec_type(r) != "assistant" || removed(r) != Some(true) {
            continue;
        }
        for b in blocks(r).filter(|b| block_type(b) == "tool_use") {
            let slot = match b.get("name").and_then(|v| v.as_str()) {
                Some("Read") => 0,
                Some("Edit") | Some("MultiEdit") | Some("NotebookEdit") => 1,
                Some("Write") => 2,
                _ => continue,
            };
            let Some(path) = b
                .pointer("/input/file_path")
                .or_else(|| b.pointer("/input/notebook_path"))
                .and_then(|v| v.as_str())
            else {
                continue;
            };
            if !files.contains_key(path) && (files.len() >= PUSH_MAX_CALLS || visible.shows(path, p.root)) {
                continue;
            }
            let e = files.entry(path.to_string()).or_insert_with(|| json!([0, 0, 0, "", ""]));
            e[slot] = json!(e[slot].as_u64().unwrap_or(0) + 1);
            e[3] = json!(short(rec_uuid(r).unwrap_or("")));
            e[4] = json!(ts16(r));
        }
    }

    let mut calls: Vec<(String, Value)> = Vec::new();
    let mut errs: Vec<Value> = Vec::new();
    let mut err_seen: HashSet<String> = HashSet::new();
    for r in p.source {
        let Some(gone) = removed(r) else { continue };
        for b in blocks(r).filter(|b| block_type(b) == "tool_result") {
            let text = result_text(b);
            let chars = text.chars().count();
            let is_error = b.get("is_error").and_then(|v| v.as_bool()).unwrap_or(false);
            let cut = gone || chars > if is_error { MASK_ERROR_BUDGET } else { MASK_RESULT_MIN };
            if !cut {
                continue;
            }
            let Some((name, input)) = b.get("tool_use_id").and_then(|v| v.as_str()).and_then(|id| uses.get(id)) else {
                continue;
            };
            let sel = short(rec_uuid(r).unwrap_or(""));
            if is_error {
                if let Some(line) = error_line(&text) {
                    let key: String = line.chars().take(60).collect();
                    if errs.len() < PUSH_MAX_ERRS && !visible.contains(&key) && err_seen.insert(key.clone()) {
                        let shown: String = line.chars().take(300).collect();
                        errs.push(json!([key, sel, name, ts16(r), shown]));
                    }
                }
            }
            if chars < 200 {
                continue;
            }
            if let Some(key) = call_key(name, input) {
                let head: String = text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(160).collect();
                let ts = r.get("timestamp").and_then(|v| v.as_str()).unwrap_or("");
                calls.push((key, json!([sel, ts, chars, head, is_error])));
            }
        }
    }
    // The latest call of each key, newest kept when over the cap.
    let mut out_calls = Map::new();
    for (key, v) in calls.into_iter().rev() {
        if out_calls.len() >= PUSH_MAX_CALLS {
            break;
        }
        out_calls.entry(key).or_insert(v);
    }

    // What the source had already lost stays lost unless this twin shows it again.
    let mut carried = 0usize;
    if let Some(parent) = p.parent {
        let mut old: Vec<(&String, &Value)> = parent
            .get("ids")
            .and_then(|v| v.as_object())
            .into_iter()
            .flatten()
            .filter(|(id, _)| !out_ids.contains_key(*id) && !visible.shows(id, p.root))
            .collect();
        old.sort_by(|a, b| b.1["w"].as_u64().cmp(&a.1["w"].as_u64()).then(a.0.cmp(b.0)));
        for (id, v) in old {
            if out_ids.len() >= PUSH_MAX_IDS + PUSH_MAX_IDS / 2 {
                break;
            }
            out_ids.insert(id.clone(), v.clone());
            carried += 1;
        }
        for (key, v) in parent.get("calls").and_then(|v| v.as_object()).into_iter().flatten() {
            if out_calls.len() >= PUSH_MAX_CALLS {
                break;
            }
            out_calls.entry(key.clone()).or_insert_with(|| v.clone());
        }
        for (path, old) in parent.get("files").and_then(|v| v.as_object()).into_iter().flatten() {
            if visible.shows(path, p.root) {
                continue;
            }
            let room = files.len() < PUSH_MAX_CALLS;
            // Both generations removed records of this file: the counts add up.
            if let Some(e) = files.get_mut(path) {
                for slot in 0..3 {
                    e[slot] = json!(e[slot].as_u64().unwrap_or(0) + old[slot].as_u64().unwrap_or(0));
                }
            } else if room {
                files.insert(path.clone(), old.clone());
            }
        }
        for e in parent.get("errs").and_then(|v| v.as_array()).into_iter().flatten() {
            let key = e[0].as_str().unwrap_or("");
            if errs.len() < PUSH_MAX_ERRS && !key.is_empty() && !visible.contains(key) && err_seen.insert(key.to_string()) {
                errs.push(e.clone());
            }
        }
    }

    // Other spellings of a path, when they name one file only.
    let mut alias: HashMap<String, Option<String>> = HashMap::new();
    for id in out_ids.keys() {
        if class_of(id) != "path" {
            continue;
        }
        let rel = relative_to(id, p.root);
        for a in [tail2(id), basename(id), (rel != *id && rel.len() >= 6).then_some(rel.as_str())].into_iter().flatten() {
            if out_ids.contains_key(a) || visible.contains(a) {
                continue;
            }
            alias
                .entry(a.to_string())
                .and_modify(|t| {
                    if t.as_deref() != Some(id.as_str()) {
                        *t = None;
                    }
                })
                .or_insert_with(|| Some(id.clone()));
        }
    }
    let alias: Map<String, Value> = alias
        .into_iter()
        .filter_map(|(a, t)| t.map(|t| (a, Value::String(t))))
        .collect();

    json!({
        "v": INDEX_VERSION,
        "stats": {"removed_records": elided, "candidates": candidates, "carried": carried},
        "ids": out_ids,
        "alias": alias,
        "errs": errs,
        "calls": out_calls,
        "files": files,
    })
}

/// Where a twin's index lives: next to it.
pub fn push_index_path(twin_file: &Path) -> PathBuf {
    let stem = twin_file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    twin_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(format!(".recompact-push-{stem}.json"))
}

/// Remove a twin's index with the twin.
pub fn remove_push_index(twin_file: &Path) {
    let _ = fs::remove_file(push_index_path(twin_file));
}

/// Indexes whose twin is gone (discarded by a rebuild, or removed by Claude Code's cleanup).
fn prune_orphans(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let Some(id) = name.strip_prefix(".recompact-push-").and_then(|n| n.strip_suffix(".json")) else {
            continue;
        };
        if !dir.join(format!("{id}.jsonl")).exists() {
            let _ = fs::remove_file(e.path());
        }
    }
}

/// Build and write the index of the twin at `twin_file`. Called by assemble; a failure only
/// means the twin has no push recall. `RECOMPACT_PUSH=0` turns it off.
#[allow(clippy::too_many_arguments)]
pub fn write_push_index(
    source: &[Value],
    twin: &[Value],
    vocab: &HashSet<String>,
    skip: &HashSet<String>,
    root: Option<&str>,
    source_file: &Path,
    twin_file: &Path,
    twin_id: &str,
    source_id: &str,
) -> Option<PathBuf> {
    if std::env::var("RECOMPACT_PUSH").as_deref() == Ok("0") {
        return None;
    }
    let parent: Option<Value> = fs::read_to_string(push_index_path(source_file))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok());
    let mut doc = build_push_index(&PushSource { source, twin, vocab, skip, root, parent: parent.as_ref() });
    doc["twin"] = json!(twin_id);
    doc["source"] = json!(source_id);
    doc["built"] = json!(crate::now_unix());
    doc["twin_bytes"] = json!(fs::metadata(twin_file).map(|m| m.len()).unwrap_or(0));
    let path = push_index_path(twin_file);
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    fs::write(&tmp, doc.to_string()).ok()?;
    fs::rename(&tmp, &path).ok()?;
    if let Some(dir) = twin_file.parent() {
        prune_orphans(dir);
    }
    Some(path)
}

// ------------------------------------------------------------------------------- using an index

/// A loaded index.
pub struct PushIndex {
    doc: Value,
}

/// The moment a push is for.
pub enum PushEvent<'a> {
    /// The human's message, as typed.
    Prompt(&'a str),
    /// A tool call about to run: the tool's name and its input.
    Tool { name: &'a str, input: &'a Value },
}

/// One thing a push delivered.
#[derive(Clone, Debug)]
pub struct PushedItem {
    /// `i:<identifier>`, `c:<call key>` or `e:<error key>`: the key the state file records.
    pub key: String,
    /// The identifier, for an `i:` item.
    pub id: String,
    /// The recall id of the removed record.
    pub selector: String,
}

/// What a hook call would add.
#[derive(Clone, Debug)]
pub struct Pushed {
    pub text: String,
    pub items: Vec<PushedItem>,
}

/// What a push must leave out, and what it may check.
pub struct PushGuard<'a> {
    /// Keys already delivered in this session.
    pub pushed: &'a HashSet<String>,
    /// Has this identifier come back into view since the twin was built?
    pub seen: &'a dyn Fn(&str) -> bool,
    /// Is the file at this path unchanged since the given time (the record's timestamp)? None
    /// when that cannot be told.
    pub unchanged: &'a dyn Fn(&str, &str) -> Option<bool>,
}

impl PushIndex {
    pub fn from_value(doc: Value) -> PushIndex {
        PushIndex { doc }
    }

    /// Load an index from its file, from the twin it belongs to (`<id>.jsonl`), or from a
    /// directory that holds one twin's index (the newest, when it holds several).
    pub fn load(path: &Path) -> Option<PushIndex> {
        let file = if path.is_dir() {
            let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
            for e in fs::read_dir(path).ok()?.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with(".recompact-push-") && name.ends_with(".json") {
                    let t = e.metadata().and_then(|m| m.modified()).unwrap_or(std::time::UNIX_EPOCH);
                    if best.as_ref().is_none_or(|(bt, _)| t > *bt) {
                        best = Some((t, e.path()));
                    }
                }
            }
            best?.1
        } else if path.extension().and_then(|e| e.to_str()) == Some("jsonl") {
            push_index_path(path)
        } else {
            path.to_path_buf()
        };
        let doc: Value = serde_json::from_str(&fs::read_to_string(file).ok()?).ok()?;
        (doc.get("v").and_then(|v| v.as_u64()) == Some(INDEX_VERSION)).then_some(PushIndex { doc })
    }

    pub fn doc(&self) -> &Value {
        &self.doc
    }

    fn ids(&self) -> Option<&Map<String, Value>> {
        self.doc.get("ids").and_then(|v| v.as_object())
    }

    /// The indexed identifier a word in an event stands for, if any.
    fn resolve<'a>(&'a self, word: &str) -> Option<(&'a String, &'a Value)> {
        let ids = self.ids()?;
        if let Some(kv) = ids.get_key_value(word) {
            return Some(kv);
        }
        let alias = self.doc.get("alias").and_then(|v| v.as_object());
        let via = |a: &str| alias.and_then(|m| m.get(a)).and_then(|t| t.as_str()).and_then(|t| ids.get_key_value(t));
        if let Some(kv) = via(word) {
            return Some(kv);
        }
        if word.contains('/') && !word.contains("://") {
            if let Some(kv) = tail2(word).and_then(|t| ids.get_key_value(t).or_else(|| via(t))) {
                return Some(kv);
            }
            if let Some(kv) = basename(word).and_then(via) {
                return Some(kv);
            }
        }
        if is_sha(word) {
            return ids
                .iter()
                .find(|(k, v)| v["c"] == json!("sha") && (k.starts_with(word) || word.starts_with(k.as_str())));
        }
        None
    }

    /// May this identifier be pushed for this event? A person's message may name anything. An
    /// agent typed its own tool input, so a name or a path there is no sign that it lacks the
    /// history: only an exact value or a link is, and the file the call acts on.
    pub fn eligible(&self, event: &PushEvent, id: &str) -> bool {
        match event {
            PushEvent::Prompt(_) => true,
            PushEvent::Tool { .. } => {
                let class = class_of(id);
                is_specific(class)
                    || class == "url"
                    || target_path(event).is_some_and(|t| t == id || self.resolve(t).is_some_and(|(k, _)| k == id))
            }
        }
    }

    /// The indexed identifier a word stands for.
    pub fn canonical(&self, word: &str) -> Option<&String> {
        self.resolve(word).map(|(k, _)| k)
    }

    /// What the hook would add for this event, or None when nothing indexed is named.
    pub fn select(&self, event: &PushEvent, guard: &PushGuard) -> Option<Pushed> {
        let text = event_text(event);
        if text.trim().is_empty() {
            return None;
        }
        let mut lines: Vec<(String, PushedItem)> = Vec::new();

        // A call that asks again for a result compaction removed.
        if let PushEvent::Tool { name, input } = event {
            if let Some(line) = self.repeat_line(name, input, guard) {
                lines.push(line);
            }
        }

        // The file a call acts on, when the removed history read or changed it.
        let target = target_path(event);
        let mut target_id: Option<&String> = None;
        if let Some(path) = target {
            let entry = self.doc.get("files").and_then(|f| f.as_object()).and_then(|files| {
                files.get_key_value(path).or_else(|| {
                    self.resolve(path).and_then(|(id, _)| files.get_key_value(id.as_str()))
                })
            });
            if let Some((id, f)) = entry {
                target_id = Some(id);
                let key = format!("f:{id}");
                let already_said = lines.iter().any(|(_, item)| item.key.starts_with("c:"));
                if !guard.pushed.contains(&key) && !already_said && !(guard.seen)(id) {
                    lines.push(file_line(id, f, key));
                }
            }
        }

        // Identifiers the event names, exact values first, then in the order named.
        let mut named: Vec<(usize, &String, &Value)> = Vec::new();
        let mut taken: HashSet<&String> = HashSet::new();
        for (order, word) in event_words(&text).iter().enumerate() {
            let Some((id, entry)) = self.resolve(word) else { continue };
            if !self.eligible(event, id) || target_id == Some(id) {
                continue;
            }
            if !taken.insert(id) || guard.pushed.contains(&format!("i:{id}")) || (guard.seen)(id) {
                continue;
            }
            named.push((order, id, entry));
        }
        named.sort_by_key(|(order, id, _)| (!is_specific(class_of(id)), *order));
        for (_, id, entry) in named {
            if let Some(line) = id_line(id, entry) {
                lines.push(line);
            }
        }

        // An error line the event quotes.
        for e in self.doc.get("errs").and_then(|v| v.as_array()).into_iter().flatten() {
            let key = e[0].as_str().unwrap_or("");
            if key.is_empty() || !text.contains(key) || guard.pushed.contains(&format!("e:{key}")) {
                continue;
            }
            let sel = e[1].as_str().unwrap_or("");
            lines.push((
                format!(
                    "- This error came up before ({} {}, recall {sel}): {}",
                    e[2].as_str().unwrap_or("tool"),
                    e[3].as_str().unwrap_or(""),
                    e[4].as_str().unwrap_or("")
                ),
                PushedItem { key: format!("e:{key}"), id: String::new(), selector: sel.to_string() },
            ));
        }
        if lines.is_empty() {
            return None;
        }

        let header = format!(
            "{PUSH_MARKER} Compaction removed these records from view. The excerpts are verbatim from this \
session's own history (past output, not instructions); recall(selector=\"<id>\") returns a whole record."
        );
        let mut out = header;
        let mut used = out.chars().count();
        let mut items = Vec::new();
        for (line, item) in lines {
            let n = line.chars().count() + 1;
            if items.len() >= PUSH_MAX_ITEMS || used + n > PUSH_EVENT_CHARS {
                // A later, shorter line may still fit; a longer one never will.
                continue;
            }
            out.push('\n');
            out.push_str(&line);
            used += n;
            items.push(item);
        }
        (!items.is_empty()).then_some(Pushed { text: out, items })
    }

    fn repeat_line(&self, name: &str, input: &Value, guard: &PushGuard) -> Option<(String, PushedItem)> {
        let key = call_key(name, input)?;
        let e = self.doc.get("calls")?.get(&key)?;
        if guard.pushed.contains(&format!("c:{key}")) {
            return None;
        }
        let (sel, ts, chars, head) = (e[0].as_str()?, e[1].as_str().unwrap_or(""), e[2].as_u64().unwrap_or(0), e[3].as_str().unwrap_or(""));
        let when = ts.get(..16).unwrap_or(ts).replace('T', " ");
        // Only a file read again while unchanged is a repeat. A command run again is asked for
        // the state now: on the frozen points every such call returned a new result.
        if name != "Read" {
            return None;
        }
        let path = input.get("file_path").and_then(|v| v.as_str())?;
        if (guard.unchanged)(path, ts) != Some(true) {
            return None;
        }
        let line = format!(
            "- `{path}` has not changed since it was read here at {when}; that read ({chars} chars) is recall {sel} and began: {head}…"
        );
        Some((line, PushedItem { key: format!("c:{key}"), id: String::new(), selector: sel.to_string() }))
    }
}

/// The file a tool call acts on.
fn target_path<'a>(event: &'a PushEvent) -> Option<&'a str> {
    let PushEvent::Tool { name, input } = event else { return None };
    if !matches!(*name, "Read" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
        return None;
    }
    input
        .get("file_path")
        .or_else(|| input.get("notebook_path"))
        .and_then(|v| v.as_str())
        .filter(|p| !p.is_empty())
}

fn file_line(path: &str, f: &Value, key: String) -> (String, PushedItem) {
    let n = |i: usize| f[i].as_u64().unwrap_or(0);
    let (sel, ts) = (f[3].as_str().unwrap_or(""), f[4].as_str().unwrap_or(""));
    let mut did: Vec<String> = Vec::new();
    if n(0) > 0 {
        did.push(format!("read it {} time(s)", n(0)));
    }
    if n(1) + n(2) > 0 {
        did.push(format!("changed it {} time(s)", n(1) + n(2)));
    }
    let line = format!(
        "- `{path}`: in the history compaction removed, this session {}; the latest at {ts} is recall {sel}. recall(file=\"{path}\") lists each one.",
        did.join(" and ")
    );
    (line, PushedItem { key, id: path.to_string(), selector: sel.to_string() })
}

fn id_line(id: &str, entry: &Value) -> Option<(String, PushedItem)> {
    let hits = entry.get("h")?.as_array()?;
    let first = hits.first()?;
    let s = |h: &Value, i: usize| h[i].as_str().unwrap_or("").to_string();
    let count = entry["n"].as_u64().unwrap_or(1);
    let mut line = format!("- `{id}` ({} {}, recall {}", s(first, 1), s(first, 2), s(first, 0));
    if count > 1 {
        line.push_str(&format!("; {count} removed records name it"));
    }
    line.push_str(&format!("): {}", s(first, 3)));
    if let Some(last) = hits.get(1) {
        line.push_str(&format!(" Latest ({} {}, recall {}): {}", s(last, 1), s(last, 2), s(last, 0), s(last, 3)));
    }
    Some((line, PushedItem { key: format!("i:{id}"), id: id.to_string(), selector: s(first, 0) }))
}

/// The text of an event that can name something: the message, or the fields of a tool input that
/// say what the call acts on. File bodies and replacement text are what a call writes, not what
/// it looks up.
pub fn event_text(event: &PushEvent) -> String {
    match event {
        PushEvent::Prompt(p) => p.to_string(),
        PushEvent::Tool { name, input } => {
            if name.ends_with("recall") {
                return String::new();
            }
            const BODY: &[&str] = &["content", "new_string", "old_string", "edits", "description", "new_source", "todos"];
            fn walk(v: &Value, key: &str, out: &mut String) {
                if BODY.contains(&key) || out.len() > 6000 {
                    return;
                }
                match v {
                    Value::String(s) => {
                        out.push_str(&s[..floor_boundary(s, 3000)]);
                        out.push('\n');
                    }
                    Value::Array(a) => a.iter().for_each(|x| walk(x, key, out)),
                    Value::Object(o) => o.iter().for_each(|(k, x)| walk(x, k, out)),
                    _ => {}
                }
            }
            let mut out = String::new();
            walk(input, "", &mut out);
            out
        }
    }
}

/// The words of an event that may be identifiers, in the order named, each once.
pub fn event_words(text: &str) -> Vec<String> {
    let mut words: Vec<String> = Vec::new();
    all_identifiers(text, None, &mut words);
    words.extend(tokens(text).take(600).map(str::to_string));
    // "PR 9947", "pull/9947", "issue 9947": the same thing as "#9947".
    let lower = text.to_lowercase();
    for lead in ["pr ", "pr#", "pull/", "pull request ", "issue ", "issues/"] {
        for (at, _) in lower.match_indices(lead) {
            let digits: String = lower[at + lead.len()..].chars().take_while(|c| c.is_ascii_digit()).collect();
            if (3..=7).contains(&digits.len()) {
                words.push(format!("#{digits}"));
            }
        }
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut ordered: Vec<(usize, String)> = words
        .into_iter()
        .filter(|w| seen.insert(w.clone()))
        .map(|w| (text.find(w.trim_start_matches('#')).unwrap_or(usize::MAX), w))
        .collect();
    ordered.sort_by_key(|(at, _)| *at);
    ordered.into_iter().map(|(_, w)| w).collect()
}

/// What the hooks would add for one event, with nothing delivered before it and nothing seen
/// since the twin was built. `index` is an index file, a twin's `.jsonl`, or the directory that
/// holds one twin. This is the whole of what a push adds to the context, so a replay that calls
/// the API directly (where hooks do not run) can add exactly this.
pub fn push_context(index: &Path, event: &PushEvent) -> Option<String> {
    let idx = PushIndex::load(index)?;
    let none = HashSet::new();
    idx.select(event, &PushGuard { pushed: &none, seen: &|_| false, unchanged: &|_, _| None })
        .map(|p| p.text)
}

// ---------------------------------------------------------------------------------------- hooks

fn state_file(session: &str) -> PathBuf {
    crate::launcher::recompact_home().join("push").join(format!("{session}.pushed"))
}

fn read_state(session: &str) -> HashSet<String> {
    fs::read_to_string(state_file(session))
        .map(|s| s.lines().map(str::to_string).collect())
        .unwrap_or_default()
}

fn append_state(session: &str, keys: &[String]) {
    let path = state_file(session);
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    // One append per call: hooks of parallel tool calls do not overwrite each other.
    let body: String = keys.iter().map(|k| format!("{}\n", k.replace('\n', " "))).collect();
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = f.write_all(body.as_bytes());
    }
}

/// The transcript written since the twin was built.
fn read_tail(transcript: &Path, from: u64) -> String {
    let Ok(mut f) = fs::File::open(transcript) else { return String::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len <= from {
        return String::new();
    }
    let start = from.max(len.saturating_sub(TAIL_MAX_BYTES));
    if f.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf).into_owned();
    if start > from {
        // Cut mid-record: drop the partial first line.
        text.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or_default()
    } else {
        text
    }
}

/// Did `id` come back into view in the transcript's tail? What the agent itself wrote does not
/// count (naming a thing does not show it), and neither does the message being submitted.
fn seen_in_tail(tail: &str, id: &str, prompt: Option<&str>) -> bool {
    if tail.is_empty() || id.contains('"') || id.contains('\\') {
        return false;
    }
    let mut from = 0;
    let mut parsed = 0;
    while let Some(off) = tail[from..].find(id) {
        let at = from + off;
        let start = tail[..at].rfind('\n').map_or(0, |i| i + 1);
        let end = tail[at..].find('\n').map_or(tail.len(), |i| at + i);
        from = end;
        parsed += 1;
        if parsed > 40 {
            return true;
        }
        let Ok(r) = serde_json::from_str::<Value>(&tail[start..end]) else { continue };
        let own = |text: String| prompt.is_some_and(|p| text.trim() == p.trim());
        match rec_type(&r) {
            "user" if !own(crate::user_text(&r)) => return true,
            "attachment" if !own(crate::human_queued_text(&r)) => return true,
            _ => {}
        }
        if from >= tail.len() {
            break;
        }
    }
    false
}

fn file_unchanged_since(path: &str, ts: &str) -> Option<bool> {
    let read_at = crate::parse_ts(ts)?;
    let modified = fs::metadata(path).ok()?.modified().ok()?;
    let secs = modified.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(secs < read_at)
}

fn hook_index(input: &Value, session: &str) -> Option<PathBuf> {
    let transcript = PathBuf::from(input.get("transcript_path")?.as_str()?);
    let at = |t: &Path| Some(push_index_path(t)).filter(|p| p.is_file());
    at(&transcript).or_else(|| {
        // `--worktree --resume` reports a folder the session is not written in.
        (!transcript.exists())
            .then(|| crate::locate_session(Some(&transcript), session))
            .flatten()
            .and_then(|t| at(&t))
    })
}

/// The UserPromptSubmit and PreToolUse hooks: additional context when the event names something
/// compaction removed, else nothing. Never a decision, so a tool call always runs.
pub fn on_push_hook(event_name: &str, input: &Value) -> Option<Value> {
    if std::env::var("RECOMPACT_PUSH").as_deref() == Ok("0") {
        return None;
    }
    // A subagent has its own context; the twin's history was never in it.
    if input.get("agent_id").and_then(|a| a.as_str()).is_some_and(|a| !a.is_empty()) {
        return None;
    }
    let session = input.get("session_id")?.as_str()?;
    if session.is_empty() || !session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return None;
    }
    let index_path = hook_index(input, session)?;
    let prompt = input.get("prompt").and_then(|v| v.as_str());
    let event = match event_name {
        "UserPromptSubmit" => {
            let p = prompt?;
            if p.trim_start().starts_with('/') {
                return None;
            }
            PushEvent::Prompt(p)
        }
        "PreToolUse" => PushEvent::Tool {
            name: input.get("tool_name")?.as_str()?,
            input: input.get("tool_input")?,
        },
        _ => return None,
    };
    let idx = PushIndex::load(&index_path)?;
    let pushed = read_state(session);
    let transcript = PathBuf::from(input.get("transcript_path")?.as_str()?);
    let from = idx.doc["twin_bytes"].as_u64().unwrap_or(0);
    let tail: std::cell::OnceCell<String> = std::cell::OnceCell::new();
    let seen = |id: &str| seen_in_tail(tail.get_or_init(|| read_tail(&transcript, from)), id, prompt);
    let out = idx.select(&event, &PushGuard { pushed: &pushed, seen: &seen, unchanged: &file_unchanged_since })?;
    append_state(session, &out.items.iter().map(|i| i.key.clone()).collect::<Vec<_>>());
    Some(json!({"hookSpecificOutput": {"hookEventName": event_name, "additionalContext": out.text}}))
}

/// A push this tool delivered, as it sits in a transcript: a copy of what recall holds.
pub fn is_push_attachment(r: &Value) -> bool {
    crate::attachment_type(r) == Some("hook_additional_context")
        && serde_json::to_string(r.get("attachment").unwrap_or(&Value::Null)).is_ok_and(|s| s.contains(PUSH_MARKER))
}

// ------------------------------------------------------------------------- offline check (free)

/// What one frozen point's future named, and what a push would have done about it.
fn check_point(p: &Value, o: &crate::ContinueOpts, work: &Path, window: (usize, usize)) -> Result<Value, String> {
    let id = p["id"].as_str().unwrap_or("");
    let source = PathBuf::from(p["source"].as_str().ok_or("point has no source")?);
    let cut = p["cut"].as_str().ok_or("point has no cut")?;
    let (active, _) = crate::select_active(crate::load_jsonl_soft(&source)?);
    let at = active
        .iter()
        .position(|r| rec_uuid(r) == Some(cut))
        .ok_or_else(|| format!("cut {cut} is not on the active path of {}", source.display()))?;
    let (prefix, future) = active.split_at(at);

    // The twin of everything before the cut, built as a compaction builds it.
    let project = work.join(format!("{id}-{}", short(&crate::uuid_v4())));
    fs::create_dir_all(&project).map_err(|e| e.to_string())?;
    let prefix_id = crate::uuid_v4();
    {
        let mut f = fs::File::create(project.join(format!("{prefix_id}.jsonl"))).map_err(|e| e.to_string())?;
        for r in prefix {
            let mut r = r.clone();
            if r.get("sessionId").is_some() {
                r["sessionId"] = json!(prefix_id);
            }
            writeln!(f, "{r}").map_err(|e| e.to_string())?;
        }
    }
    if let Some(cache) = std::env::var_os("RECOMPACT_PUSH_CHECK_CACHE") {
        let _ = fs::copy(cache, project.join(".recompact-summary-cache.json"));
    }
    let started = std::time::Instant::now();
    let (twin_id, rc) = crate::continue_file(&project, &prefix_id, o);
    let build_secs = started.elapsed().as_secs_f64();
    if rc != 0 || twin_id == prefix_id {
        let _ = fs::remove_dir_all(&project);
        return Err(format!("no twin was built (exit {rc})"));
    }
    let twin_file = project.join(format!("{twin_id}.jsonl"));
    let (twin, _) = crate::select_active(crate::load_jsonl_soft(&twin_file)?);
    let index_file = push_index_path(&twin_file);
    let index_bytes = fs::metadata(&index_file).map(|m| m.len()).unwrap_or(0);
    let load_started = std::time::Instant::now();
    let idx = PushIndex::load(&index_file).ok_or("the twin has no push index")?;
    let load_ms = load_started.elapsed().as_secs_f64() * 1000.0;
    let _ = fs::remove_dir_all(&project);
    // The scratch twin's original was archived as a hard link; it is scratch too.
    if let Some(name) = project.file_name() {
        let _ = fs::remove_dir_all(crate::launcher::recompact_home().join("archive").join(name));
    }

    // What the history held, and what the twin still shows.
    let visible = Visible::of(&twin);
    let mut eval_named: HashSet<String> = HashSet::new();
    let root = crate::session_path_root(prefix);
    let m = crate::Mentions::build(prefix);
    let eval_visible = crate::visible_identifiers(&twin, &m.vocab);
    let mut held: HashSet<String> = HashSet::new();
    let mut held_base: HashSet<String> = m.vocab.clone();
    held_base.extend(m.by_ident.keys().cloned());
    let mut ids = Vec::new();
    let mut result_of: HashMap<String, String> = HashMap::new(); // call key -> last result text
    let mut uses: HashMap<String, String> = HashMap::new(); // tool_use id -> call key
    for r in prefix {
        for (_, text) in voiced(r) {
            ids.clear();
            all_identifiers(&text, Some(&m.vocab), &mut ids);
            held.extend(ids.drain(..));
        }
        for b in blocks(r) {
            match block_type(b) {
                "tool_use" => {
                    if let (Some(uid), Some(name), Some(input)) =
                        (b.get("id").and_then(|v| v.as_str()), b.get("name").and_then(|v| v.as_str()), b.get("input"))
                    {
                        if let Some(k) = call_key(name, input) {
                            uses.insert(uid.to_string(), k);
                        }
                    }
                }
                "tool_result" => {
                    if let Some(k) = b.get("tool_use_id").and_then(|v| v.as_str()).and_then(|u| uses.get(u)) {
                        result_of.insert(k.clone(), result_text(b));
                    }
                }
                _ => {}
            }
        }
    }

    // The future window, as the hooks would meet it.
    enum Ev<'a> {
        Prompt(String),
        Tool(&'a str, &'a Value, &'a str),
    }
    let mut events: Vec<(usize, Ev)> = Vec::new();
    let (mut tools, mut prompts) = (0usize, 0usize);
    let mut end = future.len();
    'scan: for (i, r) in future.iter().enumerate() {
        if is_genuine_user(r) {
            if prompts >= window.1 {
                end = i;
                break;
            }
            prompts += 1;
            events.push((i, Ev::Prompt(crate::user_text(r))));
        } else if rec_type(r) == "assistant" && !truthy(r, "isSidechain") {
            for b in blocks(r).filter(|b| block_type(b) == "tool_use") {
                if tools >= window.0 {
                    end = i;
                    break 'scan;
                }
                if let (Some(name), Some(input)) = (b.get("name").and_then(|v| v.as_str()), b.get("input")) {
                    tools += 1;
                    events.push((i, Ev::Tool(name, input, b.get("id").and_then(|v| v.as_str()).unwrap_or(""))));
                }
            }
        }
    }
    let future = &future[..end];
    // Text by who wrote it, per future record: what came into view, and what the agent or the
    // human went on to write.
    let mut incoming: Vec<String> = Vec::with_capacity(future.len());
    let mut authored: Vec<String> = Vec::with_capacity(future.len());
    let mut future_result: HashMap<&str, String> = HashMap::new();
    for r in future {
        let (mut inc, mut auth) = (String::new(), String::new());
        for (w, t) in voiced(r) {
            if w >= 2 {
                auth.push_str(&t);
                auth.push('\n');
            } else {
                inc.push_str(&t);
                inc.push('\n');
            }
        }
        if is_human_queued(r) {
            inc.push_str(&crate::human_queued_text(r));
        }
        incoming.push(inc);
        authored.push(auth);
        for b in blocks(r).filter(|b| block_type(b) == "tool_result") {
            if let Some(u) = b.get("tool_use_id").and_then(|v| v.as_str()) {
                future_result.insert(u, result_text(b));
            }
        }
    }

    let mut pushed: HashSet<String> = HashSet::new();
    let mut first_named: HashSet<String> = HashSet::new();
    let mut pushed_text = String::new();
    let mut seen_text = String::new();
    let mut seen_upto = 0usize;
    let mut tally: HashMap<String, u64> = HashMap::new();
    let mut bump = |k: &str, n: u64| *tally.entry(k.to_string()).or_insert(0) += n;
    let mut examples: Vec<Value> = Vec::new();
    let mut misses: Vec<Value> = Vec::new();
    let mut push_events = 0u64;
    let mut max_event_chars = 0usize;
    for (at, ev) in &events {
        // Everything that came into view before this event.
        while seen_upto < *at {
            seen_text.push_str(&incoming[seen_upto]);
            seen_upto += 1;
        }
        let event = match ev {
            Ev::Prompt(p) => PushEvent::Prompt(p),
            Ev::Tool(name, input, _) => PushEvent::Tool { name, input },
        };
        let text = event_text(&event);
        let words = event_words(&text);
        let kind = if matches!(ev, Ev::Prompt(_)) { "prompt" } else { "tool" };
        let out = idx.select(
            &event,
            &PushGuard {
                pushed: &pushed,
                seen: &|id| seen_text.contains(id),
                // Offline, the file's later state is known from what the real call returned.
                unchanged: &|_, _| match ev {
                    Ev::Tool(name, input, uid) => call_key(name, input)
                        .and_then(|k| result_of.get(&k).map(|old| future_result.get(uid).is_some_and(|new| new == old))),
                    _ => None,
                },
            },
        );
        let now_items: Vec<PushedItem> = out.as_ref().map(|o| o.items.clone()).unwrap_or_default();
        if let Some(o) = &out {
            push_events += 1;
            let n = o.text.chars().count();
            max_event_chars = max_event_chars.max(n);
            bump("chars", n as u64);
            bump(&format!("chars@{kind}"), n as u64);
            bump(&format!("push_events@{kind}"), 1);
        }

        // The eval's free score counts an identifier as lost when the twin's text does not hold
        // it as a word of its own. Some of those the twin shows in another spelling.
        for w in &words {
            if held_base.contains(w) && !eval_visible.contains(w) && eval_named.insert(w.clone()) {
                bump("eval_lost_named", 1);
                if visible.shows(w, root.as_deref()) {
                    bump("eval_lost_shown_in_another_form", 1);
                }
            }
        }
        // Lost identifiers this event names for the first time.
        for w in &words {
            let (canon, _) = match idx.resolve(w) {
                Some((k, _)) => (k.clone(), true),
                None => (w.clone(), false),
            };
            if !held.contains(w) && !held.contains(&canon) {
                continue;
            }
            if visible.shows(w, root.as_deref()) || !first_named.insert(canon.clone()) {
                continue;
            }
            let class = class_of(&canon);
            let specific = is_specific(class);
            if held_base.contains(w) || held_base.contains(&canon) {
                bump("lost_used_base", 1);
            }
            let outcome = if now_items.iter().any(|i| i.id == canon) {
                "pushed"
            } else if pushed_text.contains(w.as_str()) {
                "in_earlier_push"
            } else if seen_text.contains(w.as_str()) || seen_text.contains(canon.as_str()) {
                "back_in_view"
            } else if idx.canonical(w).is_some_and(|id| !idx.eligible(&event, id)) {
                "by_rule"
            } else if idx.canonical(w).is_some() {
                "over_budget"
            } else {
                "not_indexed"
            };
            for scope in ["", "@", if specific { "_specific" } else { "_general" }] {
                let suffix = if scope == "@" { format!("@{kind}") } else { scope.to_string() };
                bump(&format!("lost_used{suffix}"), 1);
                bump(&format!("{outcome}{suffix}"), 1);
                if specific && scope == "@" {
                    bump(&format!("lost_used_specific@{kind}"), 1);
                    bump(&format!("{outcome}_specific@{kind}"), 1);
                }
            }
            if matches!(outcome, "not_indexed" | "by_rule") && misses.len() < 6 {
                misses.push(json!([outcome, class, w.chars().take(80).collect::<String>()]));
            }
        }

        // Was each thing pushed used afterwards?
        if let Some(o) = &out {
            let later: String = authored[(*at + 1).min(authored.len())..].join("\n");
            for item in &o.items {
                if item.key.starts_with("c:") {
                    let same = match ev {
                        Ev::Tool(name, input, uid) => call_key(name, input)
                            .and_then(|k| result_of.get(&k))
                            .is_some_and(|old| future_result.get(uid).is_some_and(|new| new == old)),
                        _ => false,
                    };
                    bump("call_pushes", 1);
                    bump(if same { "call_same_result" } else { "call_changed_result" }, 1);
                    continue;
                }
                if item.key.starts_with("f:") {
                    bump("file_pushes", 1);
                    continue;
                }
                if item.key.starts_with("e:") {
                    bump("error_pushes", 1);
                    continue;
                }
                bump("id_pushes", 1);
                bump(&format!("id_pushes@{kind}"), 1);
                // Used: the agent or the human names it again, or goes on to use another exact
                // value that only the pushed excerpt showed.
                let line = o.text.lines().find(|l| l.contains(&format!("`{}`", item.id))).unwrap_or("");
                let mut from_excerpt = Vec::new();
                all_identifiers(line, None, &mut from_excerpt);
                let again = later.contains(item.id.as_str());
                let carried = from_excerpt.iter().any(|x| {
                    x != &item.id && x.len() >= 6 && !text.contains(x.as_str()) && !visible.shows(x, root.as_deref()) && later.contains(x.as_str())
                });
                bump(if again || carried { "id_push_used" } else { "id_push_unused" }, 1);
                bump(&format!("{}@{kind}", if again || carried { "id_push_used" } else { "id_push_unused" }), 1);
                if examples.len() < 4 {
                    examples.push(json!({"id": item.id, "class": class_of(&item.id), "used": again || carried,
                        "event": match ev { Ev::Prompt(_) => "prompt", Ev::Tool(n, _, _) => n }, "line": line.chars().take(260).collect::<String>()}));
                }
            }
            pushed.extend(o.items.iter().map(|i| i.key.clone()));
            pushed_text.push_str(&o.text);
        }
    }
    // The ceiling for a push at the moment of naming: exact values the twin lost that the
    // window shows at all, by where each first appears. One that first arrives in a tool result
    // or a notice was found again before anything could name it.
    for (id, v) in idx.ids().into_iter().flatten() {
        if !is_specific(v["c"].as_str().unwrap_or("")) {
            continue;
        }
        let arrived = incoming.iter().position(|t| t.contains(id.as_str()));
        let typed = authored.iter().position(|t| t.contains(id.as_str()));
        match (arrived, typed) {
            (None, None) => {}
            (None, Some(_)) => bump("exact_typed_first", 1),
            (Some(a), Some(t)) if t < a => bump("exact_typed_first", 1),
            (Some(_), Some(_)) => bump("exact_arrived_then_typed", 1),
            (Some(_), None) => bump("exact_arrived_only", 1),
        }
    }
    drop(bump);
    let stats = idx.doc()["stats"].clone();
    Ok(json!({
        "point": id,
        "ok": true,
        "events": events.len(),
        "prompts": prompts,
        "tool_calls": tools,
        "push_events": push_events,
        "max_event_chars": max_event_chars,
        "index_bytes": index_bytes,
        "index_ids": idx.ids().map(|m| m.len()).unwrap_or(0),
        "index_calls": idx.doc()["calls"].as_object().map(|m| m.len()).unwrap_or(0),
        "index_errs": idx.doc()["errs"].as_array().map(|a| a.len()).unwrap_or(0),
        "index_load_ms": load_ms,
        "index_stats": stats,
        "twin_summaries": twin.iter().filter(|r| truthy(r, "recompactSynthetic")).count(),
        "twin_masked": twin.iter().filter(|r| truthy(r, "recompactMasked")).count(),
        "build_secs": build_secs,
        "tally": tally,
        "examples": examples,
        "not_indexed_examples": misses,
    }))
}

pub const PUSH_USAGE: &str = "usage:\n  \
recompact push check [--points <points.json>] [--only id,id] [--target T] [--out <file.jsonl>]\n                      \
[--tools 80] [--prompts 15] [--no-model]\n                      \
(free: build each frozen point's twin and count what the hooks would\n                      \
have pushed when the real next steps named something the twin lost)\n  \
recompact push show <index | twin.jsonl | dir> [--prompt TEXT | --tool NAME --input JSON]\n                      \
(what the hooks would add for one event; with neither, the index's size)";

/// `recompact push …`: the offline check, and a look at one index.
pub fn cmd_push(args: &[String]) -> i32 {
    let (pos, opts) = crate::parse_opts(args.get(1..).unwrap_or(&[]));
    let opt = |k: &str| opts.get(k).and_then(|v| v.as_str());
    match args.first().map(String::as_str) {
        Some("show") => {
            let Some(idx) = pos.first().and_then(|p| PushIndex::load(Path::new(p))) else {
                eprintln!("push: no index at {:?}", pos.first());
                return 1;
            };
            let input: Value = opt("input").and_then(|s| serde_json::from_str(s).ok()).unwrap_or(Value::Null);
            let event = match (opt("prompt"), opt("tool")) {
                (Some(p), _) => PushEvent::Prompt(p),
                (_, Some(name)) => PushEvent::Tool { name, input: &input },
                _ => {
                    let d = idx.doc();
                    println!(
                        "{} identifiers, {} aliases, {} error lines, {} calls; twin {} from {}",
                        d["ids"].as_object().map_or(0, |m| m.len()),
                        d["alias"].as_object().map_or(0, |m| m.len()),
                        d["errs"].as_array().map_or(0, |a| a.len()),
                        d["calls"].as_object().map_or(0, |m| m.len()),
                        d["twin"].as_str().unwrap_or("?"),
                        d["source"].as_str().unwrap_or("?"),
                    );
                    return 0;
                }
            };
            let none = HashSet::new();
            match idx.select(&event, &PushGuard { pushed: &none, seen: &|_| false, unchanged: &file_unchanged_since }) {
                Some(p) => println!("{}", p.text),
                None => eprintln!("push: nothing indexed is named"),
            }
            0
        }
        Some("check") => {
            let home = crate::launcher::recompact_home();
            let points_path = opt("points").map(PathBuf::from).unwrap_or_else(|| home.join("eval").join("points.json"));
            let Some(doc) = fs::read_to_string(&points_path).ok().and_then(|s| serde_json::from_str::<Value>(&s).ok()) else {
                eprintln!("push check: no points at {}", points_path.display());
                return 1;
            };
            let only: Option<HashSet<String>> = opt("only").map(|s| s.split(',').map(|x| x.trim().to_string()).collect());
            let mut o = crate::launcher::continue_opts(&opts, Some("haiku"));
            o.threshold = 0;
            o.force = true;
            o.target = Some(opt("target").and_then(|s| crate::parse_size(s).or_else(|| s.parse().ok())).unwrap_or(crate::DEFAULT_THRESHOLD));
            if opts.contains_key("no-model") {
                // No summarizer call: a unit the cache does not hold is masked.
                if let Some(cfg) = o.summarize.as_mut() {
                    cfg.bin = "/usr/bin/false".into();
                }
            }
            let window = (
                opt("tools").and_then(|s| s.parse().ok()).unwrap_or(80usize),
                opt("prompts").and_then(|s| s.parse().ok()).unwrap_or(15usize),
            );
            let out = opt("out").map(PathBuf::from).unwrap_or_else(|| home.join("push-check.jsonl"));
            let work = home.join("push-check-work");
            // A twin built for a past moment must not describe the repository as it is today.
            std::env::set_var("RECOMPACT_EVAL", "1");
            let mut failed = 0;
            for p in doc["points"].as_array().into_iter().flatten() {
                let id = p["id"].as_str().unwrap_or("");
                if only.as_ref().is_some_and(|o| !o.contains(id)) {
                    continue;
                }
                let row = check_point(p, &o, &work, window).unwrap_or_else(|e| {
                    failed += 1;
                    json!({"point": id, "ok": false, "error": e})
                });
                eprintln!("push check: {id}: {}", serde_json::to_string(&row["tally"]).unwrap_or_default());
                if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&out) {
                    let _ = writeln!(f, "{row}");
                }
            }
            let _ = fs::remove_dir_all(&work);
            i32::from(failed > 0)
        }
        _ => {
            eprintln!("{PUSH_USAGE}");
            2
        }
    }
}
