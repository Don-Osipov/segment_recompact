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
    // A session record counts while its claude's own record stands.
    on_inproc_start(&json!({"session_id": session_id(), "version": "2.1.341", "interactive": true,
                            "pid": std::process::id()}));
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
    assert!(at_window_end("plugin", 990_000, 1_000_000), "recompact's own call after a turn ended at the window");
    assert!(!at_window_end("manual", 990_000, 1_000_000), "a /compact someone asked for");
    assert!(!at_window_end("auto", 990_000, 0), "window unknown");
}

#[test]
fn inside_a_turn_the_plan_keeps_recent_output_and_lands_well_under_the_trigger() {
    // Between turns: half the conversation, a quarter verbatim, any result taken.
    let p = build_plan("manual", true, 170_000, 35_000, 135_000, 120_000, 21_000);
    assert!(!p.mid_turn);
    assert_eq!(p.steps.len(), 1);
    assert_eq!(p.steps[0].tail, 33_750);
    // Claude Code's threshold inside a turn: aim at 45% of the triggering size, the turn's newest
    // output gets two thirds of the room above the system prompt, then less; accept up to 60%.
    let p = build_plan("auto", true, 170_000, 35_000, 135_000, 120_000, 21_000);
    assert!(p.mid_turn);
    assert_eq!(p.steps[0].target, 76_500);
    assert_eq!(p.room, 41_500);
    assert_eq!(p.steps.iter().map(|s| s.tail).collect::<Vec<_>>(), vec![27_666, 21_000], "never less than the newest output");
    assert_eq!(p.accept_at, 102_000);
    // A threshold so close to the system prompt that the newest output cannot stay readable under
    // 60%: nothing is built, and the compaction is declined until the turn ends.
    assert!(build_plan("auto", true, 70_000, 35_000, 35_000, 120_000, 21_000).steps.is_empty());
    // At a turn boundary Claude Code's `auto` is a plain compaction.
    assert!(!build_plan("auto", false, 170_000, 35_000, 135_000, 120_000, 21_000).mid_turn);
}

#[test]
fn a_turn_is_under_way_when_the_source_ends_in_a_tool_step() {
    let s = session_id();
    let rec = |kind: &str, content: Value| json!({"type": kind, "uuid": uuid_v4(), "sessionId": s, "isSidechain": false,
                                                    "message": {"role": kind, "content": content}});
    let prompt = rec("user", json!("read it"));
    let call = rec("assistant", json!([{"type": "tool_use", "id": "t1", "name": "Read", "input": {}}]));
    let result = rec("user", json!([{"type": "tool_result", "tool_use_id": "t1", "content": "x"}]));
    let reply = rec("assistant", json!([{"type": "text", "text": "done"}]));
    assert!(inside_a_turn(&[prompt.clone(), call.clone(), result.clone()]));
    assert!(inside_a_turn(&[prompt.clone(), call.clone()]));
    assert!(!inside_a_turn(&[prompt.clone(), call, result, reply]));
    assert!(!inside_a_turn(&[prompt]), "a prompt not yet answered is a boundary");
}

#[test]
fn an_unseen_result_larger_than_the_room_is_never_shown_and_says_so() {
    let s = session_id();
    let source = vec![
        json!({"type": "user", "uuid": "a1000000-0000-4000-8000-000000000001", "sessionId": s, "message": {"role": "user", "content": "read"}}),
        json!({"type": "assistant", "uuid": "a1000000-0000-4000-8000-000000000002", "sessionId": s,
               "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "big", "name": "Bash", "input": {}}]}}),
        json!({"type": "user", "uuid": "b2000000-0000-4000-8000-000000000003", "sessionId": s,
               "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "big", "content": "y".repeat(50_000)}]}}),
    ];
    let mut msgs = vec![
        json!({"role": "user", "text": "", "toolUses": [], "handle": "a1000000-0000-4000-8000-000000000001"}),
        json!({"role": "assistant", "text": "", "toolUses": [{"tool_use_id": "big", "tool": "Bash", "input": {}}]}),
        json!({"role": "user", "text": "", "toolUses": [], "toolResults": [{"tool_use_id": "big", "text": "[recompact: elided]", "isError": false}]}),
    ];
    restore_unseen_results(&source, &mut msgs, 10_000);
    let t = msgs[2]["toolResults"][0]["text"].as_str().unwrap();
    assert!(t.contains("too large for the context window, so it was never shown") && t.contains("rehydrate b2000000"), "{t}");
    restore_unseen_results(&source, &mut msgs, usize::MAX);
    assert_eq!(msgs[2]["toolResults"][0]["text"].as_str().unwrap().len(), 50_000);
}

#[test]
fn the_window_claude_code_reports_sets_the_default_mark() {
    // A Sonnet or Opus plan with a 200k window: the model name alone reads as 1M (mark 500k).
    let dir = tmp_dir();
    let s = session_id();
    let t = transcript(&dir, &s, 30_000);
    start(&s, &t);
    update_session(&s, |v| v["window"] = json!(200_000));
    switch("on", None, Some(&s), None, Some(&t), false);
    let d = on_inproc_due(&json!({"session_id": s, "transcript_path": t, "tokens": 150_000}));
    assert_eq!(d["compact"], true, "{d}");
    let text = switch("status", None, Some(&s), None, Some(&t), false);
    assert!(text.contains("at 140k"), "{text}");
}

#[test]
fn a_turn_that_ended_at_the_window_is_compacted_whatever_the_setting() {
    // Claude Code's auto-compaction off, recompact's off too: "Prompt is too long" ends the turn.
    let dir = tmp_dir();
    let s = session_id();
    let t = transcript(&dir, &s, 30_000);
    start(&s, &t);
    update_session(&s, |v| v["window"] = json!(200_000));
    transcript(&dir, &s, 190_000);
    let d = on_inproc_due(&json!({"session_id": s, "transcript_path": t, "tokens": 190_000}));
    assert_eq!(d["compact"], true, "{d}");
    assert_eq!(d["prompt"], Value::Null, "a turn that ended on its own waits for the person");
    // The API refused the next turn as too long: the cut-off work goes on.
    append(&t, &[json!({"type": "assistant", "uuid": uuid_v4(), "parentUuid": null, "sessionId": s, "isSidechain": false,
                        "isApiErrorMessage": true, "apiError": "prompt_too_long",
                        "message": {"id": uuid_v4(), "role": "assistant", "model": "<synthetic>", "type": "message",
                                    "content": [{"type": "text", "text": "Prompt is too long"}]}})]);
    let d = on_inproc_due(&json!({"session_id": s, "transcript_path": t, "tokens": 0}));
    assert_eq!(d["compact"], true, "{d}");
    assert_eq!(d["prompt"], KICK_PROMPT, "and the cut-off work goes on");
    let roomy = session_id();
    let t = transcript(&dir, &roomy, 30_000);
    start(&roomy, &t);
    update_session(&roomy, |v| v["window"] = json!(200_000));
    transcript(&dir, &roomy, 120_000);
    let d = on_inproc_due(&json!({"session_id": roomy, "transcript_path": t, "tokens": 120_000}));
    assert_eq!(d["compact"], false, "room left: the setting decides");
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
