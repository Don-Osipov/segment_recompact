//! Nothing compaction removes may become unrecoverable (review R2, 2026-12-10). Each test here is
//! a case that lost words: a gzipped generation that query, consolidation or the state fold could
//! not read; an ordinary twin made after an in-place switch that hid the originals before the
//! boundary; an in-place twin id that stopped resolving once the session moved to another project
//! folder; an archive lookup that took a shorter copy; an archive gzipped while its original lived
//! on and kept growing; a consolidation that dropped changed files without saying so; and a read
//! that failed while the archive compressed the file under it.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, OnceLock};

use recompact::*;
use serde_json::{json, Value};

thread_local! {
    static SID: std::cell::RefCell<String> = std::cell::RefCell::new(uuid_v4());
}

/// This test's session id. Each test runs on its own thread, so each has its own: the archive is
/// shared, and one id archived from two project folders is one session copied between them.
fn sid() -> String {
    SID.with(|s| s.borrow().clone())
}

fn base() -> PathBuf {
    std::env::var_os("RECOMPACT_HOME").map(PathBuf::from).unwrap_or_else(std::env::temp_dir)
}

/// One RECOMPACT_HOME for this test binary: the archive and the twin store land there.
fn home() -> &'static PathBuf {
    static HOME: OnceLock<PathBuf> = OnceLock::new();
    HOME.get_or_init(|| {
        let home = base().join(format!("phase37-home-{}", uuid_v4()));
        fs::create_dir_all(&home).unwrap();
        std::env::set_var("RECOMPACT_HOME", &home);
        home
    })
}

/// `compress_orphans` walks the whole archive, so tests that archive run one at a time.
fn serial() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A scratch root with `projects/<proj>`.
fn root(proj: &str) -> PathBuf {
    home();
    let r = base().join(format!("phase37-scratch-{}", uuid_v4()));
    fs::create_dir_all(r.join("projects").join(proj)).unwrap();
    r
}

fn rec(kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    let mut r = json!({
        "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": sid(),
        "timestamp": "2026-11-10T10:00:00.000Z", "cwd": "/tmp/p", "userType": "external",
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

fn u(p: &str, n: u32) -> String {
    format!("{p}000000-0000-4000-8000-{n:012}")
}

/// Four turns; the first turn's tool output holds `word` in the middle of a large result.
fn session(p: &str, word: &str) -> Vec<Value> {
    let out = format!("HEAD {} the secret is {word} here {} TAIL", "row ok\n".repeat(20000), "row ok\n".repeat(20000));
    vec![
        rec("user", &u(p, 1), None, json!("find the bad export row")),
        rec("assistant", &u(p, 2), Some(&u(p, 1)), json!([{"type": "tool_use", "id": format!("b{p}"), "name": "Bash", "input": {"command": "./export --check"}}])),
        rec("user", &u(p, 3), Some(&u(p, 2)), json!([{"type": "tool_result", "tool_use_id": format!("b{p}"), "content": out}])),
        rec("assistant", &u(p, 4), Some(&u(p, 3)), json!([{"type": "text", "text": "Found the bad row."}])),
        rec("user", &u(p, 5), Some(&u(p, 4)), json!("fix it")),
        rec("assistant", &u(p, 6), Some(&u(p, 5)), json!([{"type": "text", "text": "Fixed."}])),
        rec("user", &u(p, 7), Some(&u(p, 6)), json!("thanks")),
        rec("assistant", &u(p, 8), Some(&u(p, 7)), json!([{"type": "text", "text": "Done."}])),
    ]
}

/// `more` chained after `parent`.
fn after(parent: &str, more: Vec<Value>) -> Vec<Value> {
    let mut parent = parent.to_string();
    more.into_iter()
        .enumerate()
        .map(|(i, mut r)| {
            if i == 0 {
                r["parentUuid"] = json!(parent.clone());
            }
            parent = r["uuid"].as_str().unwrap().to_string();
            r
        })
        .collect()
}

fn write(path: &Path, records: &[Value]) {
    let mut f = fs::File::create(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

fn append(path: &Path, records: &[Value]) {
    let mut f = fs::OpenOptions::new().append(true).open(path).unwrap();
    for r in records {
        writeln!(f, "{r}").unwrap();
    }
}

fn gzip(path: &Path, records: &[Value]) {
    let mut enc = flate2::write::GzEncoder::new(fs::File::create(path).unwrap(), flate2::Compression::default());
    for r in records {
        writeln!(enc, "{r}").unwrap();
    }
    enc.finish().unwrap();
}

fn lines(path: &Path) -> Vec<Value> {
    read_text(path).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// An ordinary mask twin of `src`, in the same project folder. Returns its path.
fn mask(src: &Path) -> PathBuf {
    let dir = src.parent().unwrap();
    let before: Vec<PathBuf> = fs::read_dir(dir).unwrap().flatten().map(|e| e.path()).collect();
    let args: Vec<String> = vec![src.to_string_lossy().into(), "--mode".into(), "mask".into()];
    assert_eq!(cmd_assemble(&args), 0);
    fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| !before.contains(p) && p.extension().is_some_and(|x| x == "jsonl"))
        .expect("the new twin")
}

fn stem(p: &Path) -> String {
    p.file_stem().unwrap().to_string_lossy().into_owned()
}

fn query(ctx: &RecallCtx, q: &str) -> String {
    recall_query(ctx, q, None, 12).unwrap_or_else(|e| format!("ERR {e}"))
}

/// The in-place switch of `s` as Claude Code writes it: recompact's in-place twin (stored in the
/// twin store), then a compact boundary and every row of the answer again under a new uuid.
/// Returns the in-place twin's id.
fn switch_in_place(r: &Path, s: &Path, original: &[Value]) -> String {
    let out = r.join(format!("inproc-{}.json", uuid_v4()));
    let rc = cmd_inproc_twin(&[
        s.to_string_lossy().into_owned(),
        "--out".into(),
        out.to_string_lossy().into_owned(),
        "--trigger".into(),
        "manual".into(),
        "--summarize-with".into(),
        "mask".into(),
        "--target".into(),
        "1000".into(),
    ]);
    assert_eq!(rc, 0);
    let answer: Value = serde_json::from_str(&fs::read_to_string(&out).unwrap()).unwrap();
    let msgs = answer["messages"].as_array().unwrap_or_else(|| panic!("no messages: {answer}")).clone();
    let b = u("b0", 0);
    let mut post = vec![json!({"type": "system", "subtype": "compact_boundary", "uuid": b, "parentUuid": null,
        "sessionId": sid(), "timestamp": "2026-11-10T11:00:00.000Z", "content": "Conversation compacted"})];
    let mut parent = b;
    for (i, m) in msgs.iter().enumerate() {
        let id = u("c0", i as u32 + 1);
        let role = m["role"].as_str().unwrap();
        if let Some(h) = m["handle"].as_str() {
            let mut c = original.iter().find(|r| r["uuid"] == h).unwrap().clone();
            c["uuid"] = json!(id);
            c["parentUuid"] = json!(parent);
            post.push(c);
            parent = id;
            continue;
        }
        let mut blocks: Vec<Value> = Vec::new();
        if !m["text"].as_str().unwrap_or("").is_empty() {
            blocks.push(json!({"type": "text", "text": m["text"]}));
        }
        for tu in m["toolUses"].as_array().cloned().unwrap_or_default() {
            blocks.push(json!({"type": "tool_use", "id": tu["tool_use_id"], "name": tu["tool"], "input": tu["input"]}));
        }
        for tr in m["toolResults"].as_array().cloned().unwrap_or_default() {
            blocks.push(json!({"type": "tool_result", "tool_use_id": tr["tool_use_id"], "content": tr["text"]}));
        }
        post.push(rec(role, &id, Some(&parent), json!(blocks)));
        parent = id;
    }
    // More work after the switch.
    post.extend(after(&parent, session("2b", "OTHERWORD")));
    append(s, &post);
    answer["twin"].as_str().unwrap().to_string()
}

// ------------------------------------------------------------------- 1. gzipped generations

/// P -> T1 -> T2 (mask twins). Claude Code deletes P and T1; the archive gzips them. Query from
/// T2 still finds the word only P holds verbatim.
#[test]
fn query_reaches_past_a_gzipped_generation() {
    let _g = serial();
    let r = root("-tmp-e1");
    let proj = r.join("projects").join("-tmp-e1");
    let p = proj.join(format!("{}.jsonl", sid()));
    write(&p, &session("0e", "ZEBRAFINCH"));
    let t1 = mask(&p);
    let last = lines(&t1).iter().rev().find_map(|r| r["uuid"].as_str().map(String::from)).unwrap();
    append(&t1, &after(&last, session("1a", "OTHERWORD")));
    let t2 = mask(&t1);
    let ctx = RecallCtx { dir: proj.clone(), session: Some(stem(&t2)) };
    assert!(query(&ctx, "ZEBRAFINCH").contains("secret is ZEBRAFINCH"), "found before the cleanup");
    archive_lineage_dir(&proj);
    fs::remove_file(&p).unwrap();
    fs::remove_file(&t1).unwrap();
    assert!(compress_orphans(std::time::Duration::from_secs(30)) >= 2);
    assert!(locate_archived(&stem(&t1)).is_some_and(|a| a.extension().is_some_and(|x| x == "gz")));
    let q = query(&ctx, "ZEBRAFINCH");
    assert!(q.contains("secret is ZEBRAFINCH"), "query no longer reaches P after the gzip:\n{q}");
    let files = lineage_files(&t2);
    assert_eq!(files.len(), 3, "T2, T1 and P: {files:?}");
}

/// Consolidation re-derives old summaries from their raw records; a gzipped raw source must not
/// make the epoch unresolvable.
#[test]
fn consolidation_reads_a_gzipped_raw_source() {
    let _g = serial();
    let r = root("-tmp-ep");
    let dir = r.join("projects").join("-tmp-ep");
    let sid = "twin-ep";
    let user = |uuid: &str, parent: Option<&str>, text: &str| {
        json!({"type": "user", "uuid": uuid, "parentUuid": parent, "sessionId": sid,
               "timestamp": "2026-07-17T00:00:00.000Z", "cwd": "/tmp/p", "userType": "external",
               "isSidechain": false, "message": {"role": "user", "content": text}})
    };
    let asst = |uuid: &str, parent: &str, text: &str, s: &str| {
        json!({"type": "assistant", "uuid": uuid, "parentUuid": parent, "sessionId": s,
               "timestamp": "2026-07-17T00:00:01.000Z", "userType": "external", "isSidechain": false,
               "message": {"id": format!("msg_{uuid}"), "role": "assistant", "model": "claude-opus-4-7",
                           "type": "message", "stop_reason": "end_turn",
                           "content": [{"type": "text", "text": text}]}})
    };
    let raw = dir.join("gen0.jsonl.gz");
    let raw_s = raw.to_string_lossy().into_owned();
    gzip(
        &raw,
        &[
            json!({"type": "user", "uuid": "ru1", "parentUuid": null, "sessionId": "gen0",
                   "timestamp": "2026-07-17T00:00:00.000Z", "cwd": "/tmp/p", "userType": "external",
                   "isSidechain": false, "message": {"role": "user", "content": "build the widget"}}),
            asst("ra1", "ru1", "RAW-MARKER-ONE: I designed the widget frame.", "gen0"),
            asst("ra2", "ra1", "RAW-MARKER-TWO: I welded the widget frame.", "gen0"),
            asst("ra2b", "ra2", "RAW-MARKER-TWO-B: I painted the frame.", "gen0"),
            asst("ra2c", "ra2b", "RAW-MARKER-TWO-C: I mounted the wheels.", "gen0"),
            asst("ra2d", "ra2c", "RAW-MARKER-TWO-D: I tested the brakes.", "gen0"),
            asst("ra3", "ra2d", "RAW-MARKER-THREE: I polished the widget.", "gen0"),
        ],
    );
    let fat = |tag: &str| format!("OLD-SUMMARY-{tag} about the widget. {}", "detail ".repeat(600));
    let synth = |uuid: &str, parent: &str, tag: &str, covered: &[&str]| {
        let mut s = asst(uuid, parent, &fat(tag), sid);
        s["timestamp"] = json!("2026-07-17T00:00:02.000Z");
        s["recompactSynthetic"] = json!(true);
        s["recompactProvenance"] = json!({"source": raw_s, "sourceSessionId": "gen0", "part": "1",
                                          "coveredUuids": covered});
        s
    };
    write(
        &dir.join(format!("{sid}.jsonl")),
        &[
            user("u1", None, "build the widget"),
            synth("syn1", "u1", "ALPHA", &["ra1", "ra2"]),
            synth("syn1b", "syn1", "BRAVO", &["ra2b"]),
            synth("syn1c", "syn1b", "CHARLIE", &["ra2c"]),
            synth("syn1d", "syn1c", "DELTA", &["ra2d"]),
            user("u2", Some("syn1d"), "polish the widget"),
            synth("syn2", "u2", "BETA", &["ra3"]),
            user("u3", Some("syn2"), "now write the report"),
            asst("a3", "u3", &format!("REPORT {}", "verbose ".repeat(6000)), sid),
            user("u4", Some("a3"), "thanks"),
            asst("a4", "u4", "done", sid),
            json!({"type": "last-prompt", "leafUuid": "a4", "sessionId": sid, "lastPrompt": "thanks"}),
        ],
    );
    let stub = dir.join("stub-claude.sh");
    fs::write(
        &stub,
        "#!/bin/sh\nkeys=$(sed -n 's/^### UNIT //p')\nprintf '{'\nfirst=1\nfor k in $keys; do\n  [ $first -eq 1 ] || printf ','\n  printf '\"%s\":\"Epoch recap for unit %s.\"' \"$k\" \"$k\"\n  first=0\ndone\nprintf '}\\n'\n",
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stub, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let rc = cmd_continue(&[
        dir.join(format!("{sid}.jsonl")).to_string_lossy().into_owned(),
        "--threshold".into(),
        "1500".into(),
        "--summarize-with".into(),
        "stub-model".into(),
        "--claude-bin".into(),
        stub.to_string_lossy().into_owned(),
    ]);
    assert_eq!(rc, 0);
    let latest = lineage_latest(&dir, sid);
    assert_ne!(latest, sid);
    let out = fs::read_to_string(dir.join(format!("{latest}.jsonl"))).unwrap();
    assert!(
        !out.contains("OLD-SUMMARY-ALPHA") && out.contains("Epoch recap"),
        "the full group of old summaries consolidates from the gzipped raw source"
    );
}

/// The working-state fold walks a chain's preambles; a gzipped middle generation must not cut
/// the chain short.
#[test]
fn state_fold_walks_through_a_gzipped_generation() {
    let _g = serial();
    let arch = home().join("archive").join("-tmp-st");
    fs::create_dir_all(&arch).unwrap();
    let (p, t1) = (uuid_v4(), uuid_v4());
    let gone = |id: &str| format!("/nonexistent/projects/-tmp-st/{id}.jsonl");
    let preamble = |src: &str, ts: &str| {
        json!({"type": "assistant", "uuid": uuid_v4(), "parentUuid": null, "sessionId": "x",
               "timestamp": ts, "recompactPreamble": true,
               "recompactSource": {"path": gone(src), "sessionId": src},
               "message": {"role": "assistant", "content": [{"type": "text", "text": "brief"}]}})
    };
    gzip(&arch.join(format!("{p}.jsonl.gz")), &session("0a", "WREN"));
    let mut t1_recs = vec![preamble(&p, "2026-11-10T10:00:00.000Z")];
    t1_recs.extend(session("1b", "WREN"));
    gzip(&arch.join(format!("{t1}.jsonl.gz")), &t1_recs);
    let mut t2 = vec![preamble(&t1, "2026-11-10T10:00:00.000Z")];
    t2.extend(session("2c", "WREN"));
    let built = state::build(&t2);
    assert_eq!(built.basis, "ancestry");
    assert_eq!(built.generations, 2, "T1 and P both fold");
}

// --------------------------------------------------------------- 2. history across a switch

/// In-place compaction of S, Claude Code's boundary and rebuilt rows, then a later ordinary twin
/// T of S. Query from T finds what the in-place compaction removed.
#[test]
fn ordinary_twin_after_an_in_place_switch_finds_the_originals_before_the_boundary() {
    let _g = serial();
    let r = root("-tmp-e2");
    let proj = r.join("projects").join("-tmp-e2");
    let s = proj.join(format!("{}.jsonl", sid()));
    let recs = session("0e", "KINGFISHER");
    write(&s, &recs);
    switch_in_place(&r, &s, &recs);
    let ctx_s = RecallCtx { dir: proj.clone(), session: Some(sid()) };
    assert!(query(&ctx_s, "KINGFISHER").contains("secret is KINGFISHER"), "found from S");
    let t = mask(&s);
    let ctx_t = RecallCtx { dir: proj.clone(), session: Some(stem(&t)) };
    let q = query(&ctx_t, "KINGFISHER");
    assert!(q.contains("secret is KINGFISHER"), "query from the next twin misses what the switch removed:\n{q}");
}

/// The control: a twin cut BEFORE the in-place switch does not take in turns S wrote after the
/// cut, even though they sit before the boundary.
#[test]
fn a_twin_cut_before_an_in_place_switch_does_not_claim_later_turns() {
    let _g = serial();
    let r = root("-tmp-e2c");
    let proj = r.join("projects").join("-tmp-e2c");
    let s = proj.join(format!("{}.jsonl", sid()));
    let mut recs = session("0e", "KINGFISHER");
    write(&s, &recs);
    let t = mask(&s);
    let later = after(&u("0e", 8), session("5f", "ALBATROSS"));
    append(&s, &later);
    recs.extend(later);
    switch_in_place(&r, &s, &recs);
    let ctx_t = RecallCtx { dir: proj.clone(), session: Some(stem(&t)) };
    assert!(query(&ctx_t, "KINGFISHER").contains("secret is KINGFISHER"), "T's own history");
    let q = query(&ctx_t, "ALBATROSS");
    assert!(!q.contains("the secret is ALBATROSS"), "a turn after T's cut is not T's history:\n{q}");
}

// ------------------------------------------------------------- 3. in-place twin after a move

/// A twin-only id (the in-place twin's preamble) resolves after the session moves to another
/// project folder.
#[test]
fn in_place_twin_ids_resolve_after_the_session_moves() {
    let _g = serial();
    let r = root("-tmp-e5");
    let proj = r.join("projects").join("-tmp-e5");
    let s = proj.join(format!("{}.jsonl", sid()));
    let recs = session("0e", "HERON");
    write(&s, &recs);
    let twin = switch_in_place(&r, &s, &recs);
    let stored = twin_store(&proj).join(format!("{twin}.jsonl"));
    let only: Vec<String> = lines(&stored)
        .iter()
        .filter_map(|r| r["uuid"].as_str().map(String::from))
        .filter(|u| !recs.iter().any(|o| o["uuid"] == *u))
        .collect();
    let sel = only.first().cloned().expect("a twin-only record");
    assert!(recall_select(&proj, &sel, None).is_ok(), "resolves from the original folder");
    let other = r.join("projects").join("-tmp-e5-wt");
    fs::create_dir_all(&other).unwrap();
    fs::rename(&s, other.join(format!("{}.jsonl", sid()))).unwrap();
    let there = recall_select(&other, &sel, Some(sid().as_str())).map(|r| r.records.len());
    assert!(there.is_ok(), "twin-only id unresolvable after the move: {there:?}");
    let there = recall_select(&other, &sel, None).map(|r| r.records.len());
    assert!(there.is_ok(), "and without naming the session: {there:?}");
}

// ---------------------------------------------------------------- 4. the most complete copy

/// One session archived under three project folders (copied between worktrees): the longest copy
/// wins, whatever order the folders list in.
#[test]
fn locate_archived_picks_the_most_complete_copy() {
    let _g = serial();
    let id = uuid_v4();
    for (d, n) in [("-c3-a", 3), ("-c3-z", 1), ("-c3-m", 2)] {
        let dir = home().join("archive").join(d);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{id}.jsonl")), "x\n".repeat(n)).unwrap();
    }
    let got = locate_archived(&id).unwrap();
    assert_eq!(got.parent().unwrap().file_name().unwrap(), "-c3-a", "{}", got.display());
    // A gzipped copy is weighed by what it holds, not by its compressed size.
    let gz_dir = home().join("archive").join("-c3-g");
    fs::create_dir_all(&gz_dir).unwrap();
    let big: Vec<Value> = (0..40).map(|i| json!({"n": i})).collect();
    gzip(&gz_dir.join(format!("{id}.jsonl.gz")), &big);
    let got = locate_archived(&id).unwrap();
    assert_eq!(got.parent().unwrap().file_name().unwrap(), "-c3-g", "{}", got.display());
}

/// A record written in only one copy is found there, even when that copy is not the longest.
#[test]
fn a_source_resolves_to_the_copy_that_holds_its_records() {
    let _g = serial();
    let id = uuid_v4();
    let q = uuid_v4();
    for (d, body) in [
        ("-c4-a", format!("{}\n{}\n{}\n", json!({"uuid": uuid_v4()}), json!({"uuid": uuid_v4()}), json!({"uuid": uuid_v4()}))),
        ("-c4-z", format!("{}\n", json!({"uuid": uuid_v4()}))),
        ("-c4-m", format!("{}\n{}\n", json!({"uuid": uuid_v4()}), json!({"uuid": q}))),
    ] {
        let dir = home().join("archive").join(d);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{id}.jsonl")), body).unwrap();
    }
    let prov = json!({"source": format!("/nonexistent/projects/-c4/{id}.jsonl"), "sourceSessionId": id, "coveredUuids": [q]});
    let got = resolve_source(&prov).unwrap();
    assert_eq!(got.parent().unwrap().file_name().unwrap(), "-c4-m", "{}", got.display());
}

// --------------------------------------------------------- 5. the archive of a live original

/// The archive is a separate inode (a copy, or Claude Code replaced the file): it is not gzipped
/// while the original lives on, and the original's growth is archived.
#[test]
fn an_archive_is_not_gzipped_while_its_original_exists() {
    let _g = serial();
    let r = root("-tmp-e4");
    let proj = r.join("projects").join("-tmp-e4");
    let p = proj.join(format!("{}.jsonl", sid()));
    write(&p, &session("0e", "OSPREY"));
    mask(&p);
    archive_lineage_dir(&proj);
    // The original is replaced by a new inode with more lines (write-new-then-rename).
    let mut recs = session("0e", "OSPREY");
    recs.extend(after(&u("0e", 8), session("4d", "PELICAN")));
    let tmp = proj.join(".tmp");
    write(&tmp, &recs);
    fs::rename(&tmp, &p).unwrap();
    compress_orphans(std::time::Duration::from_secs(30));
    let arch = home().join("archive").join("-tmp-e4");
    assert!(!arch.join(format!("{}.jsonl.gz", sid())).exists(), "gzipped while the original exists");
    archive_lineage_dir(&proj);
    let text = read_text(&locate_archived(&sid()).unwrap()).unwrap();
    assert!(text.contains("PELICAN"), "the growth after the gzip is never archived");
}

/// An archive gzipped once its original was gone is replaced when a longer original appears.
#[test]
fn a_gzipped_archive_is_refreshed_from_a_longer_original() {
    let _g = serial();
    let r = root("-tmp-e4b");
    let proj = r.join("projects").join("-tmp-e4b");
    let id = uuid_v4();
    let p = proj.join(format!("{id}.jsonl"));
    write(&p, &session("0e", "OSPREY"));
    assert_eq!(archive_session(&p), 1);
    fs::remove_file(&p).unwrap();
    compress_orphans(std::time::Duration::from_secs(30));
    let arch = home().join("archive").join("-tmp-e4b");
    assert!(arch.join(format!("{id}.jsonl.gz")).exists(), "gzipped once the original is gone");
    let mut recs = session("0e", "OSPREY");
    recs.extend(after(&u("0e", 8), session("4d", "PELICAN")));
    write(&p, &recs);
    assert_eq!(archive_session(&p), 1, "the longer original is archived again");
    let got = locate_archived(&id).unwrap();
    assert!(read_text(&got).unwrap().contains("PELICAN"));
    assert!(!arch.join(format!("{id}.jsonl.gz")).exists(), "the stale gzip is gone");
    // A shorter original does not replace it.
    write(&p, &session("0e", "OSPREY"));
    assert_eq!(archive_session(&p), 0);
}

// ----------------------------------------------------------------------------------- 6. low

/// When the carried error lines use up the budget, the changed files that no longer fit are
/// counted in the "left out" note.
#[test]
fn consolidation_notes_changed_files_it_leaves_out() {
    let mut text = String::from("Summary.\n");
    for i in 0..40 {
        let head = format!("⟨carried⟩ error from Bash: E{i:02} ");
        let pad = 99 - head.chars().count();
        text.push_str(&format!("{head}{}\n", "x".repeat(pad)));
    }
    text.push_str("⟨carried⟩ files changed: `src/a.rs`, `src/b.rs`\n");
    let records = vec![json!({"type": "assistant", "uuid": "s1", "recompactSynthetic": true,
                              "message": {"role": "assistant", "content": [{"type": "text", "text": text}]}})];
    let out = epoch_carried(&records, &[0], "");
    assert!(out.contains("error from Bash: E39"), "every error line fits");
    assert!(!out.contains("src/a.rs"));
    let tail: String = out.chars().rev().take(300).collect::<Vec<_>>().into_iter().rev().collect();
    assert!(out.contains("left out here"), "the dropped files are not reported:\n{tail}");
}

/// The archive compresses `x.jsonl` to `x.jsonl.gz` between a lookup and the read: the read
/// follows it instead of failing (and `load_jsonl` exiting the process).
#[test]
fn a_read_follows_a_file_compressed_under_it() {
    let _g = serial();
    let dir = home().join("race");
    fs::create_dir_all(&dir).unwrap();
    let plain = dir.join(format!("{}.jsonl", uuid_v4()));
    let gz = PathBuf::from(format!("{}.gz", plain.display()));
    gzip(&gz, &[json!({"uuid": "a", "word": "CORMORANT"})]);
    assert!(read_text(&plain).unwrap().contains("CORMORANT"));
    assert_eq!(load_jsonl(&plain).len(), 1);
    // And the other way: the gzip was replaced by a refreshed plain copy.
    let plain2 = dir.join(format!("{}.jsonl", uuid_v4()));
    write(&plain2, &[json!({"uuid": "b", "word": "GANNET"})]);
    let gz2 = PathBuf::from(format!("{}.gz", plain2.display()));
    assert!(read_text(&gz2).unwrap().contains("GANNET"));
}
