//! Recall binds to the session where it is now, and to all of its history.
//!
//! A recall server is started in the project dir of the cwd it was launched from. Entering a
//! worktree moves the session's transcript to another project dir, and its twin and the sidecar
//! entry naming that twin are written there; a server still bound to the first dir searched the
//! untouched parent and answered "among 0 record(s)" (98dd43db, 495ea02d). A background session's
//! tools get an id that names no transcript at all (11e5a79b). And the lineage walk stopped at 64
//! transcripts while a real chain had reached generation 48.

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};

use recompact::*;
use serde_json::{json, Value};

fn tmp_root() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("recompact-test-{}", uuid_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn user(uuid: &str, parent: Option<&str>, text: &str, session: &str) -> Value {
    json!({"type": "user", "uuid": uuid, "parentUuid": parent, "sessionId": session,
           "timestamp": "2026-09-20T10:00:00.000Z", "userType": "external", "isSidechain": false,
           "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
}

fn assistant(uuid: &str, parent: &str, text: &str, session: &str) -> Value {
    json!({"type": "assistant", "uuid": uuid, "parentUuid": parent, "sessionId": session,
           "timestamp": "2026-09-20T10:00:01.000Z", "userType": "external", "isSidechain": false,
           "message": {"id": format!("msg_{uuid}"), "role": "assistant", "model": "claude-opus-5-5",
                       "type": "message", "stop_reason": "end_turn",
                       "content": [{"type": "text", "text": text}]}})
}

fn last_prompt(leaf: &str, session: &str) -> Value {
    json!({"type": "last-prompt", "leafUuid": leaf, "sessionId": session, "lastPrompt": "x"})
}

fn write(path: &Path, records: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in records {
        writeln!(f, "{}", serde_json::to_string(r).unwrap()).unwrap();
    }
}

fn load(p: &Path) -> Vec<Value> {
    fs::read_to_string(p)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn serve(ctx: RecallCtx, args: Value) -> String {
    let req = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"recall","arguments":args}});
    let mut out: Vec<u8> = Vec::new();
    assert_eq!(mcp_serve(Cursor::new(format!("{req}\n").into_bytes()), &mut out, ctx), 0);
    let resp: Value = serde_json::from_str(String::from_utf8(out).unwrap().lines().next().unwrap()).unwrap();
    resp["result"]["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n")
}

const ORIG: &str = "0a000000-0000-4000-8000-000000000001";
const MAIN: &str = "-proj-main";
const WORKTREE: &str = "-proj-main--claude-worktrees-feature";

/// An original session in the main project dir and its assembled twin beside it.
/// Returns (main dir, twin id).
fn compacted_in_main(root: &Path) -> (PathBuf, String) {
    let dir = root.join(MAIN);
    fs::create_dir_all(&dir).unwrap();
    let orig = dir.join(format!("{ORIG}.jsonl"));
    write(
        &orig,
        &[
            user("b0000000-0000-4000-8000-000000000001", None, "investigate the outage", ORIG),
            assistant("b0000000-0000-4000-8000-000000000002", "b0000000-0000-4000-8000-000000000001",
                "Root cause: the pgbouncer pool hit max_client_conn=400 at 09:14; error PGRST-9001 in the logs.", ORIG),
            user("b0000000-0000-4000-8000-000000000003", Some("b0000000-0000-4000-8000-000000000002"), "fix it", ORIG),
            assistant("b0000000-0000-4000-8000-000000000004", "b0000000-0000-4000-8000-000000000003", "Raised the pool.", ORIG),
            last_prompt("b0000000-0000-4000-8000-000000000004", ORIG),
        ],
    );
    let sums = root.join("sums.json");
    fs::write(&sums, json!({"0": "I found the outage cause."}).to_string()).unwrap();
    let out = dir.join("twin-out.jsonl");
    assert_eq!(
        cmd_assemble(&[
            orig.to_string_lossy().into_owned(),
            sums.to_string_lossy().into_owned(),
            "--out".into(),
            out.to_string_lossy().into_owned()
        ]),
        0
    );
    let twin_id = load(&out)
        .iter()
        .find_map(|r| r["sessionId"].as_str().map(str::to_string))
        .unwrap();
    fs::rename(&out, dir.join(format!("{twin_id}.jsonl"))).unwrap();
    (dir, twin_id)
}

#[test]
fn a_session_that_moved_to_a_worktree_dir_after_the_server_started_still_recalls() {
    let root = tmp_root();
    let (main, twin_id) = compacted_in_main(&root);
    let worktree = root.join(WORKTREE);
    fs::create_dir_all(&worktree).unwrap();
    // The server started in the main checkout's dir, bound to the session id claude started with.
    let bound = || RecallCtx { dir: main.clone(), session: Some(ORIG.to_string()) };

    // Then the session entered a worktree (its transcript moved) and was switched to a twin
    // there, with the sidecar entry beside the twin.
    for id in [ORIG, twin_id.as_str()] {
        fs::rename(main.join(format!("{id}.jsonl")), worktree.join(format!("{id}.jsonl"))).unwrap();
    }
    let twin_path = worktree.join(format!("{twin_id}.jsonl"));
    lineage_record(&worktree, ORIG, &twin_id, &twin_path);

    let live = bound().live();
    assert_eq!(live.session.as_deref(), Some(twin_id.as_str()), "bound to the twin");
    assert_eq!(live.dir, worktree, "bound to the dir the session is in now");
    let t = serve(bound(), json!({"query": "max_client_conn"}));
    assert!(t.contains("1 match") && t.contains("max_client_conn=400"), "{t}");
    // A uuid selector and a summary key resolve against the moved session too.
    let t = serve(bound(), json!({"selector": "0"}));
    assert!(t.contains("max_client_conn=400"), "{t}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_chain_whose_sidecar_entries_sit_in_two_project_dirs_is_followed_to_its_head() {
    let root = tmp_root();
    let main = root.join(MAIN);
    let worktree = root.join(WORKTREE);
    fs::create_dir_all(&worktree).unwrap();
    // First compaction in the main dir; the sidecar entry is written there.
    let (_, twin1) = compacted_in_main(&root);
    let twin1_main = main.join(format!("{twin1}.jsonl"));
    lineage_record(&main, ORIG, &twin1, &twin1_main);
    // The twin moves to the worktree and is compacted again there: the second entry is in the
    // worktree's sidecar. (A copy of the twin stands in for its own twin: the query only needs
    // its summaries.)
    let twin1_wt = worktree.join(format!("{twin1}.jsonl"));
    fs::rename(&twin1_main, &twin1_wt).unwrap();
    let twin2 = "0c000000-0000-4000-8000-000000000002";
    let twin2_path = worktree.join(format!("{twin2}.jsonl"));
    std::thread::sleep(std::time::Duration::from_millis(20));
    fs::copy(&twin1_wt, &twin2_path).unwrap();
    lineage_record(&worktree, &twin1, twin2, &twin2_path);

    let bound = || RecallCtx { dir: main.clone(), session: Some(ORIG.to_string()) };
    let live = bound().live();
    assert_eq!(live.session.as_deref(), Some(twin2));
    assert_eq!(live.dir, worktree);
    let t = serve(bound(), json!({"query": "PGRST-9001"}));
    assert!(t.contains("1 match") && t.contains("b0000000"), "{t}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_background_sessions_own_id_resolves_through_the_ids_its_records_carry() {
    let root = tmp_root();
    let (main, twin_id) = compacted_in_main(&root);
    let worktree = root.join(WORKTREE);
    fs::create_dir_all(&worktree).unwrap();
    let twin_path = worktree.join(format!("{twin_id}.jsonl"));
    fs::rename(main.join(format!("{twin_id}.jsonl")), &twin_path).unwrap();
    lineage_record(&worktree, ORIG, &twin_id, &twin_path);
    // The process id stamped on the records it writes names no transcript.
    let process = "fe000000-0000-4000-8000-0000000000fe";
    let mut f = fs::OpenOptions::new().append(true).open(&twin_path).unwrap();
    let mut turn = user("c0000000-0000-4000-8000-000000000001", None, "what was the cause?", &twin_id);
    turn["session_id"] = json!(process);
    turn["sessionKind"] = json!("bg");
    writeln!(f, "{turn}").unwrap();
    drop(f);

    let bound = || RecallCtx { dir: main.clone(), session: Some(process.to_string()) };
    assert_eq!(bound().live().session.as_deref(), Some(twin_id.as_str()));
    let t = serve(bound(), json!({"query": "max_client_conn"}));
    assert!(t.contains("1 match") && t.contains("max_client_conn=400"), "{t}");

    // An id no transcript names or carries stays as it was: nothing is guessed.
    let stranger = RecallCtx { dir: main.clone(), session: Some("dddddddd-0000-4000-8000-00000000dddd".into()) };
    assert_eq!(stranger.live().session.as_deref(), Some("dddddddd-0000-4000-8000-00000000dddd"));
    fs::remove_dir_all(&root).ok();
}

fn gen_id(k: usize) -> String {
    format!("{k:08x}-0000-4000-8000-00000000c4a1")
}

/// Generation 0 is an original session; each later generation is a twin whose summary covers
/// every record of the one before it (its summary included), as real twins of twins do.
fn chain(dir: &Path, generations: usize) -> PathBuf {
    let mut prev: Option<(PathBuf, Vec<String>)> = None;
    for k in 0..=generations {
        let id = gen_id(k);
        let path = dir.join(format!("{id}.jsonl"));
        let u = |n: usize| format!("{k:08x}-{n:04x}-4000-8000-000000000000");
        let mut records = Vec::new();
        match &prev {
            None => {
                records.push(user(&u(1), None, "the oldest original: ANCIENT-TOKEN-7731 lives here", &id));
                records.push(assistant(&u(2), &u(1), "noted", &id));
            }
            Some((src, covered)) => {
                let mut s = assistant(&u(0), "", &format!("summary of generation {}", k - 1), &id);
                s["parentUuid"] = Value::Null;
                s["recompactSynthetic"] = json!(true);
                s["recompactProvenance"] = json!({
                    "source": src.to_string_lossy(),
                    "sourceSessionId": gen_id(k - 1),
                    "part": "0",
                    "coveredUuids": covered,
                });
                records.push(s);
                records.push(user(&u(1), Some(&u(0)), &format!("turn of generation {k}"), &id));
            }
        }
        let uuids = records.iter().filter_map(|r| r["uuid"].as_str().map(str::to_string)).collect();
        write(&path, &records);
        prev = Some((path, uuids));
    }
    prev.unwrap().0
}

#[test]
fn a_chain_longer_than_64_generations_recalls_its_oldest_original() {
    let root = tmp_root();
    let dir = root.join(MAIN);
    fs::create_dir_all(&dir).unwrap();
    let generations = 80;
    let head = chain(&dir, generations);

    let files = lineage_files(&head);
    assert_eq!(files.len(), generations + 1, "every generation is in the lineage");
    assert_eq!(files.last().map(|p| p.file_stem().unwrap().to_string_lossy().into_owned()), Some(gen_id(0)));

    let ctx = RecallCtx { dir: dir.clone(), session: Some(gen_id(generations)) };
    let t = recall_query(&ctx, "ANCIENT-TOKEN-7731", None, 8).unwrap();
    assert!(t.contains("1 match") && t.contains("81 transcript(s)") && t.contains("lives here"), "{t}");
    fs::remove_dir_all(&root).ok();
}

#[test]
fn a_lineage_cycle_ends() {
    let root = tmp_root();
    let dir = root.join(MAIN);
    fs::create_dir_all(&dir).unwrap();
    let a = "aaaaaaaa-0000-4000-8000-00000000000a";
    let b = "bbbbbbbb-0000-4000-8000-00000000000b";
    let one = |id: &str, other: &str| {
        let mut s = assistant(&format!("{}-1111-4000-8000-000000000000", &id[..8]), "", "summary", id);
        s["recompactSynthetic"] = json!(true);
        s["recompactProvenance"] = json!({"source": dir.join(format!("{other}.jsonl")).to_string_lossy(),
            "sourceSessionId": other, "part": "0", "coveredUuids": []});
        s
    };
    write(&dir.join(format!("{a}.jsonl")), &[one(a, b)]);
    write(&dir.join(format!("{b}.jsonl")), &[one(b, a)]);
    lineage_record(&dir, a, b, &dir.join(format!("{b}.jsonl")));
    lineage_record(&dir, b, a, &dir.join(format!("{a}.jsonl")));
    assert_eq!(lineage_files(&dir.join(format!("{a}.jsonl"))).len(), 2);
    let ctx = RecallCtx { dir: dir.clone(), session: Some(a.to_string()) };
    let live = ctx.live();
    assert!(live.session.as_deref() == Some(a) || live.session.as_deref() == Some(b));
    fs::remove_dir_all(&root).ok();
}
