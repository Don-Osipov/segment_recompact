//! The switch in place as the default: a claude whose hooks module reported itself at session
//! start compacts in place, and every other path (launcher handoff, PreCompact block, checkpoint
//! request for a restart, gateway marker) stands aside for its sessions.
//!
//! This test binary runs as "a claude that loaded the module": CLAUDE_PID is this process, and
//! the module's report names it. `inproc_fallback.rs` is the same hooks with no report.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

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

fn tmp_dir() -> PathBuf {
    isolate();
    let dir = std::env::temp_dir().join(format!("recompact-test-{}", uuid_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn session_id() -> String {
    uuid_v4()
}

fn append(path: &Path, records: &[Value]) {
    let mut f = fs::OpenOptions::new().create(true).append(true).open(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

/// A transcript whose last response says the context holds `tokens`.
fn transcript(dir: &Path, session: &str, tokens: u64) -> PathBuf {
    let p = dir.join(format!("{session}.jsonl"));
    append(&p, &[
        json!({"type": "user", "uuid": uuid_v4(), "parentUuid": null, "sessionId": session,
               "timestamp": "2026-12-10T10:00:00.000Z", "isSidechain": false,
               "message": {"role": "user", "content": "go on"}}),
        json!({"type": "assistant", "uuid": uuid_v4(), "parentUuid": null, "sessionId": session,
               "timestamp": "2026-12-10T10:00:01.000Z", "isSidechain": false,
               "message": {"id": format!("msg_{}", uuid_v4()), "role": "assistant", "model": "claude-opus-5-5",
                           "type": "message", "stop_reason": "end_turn",
                           "content": [{"type": "text", "text": "done"}],
                           "usage": {"input_tokens": 5, "cache_read_input_tokens": tokens - 5,
                                     "cache_creation_input_tokens": 0, "output_tokens": 10}}}),
    ]);
    p
}

fn start(session: &str, transcript: &Path) -> Value {
    on_inproc_start(&json!({"session_id": session, "transcript_path": transcript,
                            "version": "2.1.341", "interactive": true,
                            "pid": std::process::id(), "engine_auto": false}))
}

fn hook_input(session: &str, transcript: &Path) -> Value {
    json!({"session_id": session, "transcript_path": transcript})
}

fn record(session: &str) -> Value {
    serde_json::from_str(&fs::read_to_string(session_state_path(session)).unwrap()).unwrap()
}

#[test]
fn the_module_report_makes_the_session_and_the_process_in_place() {
    let dir = tmp_dir();
    let s = session_id();
    let t = transcript(&dir, &s, 50_000);
    assert_eq!(start(&s, &t)["active"], true);
    let rec = active_for(Some(&s)).expect("in place");
    assert_eq!(rec["version"], "2.1.341");
    assert!(pid_state_path(std::process::id()).exists());
    // After /clear the session id is new; the process's record covers it, and the session gets
    // a record of its own.
    let cleared = session_id();
    assert!(active_for(Some(&cleared)).is_some());
    assert_eq!(record(&cleared)["pid"], std::process::id());
}

#[test]
fn a_record_from_a_process_that_ended_counts_for_nothing() {
    isolate();
    let s = session_id();
    // A pid that names no running process.
    let mut child = std::process::Command::new("true").spawn().unwrap();
    let dead = child.id();
    child.wait().unwrap();
    update_session(&s, |v| {
        v["pid"] = json!(dead);
        v["active"] = json!(true);
    });
    assert!(active_with(Some(&s), None).is_none(), "dead pid");
    // A live pid whose start time differs: the pid was reused by another process.
    update_session(&s, |v| {
        v["pid"] = json!(std::process::id());
        v["started"] = json!("Thu Jan  1 00:00:00 1970");
    });
    assert!(active_with(Some(&s), None).is_none(), "reused pid");
    update_session(&s, |v| v["started"] = json!(process_started(std::process::id())));
    assert!(active_with(Some(&s), None).is_some(), "the same process");
}

#[test]
fn the_module_turned_off_leaves_the_old_path() {
    isolate();
    let s = session_id();
    let rec = on_inproc_start(&json!({"session_id": s, "disabled": "RECOMPACT_INPROC=0", "pid": 1}));
    assert_eq!(rec["active"], false);
    assert_eq!(rec["why"], "RECOMPACT_INPROC=0");
    assert!(active_with(Some(&s), None).is_none());
    let lacking = session_id();
    let rec = on_inproc_start(&json!({"session_id": lacking, "missing": ["$.process.run"], "pid": 1}));
    assert!(rec["why"].as_str().unwrap().contains("$.process.run"), "{rec}");
}

#[test]
fn every_other_path_stands_aside_for_an_in_place_session() {
    let dir = tmp_dir();
    let s = session_id();
    let t = transcript(&dir, &s, 700_000);
    start(&s, &t);
    let input = hook_input(&s, &t);
    // A launcher's state for the same session: its handoff must not run.
    let state = dir.join("shell");
    fs::create_dir_all(&state).unwrap();
    let shell = || Shell {
        dir: state.clone(),
        config: json!({"launcher": std::process::id(), "child": std::process::id(), "auto": true, "inplace": true}),
    };
    fs::write(state.join("session.json"), json!({"session": s, "transcript": t}).to_string()).unwrap();
    // PreCompact: no block for the engine's own compaction (it runs only when the module stood aside).
    let mut pc = input.clone();
    pc["trigger"] = json!("auto");
    assert_eq!(on_pre_compact_in(Some(shell()), &pc), None);
    // Stop: no handoff request, whatever the size.
    let out = on_stop_in(Some(shell()), &input);
    assert!(!state.join("request.json").exists(), "no launcher request; got {out:?}");
    // A typed /recompact is queued for the module, not handed to the launcher.
    let mut p = input.clone();
    p["prompt"] = json!("/recompact");
    let out = on_prompt_in(Some(shell()), &p).expect("blocked");
    assert!(out["reason"].as_str().unwrap().contains("in place"), "{out}");
    assert!(!state.join("request.json").exists());
    assert_eq!(record(&s)["pending"]["reason"], "manual");
}

#[test]
fn the_mark_is_judged_by_the_binary_when_the_session_goes_idle() {
    let dir = tmp_dir();
    let s = session_id();
    // Opened small (a session opened over its mark waits for real growth first).
    let t = transcript(&dir, &s, 30_000);
    start(&s, &t);
    let due =|tokens: u64| on_inproc_due(&json!({"session_id": s, "transcript_path": t, "tokens": tokens}));
    // Off by default: nothing.
    assert_eq!(due(300_000)["compact"], false);
    // `/recompact on 200k` for this session.
    let out = switch("on", Some("200k"), Some(&s), None, Some(&t), false);
    assert!(!out.contains("not started through recompact"), "{out}");
    assert_eq!(due(150_000)["compact"], false);
    let d = due(300_000);
    assert_eq!(d["compact"], true, "{d}");
    assert_eq!(d["kick"], false);
    // After an in-place compaction that left 180k, the next one waits for real growth.
    update_session(&s, |v| v["last_twin"] = json!({"tokens": 180_000}));
    assert_eq!(due(210_000)["compact"], false, "re-armed");
    assert_eq!(due(240_000)["compact"], true);
    // A queued request (`recompact handoff --continue-after`) goes at the next idle, with the
    // prompt that tells the session to carry on.
    queue(&s, "agent", true);
    let d = due(10_000);
    assert_eq!(d["compact"], true);
    assert_eq!(d["prompt"], KICK_PROMPT);
    assert!(record(&s).get("pending").is_none(), "taken once");
    // The module's own pending /recompact.
    let d = on_inproc_due(&json!({"session_id": s, "transcript_path": t, "tokens": 1, "pending": true}));
    assert_eq!(d["compact"], true);
}

#[test]
fn a_long_turn_is_asked_to_checkpoint_unless_the_engine_compacts_first() {
    let dir = tmp_dir();
    let s = session_id();
    let t = transcript(&dir, &s, 30_000);
    start(&s, &t);
    switch("on", Some("500k"), Some(&s), None, Some(&t), false);
    transcript(&dir, &s, 700_000);
    let input = hook_input(&s, &t);
    // The engine's threshold (in place, answered by the module) comes before the checkpoint.
    update_session(&s, |v| {
        v["engine_auto"] = json!(true);
        v["engine_auto_at"] = json!(600_000);
    });
    assert_eq!(on_post_tool_use_in(None, &input), None);
    // Engine auto-compaction off (Don's setting): the checkpoint request, worded for in place.
    update_session(&s, |v| v["engine_auto"] = json!(false));
    let out = on_post_tool_use_in(None, &input).expect("checkpoint");
    let text = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(text.contains("compacted in place"), "{text}");
    assert_eq!(on_post_tool_use_in(None, &input), None, "once per 50k");
    // When the turn ends the session compacts and is told to continue.
    let d = on_inproc_due(&json!({"session_id": s, "transcript_path": t, "tokens": 700_000}));
    assert_eq!(d["compact"], true);
    assert_eq!(d["kick"], true);
    assert_eq!(d["prompt"], KICK_PROMPT);
}

#[test]
fn only_the_end_of_the_window_skips_the_summarizer() {
    assert!(at_window_end("auto", 990_000, 1_000_000), "the overflow");
    assert!(at_window_end("auto", 170_000, 200_000), "a threshold in the last 15%");
    assert!(!at_window_end("auto", 600_000, 1_000_000), "a threshold with room left");
    assert!(!at_window_end("manual", 990_000, 1_000_000), "a /compact someone asked for");
    assert!(!at_window_end("auto", 990_000, 0), "window unknown");
}

#[test]
fn handoff_from_the_agent_is_queued_for_the_module() {
    let dir = tmp_dir();
    let s = session_id();
    let t = transcript(&dir, &s, 100_000);
    start(&s, &t);
    assert_eq!(cmd_handoff(&[s.clone(), "--continue-after".into()]), 0);
    assert_eq!(record(&s)["pending"]["kick"], true);
}

#[test]
fn status_and_doctor_say_which_path_and_why() {
    let dir = tmp_dir();
    let s = session_id();
    let t = transcript(&dir, &s, 100_000);
    start(&s, &t);
    let (on, why) = path_report(Some(&s));
    assert!(on);
    assert!(why.contains("in place") && why.contains("2.1.341"), "{why}");
    let text = switch("status", None, Some(&s), None, Some(&t), false);
    assert!(text.contains("Path: this session compacts in place"), "{text}");
}
