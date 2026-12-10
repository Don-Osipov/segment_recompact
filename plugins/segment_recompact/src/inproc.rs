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
use std::process::Command;
use std::time::Duration;

use serde_json::{json, Value};

use crate::launcher::{
    self, auto_for, fmt_k, get_s, get_u, hook_session, hook_transcript, live_status, read_json,
    recompact_home, write_json, Job, Shell,
};
use crate::{
    archive_session, calibrate_lineage, content, continue_file, has_active_goal, in_place_preamble,
    lineage_remove, load_jsonl, parse_opts, rec_type, rec_uuid, select_active, tool_result_text,
    truthy,
};

// ------------------------------------------------------------------------------ which path

// A claude whose Claude Code loaded this plugin's hooks module reports it at session start
// (`hooks/inproc.ts` runs `recompact hook inproc-start`). Two records, one writer each moment:
//   - `inproc/pids/<claude pid>.json`: the process can switch in place (its capability). Hooks
//     find it from `CLAUDE_PID`, which Claude Code gives its hooks and tools; a `/clear` or a
//     `/resume` changes the session id but not the process.
//   - `inproc/sessions/<session>.json`: the same capability for the session, plus what the
//     session's compaction needs between hooks: a queued request, the checkpoint request, the
//     last twin's size, the count of compactions so far.
// A record whose process is gone (or whose pid now names another process) counts for nothing,
// so a session resumed later in a claude without the module takes the old path again.

pub fn inproc_dir() -> PathBuf {
    recompact_home().join("inproc")
}

fn safe(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
        .collect()
}

pub fn session_state_path(session: &str) -> PathBuf {
    inproc_dir().join("sessions").join(format!("{}.json", safe(session)))
}

pub fn pid_state_path(pid: u32) -> PathBuf {
    inproc_dir().join("pids").join(format!("{pid}.json"))
}

/// When `pid` started, as `ps` prints it. With the pid it names one process: a pid is reused.
pub fn process_started(pid: u32) -> Option<String> {
    let out = Command::new("ps").args(["-o", "lstart=", "-p", &pid.to_string()]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Is the process a record names still the one that wrote it?
fn same_process(rec: &Value) -> bool {
    let Some(pid) = get_u(rec, "pid").map(|p| p as u32) else { return false };
    if !launcher::pid_alive(pid) {
        return false;
    }
    match get_s(rec, "started") {
        Some(s) => process_started(pid).as_deref() == Some(s),
        None => true,
    }
}

fn claude_pid_env() -> Option<u32> {
    std::env::var("CLAUDE_PID").ok()?.parse().ok()
}

/// The capability fields a session record shares with its process's record.
const CAPABILITY: &[&str] = &[
    "pid", "started", "version", "interactive", "active", "why", "engine_auto", "engine_auto_at",
];

fn write_state(path: &Path, v: &Value) {
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    write_json(path, v);
}

/// Change a session's record (read, change, write back).
pub fn update_session(session: &str, f: impl FnOnce(&mut Value)) {
    let path = session_state_path(session);
    let mut v = read_json(&path).unwrap_or_else(|| json!({"session": session}));
    f(&mut v);
    write_state(&path, &v);
}

/// `recompact hook inproc-start`: the hooks module's report at session start. Input: the
/// session, its transcript, Claude Code's version, whether a person is at the prompt, why the
/// module is off (`disabled`) or which calls it lacks (`missing`), and the engine's own
/// auto-compaction (`engine_auto`, `engine_auto_at`). The claude is this process's parent (the
/// module runs the binary directly), unless `pid` names it. Answers `{active, why}`.
pub fn on_inproc_start(input: &Value) -> Value {
    let Some(session) = hook_session(input) else {
        return json!({"active": false, "why": "no session id"});
    };
    let pid = get_u(input, "pid")
        .map(|p| p as u32)
        .unwrap_or_else(std::os::unix::process::parent_id);
    let missing: Vec<String> = input
        .get("missing")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let why = if let Some(d) = get_s(input, "disabled") {
        d.to_string()
    } else if !missing.is_empty() {
        format!("this Claude Code's hooks module API lacks {}", missing.join(", "))
    } else if std::env::var("RECOMPACT_INPROC").is_ok_and(|v| v == "0") {
        "RECOMPACT_INPROC=0".to_string()
    } else {
        String::new()
    };
    let active = why.is_empty();
    let transcript = hook_transcript(input);
    let cap = json!({
        "pid": pid,
        "started": process_started(pid),
        "version": get_s(input, "version"),
        "interactive": input.get("interactive").cloned().unwrap_or(Value::Null),
        "active": active,
        "why": if active { Value::Null } else { json!(why) },
        "engine_auto": input.get("engine_auto").cloned().unwrap_or(Value::Null),
        "engine_auto_at": input.get("engine_auto_at").cloned().unwrap_or(Value::Null),
    });
    let mut proc_rec = cap.clone();
    proc_rec["session"] = json!(session);
    write_state(&pid_state_path(pid), &proc_rec);
    let start_tokens = transcript.as_deref().and_then(live_status).map(|(t, _)| t);
    update_session(session, |v| {
        // A record from another process holds that process's runtime state: start clean.
        if get_u(v, "pid") != Some(pid as usize) {
            *v = json!({"session": session});
        }
        for k in CAPABILITY {
            v[*k] = cap[*k].clone();
        }
        v["transcript"] = json!(transcript);
        v["at"] = json!(crate::now_unix());
        if v.get("start_tokens").is_none() {
            v["start_tokens"] = json!(start_tokens);
        }
    });
    json!({"active": active, "why": why})
}

/// The in-place record of `session` when the calling claude compacts in place, else None: the
/// old path (launcher, background job, gateway) is then the one that runs, exactly as before.
pub fn active_for(session: Option<&str>) -> Option<Value> {
    active_with(session, claude_pid_env())
}

/// `active_for` with the calling claude's pid given (None: the caller is not inside a claude,
/// such as the launcher; the session's own record decides).
pub fn active_with(session: Option<&str>, claude_pid: Option<u32>) -> Option<Value> {
    let by_pid = claude_pid.and_then(|p| read_json(&pid_state_path(p)).map(|r| (p, r)));
    let rec = match (by_pid, session) {
        (Some((pid, proc_rec)), _) => {
            if proc_rec.get("active") != Some(&json!(true)) || !same_process(&proc_rec) {
                return None;
            }
            let Some(session) = session else { return Some(proc_rec) };
            // After /clear or /resume the session is new to the records: it inherits the
            // process's capability.
            let path = session_state_path(session);
            let mut rec = read_json(&path).unwrap_or_else(|| json!({"session": session}));
            if get_u(&rec, "pid") != Some(pid as usize) {
                rec = json!({"session": session});
                for k in CAPABILITY {
                    rec[*k] = proc_rec[*k].clone();
                }
                write_state(&path, &rec);
            }
            rec
        }
        (None, Some(session)) => {
            let rec = read_json(&session_state_path(session))?;
            // Inside a claude, the record must be that claude's own.
            if claude_pid.is_some_and(|p| get_u(&rec, "pid") != Some(p as usize)) {
                return None;
            }
            if rec.get("active") != Some(&json!(true)) || !same_process(&rec) {
                return None;
            }
            rec
        }
        (None, None) => return None,
    };
    Some(rec)
}

/// Wait up to `limit` for the hooks module of the calling claude to report itself active.
pub fn wait_active(session: Option<&str>, limit: Duration) -> bool {
    if !claude_may_load_modules() {
        return false;
    }
    let started = std::time::Instant::now();
    loop {
        if active_for(session).is_some() {
            return true;
        }
        // A record that says the module is off is final.
        if let Some(p) = claude_pid_env() {
            if read_json(&pid_state_path(p)).is_some() {
                return false;
            }
        }
        if started.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Can the calling claude load hooks modules at all? Its version is in the path of the binary
/// Claude Code runs (`CLAUDE_CODE_EXECPATH`, `…/versions/2.1.341`); an unknown form counts as yes.
pub fn claude_may_load_modules() -> bool {
    let Ok(p) = std::env::var("CLAUDE_CODE_EXECPATH") else { return true };
    let name = Path::new(&p).file_name().and_then(|n| n.to_str()).unwrap_or("");
    let parts: Vec<u64> = name.split('.').map_while(|x| x.parse().ok()).collect();
    match parts.as_slice() {
        [a, b, c] => (*a, *b, *c) >= (2, 1, MODULES_FLOOR_PATCH),
        _ => true,
    }
}

/// The oldest 2.1 build seen switching in place is 2.1.335; 2.1.300 loads the module but lacks a
/// call it makes, so builds below 2.1.300 are not waited for.
const MODULES_FLOOR_PATCH: u64 = 300;

/// Queue a compaction for the hooks module: it compacts when the session next goes idle.
pub fn queue(session: &str, reason: &str, kick: bool) {
    update_session(session, |v| {
        v["pending"] = json!({"reason": reason, "kick": kick, "at": crate::now_unix()});
    });
}

/// The settings that decide when this session compacts: the launcher's, when it runs under one,
/// else the environment's; with the re-arm floor after an in-place compaction.
fn config_for(rec: &Value, session: &str, model: &str, live: usize) -> Value {
    let mut config = Shell::from_env()
        .filter(|s| s.job().is_none())
        .map(|s| s.config)
        .unwrap_or_else(launcher::env_config);
    if let Some(after) = rec.pointer("/last_twin/tokens").and_then(|v| v.as_u64()) {
        let at = launcher::mark_from(&config, session, model, live);
        config["rearm"] = json!(launcher::rearm_for(after as usize, at));
    }
    config
}

/// Is the engine's own threshold at or under `size`, so that it compacts (in place, answered by
/// the module) before a turn grows past `size`?
fn engine_compacts_by(rec: &Value, size: usize) -> bool {
    rec.get("engine_auto") == Some(&json!(true))
        && get_u(rec, "engine_auto_at").is_some_and(|t| t <= size)
}

/// The prewarm, as the Stop hook starts it under the launcher: from halfway to the size where the
/// next compaction comes (recompact's mark when its auto-compaction is on, Claude Code's own
/// threshold when that is on, the lower of the two), keep the summary cache warm, so the
/// compaction in the hook finds its summaries written.
#[allow(clippy::too_many_arguments)]
fn prewarm_if_due(
    rec: &Value,
    config: &Value,
    on: bool,
    session: &str,
    transcript: &Path,
    live: usize,
    at: usize,
    target: usize,
) {
    let engine = (rec.get("engine_auto") == Some(&json!(true))).then(|| get_u(rec, "engine_auto_at")).flatten();
    let comes_at = match (on, engine) {
        (true, Some(e)) => at.min(e),
        (true, None) => at,
        (false, Some(e)) => e,
        (false, None) => return,
    };
    if config.get("summarize") == Some(&json!(true)) && live * 2 >= comes_at && live > target {
        launcher::prewarm_in(
            &inproc_dir().join("sessions").join(format!("{}.prewarm.json", safe(session))),
            get_s(config, "summarize_with"),
            session,
            transcript,
            live,
            target,
            true,
        );
    }
}

/// Is this compaction Claude Code's overflow at the end of the window (or its threshold within the
/// last 15% of it), where the twin must be made without a model request? `window` 0: unknown.
pub fn at_window_end(trigger: &str, tokens: usize, window: usize) -> bool {
    trigger == "auto" && window > 0 && tokens * 100 >= window * 85
}

/// The verbatim tail of an in-place twin: a quarter of the conversation. The engine also
/// compacts in the middle of a long turn (`auto`), where keeping the last turn whole would keep
/// nearly everything. The prewarm cuts its units with the same budget, or their summaries would
/// not be found.
pub fn in_place_tail_budget(conversation: usize) -> usize {
    (conversation / 4).max(2000)
}

/// `recompact hook inproc-due`: the hooks module asks, when the session goes idle after a turn,
/// whether to compact now. Input: the session, its transcript, the context size the engine
/// reports (`tokens`), the module's own queued request (`pending`), and the engine's
/// auto-compaction. Answers `{compact, kick, reason, prompt}`; `prompt` is what to send after the
/// compaction when the session was asked to checkpoint mid-task.
pub fn on_inproc_due(input: &Value) -> Value {
    let no = |why: &str| json!({"compact": false, "reason": why});
    let Some(session) = hook_session(input) else { return no("no session id") };
    let Some(rec) = active_for(Some(session)) else { return no("not in place") };
    if let Some(a) = input.get("engine_auto").filter(|v| v.is_boolean()) {
        let at = input.get("engine_auto_at").cloned().unwrap_or(Value::Null);
        update_session(session, |v| {
            v["engine_auto"] = a.clone();
            v["engine_auto_at"] = at;
        });
    }
    let transcript = hook_transcript(input);
    let kick_prompt = |kick: bool| -> Value {
        if !kick {
            return Value::Null;
        }
        let goal = transcript.as_deref().is_some_and(|t| has_active_goal(&load_jsonl(t)));
        json!(if goal { launcher::GOAL_KICK_PROMPT } else { launcher::KICK_PROMPT })
    };
    let module_pending = input.get("pending").is_some_and(|p| p == &json!(true));
    if let Some(p) = rec.get("pending").filter(|p| p.is_object()).cloned() {
        update_session(session, |v| {
            v.as_object_mut().map(|o| o.remove("pending"));
        });
        let kick = p.get("kick") == Some(&json!(true));
        return json!({"compact": true, "kick": kick, "reason": get_s(&p, "reason").unwrap_or("queued"),
                      "prompt": kick_prompt(kick)});
    }
    if module_pending {
        return json!({"compact": true, "kick": false, "reason": "manual", "prompt": Value::Null});
    }
    let Some(transcript) = transcript.clone() else { return no("no transcript") };
    let status = live_status(&transcript);
    let live = get_u(input, "tokens").or(status.as_ref().map(|s| s.0)).unwrap_or(0);
    let model = status.map(|s| s.1).unwrap_or_default();
    let config = config_for(&rec, session, &model, live);
    let (on, _) = auto_for(&config, Some(session));
    let start = get_u(&rec, "start_tokens");
    let (at, _, target) = launcher::thresholds_from(&config, start, session, &model, live);
    prewarm_if_due(&rec, &config, on, session, &transcript, live, at, target);
    if !on {
        return no("auto-compaction is off for this session");
    }
    if live < at {
        return json!({"compact": false, "reason": format!("{} < {}", fmt_k(live), fmt_k(at))});
    }
    let kick = rec.get("nudged").is_some_and(|n| n.is_object());
    json!({"compact": true, "kick": kick, "reason": format!("{} ≥ {}", fmt_k(live), fmt_k(at)),
           "prompt": kick_prompt(kick)})
}

/// PostToolUse in a session that compacts in place. Deep into one long turn, ask the agent to
/// reach a checkpoint and end its turn: the session then compacts in place when it goes idle, and
/// the module tells it to continue. Not asked when the engine's own threshold comes first (the
/// module answers that compaction in place, inside the turn).
pub fn on_post_tool_use(rec: &Value, input: &Value) -> Option<Value> {
    let session = hook_session(input)?;
    let transcript = hook_transcript(input)?;
    let (live, model) = live_status(&transcript)?;
    let config = config_for(rec, session, &model, live);
    let on = launcher::auto_on(&config, Some(session));
    let start = get_u(rec, "start_tokens");
    let (at, checkpoint, target) = launcher::thresholds_from(&config, start, session, &model, live);
    prewarm_if_due(rec, &config, on, session, &transcript, live, at, target);
    if !on || live < checkpoint || engine_compacts_by(rec, checkpoint) {
        return None;
    }
    if rec.pointer("/nudged/tokens").and_then(|t| t.as_u64()).is_some_and(|t| live < t as usize + 50_000) {
        return None;
    }
    update_session(session, |v| v["nudged"] = json!({"tokens": live}));
    Some(json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": format!(
        "recompact: the context is at {} tokens. Reach a clean checkpoint: finish the step in progress \
(do not start a new one), then end your turn with a short status: done, in progress, and the exact next \
step with the reason for it (the hypothesis or the planned change, and the evidence). The session is then \
compacted in place (same process; background work keeps running) and you will be told to continue.",
        fmt_k(live))}}))
}

/// Stop in a session that compacts in place: the module decides at idle, so this only says once
/// per 100k of growth that a large session with auto-compaction off can be compacted.
pub fn on_stop(rec: &Value, session: &str, transcript: &Path) -> Option<Value> {
    let (live, model) = live_status(transcript)?;
    let config = config_for(rec, session, &model, live);
    if launcher::auto_on(&config, Some(session)) {
        return None;
    }
    let at = launcher::mark_from(&config, session, &model, live);
    if live < at || rec.pointer("/suggested/tokens").and_then(|t| t.as_u64()).is_some_and(|t| live < t as usize + 100_000) {
        return None;
    }
    update_session(session, |v| v["suggested"] = json!({"tokens": live}));
    Some(json!({"systemMessage": format!(
        "recompact: this session is at {} tokens. Type /recompact to compact it in place (nothing \
restarts); /recompact on makes it happen by itself.", fmt_k(live))}))
}

/// Which path a session's compaction takes, and why: (in place, one line).
pub fn path_report(session: Option<&str>) -> (bool, String) {
    if let Some(rec) = active_for(session) {
        return (
            true,
            format!(
                "compacts in place (Claude Code {} loaded recompact's hooks module): it keeps its \
process, id, background work and helpers",
                get_s(&rec, "version").unwrap_or("?")
            ),
        );
    }
    let why = why_not(session);
    let fallback = match Shell::from_env().filter(|s| s.is_own_claude()) {
        Some(s) if s.job().is_some() => "switches background job by `claude attach`, or restarts it".to_string(),
        Some(_) => "switches by the launcher (typing /resume, or a restart)".to_string(),
        None if Job::from_env().is_some() => "has no automatic switch (an unidentified background job)".to_string(),
        None if launcher::served_by_gateway() => "compacts through the desktop gateway".to_string(),
        None => "has no switch: /recompact compacts and prints a resume command".to_string(),
    };
    (false, format!("{fallback}; not in place because {why}"))
}

fn why_not(session: Option<&str>) -> String {
    let by_pid = claude_pid_env().and_then(|p| read_json(&pid_state_path(p)));
    let rec = by_pid.or_else(|| session.and_then(|s| read_json(&session_state_path(s))));
    match rec {
        Some(r) if r.get("active") != Some(&json!(true)) => get_s(&r, "why").unwrap_or("the module is off").to_string(),
        Some(_) => "its record is from a claude process that has ended".to_string(),
        None if std::env::var("RECOMPACT_INPROC").is_ok_and(|v| v == "0") => "RECOMPACT_INPROC=0".to_string(),
        None if !claude_may_load_modules() => {
            "this Claude Code is older than the hooks modules the switch needs (2.1.335+)".to_string()
        }
        None => "Claude Code did not load recompact's hooks module (an older build, a host without \
hooks modules, or it refused the module: `claude --debug` logs which)"
            .to_string(),
    }
}

/// `recompact doctor`'s line on the default.
pub fn doctor_default_line() -> String {
    if std::env::var("RECOMPACT_INPROC").is_ok_and(|v| v == "0") {
        "note  in-place switch: off here (RECOMPACT_INPROC=0); compaction takes the launcher path".into()
    } else {
        "ok    in-place switch: on wherever Claude Code loads recompact's hooks module (2.1.335+); \
elsewhere the launcher path runs as before. RECOMPACT_INPROC=0 turns it off"
            .into()
    }
}

// ------------------------------------------------------------------------------ in-place twins

/// Where in-place twins are kept. They are records of a compaction, not sessions (the session
/// kept its id), so they stay out of the projects folder that `/resume` lists; recall searches
/// here too.
pub fn twin_store(project_dir: &Path) -> PathBuf {
    let name = project_dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    recompact_home().join("twins").join(name)
}

fn twin_index(store: &Path) -> serde_json::Map<String, Value> {
    read_json(&store.join("index.json"))
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// The in-place twins of `session` recorded in `store`, oldest first.
pub fn stored_twins(store: &Path, session: &str) -> Vec<String> {
    let mut v: Vec<(u64, String)> = twin_index(store)
        .into_iter()
        .filter(|(_, e)| get_s(e, "session") == Some(session))
        .map(|(k, e)| (e.get("at").and_then(|a| a.as_u64()).unwrap_or(0), k))
        .collect();
    v.sort();
    v.into_iter().map(|(_, k)| k).collect()
}

/// Move a twin out of the project folder into the store and record it.
pub fn store_twin(project_dir: &Path, twin: &str, session: &str, generation: u64) -> Option<PathBuf> {
    let store = twin_store(project_dir);
    fs::create_dir_all(&store).ok()?;
    let from = project_dir.join(format!("{twin}.jsonl"));
    let to = store.join(format!("{twin}.jsonl"));
    if fs::rename(&from, &to).is_err() {
        fs::copy(&from, &to).ok()?;
        let _ = fs::remove_file(&from);
    }
    // Its push index goes with it (the session's own hooks do not read a twin's index).
    let _ = fs::rename(crate::push_index_path(&from), crate::push_index_path(&to));
    let mut index = twin_index(&store);
    index.insert(
        twin.to_string(),
        json!({"session": session, "generation": generation, "at": crate::now_unix(),
               "source": project_dir.join(format!("{session}.jsonl"))}),
    );
    write_json(&store.join("index.json"), &Value::Object(index));
    Some(to)
}

fn unstore_twin(project_dir: &Path, twin: &str) {
    let store = twin_store(project_dir);
    let mut index = twin_index(&store);
    if index.remove(twin).is_some() {
        write_json(&store.join("index.json"), &Value::Object(index));
    }
}

/// A session's in-place record, whether or not its claude still runs (`{}` when none).
fn session_record(session: &str) -> Value {
    read_json(&session_state_path(session)).unwrap_or_else(|| json!({}))
}

/// A stored in-place twin by id, in any project's store.
pub fn locate_stored_twin(id: &str) -> Option<PathBuf> {
    let name = format!("{}.jsonl", id.strip_suffix(".jsonl").unwrap_or(id));
    fs::read_dir(recompact_home().join("twins"))
        .ok()?
        .flatten()
        .map(|e| e.path().join(&name))
        .find(|p| p.is_file())
}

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
        // The brief goes to the model as a reminder of its own, not appended to its last reply:
        // read as its own words, the brief's rules on markers did not hold (in a scratch check,
        // haiku took back correct answers 1 time in 3; as a reminder, 0 in 3), and an assistant
        // row last would be a prefill when the engine compacts in the middle of a turn.
        if truthy(r, "recompactPreamble") {
            let blocks = blocks_of(r);
            let body: Vec<&str> = blocks
                .iter()
                .filter(|b| block_type(b) == "text")
                .filter_map(|b| b.get("text").and_then(|v| v.as_str()))
                .collect();
            if !body.is_empty() {
                let text = format!("<system-reminder>\n{}\n</system-reminder>", body.join("\n"));
                out.push(json!({"role": "user", "text": text, "toolUses": []}));
                stats.built += 1;
                last_kind = "";
            }
            continue;
        }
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
    // The brief's own row closes the answer; the results the model has not read are the row before.
    let is_brief = |m: &Value| m["text"].as_str().is_some_and(|t| t.starts_with(crate::IN_PLACE_BRIEF_OPENING));
    let end = messages.len() - messages.iter().rev().take_while(|m| is_brief(m)).count();
    let Some(last) = messages[..end].last_mut() else { return };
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

    // Without a target the twin aims at half the conversation (the system prompt and tools
    // stay), and no higher than the size the session's mark aims at (what the prewarm summarized
    // for), so a `/compact` below the mark still makes it smaller. The engine also compacts in
    // the middle of a long turn (`auto`), where keeping the last turn whole would keep nearly
    // everything, so the verbatim tail gets a quarter.
    let trigger = opts.get("trigger").and_then(|v| v.as_str()).unwrap_or("").to_string();
    opts.insert("force".into(), Value::Bool(true));
    let live: Vec<Value> = source.iter().filter(|r| !truthy(r, "recompactPreamble")).cloned().collect();
    let calib = calibrate_lineage(&live);
    let now = calib.current_tokens(&live);
    let conversation = now.saturating_sub(calib.overhead);
    let rec = session_record(&id);
    let model = live_status(&given).map(|s| s.1).unwrap_or_default();
    let config = config_for(&rec, &id, &model, now);
    let (_, _, mark_target) = launcher::thresholds_from(&config, None, &id, &model, now);
    if !opts.contains_key("target") {
        let target = (calib.overhead + conversation / 2).min(mark_target).max(1);
        opts.insert("target".into(), Value::String(target.to_string()));
    }
    if !opts.contains_key("tail-budget") {
        opts.insert("tail-budget".into(), Value::String(in_place_tail_budget(conversation).to_string()));
    }
    // At the end of the window (the overflow, "prompt too long", arrives as `auto` like the
    // threshold) the twin must come fast: it takes the summaries the prewarm wrote and masks the
    // rest. Anywhere else what the cache lacks is summarized: masking a long turn's results in the
    // middle of it lost what the turn still needed (the model read them again, the context
    // refilled, and Claude Code stopped compacting as thrashing).
    let window = opts.get("window").and_then(|v| v.as_str()).and_then(|s| s.parse::<usize>().ok()).unwrap_or(0);
    let reported = opts.get("context-tokens").and_then(|v| v.as_str()).and_then(|s| s.parse::<usize>().ok());
    if at_window_end(&trigger, now.max(reported.unwrap_or(0)), window) {
        opts.insert("cache-only".into(), Value::Bool(true));
    }
    let o = launcher::continue_opts(&opts, get_s(&config, "summarize_with").or(Some("haiku")));
    let (twin_id, rc) = continue_file(&dir, &id, &o);
    if rc != 0 || twin_id == id {
        return fail(out, "recompact made no smaller twin of this session");
    }
    // The session keeps its id and its file, so the twin is a record of this compaction (recall
    // reads its provenance), not the session's successor: out of the lineage, and out of the
    // project folder, where `/resume` would list it as a session.
    lineage_remove(&dir, &twin_id);
    let generation = 1 + stored_twins(&twin_store(&dir), &id).len() as u64;
    let Some(twin_path) = store_twin(&dir, &twin_id, &id, generation) else {
        let _ = fs::remove_file(dir.join(format!("{twin_id}.jsonl")));
        return fail(out, "could not move the twin into recompact's store");
    };
    // The originals stay in the live file, above the compact boundary; keep them where Claude
    // Code's cleanup does not reach.
    archive_session(&given);
    let mut twin: Vec<Value> = load_jsonl(&twin_path)
        .into_iter()
        .filter(|r| rec_uuid(r).is_some())
        .collect();
    for r in twin.iter_mut().filter(|r| truthy(r, "recompactPreamble")) {
        if let Some(Value::Array(blocks)) = r.pointer_mut("/message/content") {
            for b in blocks.iter_mut().filter(|b| block_type(b) == "text") {
                let t = b["text"].as_str().unwrap_or("").to_string();
                b["text"] = json!(in_place_preamble(&t, &id, generation));
            }
        }
        r["recompactGeneration"] = json!(generation);
        r["recompactInPlace"] = json!(true);
    }
    let body: String = twin.iter().map(|r| format!("{r}\n")).collect();
    let _ = fs::write(&twin_path, body);
    let (mut messages, stats) = twin_messages(&source, &twin, handles.as_ref());
    restore_unseen_results(&source, &mut messages);
    // A user turn whose images the twin elided is built, not kept: only the turns the twin left
    // whole are owed by handle.
    let whole: HashSet<&str> = messages.iter().filter_map(|m| m["handle"].as_str()).collect();
    let owed: Vec<String> = user_handles.into_iter().filter(|h| whole.contains(h.as_str())).collect();
    if let Err(e) = check_messages(&messages, &owed) {
        let _ = fs::remove_file(&twin_path);
        unstore_twin(&dir, &twin_id);
        return fail(out, &format!("the twin does not map to engine rows: {e}"));
    }
    let (twin_active, _) = select_active(twin.clone());
    let twin_tokens = calib.context_tokens(&twin_active);
    update_session(&id, |v| {
        v["last_twin"] = json!({"twin": twin_id, "tokens": twin_tokens, "before": now,
                                "trigger": trigger, "at": crate::now_unix()});
        v["compactions"] = json!(get_u(v, "compactions").unwrap_or(0) + 1);
        if let Some(o) = v.as_object_mut() {
            o.remove("nudged");
        }
    });
    let body = json!({
        "messages": messages,
        "twin": twin_id,
        "twinPath": twin_path,
        "generation": generation,
        "tokensBefore": now,
        "tokensAfter": twin_tokens,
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
