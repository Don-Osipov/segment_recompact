//! A background task's end notice survives compaction, and every marker carries a recall id.
//!
//! On resume Claude Code (2.1.341) reports each task the transcript dispatched as "didn't finish
//! before the previous session ended" unless a later `<task-notification>` with that task id and a
//! `<status>` is in the transcript. Twins replaced every notice with a bare marker, so 42 tasks that
//! had finished were reported stopped after in-place switches (`1597f11d`: agent
//! `a5e7f58b2f91e461a`, whose "completed" notice is line 1259 of its parent `bf52442c`). And 6,185
//! of 9,648 markers in the twins named no id: the notice markers and the inline "…[N chars
//! elided]…" cuts inside kept calls and results.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use recompact::*;
use serde_json::{json, Value};

const S: &str = "33000000-0000-4000-8000-000000000001";
const AGENT: &str = "aaaa1111bbbb2222c";

fn rec(kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    let mut r = json!({
        "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": S,
        "timestamp": "2026-12-10T10:00:00.000Z", "cwd": "/tmp/p33", "userType": "external",
        "isSidechain": false, "message": {"role": kind, "content": content}
    });
    if kind == "assistant" {
        r["message"]["id"] = json!(format!("msg_{uuid}"));
        r["message"]["model"] = json!("claude-opus-5-5");
        r["message"]["type"] = json!("message");
    }
    if kind == "user" && content.is_array() {
        r["sourceToolAssistantUUID"] = json!(parent);
    }
    r
}

fn u(n: u32) -> String {
    format!("33{n:06}-0000-4000-8000-000000000000")
}

fn sel(n: u32) -> String {
    u(n)[..8].to_string()
}

fn notice(uuid: &str, parent: &str, tool_use: &str, report: &str) -> Value {
    let text = format!(
        "<task-notification>\n<task-id>{AGENT}</task-id>\n<tool-use-id>{tool_use}</tool-use-id>\n\
         <output-file>/tmp/tasks/{AGENT}.output</output-file>\n<status>completed</status>\n\
         <summary>Agent \"Count rows\" finished</summary>\n<note>A task-notification fires each time this \
         agent stops.</note>\n<result>{report}</result>\n</task-notification>"
    );
    let mut r = rec("user", uuid, Some(parent), json!(text));
    r["origin"] = json!({"kind": "task-notification"});
    r
}

/// One turn that starts a helper, hears it finish, sends it more work, hears it finish again, and
/// runs a long command that fails; then a short closing turn. `mention` names the helper again in
/// the last turn.
fn session(mention: bool) -> Vec<Value> {
    let first = format!("FIRST REPORT {}", "first findings. ".repeat(60));
    let second = format!("SECOND REPORT {} the count is 48213", "second findings. ".repeat(60));
    let cmd = format!("echo BIGCMD-HEAD {} CMD-MIDDLE-7731 {} BIGCMD-TAIL", "a".repeat(1500), "b".repeat(1500));
    let err = format!("ERR-HEAD {} ERR-MIDDLE-5150 {} ERR-TAIL", "x".repeat(1500), "y".repeat(1500));
    let closing = if mention { format!("Helper {AGENT} reported 48213.") } else { "Done.".to_string() };
    vec![
        rec("user", &u(1), None, json!("count the rows with a helper")),
        rec("assistant", &u(2), Some(&u(1)), json!([{"type": "tool_use", "id": "t1", "name": "Agent", "input": {"description": "Count rows", "prompt": "Count the rows.", "run_in_background": true}}])),
        rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "t1", "content": format!("Async agent launched successfully.\nagentId: {AGENT} (internal ID)")}])),
        rec("assistant", &u(4), Some(&u(3)), json!([{"type": "text", "text": "Started."}])),
        notice(&u(5), &u(4), "t1", &first),
        rec("assistant", &u(6), Some(&u(5)), json!([{"type": "tool_use", "id": "t2", "name": "SendMessage", "input": {"to": AGENT, "message": "check again"}}])),
        rec("user", &u(7), Some(&u(6)), json!([{"type": "tool_result", "tool_use_id": "t2", "content": format!("{{\"success\":true,\"resumedAgentId\":\"{AGENT}\"}}")}])),
        notice(&u(8), &u(7), "t2", &second),
        rec("assistant", &u(9), Some(&u(8)), json!([{"type": "tool_use", "id": "t3", "name": "Bash", "input": {"command": cmd}}])),
        rec("user", &u(10), Some(&u(9)), json!([{"type": "tool_result", "tool_use_id": "t3", "content": err, "is_error": true}])),
        rec("assistant", &u(11), Some(&u(10)), json!([{"type": "text", "text": "The helper counted the rows."}])),
        rec("user", &u(12), Some(&u(11)), json!("thanks")),
        rec("assistant", &u(13), Some(&u(12)), json!([{"type": "text", "text": closing}])),
        json!({"type": "last-prompt", "leafUuid": u(13), "sessionId": S, "lastPrompt": "thanks"}),
    ]
}

fn write(path: &Path, records: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

fn read(path: &Path) -> Vec<Value> {
    fs::read_to_string(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

fn dir(tag: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("recompact-phase33-{tag}-{}", uuid_v4())).join("-tmp-p33");
    fs::create_dir_all(&d).unwrap();
    d
}

fn assemble(src: &Path, out: &Path, summaries: Option<&Path>) {
    let mut args: Vec<String> = vec![src.to_string_lossy().into()];
    match summaries {
        Some(s) => args.push(s.to_string_lossy().into()),
        None => args.extend(["--mode".to_string(), "mask".to_string()]),
    }
    args.extend(["--out".to_string(), out.to_string_lossy().into()]);
    assert_eq!(cmd_assemble(&args), 0);
}

/// The text of every user record that opens with a notice, as Claude Code reads it on resume.
fn notices(records: &[Value]) -> Vec<String> {
    records
        .iter()
        .filter(|r| r["type"] == "user")
        .filter_map(|r| r.pointer("/message/content").and_then(|c| c.as_str()))
        .filter(|t| t.starts_with("<task-notification>"))
        .map(str::to_string)
        .collect()
}

/// Claude Code's own test: a notice that opens with the task id and carries a status.
fn ends_task(text: &str) -> bool {
    text.starts_with(&format!("<task-notification>\n<task-id>{AGENT}</task-id>\n")) && text.contains("<status>completed</status>")
}

fn visible(records: &[Value]) -> String {
    records.iter().map(|r| r["message"].to_string()).collect()
}

#[test]
fn mask_keeps_the_last_end_notice_and_marks_the_earlier_one_with_its_id() {
    let d = dir("mask");
    let src = d.join(format!("{S}.jsonl"));
    write(&src, &session(false));
    let out = d.join("twin.jsonl");
    assemble(&src, &out, None);
    let twin = read(&out);

    // The last notice of the task stays, in the form Claude Code reads as the task's end.
    let kept = notices(&twin);
    assert_eq!(kept.len(), 1, "one end notice, not two: {kept:?}");
    let end = &kept[0];
    assert!(ends_task(end), "{end}");
    assert!(end.contains("<tool-use-id>t2</tool-use-id>") && end.contains("<summary>Agent \"Count rows\" finished</summary>"));
    assert!(!end.contains("<note>"), "the harness boilerplate goes");
    assert!(!end.contains("48213"), "the long report is elided");
    assert!(end.contains(&format!("<result>[recompact: elided ")) && end.contains(&format!("rehydrate {} to recover it]</result>", sel(8))), "{end}");
    assert!(end.ends_with("</task-notification>"));

    // The earlier notice of the same task gives way to a marker that names it and its id.
    let text = visible(&twin);
    let marker = format!("[recompact: task notification elided ({AGENT} completed: \\\"Agent \\\"Count rows\\\" finished\\\"); rehydrate {} to recover it]", sel(5));
    assert!(text.contains(&marker), "notice marker with task, status, summary and id");
    assert!(!text.contains("FIRST REPORT"));

    // Inline cuts say what they cut and carry the id of the record they cut.
    assert!(text.contains(&format!("chars elided from Bash input `command`; rehydrate {}]…", sel(9))), "input cut");
    assert!(text.contains(&format!("chars elided from this error output; rehydrate {}]…", sel(10))), "error cut");
    assert!(!text.contains("chars elided]…"), "no cut without an id");

    // Each id recalls the verbatim record.
    for (n, needle) in [(8, "the count is 48213"), (5, "FIRST REPORT"), (9, "CMD-MIDDLE-7731"), (10, "ERR-MIDDLE-5150")] {
        let got = rehydrate_select(&twin, &sel(n)).expect("the id resolves");
        assert_eq!(got.len(), 1);
        assert!(got[0].to_string().contains(needle), "{} recalls {needle}", sel(n));
        assert!(got[0].get("recompactMasked").is_none(), "the original, not the masked copy");
    }
    assert_eq!(
        cmd_verify(&[out.to_string_lossy().into_owned(), "--source".into(), src.to_string_lossy().into_owned()]),
        0
    );
}

#[test]
fn a_kept_end_notice_is_kept_again_by_the_next_generation_and_never_twice() {
    let d = dir("gen");
    let src = d.join(format!("{S}.jsonl"));
    write(&src, &session(true));
    let gen1 = d.join("gen1.jsonl");
    assemble(&src, &gen1, None);
    let gen2 = d.join("gen2.jsonl");
    assemble(&gen1, &gen2, None);
    let (one, two) = (read(&gen1), read(&gen2));
    assert_eq!(notices(&one), notices(&two), "the kept form is kept unchanged");
    assert_eq!(notices(&two).len(), 1);
    // Markers are not re-cut or re-written either.
    let count = |t: &str, m: &str| t.matches(m).count();
    for m in ["chars elided from", "task notification elided (", "rehydrate "] {
        assert_eq!(count(&visible(&one), m), count(&visible(&two), m), "{m}");
    }
    // A summary of generation 2 still carries the end notice once.
    let sums = d.join("sums.json");
    fs::write(&sums, json!({"0": "I started a helper that counted the rows."}).to_string()).unwrap();
    let gen3 = d.join("gen3.jsonl");
    assemble(&gen2, &gen3, Some(&sums));
    let three = read(&gen3);
    assert_eq!(notices(&three), notices(&two));
    // An id from generation 1 still recalls the original two generations later.
    let got = rehydrate_select(&three, &sel(8)).expect("resolves through the lineage");
    assert!(got[0].to_string().contains("the count is 48213"));
}

#[test]
fn summarize_keeps_the_end_notice_while_the_task_is_still_named() {
    let d = dir("sum");
    let src = d.join(format!("{S}.jsonl"));
    write(&src, &session(true));
    let sums = d.join("sums.json");
    fs::write(&sums, json!({"0": "I started a helper that counted the rows."}).to_string()).unwrap();
    let out = d.join("twin.jsonl");
    assemble(&src, &out, Some(&sums));
    let twin = read(&out);
    let kept = notices(&twin);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert!(ends_task(&kept[0]) && kept[0].contains(&format!("rehydrate {}", sel(8))));
    // It follows the summary that replaced its unit.
    let at = twin.iter().position(|r| r.pointer("/message/content").and_then(|c| c.as_str()) == Some(kept[0].as_str())).unwrap();
    assert!(twin[..at].iter().any(|r| r.get("recompactSynthetic").is_some()));
}

#[test]
fn summarize_drops_an_end_notice_once_nothing_names_its_task() {
    // When the summary replaced the dispatch too, Claude Code has no dispatch to check, so the
    // notice would only grow a long-running session. The summary's provenance still covers it.
    let d = dir("orphan");
    let src = d.join(format!("{S}.jsonl"));
    write(&src, &session(false));
    let sums = d.join("sums.json");
    fs::write(&sums, json!({"0": "I started a helper that counted the rows."}).to_string()).unwrap();
    let out = d.join("twin.jsonl");
    assemble(&src, &out, Some(&sums));
    let twin = read(&out);
    assert!(notices(&twin).is_empty());
    // The history no longer names the task; the closing state block may list it as ended.
    let history: Vec<Value> = twin.iter().filter(|r| r.get("recompactPreamble").is_none()).cloned().collect();
    assert!(!visible(&history).contains(AGENT));
    let got = rehydrate_select(&twin, "0").expect("the summary recalls its records");
    assert!(got.iter().any(|r| r.to_string().contains("the count is 48213")));
}

#[test]
fn notice_parts() {
    // Claude Code's own aggregate notice names several tasks under one status.
    let agg = "<task-notification>\n<task-id>a176e2ec2bffa5fbf</task-id>\n<task-id>a921a9987d0afe568</task-id>\n<status>failed</status>\n<summary>2 background agents didn't finish</summary>\n</task-notification>";
    let t = notice_tasks(agg);
    assert_eq!(t.len(), 2);
    assert!(t.iter().all(|(_, s)| s.as_deref() == Some("failed")));
    // A monitor event has no status, so it is never a task's end.
    let ev = json!({"type": "user", "uuid": u(1), "message": {"role": "user", "content": "<task-notification>\n<task-id>bmon00001</task-id>\n<summary>Monitor event: \"x\"</summary>\n<event>[1]</event>\n</task-notification>"}});
    assert!(task_end_notices(&[ev.clone()]).is_empty());
    assert_eq!(
        notice_marker(ev.pointer("/message/content").unwrap().as_str().unwrap(), "33000000"),
        "[recompact: task notification elided (bmon00001 event: \"Monitor event: \"x\"\"); rehydrate 33000000 to recover it]"
    );
    // A short notice (a shell's exit) is kept as it is.
    let shell = json!({"type": "user", "uuid": u(2), "message": {"role": "user", "content": "<task-notification>\n<task-id>bsh000001</task-id>\n<tool-use-id>t9</tool-use-id>\n<status>completed</status>\n<summary>Background command \"wait\" completed (exit code 0)</summary>\n</task-notification>"}});
    assert_eq!(task_end_form(&shell), shell);
    // A notice delivered mid-turn is an attachment; its replayed copy is reduced too.
    let long = "R".repeat(2000);
    let body = format!("<task-notification>\n<task-id>{AGENT}</task-id>\n<status>completed</status>\n<summary>done</summary>\n<result>{long}</result>\n</task-notification>");
    let att = json!({"type": "attachment", "uuid": u(3), "attachment": {"type": "queued_command", "commandMode": "task-notification", "prompt": body},
        "rendered": [{"content": format!("<system-reminder>\n{body}\n</system-reminder>")}]});
    assert_eq!(task_end_notices(&[att.clone()]).len(), 1);
    let short = task_end_form(&att);
    let s = short.to_string();
    assert!(!s.contains(&long));
    assert!(short["attachment"]["prompt"].as_str().unwrap().starts_with(&format!("<task-notification>\n<task-id>{AGENT}</task-id>\n<status>completed</status>")));
    assert!(short["rendered"][0]["content"].as_str().unwrap().ends_with("</task-notification>\n</system-reminder>"));
    assert_eq!(task_end_form(&short), short, "idempotent");
}
