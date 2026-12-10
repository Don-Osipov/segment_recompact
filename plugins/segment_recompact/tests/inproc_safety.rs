//! The switch in place stays safe to install and to switch: it is on only where the module can
//! act, the window-end rescue never speaks unasked or loops, a killed build leaves nothing for
//! `/resume`, a summarizer that stalls is cut off, and the launcher never waits on a cold build.
//!
//! Runs as "a claude that loaded the module": CLAUDE_PID is this process.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use recompact::*;
use serde_json::{json, Value};

fn isolate() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let home = std::env::temp_dir().join(format!("recompact-test-home-{}", uuid_v4()));
        fs::create_dir_all(&home).unwrap();
        std::env::set_var("RECOMPACT_HOME", &home);
        std::env::set_var("CLAUDE_PID", std::process::id().to_string());
        for k in ["RECOMPACT_SHELL", "CLAUDE_JOB_DIR", "RECOMPACT_INPROC", "RECOMPACT_AT", "RECOMPACT_AUTO"] {
            std::env::remove_var(k);
        }
    });
}

/// A scratch folder, held with the lock that runs these tests one at a time: they share this
/// process's claude record and the summarizer's deadline, as one claude's sessions do.
struct Scratch {
    dir: PathBuf,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl std::ops::Deref for Scratch {
    type Target = PathBuf;
    fn deref(&self) -> &PathBuf {
        &self.dir
    }
}

fn tmp_dir() -> Scratch {
    static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    isolate();
    let dir = std::env::temp_dir().join(format!("recompact-test-{}", uuid_v4()));
    fs::create_dir_all(&dir).unwrap();
    Scratch { dir, _serial: serial }
}

fn append(path: &Path, records: &[Value]) {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

/// A turn whose last response says the context holds `tokens`.
fn turn(path: &Path, session: &str, tokens: u64) {
    append(path, &[
        json!({"type": "user", "uuid": uuid_v4(), "parentUuid": null, "sessionId": session,
               "timestamp": "2026-12-10T10:00:00.000Z", "isSidechain": false,
               "message": {"role": "user", "content": "go on"}}),
        json!({"type": "assistant", "uuid": uuid_v4(), "parentUuid": null, "sessionId": session,
               "timestamp": "2026-12-10T10:00:01.000Z", "isSidechain": false,
               "message": {"id": format!("msg_{}", uuid_v4()), "role": "assistant", "model": "claude-opus-5-5",
                           "type": "message", "stop_reason": "end_turn",
                           "content": [{"type": "text", "text": "Shall I go on with the second file?"}],
                           "usage": {"input_tokens": 5, "cache_read_input_tokens": tokens - 5,
                                     "cache_creation_input_tokens": 0, "output_tokens": 10}}}),
    ]);
}

/// The API's refusal of a prompt too long, as Claude Code records it.
fn overflow(path: &Path, session: &str) {
    append(path, &[
        json!({"type": "user", "uuid": uuid_v4(), "parentUuid": null, "sessionId": session, "isSidechain": false,
               "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "big"}]}}),
        json!({"type": "assistant", "uuid": uuid_v4(), "parentUuid": null, "sessionId": session, "isSidechain": false,
               "message": {"id": uuid_v4(), "model": "<synthetic>", "role": "assistant", "type": "message",
                           "stop_reason": "stop_sequence",
                           "usage": {"input_tokens": 0, "output_tokens": 0, "cache_creation_input_tokens": 0, "cache_read_input_tokens": 0},
                           "content": [{"type": "text", "text": "Prompt is too long"}]},
               "apiError": "prompt_too_long", "error": "invalid_request", "isApiErrorMessage": true}),
    ]);
}

fn start_with(session: &str, transcript: &Path, extra: Value) -> Value {
    let mut input = json!({"session_id": session, "transcript_path": transcript, "version": "2.1.341",
                           "interactive": true, "pid": std::process::id(), "engine_auto": false});
    for (k, v) in extra.as_object().unwrap() {
        input[k] = v.clone();
    }
    on_inproc_start(&input)
}

fn record(session: &str) -> Value {
    serde_json::from_str(&fs::read_to_string(session_state_path(session)).unwrap()).unwrap()
}

fn due(session: &str, transcript: &Path, tokens: u64) -> Value {
    on_inproc_due(&json!({"session_id": session, "transcript_path": transcript, "tokens": tokens}))
}

// ---------------------------------------------------------------- 1. on only where it can act

#[test]
fn headless_with_claude_code_auto_compaction_off_is_not_in_place() {
    let dir = tmp_dir();
    let s = uuid_v4();
    let t = dir.join(format!("{s}.jsonl"));
    turn(&t, &s, 30_000);
    let r = start_with(&s, &t, json!({"interactive": false, "engine_auto": false}));
    assert_eq!(r["active"], false, "{r}");
    assert!(r["why"].as_str().unwrap().contains("headless"), "{r}");
    assert!(active_for(Some(&s)).is_none());
    // Headless with Claude Code's own auto-compaction on: the module answers that one in place.
    let r = start_with(&s, &t, json!({"interactive": false, "engine_auto": true}));
    assert_eq!(r["active"], true, "{r}");
    // ... until it is turned off: then the old path runs again.
    let d = on_inproc_due(&json!({"session_id": s, "transcript_path": t, "tokens": 30_000, "engine_auto": false}));
    assert_eq!(d["compact"], false);
    assert!(active_for(Some(&s)).is_none(), "off once nothing can compact in place");
    // A person at the prompt: on, whatever Claude Code's setting.
    let r = start_with(&s, &t, json!({"interactive": true, "engine_auto": false}));
    assert_eq!(r["active"], true, "{r}");
    assert_eq!(r["pid"], std::process::id());
}

// ---------------------------------------------------------------- 2. the window-end rescue

fn at_the_window(dir: &Path) -> (String, PathBuf) {
    let s = uuid_v4();
    let t = dir.join(format!("{s}.jsonl"));
    turn(&t, &s, 30_000);
    start_with(&s, &t, json!({"window": 200_000}));
    (s, t)
}

#[test]
fn a_turn_that_ended_normally_at_the_window_is_compacted_but_nobody_is_told_to_continue() {
    let dir = tmp_dir();
    let (s, t) = at_the_window(&dir);
    turn(&t, &s, 190_000);
    let d = due(&s, &t, 190_000);
    assert_eq!(d["compact"], true, "{d}");
    assert_eq!(d["kick"], false, "the turn ended with a question to the person: {d}");
    assert_eq!(d["prompt"], Value::Null);
}

#[test]
fn the_api_refusal_gets_one_continue_prompt_until_a_turn_ends_normally() {
    let dir = tmp_dir();
    let (s, t) = at_the_window(&dir);
    turn(&t, &s, 150_000);
    overflow(&t, &s);
    assert!(ended_in_prompt_too_long(&t));
    // Claude Code reports no usage for the refused request: the size alone would not show it.
    let d = due(&s, &t, 0);
    assert_eq!(d["compact"], true, "{d}");
    assert_eq!(d["kick"], true);
    assert_eq!(d["prompt"], KICK_PROMPT);
    // The twin went in, the prompt was sent, and that turn overflowed again: compacted, but no
    // second prompt, so the session cannot loop.
    update_session(&s, |v| v["last_twin"] = json!({"tokens": 40_000}));
    overflow(&t, &s);
    let d = due(&s, &t, 0);
    assert_eq!(d["compact"], true, "{d}");
    assert_eq!(d["kick"], false, "{d}");
    // A turn that ends normally re-arms it.
    turn(&t, &s, 60_000);
    assert_eq!(due(&s, &t, 60_000)["compact"], false);
    overflow(&t, &s);
    assert_eq!(due(&s, &t, 0)["kick"], true);
}

#[test]
fn no_rescue_when_the_last_twin_was_already_at_the_end_of_the_window() {
    let dir = tmp_dir();
    let (s, t) = at_the_window(&dir);
    update_session(&s, |v| v["last_twin"] = json!({"tokens": 175_000}));
    turn(&t, &s, 190_000);
    overflow(&t, &s);
    let d = due(&s, &t, 0);
    assert_eq!(d["compact"], false, "{d}");
    assert!(d["reason"].as_str().unwrap().contains("would not help"), "{d}");
}

#[test]
fn the_checkpoint_the_agent_was_asked_for_still_continues_at_the_window() {
    let dir = tmp_dir();
    let (s, t) = at_the_window(&dir);
    update_session(&s, |v| v["nudged"] = json!({"tokens": 185_000}));
    turn(&t, &s, 190_000);
    let d = due(&s, &t, 190_000);
    assert_eq!(d["compact"], true);
    assert_eq!(d["kick"], true, "{d}");
}

// ---------------------------------------------------------------- 3. the record follows the module

#[test]
fn a_session_record_counts_only_while_its_claude_record_stands() {
    let dir = tmp_dir();
    let s = uuid_v4();
    let t = dir.join(format!("{s}.jsonl"));
    turn(&t, &s, 30_000);
    start_with(&s, &t, json!({}));
    assert!(active_with(Some(&s), None).is_some(), "the launcher (no CLAUDE_PID) sees it in place");
    // The module could not report again and removed its claude's record.
    let pid_rec = pid_state_path(std::process::id());
    let saved = fs::read_to_string(&pid_rec).unwrap();
    fs::remove_file(&pid_rec).unwrap();
    assert!(active_with(Some(&s), None).is_none(), "the launcher takes the old path");
    assert!(active_with(Some(&s), Some(std::process::id())).is_none(), "and so do the hooks");
    fs::write(&pid_rec, saved).unwrap();
}

#[test]
fn a_typed_recompact_queued_between_turns_does_not_promise_this_turn() {
    let dir = tmp_dir();
    let s = uuid_v4();
    let t = dir.join(format!("{s}.jsonl"));
    turn(&t, &s, 30_000);
    start_with(&s, &t, json!({}));
    // Claude Code's bookkeeping after a turn: the session is between turns.
    append(&t, &[json!({"type": "system", "subtype": "turn_duration", "uuid": uuid_v4(), "sessionId": s, "durationMs": 10})]);
    let out = on_prompt_in(None, &json!({"session_id": s, "transcript_path": t, "prompt": "/recompact"})).expect("blocked");
    let text = out["reason"].as_str().unwrap();
    assert!(text.contains("next turn") && text.contains("/compact"), "{text}");
}

// ---------------------------------------------------------------- 4. version floor

#[test]
fn below_the_floor_version_the_switch_is_off() {
    assert!(below_inproc_floor("2.1.334"));
    assert!(below_inproc_floor("2.1.300"));
    assert!(!below_inproc_floor("2.1.335"));
    assert!(!below_inproc_floor("2.1.341"));
    assert!(!below_inproc_floor("2.1.335-dev.20261201.t101500.sha1a2b3c4"));
    assert!(!below_inproc_floor("2.2.0"));
    assert!(!below_inproc_floor("unknown"));
    let dir = tmp_dir();
    let s = uuid_v4();
    let t = dir.join(format!("{s}.jsonl"));
    turn(&t, &s, 30_000);
    let r = start_with(&s, &t, json!({"version": "2.1.320"}));
    assert_eq!(r["active"], false);
    assert!(r["why"].as_str().unwrap().contains("older than 2.1.335"), "{r}");
    std::env::set_var("CLAUDE_CODE_EXECPATH", "/x/versions/2.1.334");
    assert!(!claude_may_load_modules());
    std::env::set_var("CLAUDE_CODE_EXECPATH", "/x/versions/2.1.335");
    assert!(claude_may_load_modules());
    std::env::remove_var("CLAUDE_CODE_EXECPATH");
}

// ---------------------------------------------------------------- 5. time limits, killed builds

fn sleeper(dir: &Path, secs: u32) -> (PathBuf, PathBuf) {
    let mark = dir.join("summarizer-started");
    let bin = dir.join("fake-claude");
    fs::write(&bin, format!("#!/bin/sh\necho started >> '{}'\ncat >/dev/null\nsleep {secs}\n", mark.display())).unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, mark)
}

#[test]
fn a_summarizer_call_past_its_limit_is_killed_and_its_units_come_back_missing() {
    let dir = tmp_dir();
    let (bin, mark) = sleeper(&dir, 30);
    let cfg = SummarizeCfg { bin: bin.to_string_lossy().into_owned(), model: "haiku".into(), escalate_with: None, escalate_above: 1.0 };
    let units = vec![("1.0".to_string(), 0.1f32, "USER: hi\nASSISTANT: hello".to_string())];
    let started = Instant::now();
    let (sums, missing) = {
        let _deadline = SummarizeDeadline::set(Duration::from_secs(2));
        headless_summarize_partial(&units, &cfg, &mut |_| {})
    };
    assert!(started.elapsed() < Duration::from_secs(10), "took {:?}", started.elapsed());
    assert!(sums.is_empty());
    assert_eq!(missing, vec!["1.0".to_string()]);
    assert!(mark.exists(), "the summarizer was called");
}

fn rec(session: &str, kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    let mut r = json!({"type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": session,
                       "timestamp": "2026-12-10T10:00:00.000Z", "cwd": "/tmp/p", "isSidechain": false,
                       "message": {"role": kind, "content": content}});
    if kind == "assistant" {
        r["message"]["id"] = json!(format!("msg_{uuid}"));
        r["message"]["model"] = json!("claude-haiku-5-5");
        r["message"]["type"] = json!("message");
    }
    r
}

/// Six turns of four large tool results each.
fn big_session(session: &str) -> Vec<Value> {
    let u = |n: u32| format!("0f000000-0000-4000-8000-{n:012}");
    let mut out = Vec::new();
    let mut parent: Option<String> = None;
    let mut n = 0u32;
    for t in 0..6 {
        n += 1;
        out.push(rec(session, "user", &u(n), parent.as_deref(), json!(format!("turn {t}: look at the logs"))));
        for step in 0..4 {
            n += 1;
            let a = u(n);
            let id = format!("tu_{t}_{step}");
            out.push(rec(session, "assistant", &a, Some(&u(n - 1)), json!([
                {"type": "text", "text": format!("Step {step} of turn {t}.")},
                {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": format!("cat log{step}")}}])));
            n += 1;
            let body = format!("log {t}/{step}: {}", "line of output that goes on\n".repeat(600));
            let mut r = rec(session, "user", &u(n), Some(&a), json!([{"type": "tool_result", "tool_use_id": id, "content": body}]));
            r["sourceToolAssistantUUID"] = json!(a);
            out.push(r);
        }
        n += 1;
        out.push(rec(session, "assistant", &u(n), Some(&u(n - 1)), json!([{"type": "text", "text": format!("Turn {t} done.")}])));
        parent = Some(u(n));
    }
    out
}

fn write_session(dir: &Path, session: &str) -> (PathBuf, Vec<Value>) {
    let records = big_session(session);
    let file = dir.join(format!("{session}.jsonl"));
    append(&file, &records);
    (file, records)
}

fn handles_of(records: &[Value]) -> Vec<Value> {
    records
        .iter()
        .map(|r| {
            let results = r["message"]["content"].as_array().is_some_and(|a| a.iter().any(|b| b["type"] == "tool_result"));
            json!({"role": r["type"], "handle": r["uuid"], "hasToolResults": results})
        })
        .collect()
}

#[test]
fn an_in_place_build_masks_what_the_summarizer_did_not_write_by_its_budget() {
    let dir = tmp_dir();
    let s = uuid_v4();
    // Long replies with tool work between them: what the plan summarizes rather than masks.
    let mut records = big_session(&s);
    for r in records.iter_mut().filter(|r| r["type"] == "assistant") {
        if let Some(Value::Array(blocks)) = r.pointer_mut("/message/content") {
            for b in blocks.iter_mut().filter(|b| b["type"] == "text") {
                let t = b["text"].as_str().unwrap().to_string();
                b["text"] = json!(format!("{t} {}", "I compared the two logs and found the retry count differs. ".repeat(120)));
            }
        }
    }
    let file = dir.join(format!("{s}.jsonl"));
    append(&file, &records);
    let (bin, mark) = sleeper(&dir, 60);
    let out = dir.join("out.json");
    let started = Instant::now();
    let rc = cmd_inproc_twin(&[
        file.to_string_lossy().into_owned(),
        "--out".into(),
        out.to_string_lossy().into_owned(),
        "--trigger".into(),
        "manual".into(),
        "--summarize-with".into(),
        "haiku".into(),
        "--claude-bin".into(),
        bin.to_string_lossy().into_owned(),
        "--budget-secs".into(),
        "3".into(),
    ]);
    assert_eq!(rc, 0);
    assert!(mark.exists(), "the plan asked the summarizer");
    assert!(started.elapsed() < Duration::from_secs(30), "took {:?}", started.elapsed());
    let answer: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    let msgs = answer["messages"].as_array().unwrap_or_else(|| panic!("no twin: {answer}"));
    assert!(msgs.iter().any(|m| m.to_string().contains("[recompact: elided")), "what was not summarized is masked");
    assert!(record(&s).get("building").is_none(), "the build mark goes with the build");
}

#[test]
fn a_killed_build_leaves_no_twin_or_lineage_entry_in_the_project_folder() {
    let dir = tmp_dir();
    let s = uuid_v4();
    let (file, _) = write_session(&dir, &s);
    start_with(&s, &file, json!({}));
    // An older twin of this session (a launcher-path compaction before), which must stay.
    let older = uuid_v4();
    fs::write(dir.join(format!("{older}.jsonl")), "{}\n").unwrap();
    let mut lineage = serde_json::Map::new();
    lineage.insert(older.clone(), json!({"parent": s, "output": "", "at": 1}));
    // The build that was killed: its mark names a process that is gone, and its twin sits in
    // the project folder with a lineage entry.
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead = child.id();
    child.wait().unwrap();
    let started = now_unix();
    update_session(&s, |v| v["building"] = json!({"at": started, "pid": dead}));
    let left = uuid_v4();
    fs::write(dir.join(format!("{left}.jsonl")), "{}\n").unwrap();
    lineage.insert(left.clone(), json!({"parent": s, "output": "", "at": started}));
    fs::write(dir.join(".recompact-lineage.json"), Value::Object(lineage).to_string()).unwrap();
    // The next idle check undoes it.
    let _ = due(&s, &file, 10_000);
    assert!(!dir.join(format!("{left}.jsonl")).exists(), "the killed build's twin is gone");
    let lineage = fs::read_to_string(dir.join(".recompact-lineage.json")).unwrap();
    assert!(!lineage.contains(&left), "{lineage}");
    assert!(lineage.contains(&older) && dir.join(format!("{older}.jsonl")).exists(), "an older twin stays");
    assert!(record(&s).get("building").is_none());
}

// ---------------------------------------------------------------- 7. smaller items

#[test]
fn the_engine_rows_may_come_in_parts() {
    let dir = tmp_dir();
    let s = uuid_v4();
    let (file, records) = write_session(&dir, &s);
    let text = serde_json::to_string(&handles_of(&records)).unwrap();
    let base = dir.join("handles.json");
    let cut = text.len() / 3;
    for (i, piece) in [&text[..cut], &text[cut..2 * cut], &text[2 * cut..]].iter().enumerate() {
        fs::write(format!("{}.{i}", base.display()), piece).unwrap();
    }
    let out = dir.join("out.json");
    let rc = cmd_inproc_twin(&[
        file.to_string_lossy().into_owned(),
        "--handles".into(),
        base.to_string_lossy().into_owned(),
        "--handles-parts".into(),
        "3".into(),
        "--out".into(),
        out.to_string_lossy().into_owned(),
        "--summarize-with".into(),
        "mask".into(),
    ]);
    assert_eq!(rc, 0);
    let answer: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    let kept = answer["messages"].as_array().unwrap().iter().filter(|m| m["handle"].is_string()).count();
    assert_eq!(kept, 6, "every human turn by handle: {answer}");
}

#[test]
fn twins_stored_at_once_all_stay_in_the_index() {
    let dir = tmp_dir();
    let threads: Vec<_> = (0..12)
        .map(|i| {
            let dir = dir.clone();
            std::thread::spawn(move || {
                for j in 0..8 {
                    let twin = format!("twin-{i}-{j}");
                    fs::write(dir.join(format!("{twin}.jsonl")), "{}\n").unwrap();
                    store_twin(&dir, &twin, &format!("session-{i}"), 1).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let store = twin_store(&dir);
    let total: usize = (0..12).map(|i| stored_twins(&store, &format!("session-{i}")).len()).sum();
    assert_eq!(total, 96);
}

#[test]
fn a_queued_request_is_answered_by_a_compaction_claude_code_made_in_the_turn() {
    let dir = tmp_dir();
    let s = uuid_v4();
    let (file, _) = write_session(&dir, &s);
    start_with(&s, &file, json!({}));
    let twin = |trigger: &str| {
        let out = dir.join("out.json");
        let rc = cmd_inproc_twin(&[
            file.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned(),
            "--trigger".into(),
            trigger.into(),
            "--summarize-with".into(),
            "mask".into(),
        ]);
        assert_eq!(rc, 0);
    };
    // A /recompact typed in the turn, then Claude Code's threshold compacted in place.
    queue(&s, "manual", false);
    twin("auto");
    assert!(record(&s).get("pending").is_none());
    assert_eq!(due(&s, &file, 10_000)["compact"], false, "not again at idle");
    // `recompact handoff --continue-after`, then the same: no second compaction, but the agent
    // that asked is told to continue.
    queue(&s, "agent", true);
    twin("auto");
    let d = due(&s, &file, 10_000);
    assert_eq!(d["compact"], false, "{d}");
    assert_eq!(d["kick"], true);
    assert_eq!(d["prompt"], KICK_PROMPT);
    assert!(record(&s).get("pending").is_none(), "taken once");
}

#[test]
fn records_of_ended_claudes_and_old_work_files_are_pruned() {
    let _scratch = tmp_dir();
    let inproc = pid_state_path(1).parent().unwrap().parent().unwrap().to_path_buf();
    for d in ["pids", "sessions", "work"] {
        fs::create_dir_all(inproc.join(d)).unwrap();
    }
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead = child.id();
    child.wait().unwrap();
    let gone = inproc.join("pids").join(format!("{dead}.json"));
    fs::write(&gone, json!({"pid": dead, "active": true}).to_string()).unwrap();
    let old_session = inproc.join("sessions").join("old-session.json");
    fs::write(&old_session, json!({"pid": dead, "active": true}).to_string()).unwrap();
    let fresh_session = inproc.join("sessions").join("fresh-session.json");
    fs::write(&fresh_session, json!({"pid": dead}).to_string()).unwrap();
    let old_work = inproc.join("work").join("x-1-0.log");
    fs::write(&old_work, "log").unwrap();
    let fresh_work = inproc.join("work").join("x-2-0.log");
    fs::write(&fresh_work, "log").unwrap();
    let week_ago = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
    for p in [&old_session, &old_work] {
        fs::File::options().write(true).open(p).unwrap().set_modified(week_ago).unwrap();
    }
    prune_inproc();
    assert!(!gone.exists() && !old_session.exists() && !old_work.exists());
    assert!(fresh_session.exists() && fresh_work.exists());
}

// ---------------------------------------------------------------- 6. the launcher script

fn target() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        _ => "unknown",
    }
}

/// A plugin copy at version 9.9.9 with no binary for it, a PATH whose `cargo` records each build
/// and takes `secs` to fail, and a `curl` that cannot fetch.
fn launcher_world(secs: u32) -> (PathBuf, PathBuf, PathBuf, String) {
    let root = tmp_dir();
    let plugin = root.join("plugin");
    fs::create_dir_all(plugin.join("bin")).unwrap();
    fs::create_dir_all(plugin.join(".claude-plugin")).unwrap();
    fs::copy(concat!(env!("CARGO_MANIFEST_DIR"), "/bin/recompact"), plugin.join("bin/recompact")).unwrap();
    fs::write(plugin.join(".claude-plugin/plugin.json"), "{\n  \"version\": \"9.9.9\"\n}\n").unwrap();
    let home = root.join("home");
    fs::create_dir_all(home.join("bin")).unwrap();
    let fake = root.join("fakebin");
    fs::create_dir_all(&fake).unwrap();
    let builds = root.join("builds");
    use std::os::unix::fs::PermissionsExt;
    let script = |p: PathBuf, body: String| {
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    };
    script(fake.join("cargo"), format!("#!/bin/sh\necho build >> '{}'\nsleep {secs}\nexit 1\n", builds.display()));
    script(fake.join("curl"), "#!/bin/sh\nexit 22\n".to_string());
    let path = format!("{}:/usr/bin:/bin", fake.display());
    (plugin, home, builds, path)
}

fn run_launcher(plugin: &Path, home: &Path, path: &str) -> (std::process::Output, Duration) {
    let started = Instant::now();
    let out = std::process::Command::new("/bin/sh")
        .arg(plugin.join("bin/recompact"))
        .arg("--version")
        .env("PATH", path)
        .env("RECOMPACT_HOME", home)
        .env_remove("RECOMPACT_BIN")
        .output()
        .unwrap();
    (out, started.elapsed())
}

#[test]
fn with_no_binary_for_this_version_the_newest_one_runs_and_the_build_goes_on_behind_it() {
    let (plugin, home, builds, path) = launcher_world(4);
    let prev = home.join("bin").join(format!("recompact-1.0.0-{}", target()));
    fs::write(&prev, "#!/bin/sh\necho \"prev $*\"\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&prev, fs::Permissions::from_mode(0o755)).unwrap();
    let (out, took) = run_launcher(&plugin, &home, &path);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "prev --version");
    assert!(took < Duration::from_secs(3), "waited {took:?} for a build");
    // The build started in the background.
    let until = Instant::now() + Duration::from_secs(5);
    while !builds.exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(builds.exists(), "cargo ran in the background");
}

#[test]
fn a_build_that_failed_is_not_waited_for_on_every_start() {
    let (plugin, home, builds, path) = launcher_world(0);
    let (first, _) = run_launcher(&plugin, &home, &path);
    assert!(!first.status.success());
    let (second, _) = run_launcher(&plugin, &home, &path);
    assert!(!second.status.success());
    let n = fs::read_to_string(&builds).unwrap().lines().count();
    assert_eq!(n, 1, "one build try in the hour, not one per start");
}
