//! A claude that did not load recompact's hooks module (an older Claude Code, a host without
//! hooks modules, a refused module, RECOMPACT_INPROC=0): no in-place record exists, and every hook
//! takes the launcher path exactly as before.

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
        std::env::set_var("CLAUDE_CODE_EXECPATH", "/Users/x/.local/share/claude/versions/2.1.290");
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

fn transcript(dir: &Path, session: &str, tokens: u64) -> PathBuf {
    let p = dir.join(format!("{session}.jsonl"));
    let mut f = fs::File::create(&p).unwrap();
    for r in [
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
    ] {
        writeln!(f, "{r}").unwrap();
    }
    p
}

#[test]
fn without_the_module_every_hook_takes_the_launcher_path() {
    let dir = tmp_dir();
    let s = uuid_v4();
    let t = transcript(&dir, &s, 700_000);
    let input = json!({"session_id": s, "transcript_path": t});
    assert!(active_for(Some(&s)).is_none());
    let state = dir.join("shell");
    fs::create_dir_all(&state).unwrap();
    let shell = || Shell {
        dir: state.clone(),
        config: json!({"launcher": std::process::id(), "child": std::process::id(), "auto": true, "inplace": true}),
    };
    fs::write(state.join("session.json"), json!({"session": s, "transcript": t}).to_string()).unwrap();
    let mut pc = input.clone();
    pc["trigger"] = json!("auto");
    assert!(on_pre_compact_in(Some(shell()), &pc).is_some(), "PreCompact blocks as before");
    let out = on_post_tool_use_in(Some(shell()), &input).expect("checkpoint request");
    let text = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
    assert!(text.contains("compacted and resumed automatically"), "{text}");
    on_stop_in(Some(shell()), &input);
    let req: Value = serde_json::from_str(&fs::read_to_string(state.join("request.json")).unwrap()).unwrap();
    assert_eq!(req["session"], s, "the launcher gets its handoff request");
    // Outside a launcher a bare /recompact is not the hook's to handle.
    let mut p = input.clone();
    p["prompt"] = json!("/recompact");
    assert_eq!(on_prompt_in(None, &p), None);
    // The module's question at idle answers no.
    assert_eq!(on_inproc_due(&json!({"session_id": s, "transcript_path": t}))["compact"], false);
    let (on, why) = path_report(Some(&s));
    assert!(!on);
    assert!(why.contains("older than the hooks modules"), "{why}");
}

#[test]
fn an_older_claude_code_is_not_kept_waiting_at_session_start() {
    isolate();
    assert!(!claude_may_load_modules(), "2.1.290 has no hooks modules");
    let started = Instant::now();
    assert!(!wait_active(Some(&uuid_v4()), Duration::from_millis(1500)));
    assert!(started.elapsed() < Duration::from_millis(100), "{:?}", started.elapsed());
}
