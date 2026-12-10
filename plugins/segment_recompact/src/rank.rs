//! Recall by query: search what compaction removed, best answer first.
//!
//! The first ranking counted matched terms and occurrences. On real calls the median query
//! matched 764 records and showed 12; in 22 of 96 the shown excerpts held fewer than half of the
//! query's words, and a third of the queries used `OR` or a question's filler words as terms.
//! This ranking scores a record by the rarity of the terms it holds (so a hit with the one rare
//! id beats a hit with three common words), rewards terms that sit close together, and shows the
//! excerpt that holds the most of them. Two things follow other harnesses: a record that is the
//! answer to an earlier recall is ranked below the record it quoted (Letta), and each hit says
//! whether a later record changed the file it is about or ran the same call again (Amp).
//! `recall_file` answers "what happened to this file" as a timeline.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use serde_json::Value;

use crate::{
    call_key, content, human_queued_text, is_ground, is_human_queued, lineage_files, load_jsonl_soft,
    payload_of, rec_type, rec_uuid, record_kind, short_id, stem_of, text_visible, truncate, truthy,
    RecallCtx, RECALL_CHUNK_CHARS,
};

/// Filler of a question typed as a query. Dropped only when other terms remain.
const STOPWORDS: &[&str] = &[
    "a", "an", "and", "about", "are", "as", "at", "be", "by", "did", "do", "does", "for", "from", "happened",
    "has", "have", "how", "in", "is", "it", "its", "not", "of", "on", "or", "that", "the", "this", "to", "was",
    "we", "were", "what", "when", "where", "which", "who", "why", "with",
];
const MAX_TERMS: usize = 16;
const WINDOW: usize = 300;

/// Query terms, lowercased: words, and "quoted phrases" kept whole. Filler words go when a term
/// with meaning remains.
pub fn query_terms(q: &str) -> Vec<String> {
    let mut terms: Vec<(String, bool)> = Vec::new();
    let mut rest = q.trim();
    while !rest.is_empty() {
        if let Some(stripped) = rest.strip_prefix('"') {
            let end = stripped.find('"').unwrap_or(stripped.len());
            let t = stripped[..end].trim().to_lowercase();
            if !t.is_empty() {
                terms.push((t, true));
            }
            rest = stripped.get(end + 1..).unwrap_or("").trim_start();
        } else {
            let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
            let t = rest[..end]
                .trim_matches(|c: char| matches!(c, ',' | ';' | '?' | '(' | ')' | '`' | '\''))
                .to_lowercase();
            if t.len() >= 2 {
                terms.push((t, false));
            }
            rest = rest[end..].trim_start();
        }
    }
    let meaningful = terms.iter().any(|(t, quoted)| *quoted || !STOPWORDS.contains(&t.as_str()));
    let mut out: Vec<String> = Vec::new();
    for (t, quoted) in terms {
        if meaningful && !quoted && STOPWORDS.contains(&t.as_str()) {
            continue;
        }
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out.truncate(MAX_TERMS);
    out
}

fn ts_of(r: &Value) -> &str {
    r.get("timestamp").and_then(|v| v.as_str()).unwrap_or("")
}

fn ts_short(ts: &str) -> String {
    ts.get(..16).unwrap_or(ts).replace('T', " ")
}

fn record_text(r: &Value) -> String {
    if is_human_queued(r) {
        human_queued_text(r)
    } else {
        payload_of(std::slice::from_ref(r)).text
    }
}

struct FileEvent {
    path: String,
    ts: String,
    id: String,
    action: &'static str,
    detail: String,
    removed: bool,
    /// The record that holds the call's result (for a read, the file's text).
    result: Option<String>,
}

/// What the session did, in time order, as far as a later record can revise an earlier one.
struct History {
    /// tool_use id -> (tool, input)
    calls: HashMap<String, (String, Value)>,
    files: Vec<FileEvent>,
    /// call key -> (time, result record)
    runs: HashMap<String, Vec<(String, String)>>,
    /// Records that are a recall call or its answer.
    recall_answers: HashSet<String>,
}

fn one_line(s: &str, n: usize) -> String {
    truncate(&s.split_whitespace().collect::<Vec<_>>().join(" "), n)
}

fn is_recall_call(name: &str, input: &Value) -> bool {
    name.ends_with("recall")
        || (name == "Bash"
            && input.get("command").and_then(|v| v.as_str()).is_some_and(|c| c.contains("recompact recall")))
}

impl History {
    fn build(records: &[&Value], visible: &HashSet<String>) -> History {
        let mut h = History { calls: HashMap::new(), files: Vec::new(), runs: HashMap::new(), recall_answers: HashSet::new() };
        let mut recall_calls: HashSet<String> = HashSet::new();
        let mut event_of: HashMap<String, usize> = HashMap::new();
        let blocks =|r: &Value| -> Vec<Value> { content(r).and_then(|c| c.as_array()).cloned().unwrap_or_default() };
        for r in records {
            if rec_type(r) != "assistant" {
                continue;
            }
            let uuid = rec_uuid(r).unwrap_or("");
            for b in blocks(r) {
                if b.get("type").and_then(|v| v.as_str()) != Some("tool_use") {
                    continue;
                }
                let (Some(id), Some(name)) = (b.get("id").and_then(|v| v.as_str()), b.get("name").and_then(|v| v.as_str())) else {
                    continue;
                };
                let input = b.get("input").cloned().unwrap_or(Value::Null);
                if is_recall_call(name, &input) {
                    recall_calls.insert(id.to_string());
                    h.recall_answers.insert(uuid.to_string());
                }
                let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("");
                let path = if s("file_path").is_empty() { s("notebook_path") } else { s("file_path") };
                let event = match name {
                    "Read" => Some(("read", String::new())),
                    "Edit" | "MultiEdit" | "NotebookEdit" => Some((
                        "edited",
                        match (s("old_string"), s("new_string")) {
                            ("", "") => String::new(),
                            (old, new) => format!("`{}` → `{}`", one_line(old, 70), one_line(new, 70)),
                        },
                    )),
                    "Write" => Some(("written", format!("{} chars", s("content").chars().count()))),
                    _ => None,
                };
                if let (Some((action, detail)), false) = (event, path.is_empty()) {
                    event_of.insert(id.to_string(), h.files.len());
                    h.files.push(FileEvent {
                        result: None,
                        path: path.to_string(),
                        ts: ts_of(r).to_string(),
                        id: short_id(uuid).to_string(),
                        action,
                        detail,
                        removed: !visible.contains(uuid),
                    });
                }
                h.calls.insert(id.to_string(), (name.to_string(), input));
            }
        }
        for r in records {
            if rec_type(r) != "user" {
                continue;
            }
            let uuid = rec_uuid(r).unwrap_or("");
            for b in blocks(r) {
                if b.get("type").and_then(|v| v.as_str()) != Some("tool_result") {
                    continue;
                }
                let Some(id) = b.get("tool_use_id").and_then(|v| v.as_str()) else { continue };
                if recall_calls.contains(id) {
                    h.recall_answers.insert(uuid.to_string());
                }
                if let Some(e) = event_of.get(id).and_then(|i| h.files.get_mut(*i)) {
                    e.result = Some(short_id(uuid).to_string());
                }
                if let Some(key) = h.calls.get(id).and_then(|(name, input)| call_key(name, input)) {
                    h.runs.entry(key).or_default().push((ts_of(r).to_string(), short_id(uuid).to_string()));
                }
            }
        }
        h.files.sort_by(|a, b| a.ts.cmp(&b.ts));
        for runs in h.runs.values_mut() {
            runs.sort();
        }
        h
    }

    /// The calls a record makes or answers.
    fn calls_of<'a>(&'a self, r: &Value) -> Vec<&'a (String, Value)> {
        let field = if rec_type(r) == "assistant" { "id" } else { "tool_use_id" };
        content(r)
            .and_then(|c| c.as_array())
            .into_iter()
            .flatten()
            .filter_map(|b| b.get(field).and_then(|v| v.as_str()))
            .filter_map(|id| self.calls.get(id))
            .collect()
    }

    /// Did a later record change what this one is about?
    fn later(&self, r: &Value) -> Option<String> {
        let (ts, me) = (ts_of(r), short_id(rec_uuid(r).unwrap_or("")));
        if ts.is_empty() {
            return None;
        }
        let mut notes: Vec<String> = Vec::new();
        for (name, input) in self.calls_of(r) {
            let path = input.get("file_path").or_else(|| input.get("notebook_path")).and_then(|v| v.as_str());
            if let Some(path) = path {
                let changes: Vec<&FileEvent> = self
                    .files
                    .iter()
                    .filter(|e| e.path == path && e.action != "read" && e.ts.as_str() > ts && e.id != me)
                    .collect();
                if let Some(last) = changes.last() {
                    let base = path.rsplit('/').next().unwrap_or(path);
                    notes.push(format!(
                        "`{base}` was changed {} time(s) after this; latest {} at {}",
                        changes.len(),
                        last.id,
                        ts_short(&last.ts)
                    ));
                    continue;
                }
            }
            if rec_type(r) != "user" || matches!(name.as_str(), "Edit" | "Write" | "MultiEdit" | "NotebookEdit") {
                continue;
            }
            let later: Vec<&(String, String)> = call_key(name, input)
                .and_then(|k| self.runs.get(&k))
                .into_iter()
                .flatten()
                .filter(|(t, id)| t.as_str() > ts && id != me)
                .collect();
            if let Some((t, id)) = later.last() {
                notes.push(format!("the same {name} call ran {} more time(s) after this; latest result {id} at {}", later.len(), ts_short(t)));
            }
        }
        notes.dedup();
        (!notes.is_empty()).then(|| notes.join("; "))
    }
}

/// The session's history for a query: the records to search, and every record for revisions.
struct Searchable {
    files: usize,
    /// (file order, session id, record): ground-truth copies of what the session no longer shows.
    removed: Vec<(usize, String, Value)>,
    history: History,
    /// A source this session's summaries point at that no longer exists.
    missing_sources: usize,
}

fn start_file(ctx: &RecallCtx, session: Option<&str>) -> Result<PathBuf, String> {
    match session.or(ctx.session.as_deref()) {
        Some(s) => ctx
            .session_file(s)
            .ok_or_else(|| format!("no session {s:?} under {} or any sibling project dir", ctx.dir.display())),
        None => Err("this recall server does not know which session you are in, so it cannot tell \
                     what compaction removed from it; pass session=<session id>."
            .into()),
    }
}

fn searchable(ctx: &RecallCtx, session: Option<&str>) -> Result<Searchable, String> {
    let start = start_file(ctx, session)?;
    let files = lineage_files(&start);
    let start_records = load_jsonl_soft(&start)?;
    // The text the session already shows is not a search result. Only the active path shows: a
    // compaction in place (`session.compact`) leaves its originals before the boundary, in this
    // same file.
    let (active, _) = crate::select_active(start_records.clone());
    let visible: HashSet<String> = active
        .iter()
        .filter(|r| text_visible(r))
        .filter_map(rec_uuid)
        .map(str::to_string)
        .collect();
    // A compaction in place writes the rows it keeps again under new uuids; their originals
    // before the boundary are still on screen.
    let visible_text: HashSet<String> = active
        .iter()
        .filter(|r| text_visible(r) && matches!(rec_type(r), "user" | "assistant"))
        .map(|r| payload_of(std::slice::from_ref(r)).text)
        .filter(|t| !t.is_empty())
        .collect();
    let known = crate::history_uuids(&start_records);
    let sources: HashMap<&str, &Value> = start_records
        .iter()
        .filter_map(|r| r.get("recompactProvenance"))
        .filter_map(|p| p.get("sourceSessionId").and_then(|v| v.as_str()).map(|s| (s, p)))
        .collect();
    let missing_sources = sources.values().filter(|p| crate::resolve_source(p).is_none()).count();
    let mut seen: HashSet<String> = HashSet::new();
    let mut any: HashMap<String, Value> = HashMap::new();
    let mut removed = Vec::new();
    for (fi, f) in files.iter().enumerate() {
        let Ok(records) = load_jsonl_soft(f) else { continue };
        let sid = stem_of(f);
        for r in records {
            let Some(u) = rec_uuid(&r).map(str::to_string) else { continue };
            // Only this session's own history: an ancestor file also holds turns written after
            // the twin was cut, and a branch's parent holds turns after the branch point.
            if !known.contains(&u) {
                continue;
            }
            if truthy(&r, "recompactSynthetic") || truthy(&r, "recompactPreamble") || truthy(&r, "recompactLedger") {
                continue;
            }
            // Calls and file paths survive masking, so any copy serves the history.
            if !any.contains_key(&u) || is_ground(&r) {
                any.insert(u.clone(), r.clone());
            }
            if !is_ground(&r) || visible.contains(&u) || !seen.insert(u) {
                continue;
            }
            if rec_type(&r) == "attachment" && !is_human_queued(&r) {
                continue;
            }
            if matches!(rec_type(&r), "user" | "assistant") && !is_human_queued(&r) {
                let text = payload_of(std::slice::from_ref(&r)).text;
                if !text.is_empty() && visible_text.contains(&text) {
                    continue;
                }
            }
            removed.push((fi, sid.clone(), r));
        }
    }
    let mut all: Vec<&Value> = any.values().collect();
    all.sort_by(|a, b| ts_of(a).cmp(ts_of(b)));
    let history = History::build(&all, &visible);
    Ok(Searchable { files: files.len(), removed, history, missing_sources })
}

/// The stretch of `lower` (at most `WINDOW` bytes) that holds the most term weight: its start,
/// and which terms it holds.
fn best_window(lower: &str, terms: &[String], idf: &[f64]) -> (usize, u32) {
    let mut at: Vec<(usize, usize)> = Vec::new();
    for (t, term) in terms.iter().enumerate() {
        at.extend(lower.match_indices(term.as_str()).take(24).map(|(i, _)| (i, t)));
    }
    at.sort();
    let (mut best, mut best_score) = ((at.first().map_or(0, |p| p.0), 0u32), -1.0);
    for i in 0..at.len() {
        let (mut mask, mut score) = (0u32, 0.0);
        for &(pos, t) in &at[i..] {
            if pos + terms[t].len() > at[i].0 + WINDOW {
                break;
            }
            if mask & (1 << t) == 0 {
                mask |= 1 << t;
                score += idf[t];
            }
        }
        if score > best_score {
            best_score = score;
            best = (at[i].0, mask);
        }
    }
    best
}

/// `WINDOW` bytes of `text` from a little before `from`, whitespace collapsed.
fn snippet_at(text: &str, from: usize) -> String {
    // `from` is an offset in the lowercased text; the two differ only around rare non-ASCII
    // letters, so settle on the nearest character boundaries.
    let mut start = from.saturating_sub(40).min(text.len());
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let mut end = (start + WINDOW + 60).min(text.len());
    while end < text.len() && !text.is_char_boundary(end) {
        end += 1;
    }
    let body = text[start..end].split_whitespace().collect::<Vec<_>>().join(" ");
    format!("{}{}{}", if start > 0 { "…" } else { "" }, body, if end < text.len() { "…" } else { "" })
}

struct Hit {
    mask: u32,
    score: f64,
    file: usize,
    session: String,
    record: Value,
    window: usize,
    recall_answer: bool,
}

/// Search the originals of everything compaction took out of this session's view: records its
/// summaries replaced, originals of masked records, and older generations' material. Records the
/// session still shows verbatim are skipped — the model can already see them.
pub fn recall_query(ctx: &RecallCtx, query: &str, session: Option<&str>, limit: usize) -> Result<String, String> {
    let terms = query_terms(query);
    if terms.is_empty() {
        return Err("query is empty: pass words or \"a quoted phrase\" to search for.".into());
    }
    let s = searchable(ctx, session)?;
    let searched = s.removed.len();
    let gone = if s.missing_sources > 0 {
        format!(" {} original transcript(s) behind this session's summaries no longer exist and could not be searched.", s.missing_sources)
    } else {
        String::new()
    };

    // Pass 1: which terms each record holds.
    let mut df = vec![0usize; terms.len()];
    let mut hits: Vec<Hit> = Vec::new();
    for (file, session, record) in s.removed {
        let text = record_text(&record);
        if text.is_empty() {
            continue;
        }
        let lower = text.to_lowercase();
        let mut mask = 0u32;
        for (t, term) in terms.iter().enumerate() {
            if lower.contains(term.as_str()) {
                mask |= 1 << t;
                df[t] += 1;
            }
        }
        if mask == 0 {
            continue;
        }
        let recall_answer = rec_uuid(&record).is_some_and(|u| s.history.recall_answers.contains(u));
        hits.push(Hit { mask, score: 0.0, file, session, record, window: 0, recall_answer });
    }
    if hits.is_empty() {
        return Ok(format!(
            "no match for {query:?} among {searched} record(s) compaction removed from view (searched {} transcript(s) of this session's lineage).{gone} \
             Try fewer or different words; exact identifiers work best.",
            s.files
        ));
    }

    // Rarity: a term few records hold says more than one most records hold.
    let idf: Vec<f64> = df.iter().map(|&d| (1.0 + searched as f64 / d.max(1) as f64).ln()).collect();
    let weight = |mask: u32| -> f64 { (0..terms.len()).filter(|t| mask & (1 << t) != 0).map(|t| idf[t]).sum() };
    for h in hits.iter_mut() {
        h.score = weight(h.mask);
    }
    let by_score = |a: &Hit, b: &Hit| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.file.cmp(&b.file))
            .then_with(|| ts_of(&b.record).cmp(ts_of(&a.record)))
    };
    hits.sort_by(by_score);
    // Pass 2, for the best candidates: terms close together count again, and an earlier recall
    // answer goes below the record it quoted.
    let refine = (limit * 6).max(60).min(hits.len());
    for h in hits[..refine].iter_mut() {
        let lower = record_text(&h.record).to_lowercase();
        let (window, near) = best_window(&lower, &terms, &idf);
        h.window = window;
        h.score += 0.6 * weight(near);
    }
    for h in hits.iter_mut() {
        if h.recall_answer {
            h.score *= 0.3;
        }
    }
    hits[..refine].sort_by(by_score);

    let total = hits.len();
    let full = (1u32 << terms.len()) - 1;
    let all_terms = hits.iter().filter(|h| h.mask == full).count();
    let mut out = if terms.len() > 1 {
        format!(
            "{total} record(s) that compaction removed hold a term of {query:?}; {all_terms} hold all {} ({} transcript(s) searched){}:\n",
            terms.len(),
            s.files,
            if total > limit { format!("; best {limit} shown") } else { String::new() }
        )
    } else {
        format!(
            "{total} match(es) for {query:?} in what compaction removed ({} transcript(s) searched){}:\n",
            s.files,
            if total > limit { format!("; best {limit} shown") } else { String::new() }
        )
    };
    for h in hits.into_iter().take(limit) {
        let r = &h.record;
        let u = rec_uuid(r).unwrap_or("????????");
        let text = record_text(r);
        let matched = h.mask.count_ones() as usize;
        out.push_str(&format!(
            "- {} · {} · {} · session {}{}{}: {}\n",
            short_id(u),
            record_kind(r),
            ts_short(ts_of(r)),
            short_id(&h.session),
            if matched < terms.len() { format!(" ({matched}/{} terms)", terms.len()) } else { String::new() },
            if h.recall_answer { " · an earlier recall answer" } else { "" },
            snippet_at(&text, h.window)
        ));
        if let Some(later) = s.history.later(r) {
            out.push_str(&format!("  ↳ later: {later}\n"));
        }
        if out.chars().count() > RECALL_CHUNK_CHARS - 400 {
            out.push_str("… (budget reached; narrow the query)\n");
            break;
        }
    }
    if !gone.is_empty() {
        out.push_str(gone.trim_start());
        out.push('\n');
    }
    // A query that names a file the session touched: its timeline is one call away.
    for term in terms.iter().filter(|t| t.contains('/') || t.contains('.')) {
        let mut touched: Vec<&str> = s
            .history
            .files
            .iter()
            .filter(|e| path_matches(&e.path.to_lowercase(), term))
            .map(|e| e.path.as_str())
            .collect();
        let events = touched.len();
        touched.sort();
        touched.dedup();
        if let [path] = touched[..] {
            out.push_str(&format!("`{path}` has {events} read/edit/write event(s) in this session's history: recall(file=\"{path}\") lists them.\n"));
        }
    }
    out.push_str("recall(selector=\"<id>\") returns any of these in full.");
    Ok(out)
}

fn path_matches(path: &str, wanted: &str) -> bool {
    let wanted = wanted.trim_start_matches("./");
    path == wanted
        || path.ends_with(&format!("/{wanted}"))
        || (wanted.starts_with('/') && wanted.ends_with(&format!("/{}", path.trim_start_matches("./"))))
}

/// What happened to one file across the session's whole history: every read, edit and write of
/// it, oldest first, with the id of each record.
pub fn recall_file(ctx: &RecallCtx, path: &str, session: Option<&str>) -> Result<String, String> {
    let wanted = path.trim().trim_matches(|c| matches!(c, '`' | '"' | '\''));
    if wanted.is_empty() {
        return Err("file is empty: pass a path, or the end of one (src/x.rs).".into());
    }
    let s = searchable(ctx, session)?;
    let mut paths: Vec<&str> = s.history.files.iter().map(|e| e.path.as_str()).filter(|p| path_matches(p, wanted)).collect();
    paths.sort();
    paths.dedup();
    if paths.is_empty() {
        return Ok(format!(
            "no Read, Edit or Write of a file matching {wanted:?} in this session's history ({} transcript(s)). \
             recall(query=\"{wanted}\") searches for the name in everything else compaction removed.",
            s.files
        ));
    }
    if paths.len() > 1 && !paths.contains(&wanted) {
        let mut out = format!("{wanted:?} matches {} files in this session's history; ask for one:\n", paths.len());
        for p in paths.iter().take(20) {
            let n = s.history.files.iter().filter(|e| e.path == *p).count();
            out.push_str(&format!("- {p} ({n} event(s))\n"));
        }
        return Ok(out);
    }
    let target = if paths.contains(&wanted) { wanted } else { paths[0] };
    let events: Vec<&FileEvent> = s.history.files.iter().filter(|e| e.path == target).collect();
    let count = |a: &str| events.iter().filter(|e| e.action == a).count();
    let mut out = format!(
        "{target}: {} read(s), {} edit(s), {} write(s) in this session's history, {} to {}.\n",
        count("read"),
        count("edited"),
        count("written"),
        ts_short(&events[0].ts),
        ts_short(&events[events.len() - 1].ts)
    );
    // Changes say what happened; reads only say when it was looked at. Oldest first, and when
    // there are too many, the first few and the latest.
    const HEAD: usize = 4;
    const TAIL: usize = 22;
    let skip = events.len().saturating_sub(HEAD + TAIL);
    for (i, e) in events.iter().enumerate() {
        if skip > 0 && i == HEAD {
            out.push_str(&format!("… {skip} more event(s) …\n"));
        }
        if skip > 0 && i >= HEAD && i < HEAD + skip {
            continue;
        }
        let text = match (&e.result, e.action) {
            (Some(id), "read") => format!(" · the text read is {id}"),
            _ => String::new(),
        };
        out.push_str(&format!(
            "- {} · {} · {}{}{}{}\n",
            e.id,
            e.action,
            ts_short(&e.ts),
            text,
            if e.removed { "" } else { " · still in view" },
            if e.detail.is_empty() { String::new() } else { format!(": {}", e.detail) }
        ));
    }
    out.push_str("recall(selector=\"<id>\") returns any of these records in full.");
    Ok(out)
}
