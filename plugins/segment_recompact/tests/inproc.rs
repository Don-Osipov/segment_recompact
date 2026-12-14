//! The switch in place: a twin turned into the rows a `session.compact` hook hands Claude Code.
//! User turns the twin kept whole go by handle; everything else is built from text and tool
//! blocks, with each tool use answered in the next row.

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::path::Path;

use recompact::*;
use serde_json::{json, Value};

const S: &str = "0e000000-0000-4000-8000-0000000000aa";

fn rec(kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    let mut r = json!({
        "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": S,
        "timestamp": "2026-12-10T10:00:00.000Z", "cwd": "/tmp/p", "userType": "external",
        "isSidechain": false, "message": {"role": kind, "content": content}
    });
    if kind == "assistant" {
        r["message"]["id"] = json!(format!("msg_{uuid}"));
        r["message"]["model"] = json!("claude-haiku-5-5");
        r["message"]["type"] = json!("message");
    }
    r
}

fn u(n: u32) -> String {
    format!("0f000000-0000-4000-8000-{n:012}")
}

fn write(path: &Path, records: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

#[test]
fn whole_user_turns_go_by_handle_and_agent_work_is_built() {
    let source = vec![
        rec("user", &u(1), None, json!("find the bad row")),
        rec("assistant", &u(2), Some(&u(1)), json!([
            {"type": "thinking", "thinking": "hmm", "signature": "sig"},
            {"type": "text", "text": "Checking."},
            {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}
        ])),
        rec("assistant", &u(3), Some(&u(2)), json!([
            {"type": "tool_use", "id": "t2", "name": "Read", "input": {"file_path": "/a"}}
        ])),
        rec("user", &u(4), Some(&u(3)), json!([{"type": "tool_result", "tool_use_id": "t1", "content": "a b"}])),
        rec("user", &u(5), Some(&u(4)), json!([{"type": "tool_result", "tool_use_id": "t2", "content": [
            {"type": "text", "text": "file"}, {"type": "image", "source": {"type": "base64", "data": "x"}}
        ]}])),
        rec("assistant", &u(6), Some(&u(5)), json!([{"type": "text", "text": "Row 7."}])),
        rec("user", &u(7), Some(&u(6)), json!("thanks")),
    ];
    // The twin: user turns verbatim, a summary in place of the first answer, the rest as is.
    let mut summary = rec("assistant", &u(90), Some(&u(1)), json!([{"type": "text", "text": "[recompact summary k1 · recall 0f000000] Looked at the files."}]));
    summary["recompactSynthetic"] = json!(true);
    let twin = vec![
        json!({"type": "system", "uuid": u(99), "subtype": "informational", "content": "brief"}),
        source[0].clone(),
        summary,
        source[2].clone(),
        source[3].clone(),
        source[4].clone(),
        source[5].clone(),
        source[6].clone(),
    ];
    // u(2) was summarized; u(3)'s use t2 needs t1's result gone too, so drop t1 from the twin.
    let mut twin = twin;
    twin[4] = rec("user", &u(4), Some(&u(3)), json!([{"type": "tool_result", "tool_use_id": "t2", "content": "[recompact: elided]"}]));
    twin.remove(5);
    let (msgs, stats) = twin_messages(&source, &twin, None);
    assert_eq!(msgs[0], json!({"role": "user", "text": "", "toolUses": [], "handle": u(1)}));
    assert_eq!(msgs[1]["role"], "assistant");
    assert!(msgs[1].get("handle").is_none());
    // The summary and the next assistant record (a tool use) are one built row.
    assert!(msgs[1]["text"].as_str().unwrap().starts_with("[recompact summary k1"));
    assert_eq!(msgs[1]["toolUses"][0]["tool_use_id"], "t2");
    assert_eq!(msgs[2]["toolResults"][0]["tool_use_id"], "t2");
    assert_eq!(msgs[2]["toolResults"][0]["text"], "[recompact: elided]");
    assert_eq!(msgs[3]["text"], "Row 7.");
    assert_eq!(msgs[4]["handle"], u(7));
    assert_eq!(msgs.len(), 5);
    assert_eq!(stats.by_handle, 2);
    assert_eq!(stats.skipped_non_message, 1);
    check_messages(&msgs, &[u(1), u(7)]).unwrap();
}

#[test]
fn parallel_results_join_one_row_and_lost_blocks_are_counted() {
    let source = vec![
        rec("user", &u(1), None, json!("go")),
        rec("assistant", &u(2), Some(&u(1)), json!([
            {"type": "thinking", "thinking": "x", "signature": "s"},
            {"type": "tool_use", "id": "a", "name": "Bash", "input": {}},
            {"type": "tool_use", "id": "b", "name": "Bash", "input": {}}
        ])),
        rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "a", "content": "1"}])),
        rec("user", &u(4), Some(&u(3)), json!([{"type": "tool_result", "tool_use_id": "b", "content": [
            {"type": "image", "source": {"type": "base64", "data": "x"}}
        ]}])),
        rec("assistant", &u(5), Some(&u(4)), json!([{"type": "thinking", "thinking": "only", "signature": "s"}])),
        rec("assistant", &u(6), Some(&u(5)), json!([{"type": "text", "text": "done"}])),
    ];
    let (msgs, stats) = twin_messages(&source, &source, None);
    assert_eq!(msgs.len(), 4, "{msgs:#?}");
    assert_eq!(msgs[1]["toolUses"].as_array().unwrap().len(), 2);
    assert_eq!(msgs[2]["toolResults"].as_array().unwrap().len(), 2);
    assert_eq!(msgs[3]["text"], "done");
    assert_eq!(stats.lost_thinking_blocks, 2);
    assert_eq!(stats.lost_media_blocks, 1);
    assert_eq!(stats.dropped_empty, 1);
    check_messages(&msgs, &[u(1)]).unwrap();
}

#[test]
fn results_the_model_has_not_read_go_back_whole() {
    let source = vec![
        rec("user", &u(1), None, json!("read it")),
        rec("assistant", &u(2), Some(&u(1)), json!([{"type": "tool_use", "id": "r1", "name": "Read", "input": {}}])),
        rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "r1", "content": "THE FILE TEXT"}])),
    ];
    let mut twin = source.clone();
    twin[2] = rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "r1", "content": "[recompact: elided 13 chars]"}]));
    let (mut msgs, _) = twin_messages(&source, &twin, None);
    assert_eq!(msgs[2]["toolResults"][0]["text"], "[recompact: elided 13 chars]");
    restore_unseen_results(&source, &mut msgs, usize::MAX);
    assert_eq!(msgs[2]["toolResults"][0]["text"], "THE FILE TEXT");
}

#[test]
fn an_earlier_brief_is_dropped_and_the_new_one_kept() {
    let old = "Done.\n\nThis transcript was compacted by segment_recompact on 2026-12-10 15:44 UTC (generation 1). How to read it: ...";
    let source = vec![
        rec("user", &u(1), None, json!("go")),
        rec("assistant", &u(2), Some(&u(1)), json!([{"type": "text", "text": old}])),
        rec("user", &u(3), Some(&u(2)), json!("next")),
    ];
    let mut brief = rec("assistant", &u(4), Some(&u(3)), json!([{"type": "text", "text": "This transcript was compacted by segment_recompact on 2026-12-10 16:00 UTC (generation 2)."}]));
    brief["recompactPreamble"] = json!(true);
    let mut twin = source.clone();
    twin.push(brief);
    let (msgs, _) = twin_messages(&source, &twin, None);
    assert_eq!(msgs[1]["text"], "Done.");
    // The new brief is a reminder row of its own, after the last turn.
    assert_eq!(msgs[3]["role"], "user");
    let text = msgs[3]["text"].as_str().unwrap();
    assert!(text.starts_with(IN_PLACE_BRIEF_OPENING) && text.contains("16:00 UTC") && text.ends_with("</system-reminder>"));
}

#[test]
fn an_in_place_brief_in_the_live_file_is_a_preamble_not_a_human_turn() {
    // What Claude Code wrote for the brief row of an earlier in-place compaction.
    let row = rec("user", &u(9), Some(&u(8)), json!(format!("{IN_PLACE_BRIEF_OPENING} in place on 2026-12-10 17:02 UTC (generation 1)\n</system-reminder>")));
    let typed = rec("user", &u(10), Some(&u(9)), json!("Quote: <system-reminder>\nThis transcript was compacted by segment_recompact"));
    let parsed = parse_jsonl(&format!("{row}\n{typed}\n")).unwrap();
    assert!(!is_genuine_user(&parsed[0]), "the brief is not the human's");
    assert_eq!(parsed[0]["recompactPreamble"], true);
    assert!(is_genuine_user(&parsed[1]), "a human quoting it mid-message is");
}

#[test]
fn unseen_results_before_the_brief_row_go_back_whole() {
    let source = vec![
        rec("user", &u(1), None, json!("read it")),
        rec("assistant", &u(2), Some(&u(1)), json!([{"type": "tool_use", "id": "r1", "name": "Read", "input": {}}])),
        rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "r1", "content": "THE FILE TEXT"}])),
    ];
    let mut twin = source.clone();
    twin[2] = rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "r1", "content": "[recompact: elided 13 chars]"}]));
    let mut brief = rec("assistant", &u(4), Some(&u(3)), json!([{"type": "text", "text": "This transcript was compacted by segment_recompact in place."}]));
    brief["recompactPreamble"] = json!(true);
    twin.push(brief);
    let (mut msgs, _) = twin_messages(&source, &twin, None);
    assert_eq!(msgs.len(), 4);
    restore_unseen_results(&source, &mut msgs, usize::MAX);
    assert_eq!(msgs[2]["toolResults"][0]["text"], "THE FILE TEXT");
    check_messages(&msgs, &[u(1)]).unwrap();
}

#[test]
fn a_user_turn_the_engine_does_not_hold_is_built_not_kept() {
    let source = vec![rec("user", &u(1), None, json!("hello"))];
    let known: HashSet<String> = HashSet::new();
    let (msgs, stats) = twin_messages(&source, &source, Some(&known));
    assert!(msgs[0].get("handle").is_none());
    assert_eq!(msgs[0]["text"], "hello");
    assert_eq!(stats.built, 1);
}

#[test]
fn the_check_refuses_broken_pairs_and_lost_turns() {
    let use_row = json!({"role": "assistant", "text": "", "toolUses": [{"tool_use_id": "x", "tool": "Bash", "input": {}}]});
    let no_result = vec![use_row.clone(), json!({"role": "user", "text": "hi", "toolUses": []})];
    assert!(check_messages(&no_result, &[]).unwrap_err().contains("no result"));
    let orphan = vec![json!({"role": "user", "text": "", "toolUses": [], "toolResults": [{"tool_use_id": "y", "text": ""}]})];
    assert!(check_messages(&orphan, &[]).unwrap_err().contains("answers no tool use"));
    let kept = vec![json!({"role": "user", "text": "", "toolUses": [], "handle": "h2"})];
    assert!(check_messages(&kept, &["h1".into(), "h2".into()]).unwrap_err().contains("h1"));
    let out_of_order = vec![
        json!({"role": "user", "text": "", "toolUses": [], "handle": "h2"}),
        json!({"role": "user", "text": "", "toolUses": [], "handle": "h1"}),
    ];
    assert!(check_messages(&out_of_order, &["h1".into(), "h2".into()]).is_err());
}

#[test]
fn ascii_json_escapes_every_non_ascii_character() {
    let s = json!({"t": "café — 𝄞 ok"}).to_string();
    let a = ascii_json(&s);
    assert!(a.is_ascii());
    let back: Value = serde_json::from_str(&a).unwrap();
    assert_eq!(back["t"], "café — 𝄞 ok");
}

#[test]
fn a_parallel_call_chained_off_the_first_stays_on_the_path() {
    // Claude Code 2.1.341: calls A then B of one response, B chained off A; B's result hangs off B,
    // A's off A, and the conversation goes on from A's result. The engine holds all four.
    let mut a = rec("assistant", &u(2), Some(&u(1)), json!([{"type": "tool_use", "id": "A", "name": "Bash", "input": {}}]));
    let mut b = rec("assistant", &u(3), Some(&u(2)), json!([{"type": "tool_use", "id": "B", "name": "ToolSearch", "input": {}}]));
    a["message"]["id"] = json!("msg_same");
    b["message"]["id"] = json!("msg_same");
    let records = vec![
        rec("user", &u(1), None, json!("go")),
        a,
        b,
        rec("user", &u(4), Some(&u(3)), json!([{"type": "tool_result", "tool_use_id": "B", "content": "b"}])),
        rec("user", &u(5), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "A", "content": "a"}])),
        rec("assistant", &u(6), Some(&u(5)), json!([{"type": "text", "text": "both done"}])),
    ];
    let (active, dropped) = select_active(records);
    assert_eq!(dropped, 0, "{active:#?}");
    let (msgs, _) = twin_messages(&active, &active, None);
    assert_eq!(msgs[1]["toolUses"].as_array().unwrap().len(), 2);
    assert_eq!(msgs[2]["toolResults"].as_array().unwrap().len(), 2);
    check_messages(&msgs, &[u(1)]).unwrap();
}

fn big_session() -> Vec<Value> {
    let mut out = Vec::new();
    let mut parent: Option<String> = None;
    let mut n = 0u32;
    for turn in 0..6 {
        n += 1;
        let user = u(n);
        out.push(rec("user", &user, parent.as_deref(), json!(format!("turn {turn}: look at the logs"))));
        for step in 0..4 {
            n += 1;
            let a = u(n);
            let id = format!("tu_{turn}_{step}");
            out.push(rec("assistant", &a, Some(&u(n - 1)), json!([
                {"type": "text", "text": format!("Step {step} of turn {turn}.")},
                {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": format!("cat log{step}")}}
            ])));
            n += 1;
            let body = format!("log {turn}/{step}: {}", "line of output that goes on\n".repeat(600));
            let mut r = rec("user", &u(n), Some(&a), json!([{"type": "tool_result", "tool_use_id": id, "content": body}]));
            r["sourceToolAssistantUUID"] = json!(a);
            out.push(r);
        }
        n += 1;
        out.push(rec("assistant", &u(n), Some(&u(n - 1)), json!([{"type": "text", "text": format!("Turn {turn} done.")}])));
        parent = Some(u(n));
    }
    out
}

#[test]
fn inproc_twin_answers_rows_for_every_engine_turn() {
    let root = std::env::temp_dir().join(format!("recompact-inproc-{}", uuid_v4()));
    fs::create_dir_all(&root).unwrap();
    std::env::set_var("RECOMPACT_HOME", root.join("home"));
    let session = big_session();
    let file = root.join(format!("{S}.jsonl"));
    write(&file, &session);
    let handles: Vec<Value> = session
        .iter()
        .map(|r| {
            let results = r["message"]["content"].as_array().is_some_and(|a| a.iter().any(|b| b["type"] == "tool_result"));
            json!({"role": r["type"], "handle": r["uuid"], "hasToolResults": results})
        })
        .collect();
    let hfile = root.join("handles.json");
    fs::write(&hfile, serde_json::to_string(&handles).unwrap()).unwrap();
    let out = root.join("out.json");
    let rc = cmd_inproc_twin(&[
        file.to_string_lossy().into_owned(),
        "--handles".into(),
        hfile.to_string_lossy().into_owned(),
        "--out".into(),
        out.to_string_lossy().into_owned(),
        "--trigger".into(),
        "manual".into(),
        "--summarize-with".into(),
        "mask".into(),
    ]);
    assert_eq!(rc, 0);
    let body = fs::read_to_string(&out).unwrap();
    assert!(body.is_ascii());
    let answer: Value = serde_json::from_str(&body).unwrap();
    let msgs = answer["messages"].as_array().unwrap_or_else(|| panic!("no messages: {answer}"));
    let users: Vec<String> = session
        .iter()
        .filter(|r| r["type"] == "user" && r["message"]["content"].is_string())
        .map(|r| r["uuid"].as_str().unwrap().to_string())
        .collect();
    let kept: Vec<&str> = msgs.iter().filter_map(|m| m["handle"].as_str()).collect();
    assert_eq!(kept, users.iter().map(String::as_str).collect::<Vec<_>>(), "every human turn by handle, in order");
    assert!(msgs.iter().any(|m| m["toolResults"].as_array().is_some_and(|a| a.iter().any(|r| r["text"].as_str().unwrap_or("").contains("[recompact")))), "a masked result carries its marker");
    check_messages(msgs, &users).unwrap();
    // The twin is kept for recall, but is no successor of the session, and is not a session in
    // the project folder (where `/resume` would list it): it lives in recompact's store.
    let twin = answer["twin"].as_str().unwrap();
    assert!(!root.join(format!("{twin}.jsonl")).exists(), "not in the project folder");
    let stored = twin_store(&root).join(format!("{twin}.jsonl"));
    assert!(stored.exists(), "in the store");
    assert_eq!(stored_twins(&twin_store(&root), S), vec![twin.to_string()]);
    assert_eq!(locate_session(None, twin), Some(stored.clone()));
    assert!(!fs::read_to_string(root.join(".recompact-lineage.json")).unwrap_or_default().contains(twin));
    assert!(body.len() < fs::metadata(&file).unwrap().len() as usize / 2, "the answer is smaller than the session");
    assert_eq!(answer["generation"], 1);
    // The brief speaks of the same session, still running, and of markers as output that
    // existed in full.
    let text: String = msgs.iter().filter_map(|m| m["text"].as_str()).collect::<Vec<_>>().join("\n");
    assert!(text.contains("compacted by segment_recompact in place"), "{text}");
    assert!(text.contains("same Claude Code process"));
    assert!(text.contains(&format!("This session: {S}.")));
    assert!(!text.contains("You may be a fresh session"));
    let marker = msgs
        .iter()
        .flat_map(|m| m["toolResults"].as_array().cloned().unwrap_or_default())
        .filter_map(|r| r["text"].as_str().map(String::from))
        .find(|t| t.starts_with("[recompact: elided"))
        .unwrap();
    assert!(marker.contains("elided from view to save space") && marker.contains("in full and it was read"), "{marker}");
    // Recall resolves the marker's id to the original, which the live file still holds. (The
    // fixture's uuids share their first 8 characters, so the full uuid the marker's id begins.)
    let sel = marker.split("; rehydrate ").nth(1).unwrap().split(' ').next().unwrap();
    let head = marker.split("it began \"").nth(1).unwrap().split(':').next().unwrap();
    let original = session
        .iter()
        .find(|r| r["uuid"].as_str().unwrap().starts_with(sel) && r.to_string().contains(&format!("\"{head}:")))
        .unwrap();
    let got = recall_select(&root, original["uuid"].as_str().unwrap(), None).unwrap();
    assert!(serde_json::to_string(&got.records).unwrap().contains("line of output that goes on"));
    // A second compaction of the same session is generation 2.
    let rc = cmd_inproc_twin(&[
        file.to_string_lossy().into_owned(),
        "--out".into(),
        out.to_string_lossy().into_owned(),
        "--summarize-with".into(),
        "mask".into(),
        "--target".into(),
        "40000".into(),
    ]);
    assert_eq!(rc, 0);
    let again: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    if again.get("messages").is_some() {
        assert_eq!(again["generation"], 2);
    }
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn inproc_twin_skips_when_the_file_is_behind_the_engine() {
    let root = std::env::temp_dir().join(format!("recompact-inproc-{}", uuid_v4()));
    fs::create_dir_all(&root).unwrap();
    let session = big_session();
    let file = root.join(format!("{S}.jsonl"));
    write(&file, &session);
    let hfile = root.join("handles.json");
    fs::write(&hfile, json!([{"role": "user", "handle": "not-in-the-file", "hasToolResults": false}]).to_string()).unwrap();
    let out = root.join("out.json");
    let rc = cmd_inproc_twin(&[
        file.to_string_lossy().into_owned(),
        "--handles".into(),
        hfile.to_string_lossy().into_owned(),
        "--out".into(),
        out.to_string_lossy().into_owned(),
        "--wait-ms".into(),
        "300".into(),
    ]);
    assert_eq!(rc, 0);
    let answer: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    assert!(answer["skip"].as_str().unwrap().contains("behind the engine"));
    assert!(answer.get("messages").is_none());
    let _ = fs::remove_dir_all(&root);
}
