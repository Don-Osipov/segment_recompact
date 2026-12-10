//! The working-state block: the last text a session resumed into a twin reads, so it can act at
//! once. Built mechanically from raw records, never from summary prose: summarizers invent open
//! to-dos and pending asks (68-86% unsupported in 2610.20927), and a rule restated right before
//! the task is broken 1.7% of the time against 32.8% when it sits far back (2612.09551).
//!
//! What it fixes, from the 2026-12-10 forensics of 182 resumed twins:
//! - orientation questions in the first 3 prompts at 13% (29% at generation 10+) against 4%;
//! - "standing instructions" that were questions or context-free answers ("yes keep my oct29
//!   answer") for 40+ generations, while a rule set in a plan file was missing (734eafd1);
//! - background work carried as fake user turns ("background command `?`"), schedules never
//!   named, and 17% of resumes opening with ListAgents / TaskList / CronList.
//!
//! The state is a fold over records. Each assembly stamps the fold's result on the preamble
//! (`recompactState`), and the next generation resumes the fold from the stamp over only the
//! records after that preamble, so the block covers the whole raw history of a chain without
//! re-reading it. A chain made before the stamp existed is walked once through its sources.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{json, Map, Value};

use crate::brief::{
    branch_created, commands_run, commit_lines, common_dir, format_utc, human_words, is_real_assistant,
    parse_ts, pr_number_after, pr_urls, relative_to, sentences, tool_result_texts,
};
use crate::{content, delivered_kind, is_genuine_user, is_human_queued, human_queued_text, rec_type, truthy, user_text};

/// `RECOMPACT_STATE=0` assembles the old brief instead (A/B and rollback).
pub fn enabled() -> bool {
    std::env::var("RECOMPACT_STATE").map_or(true, |v| v != "0")
}

const STAMP_VERSION: u64 = 1;

// ------------------------------------------------------------------------------------ the fold

#[derive(Clone, Debug, Default)]
struct Ask {
    ts: i64,
    text: String,
}

#[derive(Clone, Debug, Default)]
struct Rule {
    ts: i64,
    first_ts: i64,
    times: u32,
    text: String,
    answering: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct Decision {
    ts: i64,
    question: String,
    answer: String,
    via: String,
}

#[derive(Clone, Debug, Default)]
struct Doc {
    path: String,
    named_by_human: i64,
    reads: u32,
    edits: u32,
    last_read: i64,
    last_edit: i64,
    /// Rule lines as last seen (newest read or write first), with the time they were seen.
    lines: Vec<String>,
    lines_ts: i64,
}

#[derive(Clone, Debug, Default)]
struct Task {
    id: String,
    /// shell | monitor | agent
    kind: String,
    desc: String,
    /// The whole command (shell, monitor), or the helper's type, model and isolation.
    detail: String,
    launched: i64,
    /// running | completed | failed | killed | stopped | finished | waiting | expired
    status: String,
    ended: i64,
    note: String,
    last_event: i64,
    expires: i64,
    last_message: i64,
}

#[derive(Clone, Debug, Default)]
struct Cron {
    id: String,
    schedule: String,
    human: String,
    recurring: bool,
    durable: bool,
    prompt: String,
    created: i64,
    deleted: i64,
    last_fire: i64,
    max_age_ms: i64,
}

#[derive(Clone, Debug, Default)]
struct FileTouch {
    roles: Vec<String>,
    count: u32,
    ts: i64,
}

#[derive(Clone, Debug, Default)]
struct Pr {
    state: String,
    ts: i64,
}

#[derive(Clone, Debug, Default)]
pub struct State {
    asks: Vec<Ask>,
    rules: Vec<Rule>,
    decisions: Vec<Decision>,
    docs: BTreeMap<String, Doc>,
    tasks: BTreeMap<String, Task>,
    crons: BTreeMap<String, Cron>,
    files: BTreeMap<String, FileTouch>,
    commits: Vec<(i64, String, String)>,
    branches: Vec<(i64, String)>,
    prs: BTreeMap<String, Pr>,
    /// The agent's last message to the human, verbatim (tail), and when.
    last_text: Option<(i64, String)>,
    /// Messages since the human last wrote (for promises), newest last.
    texts_since_human: Vec<(i64, String)>,
    /// The last tool call after the last message: when, what, how it ended.
    last_action: Option<(i64, String, String)>,
    last_human: i64,
    /// A question tool the human has not answered (an AskUserQuestion with no result yet).
    pending_question: Option<(i64, String)>,
    /// When each listing tool last ran: TaskList, ListAgents, CronList.
    listed: BTreeMap<String, i64>,
    clock: i64,
    /// Tool calls waiting for their result (not carried across generations).
    pending: HashMap<String, (String, Value, i64)>,
}

// ------------------------------------------------------------------------------- small helpers

fn ts_of(r: &Value) -> Option<i64> {
    r.get("timestamp").and_then(|v| v.as_str()).and_then(parse_ts)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// At most `n` chars, cut at a char boundary, with an ellipsis.
fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// The last `n` chars, with a leading ellipsis when cut.
fn tail(s: &str, n: usize) -> String {
    let count = s.chars().count();
    if count <= n {
        return s.to_string();
    }
    let mut out = String::from("…");
    out.extend(s.chars().skip(count - n + 1));
    out
}

fn short_time(ts: i64) -> String {
    // "2026-12-10 14:25 UTC" → "2026-12-10 14:25"
    format_utc(ts).trim_end_matches(" UTC").to_string()
}

fn age(secs: i64) -> String {
    let s = secs.max(0);
    if s < 90 * 60 {
        format!("{}m", s / 60)
    } else if s < 48 * 3600 {
        format!("{}h {:02}m", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d {}h", s / 86400, (s % 86400) / 3600)
    }
}

fn result_of(r: &Value) -> Vec<(String, String, bool)> {
    tool_result_texts(r)
}

/// Lowercase words without markdown, for "is this a quote" comparisons.
fn plain_words(s: &str) -> String {
    s.chars()
        .filter(|c| !matches!(c, '*' | '`' | '_' | '"' | '“' | '”'))
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Words that carry content, for "is this the same rule again" comparisons.
fn content_words(s: &str) -> HashSet<String> {
    const STOP: &[&str] = &[
        "the", "and", "for", "that", "this", "with", "you", "your", "are", "was", "but", "not", "have", "has", "from",
        "they", "them", "then", "than", "its", "it's", "our", "can", "will", "just", "about", "what", "when", "all",
        "any", "there", "here", "into", "out", "also", "please", "dont", "don't", "lets", "let's",
    ];
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| w.len() >= 3 && !STOP.contains(w))
        .map(str::to_string)
        .collect()
}

fn overlap(a: &HashSet<String>, b: &HashSet<String>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    a.intersection(b).count() as f64 / a.len().min(b.len()) as f64
}

// ------------------------------------------------------------------- what the human typed

/// Prompts recompact itself types into claude (the launcher's kick and restore prompts) and
/// deliveries from other automation that land on the user channel. They are not the human's words.
pub fn is_injected_prompt(text: &str) -> bool {
    let t = text.trim_start();
    t.starts_with("Recompact compacted this session")
        || t.starts_with("Continue the work from where you left off")
        || t.contains(crate::ORIENT_MARKER)
        || t.starts_with("<cross-session-message")
        || t.starts_with("<agent-message")
        || t.starts_with("<teammate-message")
        || t.starts_with("<task-notification")
        || t.starts_with("[Request interrupted")
        || t.starts_with("<command-name>")
        || t.starts_with("<local-command")
}

/// The human's words in a user-channel record, or None when the record is not the human's.
pub(crate) fn human_text(r: &Value) -> Option<String> {
    let raw = if is_human_queued(r) {
        human_queued_text(r)
    } else if is_genuine_user(r) && !truthy(r, "recompactPreamble") {
        user_text(r)
    } else {
        return None;
    };
    if is_injected_prompt(&raw) {
        return None;
    }
    let words = human_words(&raw);
    let t = words.trim();
    if t.is_empty() || t.starts_with("[recompact:") {
        return None;
    }
    Some(t.to_string())
}

const FILLER: &[&str] = &[
    "ok so ", "ok ", "okay ", "ok, ", "so ", "and ", "also ", "but ", "please ", "yes ", "yes, ", "yeah ", "yeah, ",
    "alright ", "and also ", "also, ", "then ", "actually ", "btw ", "oh ", "hmm ", "well ", "great ", "great, ",
    "cool ", "cool, ", "thanks ", "thanks, ", "perfect ", "perfect, ", "nice ", "nice, ", "sure ", "sure, ",
    "i mean ", "tbh ", "like ", "wait ", "wait, ", "honestly ", "also i ", "and i ", "for now ", "for now, ",
];

fn strip_filler(s: &str) -> String {
    let mut lower = s.trim().to_lowercase();
    loop {
        let before = lower.len();
        for f in FILLER {
            if let Some(rest) = lower.strip_prefix(f) {
                lower = rest.trim_start().to_string();
            }
        }
        if lower.len() == before {
            return lower;
        }
    }
}

const QUESTION_OPENINGS: &[&str] = &[
    "what", "whats", "how ", "how's", "hows ", "why", "where", "when ", "which", "who ", "whose", "can you",
    "could you", "would you", "will you", "do you", "does ", "did ", "is it", "is there", "is this", "is that",
    "are we", "are you", "are there", "are they", "should i", "should we", "shall we", "have we", "have you",
    "has ", "was ", "were ", "any idea", "anything else", "so given this", "given this", "wait what", "am i",
    "dont we", "don't we", "dont you", "don't you", "dont they", "don't they", "isnt", "isn't", "wouldnt",
    "wouldn't", "shouldnt we", "shouldn't we", "can we", "could we", "do we", "did we", "what about", "how about",
    "why not", "is there", "aren't", "arent", "waht", "wat ", "do y", "how ", "so do", "so what", "so how",
];

const EXPLAIN_OPENINGS: &[&str] = &[
    "this is because", "because", "that's because", "thats because", "it seems", "it looks", "i see", "i saw",
    "i was ", "i'm not sure", "im not sure", "not sure", "i wonder", "i guess", "here is", "here's", "fyi",
    "i don't know", "i dont know", "i don't understand", "i dont understand", "i don't think", "i dont think",
    "i don't get", "i dont get", "i don't see", "i dont see", "i doubt", "i really doubt",
];

/// Phrases that make a sentence binding on their own, wherever they appear.
const RULE_STRONG: &[&str] = &[
    "without asking", "without my ", "without checking with me", "ask me before", "check with me before",
    "should never", "must not", "mustn't", "must never", "never ever", "don't ever", "dont ever", "out of scope",
    "as a draft", "leave it alone", "leave that alone", "don't touch", "dont touch", "do not touch",
    "do not merge", "don't merge", "dont merge", "do not push", "don't push", "dont push", "not allowed",
    "is forbidden", "non negotiable", "non-negotiable", "has to happen", "i told you", "be careful",
    "careful not to", "no matter what", "under no circumstances", "at all costs", "shouldn't be", "should not be",
    "shouldnt be", "shoudnt be",
];

/// "Make sure" sets a rule when it reaches past the task at hand ("make sure this works across all
/// query types", "make sure we are not overengineering"); "make sure it's been fixed" is a task.
const MAKE_SURE_REACH: &[&str] = &[
    " all ", " every", " any ", "always", "never", " not ", " no ", "across", " each ", "whenever", "don't", "dont ",
];

/// Openings that make a sentence a standing instruction, after filler. "I want you to …" is not
/// one: in the owner's sessions it opened a one-off task in every case read by hand.
const RULE_OPENINGS: &[&str] = &[
    "don't", "dont ", "do not", "never", "always", "be sure", "stop ", "avoid", "no need to",
    "lets not", "let's not", "only use", "only do", "only run", "only touch", "only change", "only ever",
    "from now on", "going forward", "remember", "you must", "you should", "you need to", "you shouldn't",
    "you should not", "you can't", "you cannot", "i don't want", "i dont want", "i'd rather",
    "id rather", "i prefer", "we don't", "we dont", "we never", "we always", "no more", "leave ", "skip ",
    "ask me", "ask before", "check with me", "wait for ", "wait until", "hold off", "stick to", "stay within",
    "keep it ", "keep them ", "keep the ", "keep this ", "keep all ", "keep using", "before you ",
    "before merging", "before pushing", "before committing", "each time", "every time", "whenever",
    "use only", "do it only", "must ",
];

const REQUIREMENT_MODALS: &[&str] = &[
    " should ", " shouldn't ", " shouldnt ", " should not ", " need to ", " needs to ", " have to ", " has to ",
    " must ",
];

/// Words that bind only beside an imperative or a modal: "it never worked" is not a rule.
const RULE_WEAK: &[&str] = &["from now on", "going forward", "always ", "never "];

/// Is this sentence a standing instruction (an imperative, a prohibition, a scope or process
/// rule)? Questions, explanations and fragments are not.
pub fn is_rule_sentence(sentence: &str, end: char) -> bool {
    if end == '?' || sentence.trim_end().ends_with('?') {
        return false;
    }
    // A line of pasted material (a list, a quote, a log) is not the human's instruction.
    let raw = sentence.trim_start();
    if raw.starts_with(['-', '*', '#', '>', '|']) || raw.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    let lower = strip_filler(sentence);
    let words = lower.split_whitespace().count();
    if words < 4 || sentence.len() > 400 {
        return false;
    }
    if QUESTION_OPENINGS.iter().any(|q| lower.starts_with(q)) {
        return false;
    }
    let padded = format!(" {lower} ");
    let strong = RULE_STRONG.iter().any(|c| lower.contains(c))
        || (lower.contains("make sure") && MAKE_SURE_REACH.iter().any(|m| padded.contains(m)));
    if EXPLAIN_OPENINGS.iter().any(|q| lower.starts_with(q)) {
        return strong;
    }
    if strong || RULE_OPENINGS.iter().any(|o| lower.starts_with(o)) {
        return true;
    }
    // A requirement with a subject and a modal ("it should never be post, its by video", "the
    // core system itself should be able to support this cleanly", "we need to support % upfront").
    // A sentence that opens with the modal ("Should a manager's share …") asks instead.
    // The modal binds the agent or the product, not the human ("what i should do", "anything i
    // need to know") and not a go-ahead ("no need to wait").
    // Nor does a modal inside a question or a reason ("what should we do", "why it should be
    // disabled", "hard because … has to …", "whatever you need to").
    let binding_modal = REQUIREMENT_MODALS.iter().any(|m| {
        padded.match_indices(m).any(|(i, _)| {
            let prior: Vec<&str> = padded[..i].split_whitespace().collect();
            let before = prior.last().copied().unwrap_or("");
            let near = &prior[prior.len().saturating_sub(4)..];
            !matches!(before, "i" | "no" | "you'd" | "id" | "i'd")
                && !near.iter().any(|w| {
                    matches!(*w, "what" | "waht" | "why" | "how" | "which" | "whatever" | "whether" | "if" | "think")
                })
                && !prior.contains(&"because")
        })
    });
    let tag_question = lower.ends_with(" right") || lower.ends_with(" no") || lower.ends_with(" or not");
    if words >= 6 && !lower.starts_with("should") && !lower.starts_with("i think") && !tag_question && binding_modal {
        return true;
    }
    // "from now on" / "always" / "never" inside an explanation ("this is because we dont have a
    // way to change from now on only") bind only with an imperative or a modal beside them.
    if !RULE_WEAK.iter().any(|c| lower.contains(c)) {
        return false;
    }
    let modal = [
        "don't", "dont ", "do not", "must", "should", "need to", "have to", "has to", "only ", "keep ", "stop ",
        "use ", "ask ", "leave ", "wait ",
    ];
    modal.iter().any(|m| lower.contains(m))
}

/// A message that asks rather than answers, with or without its question mark.
fn is_question_like(text: &str) -> bool {
    let t = text.trim_end();
    if t.ends_with('?') {
        return true;
    }
    let lower = strip_filler(t);
    QUESTION_OPENINGS.iter().any(|q| lower.starts_with(q))
        || [
            "what do you mean", "waht do you mean", "why do you", "how can we", "how do we", "how does", "whats the",
            "what's the", "what is the", "tell me again", "explain ",
        ]
        .iter()
        .any(|m| lower.contains(m))
}

/// Openings of a short answer to a question the agent asked.
const REPLY_OPENINGS: &[&str] = &[
    "yes", "yeah", "yep", "yup", "no", "nope", "nah", "ok", "okay", "sure", "go ahead", "go for it", "do it",
    "do that", "do both", "both", "neither", "option", "the first", "the second", "the third", "first one",
    "second one", "that one", "sounds good", "agreed", "approve", "approved", "lets do", "let's do", "lets go",
    "let's go", "go with", "keep", "fine", "correct", "right", "exactly", "1", "2", "3", "4", "5", "a)", "b)",
    "just", "send", "go", "proceed", "merge", "ship", "pick", "start", "use", "skip", "drop", "cancel", "wait",
    "hold", "not yet", "later", "for now",
];

fn looks_like_reply(text: &str) -> bool {
    let lower = text.trim().to_lowercase();
    let words = lower.split_whitespace().count();
    if words == 0 || lower.ends_with('?') {
        return false;
    }
    let opener = REPLY_OPENINGS.iter().any(|o| {
        lower.starts_with(o)
            && lower[o.len()..].chars().next().map_or(true, |c| !c.is_alphanumeric())
    });
    (opener && words <= 60) || words <= 3
}

/// Question sentences at the end of an agent message: what a reply answers.
fn questions_in(text: &str) -> Vec<String> {
    let t = tail(text, 1500);
    let qs: Vec<String> = sentences(&t)
        .into_iter()
        .filter(|(s, end)| *end == '?' && s.split_whitespace().count() >= 3)
        .map(|(s, _)| s)
        .collect();
    qs.into_iter().rev().take(2).collect::<Vec<_>>().into_iter().rev().collect()
}

/// List items "N." / "N)" / "**N." in an agent message, by number.
fn numbered_items(text: &str) -> BTreeMap<u32, String> {
    let mut out = BTreeMap::new();
    for line in text.lines() {
        let l = line.trim_start().trim_start_matches(['*', '#', '-', ' ']);
        let digits: String = l.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.is_empty() || digits.len() > 2 {
            continue;
        }
        let rest = &l[digits.len()..];
        if !(rest.starts_with('.') || rest.starts_with(')')) {
            continue;
        }
        if let Ok(n) = digits.parse::<u32>() {
            out.insert(n, clip(&one_line(l.trim_matches('*')), 200));
        }
    }
    out
}

/// Numbers a short reply refers to ("yes to 1 / for 7 …", "option 2").
fn referenced_numbers(reply: &str) -> Vec<u32> {
    let mut out = Vec::new();
    for w in reply.split(|c: char| !c.is_ascii_digit()) {
        if let Ok(n) = w.parse::<u32>() {
            if (1..=20).contains(&n) && !out.contains(&n) {
                out.push(n);
            }
        }
    }
    out
}

/// What a reply answered: the question sentences of the agent's message before it, plus any list
/// items the reply names by number.
fn answered_context(prev: &str, reply: &str) -> Option<String> {
    let mut parts: Vec<String> = questions_in(prev).iter().map(|q| clip(q, 300)).collect();
    let items = numbered_items(prev);
    for n in referenced_numbers(reply).into_iter().take(3) {
        if let Some(item) = items.get(&n) {
            parts.push(item.clone());
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join(" … "))
}

// ------------------------------------------------------------------------ documents of record

fn is_doc_ext(p: &str) -> bool {
    let l = p.to_lowercase();
    l.ends_with(".md") || l.ends_with(".markdown") || l.ends_with(".txt")
}

fn doc_name_hint(p: &str) -> bool {
    let l = p.to_lowercase();
    let base = l.rsplit('/').next().unwrap_or(&l);
    [
        "plan", "handoff", "start-here", "start_here", "rules", "decision", "state", "status", "spec", "brief",
        "runbook", "goal", "design", "roadmap", "todo", "notes", "board", "lead", "readme",
    ]
    .iter()
    .any(|k| base.contains(k))
        || l.contains("/memory/")
}

/// 3 for a file whose name says it is the session's brief or rules, 1 for a working note, 0 else.
fn doc_name_strength(p: &str) -> i64 {
    let l = p.to_lowercase();
    let base = l.rsplit('/').next().unwrap_or(&l);
    if ["start-here", "start_here", "handoff", "plan", "rules", "decision", "goals", "agents.md", "claude.md"]
        .iter()
        .any(|k| base.contains(k))
    {
        3
    } else if doc_name_hint(p) {
        1
    } else {
        0
    }
}

/// Instruction files Claude Code loads into every session itself: repeating them costs room and
/// adds nothing.
fn is_auto_loaded(p: &str) -> bool {
    let base = p.rsplit('/').next().unwrap_or(p);
    matches!(base, "CLAUDE.md" | "CLAUDE.local.md" | "AGENTS.md" | "MEMORY.md")
        && (p.contains("/.claude/") || !p.contains("/worktrees/"))
}

/// Scratch output (a job's tmp folder, /tmp): what a command printed, not a document.
fn is_scratch(p: &str) -> bool {
    p.starts_with("/tmp/") || p.starts_with("/private/") || p.contains("/tmp/") || p.contains("/.claude/jobs/")
}

/// Path-like tokens in free text: absolute or home-relative, ending in a document extension.
fn doc_paths_in(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for raw in text.split(|c: char| c.is_whitespace() || matches!(c, '`' | '"' | '\'' | '(' | ')' | '<' | '>' | ',' | ';' | '|')) {
        let tok = raw.trim_end_matches(['.', ':', ',', ')', ']']);
        let tok = tok.rsplit('=').next().unwrap_or(tok);
        if (tok.starts_with('/') || tok.starts_with("~/")) && is_doc_ext(tok) && tok.len() < 300 && !out.iter().any(|x| x == tok) {
            out.push(tok.to_string());
        }
    }
    out
}

/// Lines of a document that state a rule or a decision, scored; prefixes from `cat -n`, `grep -n`
/// and Read output removed.
fn rule_lines(text: &str) -> Vec<(u32, String)> {
    let mut out: Vec<(u32, String)> = Vec::new();
    for line in text.lines() {
        let mut l = line.trim_start();
        // Read tool: "   12\t…" or "12→…"; grep -n: "12:…" / "12-…"; sed/cat -n: "    12  …".
        let digits = l.chars().take_while(|c| c.is_ascii_digit()).count();
        if digits > 0 && digits <= 6 {
            let rest = &l[digits..];
            for sep in ["\t", "→", ":", "-", "  "] {
                if let Some(r) = rest.strip_prefix(sep) {
                    l = r;
                    break;
                }
            }
        }
        let l = l.trim();
        if l.len() < 24 || l.len() > 420 || l.starts_with("//") || l.starts_with('{') || l.starts_with("import ") || l.ends_with(';') {
            continue;
        }
        // Words, not paths: `wc -l` lines and file lists name "decisions" only in a path.
        let prose: String = l
            .split_whitespace()
            .filter(|w| !(w.contains('/') && (w.contains('.') || w.matches('/').count() > 1)))
            .collect::<Vec<_>>()
            .join(" ");
        if prose.split_whitespace().count() < 5 {
            continue;
        }
        let lower = prose.to_lowercase();
        let has = |w: &str| {
            lower.match_indices(w).any(|(i, _)| {
                let before = lower[..i].chars().next_back().map_or(true, |c| !c.is_alphanumeric());
                let after = lower[i + w.len()..].chars().next().map_or(true, |c| !c.is_alphanumeric());
                before && after
            })
        };
        let mut score = 0;
        for w in ["decided", "decision", "chose", "rule", "approved", "agreed", "owner", "don", "his", "he said"] {
            if has(w) {
                score += 2;
            }
        }
        for w in ["must", "never", "always", "only", "don't", "do not", "not allowed", "required", "forbidden", "no longer", "instead of", "stop"] {
            if has(w) {
                score += 2;
            }
        }
        // A dated line ("(Nov 11)", "2026-11-11") is a recorded decision.
        let dated = ["(jan ", "(feb ", "(mar ", "(apr ", "(may ", "(jun ", "(jul ", "(aug ", "(sep ", "(oct ", "(nov ", "(dec "]
            .iter()
            .any(|m| lower.contains(m))
            || lower.contains("(20");
        if dated {
            score += 2;
        }
        if score == 0 {
            continue;
        }
        if l.starts_with('-') || l.starts_with('*') || l.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            score += 1;
        }
        if l.contains(['|', '`']) && l.matches('`').count() > 6 {
            score -= 1;
        }
        let s = clip(&one_line(l), 300);
        if !out.iter().any(|(_, x)| x == &s) {
            out.push((score, s));
        }
    }
    out
}

const READ_VERBS: &[&str] = &["cat", "sed", "head", "tail", "grep", "rg", "awk", "nl", "less", "bat", "more"];

// ------------------------------------------------------------------------------- ingestion

fn notif_field<'a>(blk: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let i = blk.find(&open)? + open.len();
    let j = blk[i..].find(&close)?;
    Some(&blk[i..i + j])
}

fn guess_kind(id: &str) -> &'static str {
    if id.len() >= 16 && id.starts_with('a') && id[1..].chars().all(|c| c.is_ascii_hexdigit()) {
        "agent"
    } else {
        "shell"
    }
}

impl State {
    fn bump(&mut self, r: &Value) -> i64 {
        if let Some(t) = ts_of(r) {
            if t > self.clock {
                self.clock = t;
            }
        }
        self.clock
    }

    pub fn ingest_all<'a>(&mut self, records: impl IntoIterator<Item = &'a Value>) {
        for r in records {
            self.ingest(r);
        }
    }

    pub fn ingest(&mut self, r: &Value) {
        // Minted records (summaries, ledgers, preambles) are prose about the past, not the past.
        if truthy(r, "recompactSynthetic") || truthy(r, "recompactLedger") || truthy(r, "recompactPreamble") {
            return;
        }
        let ts = self.bump(r);
        match rec_type(r) {
            "assistant" => self.ingest_assistant(r, ts),
            "user" => {
                if delivered_kind(r) == Some("task_notification") {
                    self.ingest_notifications(&user_text(r), ts);
                } else if let Some(t) = human_text(r) {
                    self.ingest_human(t, ts);
                } else {
                    self.ingest_results(r, ts);
                }
            }
            "attachment" => {
                if is_human_queued(r) {
                    if let Some(t) = human_text(r) {
                        self.ingest_human(t, ts);
                    }
                } else if r.pointer("/attachment/commandMode").and_then(|v| v.as_str()) == Some("task-notification") {
                    let p = r.pointer("/attachment/prompt").and_then(|v| v.as_str()).unwrap_or("");
                    self.ingest_notifications(p, ts);
                }
            }
            "system" => {
                if r.get("subtype").and_then(|v| v.as_str()) == Some("scheduled_task_fire") {
                    if let Some(id) = r.get("taskId").and_then(|v| v.as_str()) {
                        if let Some(c) = self.crons.get_mut(id) {
                            c.last_fire = ts;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn ingest_human(&mut self, text: String, ts: i64) {
        // The agent's message this one follows, if any came after the human's previous message.
        let prev = self
            .last_text
            .as_ref()
            .filter(|(t, _)| *t >= self.last_human)
            .map(|(_, s)| s.clone());
        let context = prev.as_deref().and_then(|p| answered_context(p, &text));
        let is_reply = context.is_some() && looks_like_reply(&text) && !is_question_like(&text);
        if is_reply {
            let d = Decision {
                ts,
                question: context.clone().unwrap_or_default(),
                answer: clip(&one_line(&text), 600),
                via: "reply".into(),
            };
            let dw = content_words(&d.question);
            self.decisions.retain(|o| overlap(&content_words(&o.question), &dw) < 0.8);
            self.decisions.push(d);
            if self.decisions.len() > 30 {
                self.decisions.remove(0);
            }
        }
        // A short answer is a decision only; a longer one can also set rules, which then carry
        // the question they answered.
        if !is_reply || text.split_whitespace().count() > 15 {
            let capped: String = text.chars().take(6000).collect();
            // The human often pastes the agent's own words back to ask about them; a sentence
            // the agent's last message already holds is a quote, not the human's instruction.
            let mut quoted_from = self.last_text.as_ref().map(|(_, t)| plain_words(t)).unwrap_or_default();
            for (_, t) in &self.texts_since_human {
                quoted_from.push(' ');
                quoted_from.push_str(&plain_words(t));
            }
            for (sentence, end) in sentences(&capped) {
                if !is_rule_sentence(&sentence, end) {
                    continue;
                }
                let p = plain_words(&sentence);
                if p.len() >= 20 && quoted_from.contains(&p) {
                    continue;
                }
                let s = clip(&sentence, 300);
                let words = content_words(&s);
                let mut first_ts = ts;
                let mut times = 1;
                // A later statement of the same rule replaces the earlier one.
                self.rules.retain(|o| {
                    let same = o.text == s || overlap(&content_words(&o.text), &words) >= 0.75;
                    if same {
                        first_ts = first_ts.min(o.first_ts);
                        times += o.times;
                    }
                    !same
                });
                self.rules.push(Rule {
                    ts,
                    first_ts,
                    times,
                    text: s,
                    answering: context.clone().map(|c| clip(&c, 300)),
                });
            }
            if self.rules.len() > 60 {
                let drop = self.rules.len() - 60;
                self.rules.drain(..drop);
            }
        }
        for p in doc_paths_in(&text) {
            let d = self.docs.entry(p.clone()).or_insert_with(|| Doc { path: p, ..Doc::default() });
            d.named_by_human = ts;
        }
        self.asks.push(Ask { ts, text: text.clone() });
        if self.asks.len() > 5 {
            self.asks.remove(0);
        }
        self.last_human = ts;
        self.texts_since_human.clear();
        self.pending_question = None;
    }

    fn ingest_assistant(&mut self, r: &Value, ts: i64) {
        let real = is_real_assistant(r);
        let Some(blocks) = content(r).and_then(|c| c.as_array()) else {
            return;
        };
        for b in blocks {
            match b.get("type").and_then(|v| v.as_str()) {
                Some("text") if real => {
                    let t = b.get("text").and_then(|v| v.as_str()).unwrap_or("").trim();
                    if t.is_empty() || t.starts_with("[recompact") || t == "No response requested." {
                        continue;
                    }
                    let kept = tail(t, 4000);
                    self.last_text = Some((ts, kept.clone()));
                    self.texts_since_human.push((ts, kept));
                    if self.texts_since_human.len() > 4 {
                        self.texts_since_human.remove(0);
                    }
                    self.last_action = None;
                }
                Some("tool_use") => {
                    let id = b.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let name = b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
                    let input = b.get("input").cloned().unwrap_or(Value::Null);
                    self.on_tool_use(&name, &input, ts);
                    if real {
                        self.last_action = Some((ts, describe_call(&name, &input), "no result".into()));
                    }
                    self.pending.insert(id, (name, input, ts));
                }
                _ => {}
            }
        }
    }

    fn on_tool_use(&mut self, name: &str, input: &Value, ts: i64) {
        let path = input
            .get("file_path")
            .or_else(|| input.get("notebook_path"))
            .and_then(|v| v.as_str());
        let role = match name {
            "Edit" | "MultiEdit" | "NotebookEdit" => Some("edited"),
            "Write" => Some("written"),
            _ => None,
        };
        if let (Some(p), Some(role)) = (path, role) {
            let f = self.files.entry(p.to_string()).or_default();
            if !f.roles.iter().any(|x| x == role) {
                f.roles.push(role.to_string());
            }
            f.count += 1;
            f.ts = ts;
            if is_doc_ext(p) {
                let d = self.docs.entry(p.to_string()).or_insert_with(|| Doc { path: p.to_string(), ..Doc::default() });
                d.edits += 1;
                d.last_edit = ts;
                if role == "written" {
                    if let Some(c) = input.get("content").and_then(|v| v.as_str()) {
                        set_doc_lines(d, c, ts);
                    }
                }
            }
        }
        if name == "EnterWorktree" {
            if let Some(n) = input.get("name").and_then(|v| v.as_str()) {
                self.branches.push((ts, format!("worktree {n}")));
            }
        }
        if name == "Bash" {
            if let Some(cmd) = input.get("command").and_then(|v| v.as_str()) {
                if let Some(b) = branch_created(cmd) {
                    self.branches.push((ts, b));
                }
            }
        }
        if name == "AskUserQuestion" {
            let qs: Vec<String> = input
                .get("questions")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|q| q.get("question").and_then(|v| v.as_str())).map(str::to_string).collect())
                .unwrap_or_default();
            if !qs.is_empty() {
                self.pending_question = Some((ts, clip(&qs.join(" / "), 600)));
            }
        }
        if self.branches.len() > 30 {
            self.branches.remove(0);
        }
    }

    fn ingest_results(&mut self, r: &Value, ts: i64) {
        let tur = r.get("toolUseResult").cloned().unwrap_or(Value::Null);
        for (id, text, err) in result_of(r) {
            let Some((name, input, _)) = self.pending.remove(&id) else {
                continue;
            };
            if let Some(a) = self.last_action.as_mut() {
                if a.1 == describe_call(&name, &input) {
                    a.2 = if err { format!("error: {}", clip(&one_line(&text), 160)) } else { "ok".into() };
                }
            }
            self.on_result(&name, &input, &text, err, &tur, ts);
        }
    }

    fn on_result(&mut self, name: &str, input: &Value, text: &str, err: bool, tur: &Value, ts: i64) {
        let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
        match name {
            "Bash" => {
                let cmd = s("command");
                if !err {
                    if input.get("run_in_background").and_then(|v| v.as_bool()) == Some(true) || tur.get("backgroundTaskId").is_some() {
                        let id = tur
                            .get("backgroundTaskId")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .or_else(|| after_marker(text, "with ID: "));
                        if let Some(id) = id {
                            self.launch(Task {
                                id,
                                kind: "shell".into(),
                                desc: s("description"),
                                detail: cmd.clone(),
                                launched: ts,
                                status: "running".into(),
                                ..Task::default()
                            });
                        }
                    }
                    for (sha, msg) in commit_lines(text) {
                        self.commits.retain(|(_, x, _)| x != &sha);
                        self.commits.push((ts, sha, msg));
                    }
                    if self.commits.len() > 40 {
                        self.commits.remove(0);
                    }
                    if cmd.contains("gh pr create") {
                        for n in pr_urls(text) {
                            self.prs.insert(n, Pr { state: "opened".into(), ts });
                        }
                    }
                    if let Some(n) = pr_number_after(&cmd, "gh pr merge") {
                        let state = if text.contains("auto-merge") || cmd.contains("--auto") { "auto-merge set" } else { "merged" };
                        self.prs.insert(n, Pr { state: state.into(), ts });
                    }
                    for sub in ["gh pr view", "gh pr checks", "gh pr status"] {
                        if let Some(n) = pr_number_after(&cmd, sub) {
                            let state = if text.contains("MERGED") || text.contains("\"merged\"") {
                                Some("merged")
                            } else if text.contains("CLOSED") {
                                Some("closed")
                            } else if text.contains("OPEN") {
                                Some("open")
                            } else {
                                None
                            };
                            if let Some(st) = state {
                                self.prs.insert(n, Pr { state: st.into(), ts });
                            }
                        }
                    }
                    // A document read through the shell (`sed -n … plan.md`, `grep -n … START-HERE.md`).
                    let reads = commands_run(&cmd).iter().any(|c| {
                        c.split_whitespace().next().is_some_and(|w| READ_VERBS.contains(&w.rsplit('/').next().unwrap_or(w)))
                    });
                    if reads && !text.starts_with("[recompact:") {
                        if let Some(p) = doc_paths_in(&cmd).into_iter().find(|p| doc_name_hint(p) || is_doc_ext(p)) {
                            self.doc_read(&p, text, ts);
                        }
                    }
                }
            }
            "Read" => {
                let p = s("file_path");
                if !err && is_doc_ext(&p) && !text.starts_with("[recompact:") {
                    self.doc_read(&p, text, ts);
                } else if !err && is_doc_ext(&p) {
                    let d = self.docs.entry(p.clone()).or_insert_with(|| Doc { path: p.clone(), ..Doc::default() });
                    d.reads += 1;
                    d.last_read = ts;
                }
            }
            "Monitor" => {
                if !err {
                    let id = tur
                        .get("taskId")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| after_marker(text, "(task "));
                    if let Some(id) = id {
                        let timeout = tur
                            .get("timeoutMs")
                            .and_then(|v| v.as_i64())
                            .or_else(|| input.get("timeout_ms").and_then(|v| v.as_i64()))
                            .unwrap_or(30 * 60 * 1000);
                        let persistent = tur.get("persistent").and_then(|v| v.as_bool()).unwrap_or(false);
                        self.launch(Task {
                            id,
                            kind: "monitor".into(),
                            desc: s("description"),
                            detail: s("command"),
                            launched: ts,
                            status: "running".into(),
                            expires: if persistent { 0 } else { ts + timeout / 1000 },
                            ..Task::default()
                        });
                    }
                }
            }
            "Agent" | "Task" => {
                let async_launch = tur.get("isAsync").and_then(|v| v.as_bool()) == Some(true)
                    || text.contains("Async agent launched")
                    || tur.get("status").and_then(|v| v.as_str()) == Some("async_launched");
                if !err && async_launch {
                    let id = tur
                        .get("agentId")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| after_marker(text, "agentId: "))
                        .or_else(|| after_marker(text, "names "));
                    if let Some(id) = id {
                        let mut detail = Vec::new();
                        for k in ["subagent_type", "model", "name"] {
                            let v = s(k);
                            if !v.is_empty() {
                                detail.push(v);
                            }
                        }
                        if s("isolation") == "worktree" {
                            detail.push("own worktree".into());
                        }
                        self.launch(Task {
                            id,
                            kind: "agent".into(),
                            desc: s("description"),
                            detail: detail.join(", "),
                            launched: ts,
                            status: "running".into(),
                            ..Task::default()
                        });
                    }
                }
            }
            "SendMessage" => {
                let to = s("to");
                let resumed = tur.get("resumedAgentId").and_then(|v| v.as_str()).unwrap_or(&to).to_string();
                let ok = !err && (text.contains("\"success\":true") || tur.get("success").and_then(|v| v.as_bool()) == Some(true));
                if ok {
                    if let Some(t) = self.tasks.get_mut(&resumed) {
                        t.last_message = ts;
                        if text.contains("Resuming agent") || tur.get("resumedAgentId").is_some() {
                            t.status = "running".into();
                            t.ended = 0;
                        }
                    }
                } else if let Some(t) = self.tasks.get_mut(&to) {
                    // A helper that cannot be resumed is gone for this session, whatever it holds.
                    let gone = ["could not be resumed", "cannot be resumed", "No transcript found", "not found"].iter().any(|m| text.contains(m));
                    if gone {
                        t.status = "unreachable".into();
                        t.ended = ts;
                    }
                    t.note = format!("message failed at {}: {}", short_time(ts), clip(&one_line(text), 160));
                }
            }
            "TaskStop" | "KillShell" => {
                let id = input
                    .get("task_id")
                    .or_else(|| input.get("shell_id"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if !err {
                    if let Some(t) = self.tasks.get_mut(&id) {
                        t.status = "stopped".into();
                        t.ended = ts;
                    }
                }
            }
            "CronCreate" => {
                if !err {
                    let id = tur
                        .get("id")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                        .or_else(|| after_marker(text, " job "))
                        .or_else(|| after_marker(text, " task "));
                    if let Some(id) = id {
                        let recurring = tur
                            .get("recurring")
                            .and_then(|v| v.as_bool())
                            .or_else(|| input.get("recurring").and_then(|v| v.as_bool()))
                            .unwrap_or(!text.contains("one-shot"));
                        self.crons.insert(
                            id.clone(),
                            Cron {
                                id,
                                schedule: s("cron"),
                                human: tur.get("humanSchedule").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                recurring,
                                durable: tur.get("durable").and_then(|v| v.as_bool()).unwrap_or(false)
                                    || !text.contains("Session-only"),
                                prompt: s("prompt"),
                                created: ts,
                                max_age_ms: tur.get("maxAgeMs").and_then(|v| v.as_i64()).unwrap_or(30 * 86_400_000),
                                ..Cron::default()
                            },
                        );
                    }
                }
            }
            "CronDelete" => {
                let id = s("id");
                if !err {
                    if let Some(c) = self.crons.get_mut(&id) {
                        c.deleted = ts;
                    }
                }
            }
            "CronList" | "TaskList" | "ListAgents" => {
                if !err {
                    self.listed.insert(name.to_string(), ts);
                }
                if name == "CronList" && !err {
                    // What CronList shows is the truth about schedules at that moment.
                    let live: HashSet<String> = tur
                        .get("jobs")
                        .and_then(|v| v.as_array())
                        .map(|a| a.iter().filter_map(|j| j.get("id").and_then(|v| v.as_str())).map(str::to_string).collect())
                        .unwrap_or_default();
                    if tur.get("jobs").is_some() || text.contains("No scheduled jobs") {
                        for c in self.crons.values_mut() {
                            if c.deleted == 0 && !live.contains(&c.id) {
                                c.deleted = ts;
                            }
                        }
                    }
                }
            }
            "AskUserQuestion" => {
                self.pending_question = None;
                if !err {
                    for (q, a) in ask_answers(input, tur, text) {
                        // Typing a question back into the dialog decides nothing.
                        if is_question_like(&a) {
                            continue;
                        }
                        self.decisions.retain(|o| o.question != q);
                        self.decisions.push(Decision { ts, question: clip(&q, 400), answer: clip(&a, 400), via: "question tool".into() });
                    }
                    if self.decisions.len() > 30 {
                        self.decisions.remove(0);
                    }
                }
            }
            _ => {}
        }
    }

    fn launch(&mut self, t: Task) {
        self.tasks.insert(t.id.clone(), t);
        // Keep every running task, and the 60 newest that ended.
        let mut ended: Vec<(i64, String)> = self
            .tasks
            .values()
            .filter(|t| t.status != "running")
            .map(|t| (t.ended.max(t.launched), t.id.clone()))
            .collect();
        if ended.len() > 60 {
            ended.sort();
            for (_, id) in &ended[..ended.len() - 60] {
                self.tasks.remove(id);
            }
        }
    }

    fn doc_read(&mut self, path: &str, text: &str, ts: i64) {
        let d = self.docs.entry(path.to_string()).or_insert_with(|| Doc { path: path.to_string(), ..Doc::default() });
        d.reads += 1;
        d.last_read = ts;
        set_doc_lines(d, text, ts);
    }

    fn ingest_notifications(&mut self, text: &str, ts: i64) {
        for blk in text.split("<task-notification>").skip(1) {
            let Some(id) = notif_field(blk, "task-id").map(str::trim) else {
                continue;
            };
            let status = notif_field(blk, "status").map(str::trim).unwrap_or("");
            let summary = notif_field(blk, "summary").map(one_line).unwrap_or_default();
            let result = notif_field(blk, "result").map(one_line).unwrap_or_default();
            let event = notif_field(blk, "event").map(one_line).unwrap_or_default();
            let t = self.tasks.entry(id.to_string()).or_insert_with(|| Task {
                id: id.to_string(),
                kind: if summary.starts_with("Monitor") { "monitor".into() } else { guess_kind(id).into() },
                desc: clip(&summary, 160),
                launched: 0,
                status: "running".into(),
                ..Task::default()
            });
            if status.is_empty() {
                // A monitor event: it is alive.
                t.last_event = ts;
                if !event.is_empty() {
                    t.note = clip(&event, 200);
                }
                continue;
            }
            let waiting = summary.contains("waiting on its own background work");
            t.status = match (t.kind.as_str(), status) {
                ("agent", "completed") if waiting => "waiting".into(),
                ("agent", "completed") => "finished".into(),
                (_, s) => s.to_string(),
            };
            t.ended = ts;
            let detail = if !result.is_empty() { result } else { summary };
            t.note = clip(&detail, 240);
        }
    }

    // ---------------------------------------------------------------------------- stamp

    pub fn to_value(&self) -> Value {
        json!({
            "v": STAMP_VERSION,
            "asks": self.asks.iter().map(|a| json!([a.ts, a.text])).collect::<Vec<_>>(),
            "rules": self.rules.iter().map(|r| json!({"ts": r.ts, "first": r.first_ts, "n": r.times, "text": r.text, "answering": r.answering})).collect::<Vec<_>>(),
            "decisions": self.decisions.iter().map(|d| json!({"ts": d.ts, "q": d.question, "a": d.answer, "via": d.via})).collect::<Vec<_>>(),
            "docs": self.docs.values().map(|d| json!({"path": d.path, "named": d.named_by_human, "reads": d.reads, "edits": d.edits,
                "lastRead": d.last_read, "lastEdit": d.last_edit, "lines": d.lines, "linesTs": d.lines_ts})).collect::<Vec<_>>(),
            "tasks": self.tasks.values().map(|t| json!({"id": t.id, "kind": t.kind, "desc": t.desc, "detail": t.detail, "launched": t.launched,
                "status": t.status, "ended": t.ended, "note": t.note, "event": t.last_event, "expires": t.expires, "msg": t.last_message})).collect::<Vec<_>>(),
            "crons": self.crons.values().map(|c| json!({"id": c.id, "cron": c.schedule, "human": c.human, "recurring": c.recurring, "durable": c.durable,
                "prompt": c.prompt, "created": c.created, "deleted": c.deleted, "fired": c.last_fire, "maxAge": c.max_age_ms})).collect::<Vec<_>>(),
            "files": self.files.iter().map(|(p, f)| json!([p, f.roles, f.count, f.ts])).collect::<Vec<_>>(),
            "commits": self.commits.iter().map(|(t, s, m)| json!([t, s, m])).collect::<Vec<_>>(),
            "branches": self.branches.iter().map(|(t, b)| json!([t, b])).collect::<Vec<_>>(),
            "prs": self.prs.iter().map(|(n, p)| json!([n, p.state, p.ts])).collect::<Vec<_>>(),
            "lastText": self.last_text.as_ref().map(|(t, s)| json!([t, s])),
            "sinceHuman": self.texts_since_human.iter().map(|(t, s)| json!([t, s])).collect::<Vec<_>>(),
            "lastAction": self.last_action.as_ref().map(|(t, a, s)| json!([t, a, s])),
            "lastHuman": self.last_human,
            "pendingQuestion": self.pending_question.as_ref().map(|(t, q)| json!([t, q])),
            "listed": self.listed,
            "clock": self.clock,
        })
    }

    pub fn from_value(v: &Value) -> Option<State> {
        if v.get("v").and_then(|x| x.as_u64()) != Some(STAMP_VERSION) {
            return None;
        }
        let arr = |k: &str| v.get(k).and_then(|x| x.as_array()).cloned().unwrap_or_default();
        let i = |x: &Value, k: &str| x.get(k).and_then(|y| y.as_i64()).unwrap_or(0);
        let st = |x: &Value, k: &str| x.get(k).and_then(|y| y.as_str()).unwrap_or("").to_string();
        let at_i = |x: &Value, n: usize| x.get(n).and_then(|y| y.as_i64()).unwrap_or(0);
        let at_s = |x: &Value, n: usize| x.get(n).and_then(|y| y.as_str()).unwrap_or("").to_string();
        let mut s = State {
            asks: arr("asks").iter().map(|a| Ask { ts: at_i(a, 0), text: at_s(a, 1) }).collect(),
            rules: arr("rules")
                .iter()
                .map(|r| Rule {
                    ts: i(r, "ts"),
                    first_ts: i(r, "first"),
                    times: i(r, "n").max(1) as u32,
                    text: st(r, "text"),
                    answering: r.get("answering").and_then(|y| y.as_str()).map(str::to_string),
                })
                .collect(),
            decisions: arr("decisions")
                .iter()
                .map(|d| Decision { ts: i(d, "ts"), question: st(d, "q"), answer: st(d, "a"), via: st(d, "via") })
                .collect(),
            last_human: v.get("lastHuman").and_then(|x| x.as_i64()).unwrap_or(0),
            clock: v.get("clock").and_then(|x| x.as_i64()).unwrap_or(0),
            ..State::default()
        };
        for d in arr("docs") {
            let doc = Doc {
                path: st(&d, "path"),
                named_by_human: i(&d, "named"),
                reads: i(&d, "reads") as u32,
                edits: i(&d, "edits") as u32,
                last_read: i(&d, "lastRead"),
                last_edit: i(&d, "lastEdit"),
                lines: d.get("lines").and_then(|y| y.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect()).unwrap_or_default(),
                lines_ts: i(&d, "linesTs"),
            };
            s.docs.insert(doc.path.clone(), doc);
        }
        for t in arr("tasks") {
            let task = Task {
                id: st(&t, "id"),
                kind: st(&t, "kind"),
                desc: st(&t, "desc"),
                detail: st(&t, "detail"),
                launched: i(&t, "launched"),
                status: st(&t, "status"),
                ended: i(&t, "ended"),
                note: st(&t, "note"),
                last_event: i(&t, "event"),
                expires: i(&t, "expires"),
                last_message: i(&t, "msg"),
            };
            s.tasks.insert(task.id.clone(), task);
        }
        for c in arr("crons") {
            let cron = Cron {
                id: st(&c, "id"),
                schedule: st(&c, "cron"),
                human: st(&c, "human"),
                recurring: c.get("recurring").and_then(|y| y.as_bool()).unwrap_or(true),
                durable: c.get("durable").and_then(|y| y.as_bool()).unwrap_or(false),
                prompt: st(&c, "prompt"),
                created: i(&c, "created"),
                deleted: i(&c, "deleted"),
                last_fire: i(&c, "fired"),
                max_age_ms: i(&c, "maxAge"),
            };
            s.crons.insert(cron.id.clone(), cron);
        }
        for f in arr("files") {
            let roles = f.get(1).and_then(|y| y.as_array()).map(|a| a.iter().filter_map(|x| x.as_str()).map(str::to_string).collect()).unwrap_or_default();
            s.files.insert(at_s(&f, 0), FileTouch { roles, count: at_i(&f, 2) as u32, ts: at_i(&f, 3) });
        }
        s.commits = arr("commits").iter().map(|c| (at_i(c, 0), at_s(c, 1), at_s(c, 2))).collect();
        s.branches = arr("branches").iter().map(|b| (at_i(b, 0), at_s(b, 1))).collect();
        for p in arr("prs") {
            s.prs.insert(at_s(&p, 0), Pr { state: at_s(&p, 1), ts: at_i(&p, 2) });
        }
        s.last_text = v.get("lastText").filter(|x| x.is_array()).map(|x| (at_i(x, 0), at_s(x, 1)));
        s.texts_since_human = arr("sinceHuman").iter().map(|x| (at_i(x, 0), at_s(x, 1))).collect();
        s.last_action = v.get("lastAction").filter(|x| x.is_array()).map(|x| (at_i(x, 0), at_s(x, 1), at_s(x, 2)));
        s.pending_question = v.get("pendingQuestion").filter(|x| x.is_array()).map(|x| (at_i(x, 0), at_s(x, 1)));
        if let Some(m) = v.get("listed").and_then(|x| x.as_object()) {
            for (k, t) in m {
                s.listed.insert(k.clone(), t.as_i64().unwrap_or(0));
            }
        }
        Some(s)
    }
}

fn set_doc_lines(d: &mut Doc, text: &str, ts: i64) {
    let mut scored = rule_lines(text);
    if scored.is_empty() {
        return;
    }
    // The strongest lines, newest read first; lines from older reads fill what is left.
    scored.sort_by(|a, b| b.0.cmp(&a.0));
    let mut lines: Vec<String> = scored.into_iter().take(12).map(|(_, s)| s).collect();
    for old in &d.lines {
        if lines.len() >= 16 {
            break;
        }
        if !lines.contains(old) {
            lines.push(old.clone());
        }
    }
    d.lines = lines;
    d.lines_ts = ts;
}

/// The id-like word after `marker` in a tool result (also inside a masked result's
/// "begins …" / "names …" text).
fn after_marker(text: &str, marker: &str) -> Option<String> {
    let i = text.find(marker)? + marker.len();
    let id: String = text[i..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    (id.len() >= 6).then_some(id)
}

/// (question, answer) pairs from an AskUserQuestion call.
fn ask_answers(input: &Value, tur: &Value, text: &str) -> Vec<(String, String)> {
    let questions: Vec<String> = input
        .get("questions")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|q| q.get("question").and_then(|v| v.as_str())).map(str::to_string).collect())
        .unwrap_or_default();
    let mut out = Vec::new();
    if let Some(m) = tur.get("answers").and_then(|v| v.as_object()) {
        for (q, a) in m {
            let a = match a {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            out.push((q.clone(), a));
        }
        if !out.is_empty() {
            return out;
        }
    }
    for q in questions {
        let key = format!("\"{q}\"=\"");
        if let Some(i) = text.find(&key) {
            let rest = &text[i + key.len()..];
            // The answer ends at the quote before the next pair or the closing sentence.
            let end = rest.find("\", \"").or_else(|| rest.find("\". ")).unwrap_or(rest.len().min(400));
            out.push((q, rest[..end].to_string()));
        }
    }
    out
}

fn describe_call(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("");
    match name {
        "Bash" => format!("Bash `{}`", clip(&one_line(s("command")), 160)),
        "Read" | "Edit" | "Write" | "MultiEdit" => format!("{name} `{}`", s("file_path")),
        "Agent" | "Task" => format!("{name} \"{}\"", clip(s("description"), 100)),
        "SendMessage" => format!("SendMessage to {}", s("to")),
        _ => name.to_string(),
    }
}

// ------------------------------------------------------------------------------ rendering

/// Promises the agent made in its messages since the human last wrote.
fn promises(texts: &[(i64, String)]) -> Vec<(i64, String)> {
    const MARKS: &[&str] = &[
        "i'll report", "i will report", "i'll tell you", "i will tell you", "i'll let you know", "i will let you know",
        "i'll post", "i'll send", "i'll come back", "i will come back", "i'll check back", "i'll check again",
        "i'll update you", "i'll ping", "i'll follow up", "report back", "i'll confirm", "i will confirm",
        "i'll merge", "i'll watch", "i will watch", "i'll wait", "i will wait",
    ];
    let mut out = Vec::new();
    for (ts, t) in texts.iter().rev().take(2) {
        for (s, _) in sentences(t) {
            let l = s.to_lowercase();
            if MARKS.iter().any(|m| l.contains(m)) {
                let q = clip(&s, 260);
                if !out.iter().any(|(_, x)| x == &q) {
                    out.push((*ts, q));
                }
            }
        }
    }
    out.truncate(4);
    out
}

struct Budget {
    rules: usize,
    decisions: usize,
    docs: usize,
    doc_lines: usize,
    files: usize,
    ended: usize,
    stopped_helpers: usize,
    cmd_chars: usize,
    last_text_chars: usize,
    ask_chars: usize,
    /// Length of a task's description and last note.
    text: usize,
}

/// Tried in order until the block fits. Live-work detail and artifacts give way first; the
/// human's rules and the documents of record last.
const BUDGETS: &[Budget] = &[
    Budget { rules: 14, decisions: 8, docs: 3, doc_lines: 6, files: 12, ended: 8, stopped_helpers: 8, cmd_chars: 900, last_text_chars: 900, ask_chars: 700, text: 200 },
    Budget { rules: 14, decisions: 6, docs: 3, doc_lines: 6, files: 8, ended: 5, stopped_helpers: 5, cmd_chars: 500, last_text_chars: 700, ask_chars: 500, text: 130 },
    Budget { rules: 12, decisions: 5, docs: 3, doc_lines: 5, files: 5, ended: 3, stopped_helpers: 3, cmd_chars: 300, last_text_chars: 600, ask_chars: 400, text: 100 },
    Budget { rules: 10, decisions: 4, docs: 2, doc_lines: 4, files: 4, ended: 0, stopped_helpers: 2, cmd_chars: 200, last_text_chars: 400, ask_chars: 300, text: 80 },
];

/// A task launched this long before the cut with no word since is listed apart, as probably gone.
const SILENT_SECS: i64 = 12 * 3600;

/// The block stays under this many characters (about 5k tokens at 2.6 chars per token).
pub const MAX_BLOCK_CHARS: usize = 13_000;

impl State {
    /// The block, or None when nothing is worth saying. `cut` is the moment it describes.
    pub fn render(&self) -> Option<String> {
        let mut last = None;
        for b in BUDGETS {
            let s = self.render_with(b);
            let fits = s.as_ref().map_or(true, |s| s.len() <= MAX_BLOCK_CHARS);
            last = s;
            if fits {
                break;
            }
        }
        last
    }

    fn render_with(&self, b: &Budget) -> Option<String> {
        let cut = self.clock;
        let mut sections: Vec<String> = Vec::new();

        // Artifacts.
        let mut art: Vec<String> = Vec::new();
        if !self.files.is_empty() {
            let mut v: Vec<(&String, &FileTouch)> = self.files.iter().collect();
            v.sort_by_key(|(_, f)| std::cmp::Reverse(f.ts));
            let root = common_dir(self.files.keys().map(String::as_str));
            let shown: Vec<String> = v
                .iter()
                .take(b.files)
                .map(|(p, f)| {
                    let rel = relative_to(p, root.as_deref());
                    let role = f.roles.join("+");
                    if f.count > 1 { format!("`{rel}` ({role} ×{})", f.count) } else { format!("`{rel}` ({role})") }
                })
                .collect();
            let more = v.len().saturating_sub(b.files);
            art.push(format!(
                "- Files changed, newest first (newest at {}){}: {}{}",
                short_time(v[0].1.ts),
                root.as_deref().map(|r| format!(", under `{r}`")).unwrap_or_default(),
                shown.join(", "),
                if more > 0 { format!(", +{more} more") } else { String::new() }
            ));
        }
        if !self.commits.is_empty() {
            let shown: Vec<String> = self
                .commits
                .iter()
                .rev()
                .take(6)
                .map(|(t, sha, msg)| format!("{sha} \"{msg}\" ({})", short_time(*t)))
                .collect();
            art.push(format!("- Commits, newest first: {}", shown.join(", ")));
        }
        if !self.branches.is_empty() {
            let mut seen = HashSet::new();
            let shown: Vec<String> = self
                .branches
                .iter()
                .rev()
                .filter(|(_, n)| seen.insert(n.clone()))
                .take(6)
                .map(|(t, n)| format!("`{n}` ({})", short_time(*t)))
                .collect();
            art.push(format!("- Branches and worktrees created: {}", shown.join(", ")));
        }
        if !self.prs.is_empty() {
            let mut v: Vec<(&String, &Pr)> = self.prs.iter().collect();
            v.sort_by_key(|(_, p)| std::cmp::Reverse(p.ts));
            let shown: Vec<String> = v.iter().take(10).map(|(n, p)| format!("#{n} {} (as of {})", p.state, short_time(p.ts))).collect();
            art.push(format!("- PRs, last state seen in the transcript: {}", shown.join(" · ")));
        }
        if !art.is_empty() {
            sections.push(format!("Artifacts (each as of the time shown; check before relying on a state):\n{}", art.join("\n")));
        }

        // Live work.
        let mut running: Vec<&Task> = Vec::new();
        let mut silent: Vec<&Task> = Vec::new();
        let mut unreachable: Vec<&Task> = Vec::new();
        let mut stopped_helpers: Vec<&Task> = Vec::new();
        let mut ended: Vec<&Task> = Vec::new();
        for t in self.tasks.values() {
            let expired = t.kind == "monitor" && t.status == "running" && t.expires > 0 && t.expires < cut;
            let heard = t.launched.max(t.last_event).max(t.last_message);
            if t.status == "running" && !expired && heard > 0 && cut - heard > SILENT_SECS {
                silent.push(t);
            } else if t.status == "running" && !expired {
                running.push(t);
            } else if t.status == "unreachable" {
                unreachable.push(t);
            } else if t.kind == "agent" && matches!(t.status.as_str(), "finished" | "waiting") {
                stopped_helpers.push(t);
            } else if t.ended.max(t.expires) >= self.last_human || expired {
                ended.push(t);
            }
        }
        running.sort_by_key(|t| t.launched);
        stopped_helpers.sort_by_key(|t| std::cmp::Reverse(t.ended));
        ended.sort_by_key(|t| std::cmp::Reverse(t.ended.max(t.expires)));
        let crons: Vec<&Cron> = self
            .crons
            .values()
            .filter(|c| c.deleted == 0)
            .filter(|c| c.recurring || c.last_fire == 0)
            .filter(|c| c.max_age_ms == 0 || c.created + c.max_age_ms / 1000 > cut)
            .collect();
        let mut live: Vec<String> = Vec::new();
        if !running.is_empty() {
            live.push("Running at the cut (launched, no end notice by then):".into());
            for t in &running {
                live.push(render_task(t, b, cut));
            }
        }
        if !stopped_helpers.is_empty() {
            live.push("Helpers that stopped and wait for a message (SendMessage to the id resumes one):".into());
            for t in stopped_helpers.iter().take(b.stopped_helpers) {
                live.push(format!(
                    "- helper {} \"{}\": {} at {}{}",
                    t.id,
                    clip(&t.desc, b.text),
                    if t.status == "waiting" { "stopped while its own background work runs" } else { "finished" },
                    short_time(t.ended),
                    if t.note.is_empty() { String::new() } else { format!(": \"{}\"", clip(&t.note, b.text)) }
                ));
            }
            if stopped_helpers.len() > b.stopped_helpers {
                live.push(format!("- +{} older stopped helpers", stopped_helpers.len() - b.stopped_helpers));
            }
        }
        if !silent.is_empty() {
            let shown: Vec<String> = silent
                .iter()
                .take(8)
                .map(|t| format!("{} {} \"{}\" (launched {})", t.kind, t.id, clip(&t.desc, 80), short_time(t.launched)))
                .collect();
            live.push(format!(
                "Launched, never reported an end, and silent for over {}h by the cut (probably gone: a restart or a lost notice; check before relying on one): {}{}.",
                SILENT_SECS / 3600,
                shown.join("; "),
                if silent.len() > 8 { format!("; +{} more", silent.len() - 8) } else { String::new() }
            ));
        }
        if !unreachable.is_empty() {
            let shown: Vec<String> = unreachable
                .iter()
                .take(8)
                .map(|t| format!("{} \"{}\" ({})", t.id, clip(&t.desc, 80), clip(&t.note, 120)))
                .collect();
            live.push(format!("Helpers a message could not reach (start a new one rather than message these): {}.", shown.join("; ")));
        }
        if !crons.is_empty() {
            live.push("Scheduled prompts (CronCreate minus CronDelete; each shown in its newest definition):".into());
            for c in &crons {
                live.push(format!(
                    "- schedule {} `{}`{} {}, {}, made {}{}: \"{}\"",
                    c.id,
                    c.schedule,
                    if c.human.is_empty() { String::new() } else { format!(" ({})", c.human) },
                    if c.recurring { "recurring" } else { "one-shot" },
                    if c.durable { "durable" } else { "session-only (gone if Claude exited since)" },
                    short_time(c.created),
                    if c.last_fire > 0 { format!(", last fired {}", short_time(c.last_fire)) } else { String::new() },
                    clip(&one_line(&c.prompt), b.cmd_chars.min(600))
                ));
            }
        }
        if !ended.is_empty() && b.ended > 0 {
            let shown: Vec<String> = ended
                .iter()
                .take(b.ended)
                .map(|t| {
                    let when = if t.ended > 0 { t.ended } else { t.expires };
                    let status = if t.status == "running" { "expired" } else { t.status.as_str() };
                    format!("{} {} \"{}\" {} {}", t.kind, t.id, clip(&t.desc, 80), status, short_time(when))
                })
                .collect();
            live.push(format!("Ended since the human last wrote: {}.", shown.join("; ")));
        }
        if !live.is_empty() {
            let listed: Vec<String> = ["TaskList", "ListAgents", "CronList"]
                .iter()
                .filter_map(|k| self.listed.get(*k).map(|t| format!("{k} at {}", short_time(*t))))
                .collect();
            sections.push(format!(
                "Live work at the cut, as data (last known from the transcript, not checked since{}). \
                 Act on it directly; one call checks it if you need to (TaskList for shells and monitors, ListAgents for helpers, CronList for schedules).\n{}",
                if listed.is_empty() { String::new() } else { format!("; last listed: {}", listed.join(", ")) },
                live.join("\n")
            ));
        }

        // Decisions.
        if !self.decisions.is_empty() {
            let mut v: Vec<&Decision> = self.decisions.iter().collect();
            v.sort_by_key(|d| std::cmp::Reverse(d.ts));
            let lines: Vec<String> = v
                .iter()
                .take(b.decisions)
                .map(|d| format!("- {}: asked \"{}\" → the human: \"{}\"", short_time(d.ts), d.question, d.answer))
                .collect();
            sections.push(format!("Decisions the human made, newest first (question as the agent asked it, answer verbatim):\n{}", lines.join("\n")));
        }

        // Where things stand.
        let mut stand: Vec<String> = Vec::new();
        if !self.asks.is_empty() {
            stand.push("The human's last messages, verbatim, oldest first:".into());
            for a in self.asks.iter().rev().take(3).collect::<Vec<_>>().into_iter().rev() {
                stand.push(format!(
                    "- {} ({} before the cut): \"{}\"",
                    short_time(a.ts),
                    age(cut - a.ts),
                    clip(&one_line(&a.text), b.ask_chars)
                ));
            }
        }
        if let Some((t, text)) = &self.last_text {
            stand.push(format!(
                "The agent's last message, {} ({} before the cut), ends:\n  \"{}\"",
                short_time(*t),
                age(cut - t),
                tail(&one_line(text), b.last_text_chars)
            ));
        }
        if let Some((t, a, s)) = &self.last_action {
            stand.push(format!("After it, the last tool call: {a} at {} → {s}.", short_time(*t)));
        }
        let mut open: Vec<String> = Vec::new();
        if let Some((t, q)) = &self.pending_question {
            open.push(format!("\"{q}\" (question tool, {})", short_time(*t)));
        }
        if let Some((t, text)) = &self.last_text {
            if *t >= self.last_human {
                for q in questions_in(text) {
                    open.push(format!("\"{}\" ({})", clip(&q, 300), short_time(*t)));
                }
            }
        }
        if !open.is_empty() {
            stand.push(format!("Open question to the human, not answered yet: {}", open.join("; ")));
        }
        let prom = promises(&self.texts_since_human);
        if !prom.is_empty() {
            let shown: Vec<String> = prom.iter().map(|(t, p)| format!("\"{p}\" ({})", short_time(*t))).collect();
            stand.push(format!("Promises in the agent's messages since the human last wrote (open until reported): {}", shown.join("; ")));
        }
        if !stand.is_empty() {
            sections.push(format!("Where things stand:\n{}", stand.join("\n")));
        }

        // Rules in force, last: nearest the next action.
        let mut rules: Vec<String> = Vec::new();
        if !self.rules.is_empty() {
            let start = self.rules.len().saturating_sub(b.rules);
            rules.push("The human's instructions, verbatim, oldest first, with the date each was last given (UTC). They stay in force: a later request is not permission to break one, and only the human's own later words change one (where two conflict, the later wins):".into());
            for r in &self.rules[start..] {
                let mut line = format!("- {}: \"{}\"", short_time(r.ts), r.text);
                if r.times > 1 {
                    line.push_str(&format!(" (given {}×, first {})", r.times, short_time(r.first_ts)));
                }
                if let Some(a) = &r.answering {
                    line.push_str(&format!(" — in reply to: \"{a}\""));
                }
                rules.push(line);
            }
            if start > 0 {
                rules.push(format!("- +{start} older instructions (recall(query=…) finds them)"));
            }
        }
        let docs = self.docs_of_record(b.docs);
        if !docs.is_empty() {
            rules.push("Documents of record (named by the human, or read and kept as the session's plan, handoff or rules). Their rule lines as last read; re-read the file before acting on its topic:".into());
            for d in docs {
                let mut how = Vec::new();
                if d.named_by_human > 0 {
                    how.push(format!("named by the human {}", short_time(d.named_by_human)));
                }
                if d.reads > 0 {
                    how.push(format!("read {}×, last {}", d.reads, short_time(d.last_read)));
                }
                if d.edits > 0 {
                    how.push(format!("edited {}×, last {}", d.edits, short_time(d.last_edit)));
                }
                rules.push(format!("- `{}` ({})", d.path, how.join("; ")));
                for l in d.lines.iter().take(b.doc_lines) {
                    rules.push(format!("  - \"{l}\""));
                }
            }
        }
        if !rules.is_empty() {
            sections.push(format!("Rules in force:\n{}", rules.join("\n")));
        }

        if sections.is_empty() {
            return None;
        }
        Some(format!(
            "Working state at the cut ({} UTC), derived mechanically from the raw transcript, never from summaries. It is the state to act from: do not ask the human where things stand.\n\n{}",
            short_time(cut),
            sections.join("\n\n")
        ))
    }

    fn docs_of_record(&self, n: usize) -> Vec<&Doc> {
        let mut v: Vec<&Doc> = self
            .docs
            .values()
            .filter(|d| d.named_by_human > 0 || (!is_scratch(&d.path) && !is_auto_loaded(&d.path)))
            .filter(|d| {
                // A note the agent only wrote is its output, not something it was steered by.
                d.named_by_human > 0
                    || (d.reads >= 1 && doc_name_hint(&d.path) && d.reads + d.edits >= 2)
                    || d.reads >= 3
            })
            .filter(|d| !d.lines.is_empty() || d.named_by_human > 0)
            .collect();
        // Named by the human first; then the strength of the name (a START-HERE, handoff, plan or
        // rules file is the session's brief), how often it was read, and how many of its lines
        // record the human's decisions.
        let score = |d: &Doc| {
            let attributed = d
                .lines
                .iter()
                .filter(|l| {
                    let l = l.to_lowercase();
                    ["decided", "chose", "rule", "don ", "don's", "his ", "he said", "(nov ", "(dec ", "(oct "].iter().any(|w| l.contains(w))
                })
                .count() as i64;
            (if d.named_by_human > 0 { 1000 } else { 0 })
                + 40 * doc_name_strength(&d.path)
                + 3 * d.reads.min(10) as i64
                + d.edits.min(10) as i64
                + 5 * attributed.min(8)
        };
        v.sort_by(|a, b| score(b).cmp(&score(a)).then(b.last_read.max(b.last_edit).cmp(&a.last_read.max(a.last_edit))));
        v.truncate(n);
        v
    }
}

fn render_task(t: &Task, b: &Budget, cut: i64) -> String {
    let since = if t.launched > 0 { format!(" since {}", short_time(t.launched)) } else { String::new() };
    match t.kind.as_str() {
        "agent" => format!(
            "- helper {}{}: \"{}\"{}{}{}",
            t.id,
            since,
            clip(&t.desc, b.text),
            if t.detail.is_empty() { String::new() } else { format!(" ({})", t.detail) },
            if t.last_message > 0 { format!("; last message to it {}", short_time(t.last_message)) } else { String::new() },
            if t.note.is_empty() { String::new() } else { format!("; last note: \"{}\"", clip(&t.note, b.text)) }
        ),
        "monitor" => format!(
            "- monitor {}{}: \"{}\"{}{} — `{}`",
            t.id,
            since,
            clip(&t.desc, b.text),
            if t.expires > 0 { format!(", expires {} ({} after the cut)", short_time(t.expires), age(t.expires - cut)) } else { ", persistent".into() },
            if t.last_event > 0 { format!("; last event {}: \"{}\"", short_time(t.last_event), clip(&t.note, b.text)) } else { String::new() },
            clip(&one_line(&t.detail), b.cmd_chars)
        ),
        _ => format!(
            "- shell {}{}: \"{}\" — `{}`",
            t.id,
            since,
            clip(&t.desc, b.text),
            if t.detail.is_empty() { "(command not in the transcript)".to_string() } else { clip(&t.detail, b.cmd_chars) }
        ),
    }
}

// ------------------------------------------------------------------------ building for a file

pub struct Built {
    pub block: Option<String>,
    pub stamp: Value,
    /// stamp | ancestry | records: where the history came from.
    pub basis: String,
    pub generations: usize,
}

/// The moment a twin was cut from its source: its preamble carries the source's last timestamp.
fn preamble_ts(p: &Value) -> Option<i64> {
    ts_of(p)
}

/// The last preamble line of a session file, parsed alone (a twin's file can be large).
fn last_preamble_in(path: &Path) -> Option<Value> {
    let raw = fs::read_to_string(path).ok()?;
    raw.lines()
        .rev()
        .filter(|l| l.contains("\"recompactPreamble\":true"))
        .find_map(|l| serde_json::from_str::<Value>(l).ok())
}

fn source_of(p: &Value) -> Option<PathBuf> {
    let src = p.get("recompactSource")?;
    let prov = json!({"source": src.get("path"), "sourceSessionId": src.get("sessionId")});
    crate::resolve_source(&prov)
}

/// The raw records of a file after its last preamble (all records when it has none), up to `cut`.
fn raw_after_preamble(path: &Path, cut: Option<i64>) -> Vec<Value> {
    let (active, _) = crate::select_active(crate::load_jsonl(path));
    let start = active.iter().rposition(|r| truthy(r, "recompactPreamble")).map_or(0, |i| i + 1);
    active
        .into_iter()
        .skip(start)
        .take_while(|r| match (cut, ts_of(r)) {
            (Some(c), Some(t)) => t <= c,
            _ => true,
        })
        .collect()
}

const MAX_ANCESTRY: usize = 80;

/// Resume the fold for `active` (a session's active path, its preamble included when it is a twin).
pub fn build(active: &[Value]) -> Built {
    let pidx = active.iter().rposition(|r| truthy(r, "recompactPreamble"));
    let mut state = State::default();
    let mut basis = "records".to_string();
    let mut generations = 0;
    match pidx {
        Some(p) => {
            let pre = &active[p];
            if let Some(s) = pre.get("recompactState").and_then(State::from_value) {
                state = s;
                basis = "stamp".into();
            } else if let Some((s, n)) = fold_ancestry(pre) {
                state = s;
                generations = n;
                basis = "ancestry".into();
            } else {
                state.ingest_all(&active[..p]);
            }
            state.ingest_all(&active[p + 1..]);
        }
        None => state.ingest_all(active),
    }
    Built { block: state.render(), stamp: state.to_value(), basis, generations }
}

/// The fold over a chain's raw history, oldest generation first: every ancestor's records after
/// its own preamble, each cut where its child was assembled. Stops early at an ancestor that
/// carries a stamp. None when the first source cannot be found.
fn fold_ancestry(preamble: &Value) -> Option<(State, usize)> {
    // Walk newest to oldest, collecting (file, cut); then fold oldest first, one file in memory.
    let mut chain: Vec<(PathBuf, Option<i64>)> = Vec::new();
    let mut seed: Option<State> = None;
    let mut cur = preamble.clone();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for _ in 0..MAX_ANCESTRY {
        let Some(src) = source_of(&cur) else { break };
        if !seen.insert(src.clone()) {
            break;
        }
        let cut = preamble_ts(&cur);
        chain.push((src.clone(), cut));
        match last_preamble_in(&src) {
            Some(p) => {
                if let Some(s) = p.get("recompactState").and_then(State::from_value) {
                    seed = Some(s);
                    break;
                }
                cur = p;
            }
            None => break,
        }
    }
    if chain.is_empty() {
        return None;
    }
    let mut state = seed.unwrap_or_default();
    let n = chain.len();
    for (path, cut) in chain.into_iter().rev() {
        let recs = raw_after_preamble(&path, cut);
        state.ingest_all(&recs);
    }
    Some((state, n))
}

// ------------------------------------------------------------------------------------- CLI

pub const STATE_USAGE: &str = "usage:\n  \
recompact state <session.jsonl>            (the working-state block a compaction of this file would carry)\n  \
recompact state --for-twin <twin.jsonl>    (the block that twin would have carried: its source, cut at its assembly)\n  \
recompact state --points <points.json> [--out results.jsonl] [--show DIR] [--contexts DIR]\n                                             \
(score the block against the full prefix at each frozen eval point, old brief beside it)";

pub fn cmd_state(args: &[String]) -> i32 {
    let (pos, opts) = crate::parse_opts(args);
    if let Some(p) = opts.get("points").and_then(|v| v.as_str()) {
        return crate::state_check::run_points(Path::new(p), &opts);
    }
    if opts.contains_key("sentences") {
        // Every sentence the human typed in these files, with what each classifier says: the
        // rule lane here, the old standing-instruction lane (brief.rs), for hand labelling.
        for path in &pos {
            let (active, _) = crate::select_active(crate::load_jsonl(Path::new(path)));
            for r in &active {
                let Some(t) = human_text(r) else { continue };
                let old: Vec<String> = crate::brief::constraint_lane(std::slice::from_ref(r));
                for (s, end) in sentences(&t.chars().take(6000).collect::<String>()) {
                    let new = is_rule_sentence(&s, end);
                    let was = old.iter().any(|o| o.trim_matches('"') == clip(&s, 200).as_str() || o.contains(&clip(&s, 120)));
                    println!("{}{}\t{}", if new { 'n' } else { '-' }, if was { 'o' } else { '-' }, one_line(&s));
                }
            }
        }
        return 0;
    }
    if let Some(t) = opts.get("for-twin").and_then(|v| v.as_str()) {
        let Some(pre) = last_preamble_in(Path::new(t)) else {
            eprintln!("state: {t} has no recompact preamble");
            return 1;
        };
        let Some(src) = source_of(&pre) else {
            eprintln!("state: the source of {t} is not on disk");
            return 1;
        };
        let cut = preamble_ts(&pre);
        let (active, _) = crate::select_active(crate::load_jsonl(&src));
        let active: Vec<Value> = active
            .into_iter()
            .take_while(|r| match (cut, ts_of(r)) {
                (Some(c), Some(t)) => t <= c,
                _ => true,
            })
            .collect();
        let b = build(&active);
        print_built(&b, &opts);
        return 0;
    }
    let Some(path) = pos.first() else {
        eprintln!("{STATE_USAGE}");
        return 2;
    };
    let (active, _) = crate::select_active(crate::load_jsonl(Path::new(path)));
    let b = build(&active);
    print_built(&b, &opts);
    0
}

fn print_built(b: &Built, opts: &Map<String, Value>) {
    if opts.get("json").is_some() {
        println!("{}", b.stamp);
        return;
    }
    eprintln!(
        "state: basis {}{}; block {} chars",
        b.basis,
        if b.generations > 0 { format!(" ({} generations walked)", b.generations) } else { String::new() },
        b.block.as_ref().map_or(0, String::len)
    );
    println!("{}", b.block.as_deref().unwrap_or("(nothing to say)"));
}
