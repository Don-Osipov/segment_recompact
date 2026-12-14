//! The working-state block (state.rs): the last text a resumed twin reads. Built from raw records,
//! never from summaries; the human's rules with dates (questions and context-free fragments are
//! not rules; an answer carries the question it answered); documents of record; background work
//! as data; and a stamp on the preamble that the next generation resumes from.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use recompact::*;
use serde_json::{json, Value};

const S: &str = "0e000000-0000-4000-8000-000000000030";

fn u(n: u32) -> String {
    format!("0f300000-0000-4000-8000-{n:012}")
}

struct B {
    recs: Vec<Value>,
    n: u32,
    minute: u32,
}

impl B {
    fn new() -> B {
        B { recs: Vec::new(), n: 0, minute: 0 }
    }
    fn push(&mut self, mut r: Value) -> String {
        self.n += 1;
        self.minute += 1;
        let id = u(self.n);
        let parent = self.recs.iter().rev().find_map(|r| r.get("uuid").cloned()).unwrap_or(Value::Null);
        r["uuid"] = json!(id);
        r["parentUuid"] = parent;
        r["sessionId"] = json!(S);
        r["cwd"] = json!("/tmp/p30");
        r["isSidechain"] = json!(false);
        r["userType"] = json!("external");
        r["timestamp"] = json!(format!("2026-11-{:02}T{:02}:{:02}:00.000Z", 10 + self.minute / 1440, (self.minute / 60) % 24, self.minute % 60));
        self.recs.push(r);
        id
    }
    fn human(&mut self, text: &str) {
        self.push(json!({"type": "user", "message": {"role": "user", "content": text}}));
    }
    fn say(&mut self, text: &str) {
        self.push(json!({"type": "assistant", "message": {"role": "assistant", "id": format!("m{}", self.n), "type": "message",
            "model": "claude-opus-5-5", "content": [{"type": "text", "text": text}]}}));
    }
    fn tool(&mut self, id: &str, name: &str, input: Value, result: &str, tur: Value) {
        let a = self.push(json!({"type": "assistant", "message": {"role": "assistant", "id": format!("m{}", self.n), "type": "message",
            "model": "claude-opus-5-5", "content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}));
        self.push(json!({"type": "user", "sourceToolAssistantUUID": a, "toolUseResult": tur,
            "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": result}]}}));
    }
    fn notice(&mut self, id: &str, status: &str, summary: &str) {
        self.push(json!({"type": "attachment", "attachment": {"type": "queued_command", "commandMode": "task-notification",
            "origin": {"kind": "task-notification"},
            "prompt": format!("<task-notification>\n<task-id>{id}</task-id>\n<status>{status}</status>\n<summary>{summary}</summary>\n</task-notification>")}}));
    }
}

fn session() -> B {
    let mut b = B::new();
    b.human("Read the plan at /tmp/p30/docs/PLAN.md and start. never push to main directly, always open a PR. dont use jargon please.");
    b.tool(
        "r1",
        "Read",
        json!({"file_path": "/tmp/p30/docs/PLAN.md"}),
        "     1\t# Plan\n     2\t- An edit applies to unpaid work only. Paid videos keep what they were paid. (Nov 11)\n     3\tSome context line about the page layout.\n",
        json!({}),
    );
    b.say("Read it. Which deadline do you want: Friday or Monday?");
    b.human("ok so whats our plan right now going forwards based on what weve discussed");
    b.say("Plan: ship the fix first. Should I keep your Oct 29 answer (an early payout does not start a new cycle)?");
    b.human("yes keep my oct29 answer");
    b.tool(
        "r2",
        "Read",
        json!({"file_path": "/tmp/p30/docs/PLAN.md"}),
        "     2\t- An edit applies to unpaid work only. Paid videos keep what they were paid. (Nov 11)\n",
        json!({}),
    );
    b.tool(
        "bg1",
        "Bash",
        json!({"command": "npm run build && node scripts/long-check.mjs --all --report /tmp/p30/out.txt", "description": "Run the long check", "run_in_background": true}),
        "Command running in background with ID: bk1aaaaaa. Output is being written to: /tmp/x",
        json!({"backgroundTaskId": "bk1aaaaaa"}),
    );
    b.tool(
        "bg2",
        "Bash",
        json!({"command": "sleep 5", "description": "Short wait", "run_in_background": true}),
        "Command running in background with ID: bk2bbbbbb.",
        json!({"backgroundTaskId": "bk2bbbbbb"}),
    );
    b.notice("bk2bbbbbb", "completed", "Background command \"Short wait\" completed (exit code 0)");
    b.tool(
        "ag1",
        "Agent",
        json!({"description": "Build the fix", "prompt": "long brief", "subagent_type": "general-purpose", "model": "opus", "isolation": "worktree", "run_in_background": true}),
        "Async agent launched successfully.\nagentId: a1234567890abcdef (internal ID)",
        json!({"isAsync": true, "status": "async_launched", "agentId": "a1234567890abcdef"}),
    );
    b.tool(
        "c1",
        "CronCreate",
        json!({"cron": "7 3 * * *", "recurring": true, "prompt": "OLD nightly check prompt"}),
        "Scheduled recurring job d0000001 (Every day at 3:07 AM). Session-only (not written to disk, dies when Claude exits).",
        json!({"id": "d0000001", "humanSchedule": "Every day at 3:07 AM", "recurring": true, "durable": false, "maxAgeMs": 2592000000u64}),
    );
    b.tool("c2", "CronDelete", json!({"id": "d0000001"}), "Cancelled job d0000001.", json!({"id": "d0000001"}));
    b.tool(
        "c3",
        "CronCreate",
        json!({"cron": "7 3 * * *", "recurring": true, "prompt": "NEW nightly check prompt"}),
        "Scheduled recurring job d0000002 (Every day at 3:07 AM). Session-only (not written to disk, dies when Claude exits).",
        json!({"id": "d0000002", "humanSchedule": "Every day at 3:07 AM", "recurring": true, "durable": false, "maxAgeMs": 2592000000u64}),
    );
    // recompact's own restore prompt is typed into claude; it is not the human's ask.
    b.human("Recompact compacted this session and restarted Claude, which stopped: background command `?` (x). Start again ...");
    b.say("Started the long check and a helper. I'll report when the check finishes. Do you want the report in Slack or here?");
    b
}

fn write(path: &Path, records: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

fn load(path: &Path) -> Vec<Value> {
    fs::read_to_string(path).unwrap().lines().filter(|l| !l.trim().is_empty()).map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn block_of(recs: &[Value]) -> String {
    state::build(recs).block.expect("a block")
}

#[test]
fn rules_are_instructions_with_dates_and_answers_carry_their_question() {
    let b = block_of(&session().recs);
    let rules = &b[b.find("Rules in force:").expect("rules section")..];
    assert!(rules.contains("\"never push to main directly, always open a PR\""), "{rules}");
    assert!(rules.contains("\"dont use jargon please\""), "{rules}");
    assert!(rules.contains("2026-11-10 00:01"), "each rule carries its date: {rules}");
    // A question without a question mark is not a rule, and neither is a bare answer.
    assert!(!rules.contains("\"ok so whats our plan right now"), "{rules}");
    assert!(!rules.contains("yes keep my oct29 answer"), "{rules}");
    // The answer is a decision, paired with the question it answered.
    let dec = &b[b.find("Decisions the human made").expect("decisions")..];
    assert!(
        dec.contains("Should I keep your Oct 29 answer (an early payout does not start a new cycle)") && dec.contains("\"yes keep my oct29 answer\""),
        "{dec}"
    );
}

#[test]
fn documents_of_record_carry_their_rule_lines() {
    let b = block_of(&session().recs);
    assert!(b.contains("`/tmp/p30/docs/PLAN.md` (named by the human"), "{b}");
    assert!(b.contains("\"- An edit applies to unpaid work only. Paid videos keep what they were paid. (Nov 11)\""), "{b}");
    assert!(!b.contains("Some context line about the page layout"), "{b}");
}

#[test]
fn live_work_is_data_with_full_commands_and_current_schedules() {
    let b = block_of(&session().recs);
    let live = &b[b.find("Live work at the cut").expect("live section")..];
    assert!(
        live.contains("- shell bk1aaaaaa") && live.contains("`npm run build && node scripts/long-check.mjs --all --report /tmp/p30/out.txt`"),
        "the whole command, by id: {live}"
    );
    assert!(live.contains("- helper a1234567890abcdef") && live.contains("own worktree"), "{live}");
    // The replaced schedule shows only in its newest definition.
    assert!(live.contains("schedule d0000002") && live.contains("NEW nightly check prompt"), "{live}");
    assert!(!live.contains("d0000001") && !live.contains("OLD nightly"), "{live}");
    // A task with an end notice is not running.
    let running = &live[..live.find("Scheduled prompts").unwrap_or(live.len())];
    assert!(!running.contains("- shell bk2bbbbbb"), "{live}");
    assert!(live.contains("Ended since the human last wrote: shell bk2bbbbbb"), "{live}");
    // Never "background command `?`", and recompact's own prompt is not an ask.
    assert!(!b.contains("background command `?`"), "{b}");
}

#[test]
fn where_things_stand_has_asks_the_last_message_open_questions_and_promises() {
    let b = block_of(&session().recs);
    let stand = &b[b.find("Where things stand:").expect("stand")..];
    assert!(stand.contains("\"yes keep my oct29 answer\""), "{stand}");
    assert!(stand.contains("before the cut"), "asks carry their age: {stand}");
    assert!(stand.contains("Open question to the human, not answered yet: \"Do you want the report in Slack or here"), "{stand}");
    assert!(stand.contains("I'll report when the check finishes"), "{stand}");
    // The rules come last: nearest the next action.
    assert!(b.rfind("Rules in force:") > b.rfind("Where things stand:"));
}

fn tmp(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("recompact-phase30-{name}-{}", uuid_v4()));
    let proj = root.join("projects").join("-tmp-p30");
    fs::create_dir_all(&proj).unwrap();
    std::env::set_var("RECOMPACT_HOME", root.join("home"));
    std::env::set_var("RECOMPACT_EVAL", "1");
    (root, proj)
}

fn assemble_mask(src: &Path, out: &Path) {
    let args: Vec<String> = vec![
        src.to_string_lossy().into(),
        "--mode".into(),
        "mask".into(),
        "--keep".into(),
        "1".into(),
        "--out".into(),
        out.to_string_lossy().into(),
    ];
    assert_eq!(cmd_assemble(&args), 0);
}

fn preamble(recs: &[Value]) -> &Value {
    recs.iter().rev().find(|r| r["recompactPreamble"] == true).expect("preamble")
}

#[test]
fn the_block_closes_the_twin_and_the_next_generation_resumes_from_its_stamp() {
    let (root, proj) = tmp("stamp");
    let src = proj.join(format!("{S}.jsonl"));
    write(&src, &session().recs);
    let twin1 = proj.join("0e000000-0000-4000-8000-000000000031.jsonl");
    assemble_mask(&src, &twin1);
    let t1 = load(&twin1);
    let pre = preamble(&t1);
    let text = pre["message"]["content"][0]["text"].as_str().unwrap();
    let block = block_of(&session().recs);
    assert!(text.trim_end().ends_with(block.trim_end()), "the block ends the preamble: {text}");
    assert!(!text.contains("Standing instructions from the user"), "the block replaces the old lane");
    assert!(pre["recompactState"]["v"] == 1, "the fold is stamped");
    // The preamble is the last record in the chain: nothing after it is model-visible.
    let last = t1.iter().rev().find(|r| r.get("uuid").is_some()).unwrap();
    assert_eq!(last["recompactPreamble"], true);

    // The twin resumes; the helper reports; then the next compaction.
    let mut next = t1.clone();
    let mut b = B::new();
    b.minute = 600;
    b.n = 900;
    b.notice("a1234567890abcdef", "completed", "Agent \"Build the fix\" finished");
    b.human("thanks. merge it when green");
    b.say("Merged.");
    for mut r in b.recs {
        r["sessionId"] = json!("0e000000-0000-4000-8000-000000000031");
        next.push(r);
    }
    // Relink the appended records onto the twin's leaf.
    let leaf = pre["uuid"].clone();
    let first_new = next.len() - 3;
    next[first_new]["parentUuid"] = leaf;
    write(&twin1, &next);
    let twin2 = proj.join("0e000000-0000-4000-8000-000000000032.jsonl");
    assemble_mask(&twin1, &twin2);
    let t2 = load(&twin2);
    let text2 = preamble(&t2)["message"]["content"][0]["text"].as_str().unwrap().to_string();
    // From the stamp: the document read in generation 1 (masked in the twin), and the rule's date.
    assert!(text2.contains("Paid videos keep what they were paid"), "{text2}");
    assert!(text2.contains("2026-11-10 00:01: \"never push to main directly"), "{text2}");
    // From the new records: the helper finished, and the new ask.
    assert!(text2.contains("helper a1234567890abcdef \"Build the fix\": finished"), "{text2}");
    assert!(text2.contains("\"thanks. merge it when green\""), "{text2}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_chain_made_before_the_stamp_is_walked_through_its_sources() {
    let (root, proj) = tmp("ancestry");
    let src = proj.join(format!("{S}.jsonl"));
    write(&src, &session().recs);
    let twin1 = proj.join("0e000000-0000-4000-8000-000000000033.jsonl");
    assemble_mask(&src, &twin1);
    // Make it look like a twin from before the stamp, and drop the plan read from its visible text.
    let mut t1 = load(&twin1);
    for r in t1.iter_mut() {
        if r["recompactPreamble"] == true {
            r.as_object_mut().unwrap().remove("recompactState");
        }
        if r.to_string().contains("Paid videos keep") && r["type"] == "user" && r.get("sourceToolAssistantUUID").is_some() {
            r["message"]["content"][0]["content"] = json!("[recompact: elided]");
        }
    }
    write(&twin1, &t1);
    let built = state::build(&t1);
    assert_eq!(built.basis, "ancestry");
    assert_eq!(built.generations, 1);
    let b = built.block.unwrap();
    assert!(b.contains("Paid videos keep what they were paid"), "the source's raw read: {b}");
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn a_helper_a_message_cannot_reach_is_not_listed_as_running() {
    let mut b = session();
    b.tool(
        "sm1",
        "SendMessage",
        json!({"to": "a1234567890abcdef", "message": "go on"}),
        "{\"success\":false,\"message\":\"Agent \\\"a1234567890abcdef\\\" is stopped (completed) and could not be resumed: its worktree is not recorded\"}",
        json!({"success": false}),
    );
    let block = block_of(&b.recs);
    let live = &block[block.find("Live work").unwrap()..];
    assert!(live.contains("Helpers a message could not reach") && live.contains("a1234567890abcdef"), "{live}");
    assert!(!live.contains("- helper a1234567890abcdef since"), "{live}");
}

#[test]
fn the_agents_own_words_pasted_back_are_not_the_humans_rule() {
    let mut b = B::new();
    b.human("start the review");
    b.say("Two findings. The new calculator must work out from old payments what is already paid. That takes a week.");
    b.human("The new calculator must work out from old payments what is already paid. why does that take a week. also never merge without my ok.");
    let block = block_of(&b.recs);
    let rules = &block[block.find("Rules in force:").expect("rules")..];
    assert!(!rules.contains("must work out from old payments"), "{rules}");
    assert!(rules.contains("\"also never merge without my ok.\"") || rules.contains("never merge without my ok"), "{rules}");
}

#[test]
fn rule_sentences_are_told_from_questions_and_explanations() {
    for (s, want) in [
        ("never push to main directly", true),
        ("dont use jargon please", true),
        ("i dont really care how you do it but im telling you this is a non negotiable it has to happpen", true),
        ("i told yuou that it shoudnt be only looking at the public scraper", true),
        ("ok so whats our plan right now going forwards based on what weve discussed", false),
        ("So given this, an the step back that weve taken what is the game plan going forward", false),
        ("this is because we dont currently have away to change from now on only", false),
        ("how does this decisoin affect what we want to support in payouts from now on", false),
        ("like dont we have preventative measures so that this by default canont happen", false),
        ("I don't know which yet", false),
        ("And for terminology it should never be post, its by video", true),
        ("the core system itself should be able to suppor this cleanly", true),
        ("for now what should we do", false),
        ("tell me anything i should know about the work that was done overnight", false),
        ("check the alerts again make sure its been fixed", false),
        ("i want you to think grander", false),
        ("- Web search works only if the pool passes Anthropic's built-in web search through", false),
        ("Should we merge now?", false),
    ] {
        assert_eq!(state::is_rule_sentence(s, '\n'), want, "{s}");
    }
}
