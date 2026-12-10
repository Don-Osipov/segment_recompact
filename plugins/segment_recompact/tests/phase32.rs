//! The orientation brief quotes the person and names real checks. Measured on 193 real briefs:
//! "Most recent asks" quoted recompact's own restore and kick prompts (in one 48-generation chain
//! all three asks were recompact's), "Standing instructions" carried questions and one-time
//! go-aheads into every later generation, and "Last check run" reported a test started in the
//! background as "exit 0".

use recompact::*;
use serde_json::{json, Value};

const SESSION: &str = "sess-brief";

fn user(uuid: &str, text: &str) -> Value {
    json!({
        "type": "user", "uuid": uuid, "parentUuid": null, "sessionId": SESSION,
        "timestamp": "2026-12-10T00:00:00.000Z", "cwd": "/tmp/p", "userType": "external",
        "isSidechain": false, "message": {"role": "user", "content": text}
    })
}

fn queued(uuid: &str, text: &str) -> Value {
    json!({"type": "attachment", "uuid": uuid, "parentUuid": null, "sessionId": SESSION,
        "timestamp": "2026-12-10T00:00:01.000Z", "isSidechain": false,
        "attachment": {"type": "queued_command", "commandMode": "prompt", "prompt": text}})
}

fn bash_in(uuid: &str, id: &str, input: Value) -> Value {
    json!({
        "type": "assistant", "uuid": uuid, "parentUuid": null, "sessionId": SESSION,
        "timestamp": "2026-12-10T00:00:02.000Z", "userType": "external", "isSidechain": false,
        "message": {"id": format!("msg_{uuid}"), "role": "assistant", "model": "claude-opus-5-5",
            "type": "message", "stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": id, "name": "Bash", "input": input}]}
    })
}

fn bash(uuid: &str, id: &str, cmd: &str) -> Value {
    bash_in(uuid, id, json!({"command": cmd}))
}

fn result(uuid: &str, parent: &str, id: &str, text: &str, is_error: bool) -> Value {
    json!({
        "type": "user", "uuid": uuid, "parentUuid": parent, "sessionId": SESSION,
        "timestamp": "2026-12-10T00:00:03.000Z", "userType": "external", "isSidechain": false,
        "sourceToolAssistantUUID": parent,
        "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": text, "is_error": is_error}
        ]}
    })
}

fn asks_line(records: &[Value]) -> String {
    state_brief(records)
        .into_iter()
        .find(|l| l.starts_with("Most recent asks"))
        .unwrap_or_default()
}

// ------------------------------------------------------------------ 1. recent asks

#[test]
fn recent_asks_skip_the_prompts_recompact_types_into_claude() {
    let carry = json!({"tasks": [{"command": "npm run test:watch", "description": "watch the tests"}]});
    let restore_then_continue = restore_prompt(&carry, true).expect("a restore prompt");
    let restore_then_wait = restore_prompt(&carry, false).expect("a restore prompt");
    // Every text recompact types is recognised from the one shared definition.
    for typed in [restore_then_continue.as_str(), restore_then_wait.as_str(), KICK_PROMPT, GOAL_KICK_PROMPT] {
        assert!(is_recompact_prompt(typed), "{typed}");
    }
    assert!(restore_then_continue.starts_with(RESTORE_PROMPT_OPENING));
    assert!(!is_recompact_prompt("continue with the backfill for 11-03"));
    assert!(!is_recompact_prompt("Recompact is slow today, check why"));

    let recs = vec![
        user("u1", "fix the export job"),
        user("u2", "make the backfill idempotent"),
        queued("q1", "also check the 11-03 rows"),
        user("u3", &restore_then_continue),
        user("u4", KICK_PROMPT),
        user("u5", &restore_then_wait),
        user("u6", GOAL_KICK_PROMPT),
        user("u7", "[Request interrupted by user]"),
        user("u8", "[Request interrupted by user for tool use]"),
    ];
    let line = asks_line(&recs);
    assert_eq!(
        line,
        "Most recent asks, oldest first: \"fix the export job\" → \"make the backfill idempotent\" → \"also check the 11-03 rows\""
    );
    for bad in ["Recompact compacted", "Continue the work", "Request interrupted", "\"continue\""] {
        assert!(!line.contains(bad), "{bad} in {line}");
    }
    // Nor does any of it become a standing instruction.
    let lane = constraint_lane(&recs);
    assert!(lane.iter().all(|q| !q.contains("Start again") && !q.contains("CronList")), "{lane:?}");
}

#[test]
fn with_only_recompact_prompts_after_the_last_human_turn_the_asks_reach_back_to_it() {
    // e5eb49a8's shape: the last three user turns were all recompact's.
    let carry = json!({"tasks": [{"description": "Reader builder 12"}]});
    let recs = vec![
        user("u1", "5. Large brands wait until this reading is repaired. what do you mean repaired"),
        user("u2", "yes start the helpers. ask the speedup session"),
        user("u3", &restore_prompt(&carry, true).unwrap()),
        user("u4", KICK_PROMPT),
        user("u5", &restore_prompt(&carry, true).unwrap()),
    ];
    let line = asks_line(&recs);
    assert!(line.contains("\"5. Large brands wait"), "{line}");
    assert!(line.ends_with("\"yes start the helpers. ask the speedup session\""), "{line}");
}

// ------------------------------------------------------------------ 2. standing instructions

#[test]
fn standing_instructions_drop_questions_go_aheads_and_reasons_but_keep_rules() {
    let not_rules = [
        // Questions without a question mark (each rode 40 or more twins).
        "ok so whats our plan right now going forwards based on what weve discussed",
        "So given this, an the step back that weve taken what is the game plan going forward",
        "And dont you think evaluating against the current logic remains useful going forward",
        "how does this decision affect the 3 things we want to support from now on",
        "what if we just make from now on change to whats currently unpaid",
        // One-time go-aheads.
        "yeah do this both asap no need to wait unless something is blocking it",
        "ok i mean we can play the time by ear no need to pick one",
        // A reason and a status report.
        "this is because we dont currently have a way to change from now on only",
        "ok you should have full disk access now",
    ];
    let rules = [
        "dont use jargon please",
        "You should be actively thinking through the UX of everyone involved",
        "And for terminology it should never be post, its by video",
        "I dont want you to stick to previous decisions simply because that is the way things are",
        "no i mean only make this change going forward so we dont recalculate old videos",
        "yes keep my oct29 answer",
        "lets not overindex on person waiting time",
        "Stop each read at the campaign's start date, for every brand",
        "Never deploy what is not merged",
        "go ahead, and from now on wait for CI before merging",
        "no need to ask me before merging docs PRs",
    ];
    let mut recs = Vec::new();
    for (i, t) in not_rules.iter().chain(rules.iter()).enumerate() {
        recs.push(user(&format!("u{i}"), t));
    }
    let lane = constraint_lane(&recs);
    for t in not_rules {
        assert!(!lane.iter().any(|q| q.contains(t)), "not a rule, but kept: {t}\n{lane:?}");
    }
    for t in rules {
        assert!(lane.iter().any(|q| q == &format!("\"{t}\"")), "a rule, but dropped: {t}\n{lane:?}");
    }
}

// ------------------------------------------------------------------ 3. last check

#[test]
fn a_check_started_in_the_background_is_not_reported_as_passed() {
    // bd498e35: the conformance test only started, and the brief said "exit 0".
    let cmd = "npm run test:firestore-writer-conformance > /tmp/census-reconciler.log 2>&1";
    let started = "Command running in background with ID: b8nyaz049. Output is being written to: /private/tmp/x/tasks/b8nyaz049.output. You will be notified when it completes.";
    let recs = vec![
        user("u1", "run the conformance test"),
        bash_in("a1", "t1", json!({"command": cmd, "run_in_background": true})),
        result("r1", "a1", "t1", started, false),
    ];
    let c = last_check(&recs).expect("a check ran");
    assert!(c.starts_with("`npm run test:firestore-writer-conformance"), "{c}");
    assert!(c.contains("started in the background (task b8nyaz049)"), "{c}");
    assert!(!c.contains("exit 0") && !c.contains("last line"), "{c}");

    // A call that outran its timeout and went on in the background is no result either.
    let moved = "Command did not complete within its 300s timeout and was moved to the background (ID: bavtve9qj). Output is being written to: /private/tmp/x/tasks/bavtve9qj.output.";
    let recs = vec![
        user("u1", "run the tests"),
        bash("a1", "t1", "npx vitest run lib/x"),
        result("r1", "a1", "t1", moved, false),
    ];
    let c = last_check(&recs).expect("a check ran");
    assert!(c.contains("started in the background (task bavtve9qj)"), "{c}");
}

#[test]
fn a_background_checks_task_notice_says_how_it_ended() {
    let notice = |status: &str, summary: &str, by_task_id: bool| {
        format!(
            "<task-notification>\n<task-id>b8nyaz049</task-id>\n{}<output-file>/tmp/x</output-file>\n<status>{status}</status>\n<summary>{summary}</summary>\n</task-notification>",
            if by_task_id { String::new() } else { "<tool-use-id>t1</tool-use-id>\n".into() }
        )
    };
    let started = "Command running in background with ID: b8nyaz049. Output is being written to: /tmp/x.";
    for (status, summary, by_task_id, want) in [
        ("failed", "Background command \"Run the two payout test suites\" failed with exit code 1", false, "FAILED (ran in the background)"),
        ("completed", "Background command \"Type-check the whole app\" completed (exit code 0)", true, "exit 0 (ran in the background)"),
    ] {
        let recs = vec![
            user("u1", "type-check"),
            bash_in("a1", "t1", json!({"command": "npm run typecheck", "run_in_background": true})),
            result("r1", "a1", "t1", started, false),
            queued("q1", &notice(status, summary, by_task_id)),
        ];
        let c = last_check(&recs).expect("a check ran");
        assert!(c.contains(want), "{c}");
        assert!(c.contains(summary), "{c}");
    }
    // A notice for some other task changes nothing.
    let recs = vec![
        user("u1", "type-check"),
        bash_in("a1", "t1", json!({"command": "npm run typecheck", "run_in_background": true})),
        result("r1", "a1", "t1", started, false),
        user("u2", &notice("completed", "done", true).replace("b8nyaz049", "other123")),
    ];
    assert!(last_check(&recs).unwrap().contains("started in the background"));
}

#[test]
fn the_last_line_is_the_commands_not_the_shells() {
    let recs = vec![
        user("u1", "test it"),
        bash("a1", "t1", "cd /tmp/session-board && npx vitest run 2>&1 | tail -3"),
        result("r1", "a1", "t1",
            "Test Files  4 passed (4)\n      Tests  615 passed (615)\nShell cwd was reset to /Users/x/repo",
            false),
    ];
    let c = last_check(&recs).expect("a check ran");
    assert!(c.ends_with("last line: \"Tests  615 passed (615)\""), "{c}");

    let recs = vec![
        user("u1", "test it"),
        bash("a1", "t1", "sed -i '' 's/a/b/' src/x.ts && npx tsc --noEmit"),
        result("r1", "a1", "t1",
            "src/x.ts(3,1): error TS2322: bad\n[This command modified 1 file you've previously read: src/x.ts. Call Read before editing.]",
            false),
    ];
    let c = last_check(&recs).expect("a check ran");
    assert!(c.contains("output reports failures"), "{c}");
    assert!(c.ends_with("last line: \"src/x.ts(3,1): error TS2322: bad\""), "{c}");
}

#[test]
fn a_long_command_is_named_by_the_check_it_ran() {
    // An edit script followed by a test run: the head of the line names only the edit.
    let cmd = "cd /tmp/wt && python3 - <<'PY'\nimport pathlib\np = pathlib.Path('src/retry.ts')\np.write_text(p.read_text().replace('a', 'b'))\nPY\ncd packages/data-repos && for i in 1 2 3; do npx vitest run src/__tests__/pg-restart-retry.test.ts 2>&1 | grep -E 'Tests '; done";
    let recs = vec![
        user("u1", "fix the retry"),
        bash("a1", "t1", cmd),
        result("r1", "a1", "t1", "Tests  26 passed (26)\nShell cwd was reset to /x", false),
    ];
    let c = last_check(&recs).expect("a check ran");
    assert!(
        c.starts_with("`npx vitest run src/__tests__/pg-restart-retry.test.ts (in a longer command)` → exit 0"),
        "{c}"
    );
}

#[test]
fn bookkeeping_is_not_a_check_and_runners_behind_paths_or_xargs_are() {
    for (cmd, want) in [
        // A runner named as an argument, in a heredoc, or in quoted text is not a run.
        ("uptime; pgrep -f vitest | wc -l", false),
        ("printf '%s\\n' 'npm test passes' 'cargo test ok' > /tmp/note.md", false),
        ("mkdir -p /tmp/lead && cat > /tmp/lead/body.md <<'EOF'\n## Test plan\n- npx vitest run\nEOF", false),
        ("cd ~/migration-board && python3 - <<'EOF'\nimport json\nb=json.load(open('users.json'))\nb['note']='vitest green'\nEOF\necho \"2026-10-27 | npm test passed\" >> ops-log.md", false),
        ("grep -rn jest package.json", false),
        // Real runs.
        ("cd $W && xargs npm run test:run -- < /tmp/tests.txt 2>&1 | tail -3", true),
        ("node_modules/.bin/tsc --noEmit -p tsconfig.json > /tmp/tsc.log 2>&1", true),
        ("python3 -m pytest -q", true),
        ("for i in 1 2 3; do npx vitest run src/x.test.ts | grep -E 'Tests '; done", true),
    ] {
        let recs = vec![
            user("u1", "check"),
            bash("a1", "t1", cmd),
            result("r1", "a1", "t1", "ok", false),
        ];
        assert_eq!(last_check(&recs).is_some(), want, "{cmd}");
    }
}
