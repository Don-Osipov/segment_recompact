//! Push recall. A resumed twin rarely asks recall for what it lost: in 182 real resumed twins an
//! exact id the twin no longer showed came back through recall 2 times of 123, and by running a
//! tool again 51 times. Each twin now carries an index of what it no longer shows, and the
//! UserPromptSubmit and PreToolUse hooks add the verbatim excerpt when a message or a tool call
//! names it. Recall's query ranks by the rarity of the terms a record holds, marks earlier recall
//! answers and later revisions, and lists what happened to one file.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use recompact::*;
use serde_json::{json, Value};

const S: &str = "30000000-0000-4000-8000-000000000001";
const CONTRACT: &str = "c0ffee12-3456-4789-8abc-def012345678";

/// One RECOMPACT_HOME for this test binary: hook state and the archive land there.
fn home() -> &'static PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = std::env::temp_dir().join(format!("recompact-phase30-home-{}", uuid_v4()));
        fs::create_dir_all(&home).unwrap();
        std::env::set_var("RECOMPACT_HOME", &home);
        home
    })
}

fn project(tag: &str) -> PathBuf {
    home();
    let dir = std::env::temp_dir()
        .join(format!("recompact-phase30-{tag}-{}", uuid_v4()))
        .join("projects")
        .join("-tmp-p");
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn u(n: u32) -> String {
    format!("3a{n:06}-0000-4000-8000-000000000000")
}

fn rec(kind: &str, n: u32, content: Value, ts: &str) -> Value {
    let mut r = json!({
        "type": kind, "uuid": u(n), "parentUuid": if n > 1 { json!(u(n - 1)) } else { Value::Null },
        "sessionId": S, "timestamp": ts, "cwd": "/tmp/p", "userType": "external",
        "isSidechain": false, "message": {"role": kind, "content": content}
    });
    if kind == "assistant" {
        r["message"]["id"] = json!(format!("msg_{n}"));
        r["message"]["model"] = json!("claude-opus-5-5");
        r["message"]["type"] = json!("message");
    }
    r
}

fn call(n: u32, id: &str, name: &str, input: Value, ts: &str) -> Value {
    rec("assistant", n, json!([{"type": "tool_use", "id": id, "name": name, "input": input}]), ts)
}

fn result(n: u32, id: &str, text: &str, ts: &str) -> Value {
    rec("user", n, json!([{"type": "tool_result", "tool_use_id": id, "content": text}]), ts)
}

fn say(n: u32, text: &str, ts: &str) -> Value {
    rec("assistant", n, json!([{"type": "text", "text": text}]), ts)
}

fn filler(word: &str) -> String {
    format!("{word} line ok\n").repeat(60)
}

/// A session whose first turn's tool results hold exact values that masking removes: a refund
/// figure, a contract id, a commit, and the text of a file read from `read_path`.
fn session(read_path: &str, read_ts: &str) -> Vec<Value> {
    let t = "2026-11-10T10:00:00.000Z";
    let query_out = format!(
        "{}refund total: $41.65 for contract {CONTRACT}\nrevision crosspost-worker-00011-ch4 is serving\n{}",
        filler("row"),
        filler("tail")
    );
    let log_out = format!("{}3f2a9c1d7e commit: Fix the payout rounding (#9947)\n{}", filler("older"), filler("later"));
    let file_text = format!("{}export const RATE_LIMIT = 48213;\n{}", filler("import"), filler("code"));
    vec![
        rec("user", 1, json!("look into the refund for PR #9947"), t),
        call(2, "t1", "Bash", json!({"command": "psql -f refunds.sql"}), t),
        result(3, "t1", &query_out, t),
        call(4, "t2", "Bash", json!({"command": "git log --oneline -30"}), t),
        result(5, "t2", &log_out, t),
        call(6, "t3", "Read", json!({"file_path": read_path}), read_ts),
        result(7, "t3", &file_text, read_ts),
        call(8, "t4", "Edit", json!({"file_path": read_path, "old_string": "RATE_LIMIT = 48213", "new_string": "RATE_LIMIT = 50000"}), t),
        result(9, "t4", "The file has been updated.", t),
        say(10, "The refund matches the ledger.", t),
        rec("user", 11, json!("good, now write the summary"), t),
        say(12, "Summary written.", t),
        rec("user", 13, json!("thanks"), t),
        say(14, "Done.", t),
    ]
}

fn write(path: &Path, records: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

/// Mask-compact `records` in a fresh project; returns (project dir, twin path).
fn twin_of(tag: &str, records: &[Value], twin_id: &str) -> (PathBuf, PathBuf) {
    let dir = project(tag);
    let src = dir.join(format!("{S}.jsonl"));
    write(&src, records);
    let out = dir.join(format!("{twin_id}.jsonl"));
    let args: Vec<String> = vec![
        src.to_string_lossy().into(),
        "--mode".into(),
        "mask".into(),
        "--out".into(),
        out.to_string_lossy().into(),
    ];
    assert_eq!(cmd_assemble(&args), 0);
    (dir, out)
}

fn hook_input(twin: &Path, session: &str, extra: Value) -> Value {
    let mut v = json!({"session_id": session, "transcript_path": twin.to_string_lossy(), "cwd": "/tmp/p"});
    for (k, x) in extra.as_object().unwrap() {
        v[k] = x.clone();
    }
    v
}

fn context(out: &Value) -> &str {
    out["hookSpecificOutput"]["additionalContext"].as_str().unwrap()
}

#[test]
fn a_twin_is_written_with_an_index_of_what_it_no_longer_shows() {
    let (_, twin) = twin_of("index", &session("/tmp/p/src/limits.ts", "2026-11-10T10:00:00.000Z"), "30000000-0000-4000-8000-0000000000a1");
    let path = push_index_path(&twin);
    assert!(path.is_file(), "the index is a sidecar next to the twin");
    let idx: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();

    // The figure and the contract id were in a masked result: indexed, with the recall id of
    // that record and the words around them.
    let fig = &idx["ids"]["$41.65"];
    assert_eq!(fig["c"], "figure");
    assert_eq!(fig["h"][0][0], u(3)[..8], "the selector is the masked record's id");
    assert!(fig["h"][0][3].as_str().unwrap().contains("refund total: $41.65"), "a figure keeps its label: {fig}");
    assert_eq!(idx["ids"][CONTRACT]["c"], "uuid");
    // The marker that replaced the log lists the commit as a bare name; what the log said about
    // it is gone, so it is indexed.
    assert!(fs::read_to_string(&twin).unwrap().contains("names 3f2a9c1d7e"));
    assert_eq!(idx["ids"]["3f2a9c1d7e"]["c"], "sha");
    // What the twin still shows is not indexed: the user's own turn names the PR.
    assert!(idx["ids"].get("#9947").is_none(), "{}", idx["ids"]);
    // The read whose result was masked is a known call.
    assert!(idx["calls"].as_object().unwrap().keys().any(|k| k.starts_with("Read\t/tmp/p/src/limits.ts")));
    assert!(idx["twin"].is_string() && idx["twin_bytes"].as_u64().unwrap() > 0);
}

#[test]
fn push_context_adds_the_excerpt_for_a_named_identifier_and_nothing_otherwise() {
    let (dir, twin) = twin_of("ctx", &session("/tmp/p/src/limits.ts", "2026-11-10T10:00:00.000Z"), "30000000-0000-4000-8000-0000000000a2");

    // The human names the figure.
    let got = push_context(&twin, &PushEvent::Prompt("why did the refund come to $41.65?")).expect("a push");
    assert!(got.starts_with(PUSH_MARKER));
    assert!(got.contains("refund total: $41.65 for contract"), "{got}");
    assert!(got.contains(&format!("recall {}", &u(3)[..8])), "{got}");
    assert!(got.chars().count() <= PUSH_EVENT_CHARS);
    // The same from the index file and from the twin's directory.
    assert_eq!(push_context(&push_index_path(&twin), &PushEvent::Prompt("why did the refund come to $41.65?")), Some(got.clone()));
    assert_eq!(push_context(&dir, &PushEvent::Prompt("why did the refund come to $41.65?")), Some(got));

    // A tool call names the contract id.
    let input = json!({"command": format!("psql -c \"select * from contracts where id = '{CONTRACT}'\"")});
    let got = push_context(&twin, &PushEvent::Tool { name: "Bash", input: &input }).expect("a push");
    assert!(got.contains("refund total: $41.65 for contract"), "{got}");

    // A commit named by its first seven characters, and a PR typed as words, resolve too.
    assert!(push_context(&twin, &PushEvent::Prompt("was 3f2a9c1 the fix?")).unwrap().contains("Fix the payout rounding"));

    // Nothing indexed is named: silence.
    assert_eq!(push_context(&twin, &PushEvent::Prompt("thanks, that looks right")), None);
    assert_eq!(push_context(&twin, &PushEvent::Tool { name: "Bash", input: &json!({"command": "ls -la"}) }), None);
    // What a call writes is not what it looks up.
    let write = json!({"file_path": "/tmp/p/notes.md", "content": format!("refund $41.65 for {CONTRACT}")});
    assert_eq!(push_context(&twin, &PushEvent::Tool { name: "Write", input: &write }), None);
    // The agent's own recall call is the pull this push stands in for.
    let recall = json!({"query": "$41.65"});
    assert_eq!(push_context(&twin, &PushEvent::Tool { name: "mcp__plugin_segment-recompact_recompact__recall", input: &recall }), None);
    // A twin with no index (built by an older version): silence.
    fs::remove_file(push_index_path(&twin)).unwrap();
    assert_eq!(push_context(&twin, &PushEvent::Prompt("why $41.65?")), None);
}

#[test]
fn a_tool_call_is_pushed_exact_values_but_not_names_it_typed_itself() {
    let (_, twin) = twin_of("rule", &session("/tmp/p/src/limits.ts", "2026-11-10T10:00:00.000Z"), "30000000-0000-4000-8000-0000000000a3");
    // The revision name is indexed, and a person may ask about it.
    assert!(push_context(&twin, &PushEvent::Prompt("is crosspost-worker-00011-ch4 still serving?")).is_some());
    // `RATE_LIMIT` is a plain name: the agent typing it into a search says nothing about what it lacks.
    let grep = json!({"pattern": "RATE_LIMIT", "path": "/tmp/p"});
    assert_eq!(push_context(&twin, &PushEvent::Tool { name: "Grep", input: &grep }), None);
    // A link in a tool input is pushed like an exact value; a plain path in a command is not.
    let cat = json!({"command": "cat /tmp/p/src/limits.ts | head"});
    assert_eq!(push_context(&twin, &PushEvent::Tool { name: "Bash", input: &cat }), None);
}

#[test]
fn the_hooks_add_context_once_and_never_decide() {
    let twin_id = "30000000-0000-4000-8000-0000000000a4";
    let (_, twin) = twin_of("hook", &session("/tmp/p/src/limits.ts", "2026-11-10T10:00:00.000Z"), twin_id);

    let prompt = hook_input(&twin, twin_id, json!({"hook_event_name": "UserPromptSubmit", "prompt": "why did the refund come to $41.65?"}));
    let out = on_push_hook("UserPromptSubmit", &prompt).expect("the first naming is pushed");
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "UserPromptSubmit");
    assert!(context(&out).contains("refund total: $41.65"));
    // Additional context only: no decision, nothing that could stop a prompt or a tool call.
    assert_eq!(out.as_object().unwrap().len(), 1, "{out}");
    assert_eq!(out["hookSpecificOutput"].as_object().unwrap().len(), 2, "{out}");

    // Never twice for the same item in a session, from either hook.
    assert_eq!(on_push_hook("UserPromptSubmit", &prompt), None);
    let tool = |cmd: String| hook_input(&twin, twin_id, json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": cmd}, "tool_use_id": "x"}));
    assert_eq!(on_push_hook("PreToolUse", &tool("echo '$41.65'".into())), None);
    // Another item is still new.
    let out = on_push_hook("PreToolUse", &tool(format!("./lookup {CONTRACT}"))).expect("a new item");
    assert_eq!(out["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert!(out["hookSpecificOutput"].get("permissionDecision").is_none());
    assert!(context(&out).contains(CONTRACT));
    // The state is under RECOMPACT_HOME.
    let state = fs::read_to_string(home().join("push").join(format!("{twin_id}.pushed"))).unwrap();
    assert!(state.contains("i:$41.65") && state.contains(&format!("i:{CONTRACT}")), "{state}");

    // A subagent's call, a slash command, and recompact's own runs get nothing.
    let other = "30000000-0000-4000-8000-0000000000b4";
    let mut sub = hook_input(&twin, other, json!({"tool_name": "Bash", "tool_input": {"command": "git show 3f2a9c1d7e"}}));
    sub["agent_id"] = json!("a1b2c3");
    assert_eq!(on_push_hook("PreToolUse", &sub), None);
    let slash = hook_input(&twin, other, json!({"prompt": "/recompact status 3f2a9c1d7e"}));
    assert_eq!(on_push_hook("UserPromptSubmit", &slash), None);
    // A session that is not a twin has no index: silence, and no state file.
    let plain = twin.with_file_name(format!("{S}.jsonl"));
    assert_eq!(on_push_hook("UserPromptSubmit", &hook_input(&plain, S, json!({"prompt": "why $41.65?"}))), None);
    assert!(!home().join("push").join(format!("{S}.pushed")).exists());
}

#[test]
fn what_came_back_into_view_since_the_twin_was_built_is_not_pushed() {
    let twin_id = "30000000-0000-4000-8000-0000000000a5";
    let (_, twin) = twin_of("seen", &session("/tmp/p/src/limits.ts", "2026-11-10T10:00:00.000Z"), twin_id);
    // After the resume a tool result shows the commit again.
    let mut f = fs::OpenOptions::new().append(true).open(&twin).unwrap();
    let mut shown = result(40, "t9", "3f2a9c1d7e Fix the payout rounding (#9947)", "2026-11-11T09:00:00.000Z");
    shown["sessionId"] = json!(twin_id);
    writeln!(f, "{shown}").unwrap();
    // And the agent itself wrote the contract id (naming a thing does not show it).
    let mut wrote = say(41, &format!("I will check contract {CONTRACT}."), "2026-11-11T09:00:01.000Z");
    wrote["sessionId"] = json!(twin_id);
    writeln!(f, "{wrote}").unwrap();

    let tool = |cmd: String| hook_input(&twin, twin_id, json!({"tool_name": "Bash", "tool_input": {"command": cmd}}));
    assert_eq!(on_push_hook("PreToolUse", &tool("git show 3f2a9c1d7e --stat".into())), None, "the commit is back in view");
    assert!(on_push_hook("PreToolUse", &tool(format!("./lookup {CONTRACT}"))).is_some(), "the agent's own words are not a view");
}

#[test]
fn a_file_read_again_is_told_of_the_earlier_read_only_while_it_is_unchanged() {
    let dir = project("reread");
    let file = dir.join("limits.ts");
    fs::write(&file, "export const RATE_LIMIT = 48213;\n").unwrap();
    let path = file.to_string_lossy().into_owned();

    // The earlier read is newer than the file: unchanged since.
    let twin_id = "30000000-0000-4000-8000-0000000000a6";
    let src = dir.join(format!("{S}.jsonl"));
    write(&src, &session(&path, "2099-01-01T00:00:00.000Z"));
    let twin = dir.join(format!("{twin_id}.jsonl"));
    let args = |src: &Path, out: &Path| -> Vec<String> {
        vec![src.to_string_lossy().into(), "--mode".into(), "mask".into(), "--out".into(), out.to_string_lossy().into()]
    };
    assert_eq!(cmd_assemble(&args(&src, &twin)), 0);
    let read = hook_input(&twin, twin_id, json!({"tool_name": "Read", "tool_input": {"file_path": path}}));
    let out = on_push_hook("PreToolUse", &read).expect("a repeat read of an unchanged file");
    assert!(context(&out).contains("has not changed since it was read here"), "{out}");
    assert!(context(&out).contains(&format!("recall {}", &u(7)[..8])), "the id of the earlier result: {out}");
    assert_eq!(on_push_hook("PreToolUse", &read), None, "once");

    // The file changed after the earlier read: reading it again is right, so nothing is said.
    let dir2 = project("reread-changed");
    let src2 = dir2.join(format!("{S}.jsonl"));
    write(&src2, &session(&path, "2001-01-01T00:00:00.000Z"));
    let twin2_id = "30000000-0000-4000-8000-0000000000b6";
    let twin2 = dir2.join(format!("{twin2_id}.jsonl"));
    assert_eq!(cmd_assemble(&args(&src2, &twin2)), 0);
    let read2 = hook_input(&twin2, twin2_id, json!({"tool_name": "Read", "tool_input": {"file_path": path}}));
    assert_eq!(on_push_hook("PreToolUse", &read2), None);

    // A shell command run again asks for the state now: on real sessions every such call
    // returned a new result, so nothing is said.
    let again = hook_input(&twin2, twin2_id, json!({"tool_name": "Bash", "tool_input": {"command": "psql -f refunds.sql", "description": "again"}}));
    assert_eq!(on_push_hook("PreToolUse", &again), None);
}

#[test]
fn the_next_generation_carries_what_the_one_before_had_lost() {
    let (dir, twin) = twin_of("gen2", &session("/tmp/p/src/limits.ts", "2026-11-10T10:00:00.000Z"), "30000000-0000-4000-8000-0000000000a7");
    let twin2 = dir.join("30000000-0000-4000-8000-0000000000b7.jsonl");
    let args: Vec<String> = vec![twin.to_string_lossy().into(), "--mode".into(), "mask".into(), "--out".into(), twin2.to_string_lossy().into()];
    assert_eq!(cmd_assemble(&args), 0);
    // The second twin's source showed only a marker where the figure was; its index still
    // holds the figure, with the id of the original record.
    let got = push_context(&twin2, &PushEvent::Prompt("why did the refund come to $41.65?")).expect("carried");
    assert!(got.contains("refund total: $41.65") && got.contains(&u(3)[..8]), "{got}");
    // An index whose twin is gone is removed with the next build.
    fs::remove_file(&twin).unwrap();
    let twin3 = dir.join("30000000-0000-4000-8000-0000000000c7.jsonl");
    let args: Vec<String> = vec![twin2.to_string_lossy().into(), "--mode".into(), "mask".into(), "--out".into(), twin3.to_string_lossy().into()];
    assert_eq!(cmd_assemble(&args), 0);
    assert!(!push_index_path(&twin).exists());
    assert!(push_index_path(&twin2).exists() && push_index_path(&twin3).exists());
}

#[test]
fn a_pushed_excerpt_is_not_kept_by_the_next_compaction() {
    let mut records = session("/tmp/p/src/limits.ts", "2026-11-10T10:00:00.000Z");
    let pushed = json!({
        "type": "attachment", "uuid": u(90), "parentUuid": u(1), "sessionId": S, "timestamp": "2026-11-10T10:00:00.000Z",
        "attachment": {"type": "hook_additional_context", "hookName": "UserPromptSubmit", "hookEvent": "UserPromptSubmit",
                       "content": [format!("{PUSH_MARKER} Compaction removed these records from view.\n- `$41.65` …")]}
    });
    assert!(is_ceremony(&pushed) && is_push_attachment(&pushed));
    records.insert(1, pushed);
    let (_, twin) = twin_of("ceremony", &records, "30000000-0000-4000-8000-0000000000a8");
    assert!(!fs::read_to_string(&twin).unwrap().contains(PUSH_MARKER));
}

// ------------------------------------------------------------------------------------ recall

/// A session where one record holds the rare figure and many hold the common words.
fn ranked_session() -> Vec<Value> {
    let t = |m: u32| format!("2026-11-10T10:{m:02}:00.000Z");
    let common = |n: u32| format!("{}export row check: every export row passed, export row count {n}\n{}", filler("pad"), filler("pad"));
    let rare = format!("{}the failing row is 48213 in the ledger file\n{}", filler("pad"), filler("pad"));
    let file_v1 = format!("{}limit = 48213\n{}", filler("src"), filler("src"));
    let mut r = vec![rec("user", 1, json!("find the bad export row"), &t(0))];
    let mut n = 2;
    for i in 0..6 {
        r.push(call(n, &format!("c{i}"), "Bash", json!({"command": format!("./export --check --part {i}")}), &t(1 + i)));
        r.push(result(n + 1, &format!("c{i}"), &common(i), &t(1 + i)));
        n += 2;
    }
    r.push(call(n, "rare", "Bash", json!({"command": "./ledger --scan"}), &t(10)));
    r.push(result(n + 1, "rare", &rare, &t(10)));
    // An earlier recall call whose answer quoted the rare record and all the words.
    r.push(call(n + 2, "rc", "mcp__plugin_segment-recompact_recompact__recall", json!({"query": "export row 48213"}), &t(11)));
    r.push(result(n + 3, "rc", &format!("{}1 match(es): export row 48213 … the failing row is 48213 export row\n{}", filler("pad"), filler("pad")), &t(11)));
    // A file read, then changed.
    r.push(call(n + 4, "rd", "Read", json!({"file_path": "/tmp/p/src/limits.rs"}), &t(12)));
    r.push(result(n + 5, "rd", &file_v1, &t(12)));
    r.push(call(n + 6, "ed", "Edit", json!({"file_path": "/tmp/p/src/limits.rs", "old_string": "limit = 48213", "new_string": "limit = 50000"}), &t(13)));
    r.push(result(n + 7, "ed", "The file has been updated.", &t(13)));
    r.push(say(n + 8, "Found and fixed.", &t(14)));
    r.push(rec("user", n + 9, json!("thanks"), &t(15)));
    r.push(say(n + 10, "Done.", &t(15)));
    r.push(rec("user", n + 11, json!("bye"), &t(16)));
    r.push(say(n + 12, "Bye.", &t(16)));
    r
}

#[test]
fn recall_ranks_the_record_with_the_rare_term_first_and_marks_recall_answers_and_revisions() {
    let twin_id = "30000000-0000-4000-8000-0000000000a9";
    let records = ranked_session();
    let (dir, _) = twin_of("rank", &records, twin_id);
    let ctx = RecallCtx { dir, session: Some(twin_id.to_string()) };
    let rare_id = &u(15)[..8]; // the ledger scan's result
    let answer_id = &u(17)[..8]; // the earlier recall's answer

    let out = recall_query(&ctx, "export row 48213", None, 12).unwrap();
    let lines: Vec<&str> = out.lines().filter(|l| l.starts_with("- ")).collect();
    // Six records hold "export" and "row" many times; one holds the figure once. The figure is
    // what the query is after.
    assert!(lines[0].starts_with(&format!("- {rare_id}")), "the rare term decides the first hit:\n{out}");
    assert!(lines[0].contains("the failing row is 48213"), "the excerpt is cut around the terms:\n{out}");
    // The earlier recall's answer holds every term, and still ranks below what it quoted.
    let answer = lines.iter().position(|l| l.starts_with(&format!("- {answer_id}"))).expect("listed");
    assert!(answer > 0 && lines[answer].contains("an earlier recall answer"), "{out}");
    // The header says how many records hold every term, not only how many hold any.
    assert!(out.starts_with("9 record(s) that compaction removed hold a term"), "{out}");

    // A hit about a file says that a later record changed the file.
    let read = recall_query(&ctx, "\"limit = 48213\"", None, 12).unwrap();
    assert!(read.contains("↳ later: `limits.rs` was changed 1 time(s) after this"), "{read}");
    // Filler words of a typed question, and OR, are not terms.
    assert_eq!(query_terms("what happened to the export OR ledger?"), vec!["export", "ledger"]);
    assert_eq!(query_terms("\"the export\" row"), vec!["the export", "row"]);
    assert_eq!(query_terms("what is it"), vec!["what", "is", "it"]);
}

#[test]
fn recall_lists_what_happened_to_one_file() {
    let twin_id = "30000000-0000-4000-8000-0000000000aa";
    let (dir, _) = twin_of("file", &ranked_session(), twin_id);
    let ctx = RecallCtx { dir, session: Some(twin_id.to_string()) };
    let out = recall_file(&ctx, "src/limits.rs", None).unwrap();
    assert!(out.starts_with("/tmp/p/src/limits.rs: 1 read(s), 1 edit(s), 0 write(s)"), "{out}");
    let lines: Vec<&str> = out.lines().filter(|l| l.starts_with("- ")).collect();
    assert!(lines[0].contains("· read ·") && lines[0].contains(&format!("the text read is {}", &u(19)[..8])), "{out}");
    assert!(lines[1].contains("· edited ·") && lines[1].contains("`limit = 48213` → `limit = 50000`"), "{out}");
    // A file the session never touched says so, and points at the query.
    assert!(recall_file(&ctx, "src/nothing.rs", None).unwrap().starts_with("no Read, Edit or Write"));

    // The MCP tool takes `file`.
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "recall", "arguments": {"file": "limits.rs"}}});
    let mut out = Vec::new();
    mcp_serve(std::io::Cursor::new(format!("{req}\n")), &mut out, ctx);
    let resp: Value = serde_json::from_slice(&out).unwrap();
    assert!(resp["result"]["content"][0]["text"].as_str().unwrap().contains("1 edit(s)"), "{resp}");
}
