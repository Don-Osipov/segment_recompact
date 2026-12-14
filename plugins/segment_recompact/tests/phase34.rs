//! A twin can message the helpers its parent started. Claude Code keeps a helper's records under
//! the session that started it (`<session>/subagents/agent-<id>.jsonl` and `.meta.json`, which
//! holds `worktreePath` for an isolated helper). A twin is a new session id, so after a switch the
//! lead's messages to those helpers failed ("No transcript found", "its worktree is not recorded
//! for this isolated agent"): 73 of 182 resumed twins on 2026-12-10. The twin's folder now gets a
//! hard link to each record when it is built, and again right before the switch.

use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use recompact::*;
use serde_json::{json, Value};

const S: &str = "34000000-0000-4000-8000-000000000001";

fn rec(kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    let mut r = json!({
        "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": S,
        "timestamp": "2026-12-10T10:00:00.000Z", "cwd": "/tmp/p", "userType": "external",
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
    format!("34100000-0000-4000-8000-{n:012}")
}

fn session() -> Vec<Value> {
    let out = format!("HEAD {} TAIL", "row ok\n".repeat(400));
    vec![
        rec("user", &u(1), None, json!("start a helper to check the export")),
        rec("assistant", &u(2), Some(&u(1)), json!([{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "./export --check"}}])),
        rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "b1", "content": out}])),
        rec("assistant", &u(4), Some(&u(3)), json!([{"type": "text", "text": "The helper runs."}])),
        rec("user", &u(5), Some(&u(4)), json!("ok")),
        rec("assistant", &u(6), Some(&u(5)), json!([{"type": "text", "text": "Waiting."}])),
        rec("user", &u(7), Some(&u(6)), json!("thanks")),
        rec("assistant", &u(8), Some(&u(7)), json!([{"type": "text", "text": "Done."}])),
    ]
}

fn write(path: &Path, records: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

/// One RECOMPACT_HOME for the whole file: tests run on threads of one process.
fn setup(name: &str) -> (PathBuf, PathBuf) {
    let home = std::env::temp_dir().join(format!("recompact-phase34-home-{}", std::process::id()));
    std::env::set_var("RECOMPACT_HOME", &home);
    let id = uuid_v4();
    let root = std::env::temp_dir().join(format!("recompact-phase34-{name}-{id}"));
    // The archive is keyed by project folder name: one per test keeps their archives apart.
    let proj = root.join("projects").join(format!("-tmp-p-{id}"));
    fs::create_dir_all(proj.join(S).join("subagents")).unwrap();
    write(&proj.join(format!("{S}.jsonl")), &session());
    (root, proj)
}

/// Build a mask twin of `S` in `proj`; returns its session id.
fn build_twin(proj: &Path) -> String {
    let out = proj.join(format!("twin-{}.jsonl", uuid_v4()));
    let args: Vec<String> = vec![
        proj.join(format!("{S}.jsonl")).to_string_lossy().into(),
        "--mode".into(),
        "mask".into(),
        "--out".into(),
        out.to_string_lossy().into(),
    ];
    assert_eq!(cmd_assemble(&args), 0);
    let text = fs::read_to_string(&out).unwrap();
    let last: Value = serde_json::from_str(text.lines().last().unwrap()).unwrap();
    last["sessionId"].as_str().unwrap().to_string()
}

fn sub(proj: &Path, session: &str) -> PathBuf {
    proj.join(session).join("subagents")
}

fn ino(p: &Path) -> u64 {
    fs::metadata(p).unwrap().ino()
}

#[test]
fn the_twin_folder_gets_the_helper_records() {
    let (root, proj) = setup("build");
    let meta = r#"{"agentType":"general-purpose","worktreePath":"/tmp/wt/agent-a1","spawnedWithWorktree":true}"#;
    fs::write(sub(&proj, S).join("agent-a1.jsonl"), "{\"type\":\"user\"}\n").unwrap();
    fs::write(sub(&proj, S).join("agent-a1.meta.json"), meta).unwrap();

    let twin = build_twin(&proj);
    assert_ne!(twin, S);
    let got = sub(&proj, &twin).join("agent-a1.meta.json");
    assert_eq!(fs::read_to_string(&got).unwrap(), meta);
    // Hard links: a helper's later writes show in both folders, and they cost no disk.
    assert_eq!(ino(&got), ino(&sub(&proj, S).join("agent-a1.meta.json")));
    let jl = sub(&proj, &twin).join("agent-a1.jsonl");
    assert_eq!(ino(&jl), ino(&sub(&proj, S).join("agent-a1.jsonl")));
    fs::OpenOptions::new()
        .append(true)
        .open(sub(&proj, S).join("agent-a1.jsonl"))
        .unwrap()
        .write_all(b"{\"type\":\"assistant\"}\n")
        .unwrap();
    assert!(fs::read_to_string(&jl).unwrap().contains("assistant"));

    // A twin dropped before anyone used it takes its links with it; the parent keeps its files.
    lineage_remove(&proj, &twin);
    assert!(!proj.join(&twin).exists());
    assert!(sub(&proj, S).join("agent-a1.meta.json").is_file());
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_helper_started_after_the_build_is_linked_at_the_switch() {
    let (root, proj) = setup("switch");
    fs::write(sub(&proj, S).join("agent-a1.jsonl"), "{}\n").unwrap();
    let twin = build_twin(&proj);
    assert!(!sub(&proj, &twin).join("agent-a2.meta.json").exists());

    // Between the build and the switch, the parent starts another helper.
    fs::write(sub(&proj, S).join("agent-a2.jsonl"), "{}\n").unwrap();
    fs::write(sub(&proj, S).join("agent-a2.meta.json"), r#"{"worktreePath":"/tmp/wt/a2"}"#).unwrap();

    // What the launcher runs right before it resumes the twin.
    assert_eq!(link_twin_helpers(&proj, &twin), 2);
    let got = sub(&proj, &twin).join("agent-a2.meta.json");
    assert_eq!(ino(&got), ino(&sub(&proj, S).join("agent-a2.meta.json")));
    // Again: nothing more to do.
    assert_eq!(link_twin_helpers(&proj, &twin), 0);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_longer_record_is_never_replaced_by_a_shorter_one() {
    let (root, proj) = setup("longer");
    let twin = "34000000-0000-4000-8000-0000000000aa";
    lineage_record(&proj, S, twin, &proj.join(format!("{twin}.jsonl")));
    fs::create_dir_all(sub(&proj, twin)).unwrap();

    // The twin holds a longer record than the parent: it stays.
    fs::write(sub(&proj, twin).join("agent-a1.jsonl"), "{}\n{}\n{}\n").unwrap();
    fs::write(sub(&proj, S).join("agent-a1.jsonl"), "{}\n").unwrap();
    // The twin holds a stale, shorter copy (a copy across volumes the helper outgrew): the
    // parent's longer, newer record replaces it.
    fs::write(sub(&proj, twin).join("agent-a2.jsonl"), "{}\n").unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(sub(&proj, S).join("agent-a2.jsonl"), "{}\n{}\n{}\n").unwrap();

    assert_eq!(link_twin_helpers(&proj, twin), 1);
    assert_eq!(fs::read_to_string(sub(&proj, twin).join("agent-a1.jsonl")).unwrap(), "{}\n{}\n{}\n");
    assert_eq!(
        ino(&sub(&proj, twin).join("agent-a2.jsonl")),
        ino(&sub(&proj, S).join("agent-a2.jsonl"))
    );

    // A record the twin wrote itself after the parent's (newer) is kept even when shorter.
    fs::write(sub(&proj, S).join("agent-a3.meta.json"), r#"{"description":"a long first meta"}"#).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(sub(&proj, twin).join("agent-a3.meta.json"), r#"{"finished":true}"#).unwrap();
    link_twin_helpers(&proj, twin);
    assert_eq!(
        fs::read_to_string(sub(&proj, twin).join("agent-a3.meta.json")).unwrap(),
        r#"{"finished":true}"#
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn helpers_from_older_generations_are_linked_and_the_newest_wins() {
    let (root, proj) = setup("chain");
    // S is itself a twin of G, which started helper a1 two generations back.
    let g = "34000000-0000-4000-8000-0000000000bb";
    lineage_record(&proj, g, S, &proj.join(format!("{S}.jsonl")));
    fs::create_dir_all(sub(&proj, g)).unwrap();
    fs::write(sub(&proj, g).join("agent-a1.meta.json"), r#"{"worktreePath":"/tmp/wt/a1"}"#).unwrap();
    fs::write(sub(&proj, g).join("agent-a2.meta.json"), r#"{"from":"grandparent"}"#).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::write(sub(&proj, S).join("agent-a2.meta.json"), r#"{"from":"parent"}"#).unwrap();

    let twin = build_twin(&proj);
    assert_eq!(
        ino(&sub(&proj, &twin).join("agent-a1.meta.json")),
        ino(&sub(&proj, g).join("agent-a1.meta.json"))
    );
    assert_eq!(
        fs::read_to_string(sub(&proj, &twin).join("agent-a2.meta.json")).unwrap(),
        r#"{"from":"parent"}"#
    );
    let _ = fs::remove_dir_all(root);
}
