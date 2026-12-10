//! A twin's history is append-only. Real chains rewrote 23% of their summaries each generation,
//! and 248 of 248 rewrites lost their carried error lines (visible error lines fell from 93% to
//! 27% in one generation). Records a summary re-emits (messages typed mid-turn, tool lookups) were
//! summarized again each cycle: 1,662 duplicate summaries in 76 twins, 54 copies of one.
//! Now a lone summary is never rewritten, a consolidation merges a full group of one tier and
//! keeps the carried lines of what it merges, re-emitted records are never summarized again, and
//! exact copies collapse.

use recompact::*;
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;

fn tmp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("recompact-phase30-{}", uuid_v4()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn user(uuid: &str, parent: Option<&str>, text: &str, session: &str) -> Value {
    json!({
        "type": "user", "uuid": uuid, "parentUuid": parent, "sessionId": session,
        "timestamp": "2026-12-10T00:00:00.000Z", "cwd": "/tmp/p", "version": "2.1.341",
        "userType": "external", "isSidechain": false,
        "message": {"role": "user", "content": text}
    })
}

fn assistant(uuid: &str, parent: &str, content: Value, session: &str) -> Value {
    json!({
        "type": "assistant", "uuid": uuid, "parentUuid": parent, "sessionId": session,
        "timestamp": "2026-12-10T00:00:01.000Z", "userType": "external", "isSidechain": false,
        "message": {
            "id": format!("msg_{uuid}"), "role": "assistant", "model": "claude-opus-5-5",
            "type": "message", "stop_reason": "end_turn", "content": content
        }
    })
}

fn text(uuid: &str, parent: &str, t: &str, session: &str) -> Value {
    assistant(uuid, parent, json!([{"type": "text", "text": t}]), session)
}

fn result(uuid: &str, parent: &str, id: &str, out: &str, is_error: bool, session: &str) -> Value {
    json!({
        "type": "user", "uuid": uuid, "parentUuid": parent, "sessionId": session,
        "timestamp": "2026-12-10T00:00:02.000Z", "userType": "external", "isSidechain": false,
        "sourceToolAssistantUUID": parent,
        "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": id, "content": out, "is_error": is_error}
        ]}
    })
}

fn queued(uuid: &str, parent: &str, prompt: &str, session: &str) -> Value {
    json!({
        "type": "attachment", "uuid": uuid, "parentUuid": parent, "sessionId": session,
        "timestamp": "2026-12-10T00:00:03.000Z", "userType": "external", "isSidechain": false,
        "attachment": {"type": "queued_command", "commandMode": "prompt", "prompt": prompt}
    })
}

fn synthetic(uuid: &str, parent: &str, body: &str, raw: &str, covered: &[&str], session: &str) -> Value {
    json!({
        "type": "assistant", "uuid": uuid, "parentUuid": parent, "sessionId": session,
        "timestamp": "2026-12-10T00:00:04.000Z", "userType": "external", "isSidechain": false,
        "recompactSynthetic": true,
        "recompactProvenance": {
            "source": raw, "sourceSessionId": "gen0", "part": "1",
            "coveredUuids": covered.iter().map(|s| json!(s)).collect::<Vec<_>>()
        },
        "message": {
            "id": format!("msg_{uuid}"), "role": "assistant", "model": "claude-opus-5-5",
            "type": "message", "stop_reason": "end_turn",
            "content": [{"type": "text", "text": format!("{body}\n[recompact summary 1 · recall {}]", &uuid[..uuid.len().min(8)])}]
        }
    })
}

fn last_prompt(leaf: &str, t: &str, session: &str) -> Value {
    json!({"type": "last-prompt", "leafUuid": leaf, "sessionId": session, "lastPrompt": t})
}

fn write_jsonl(path: &PathBuf, records: &[Value]) {
    let body: String = records.iter().map(|r| serde_json::to_string(r).unwrap() + "\n").collect();
    fs::write(path, body).unwrap();
}

fn read_jsonl(path: &PathBuf) -> Vec<Value> {
    fs::read_to_string(path)
        .unwrap()
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn stub(dir: &PathBuf) -> String {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join("stub-claude.sh");
    fs::write(
        &p,
        r#"#!/bin/sh
D="$(dirname "$0")"
tmp="$D/prompt-$$.txt"
cat > "$tmp"
cat "$tmp" >> "$D/prompts.log"
keys=$(sed -n 's/^### UNIT //p' "$tmp")
printf '{'
first=1
for k in $keys; do
  [ $first -eq 1 ] || printf ','
  printf '"%s":"Recap for unit %s."' "$k" "$k"
  first=0
done
printf '}\n'
"#,
    )
    .unwrap();
    fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
    p.to_string_lossy().into_owned()
}

fn cont(dir: &PathBuf, session: &str, extra: &[&str]) -> String {
    let mut args = vec![
        dir.join(format!("{session}.jsonl")).to_string_lossy().into_owned(),
        "--threshold".into(),
        "1500".into(),
        "--summarize-with".into(),
        "stub-model".into(),
        "--claude-bin".into(),
        stub(dir),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    assert_eq!(cmd_continue(&args), 0);
    let latest = lineage_latest(dir, session);
    assert_ne!(latest, session, "continue compacted");
    latest
}

fn synthetic_texts(records: &[Value]) -> Vec<String> {
    records
        .iter()
        .filter(|r| r.get("recompactSynthetic").and_then(|v| v.as_bool()) == Some(true))
        .filter_map(|r| r.pointer("/message/content/0/text").and_then(|v| v.as_str()).map(String::from))
        .collect()
}

fn gen0(dir: &PathBuf) -> String {
    let s = "gen0";
    let mut recs = vec![user("r0", None, "start", s)];
    let mut prev = "r0".to_string();
    for n in 1..=6 {
        let id = format!("ra{n}");
        recs.push(text(&id, &prev, &format!("RAW-MARKER-{n}: step {n} of the widget."), s));
        prev = id;
    }
    let p = dir.join("gen0.jsonl");
    write_jsonl(&p, &recs);
    p.to_string_lossy().into_owned()
}

fn fat(tag: &str) -> String {
    format!("OLD-SUMMARY-{tag} about the widget. {}", "detail ".repeat(600))
}

#[test]
fn a_consolidation_keeps_the_carried_lines_of_what_it_merges() {
    let dir = tmp_dir();
    let raw = gen0(&dir);
    let s = "twin-a";
    let mut recs = vec![user("u1", None, "build the widget", s)];
    let mut prev = "u1".to_string();
    for (n, tag) in ["ALPHA", "BRAVO", "CHARLIE", "DELTA"].iter().enumerate() {
        let id = format!("syn{n}");
        let body = format!(
            "{}\n⟨carried⟩ error from Bash: ERROR-LINE-{tag} exit 1 at 05:09:55Z\n⟨carried⟩ used later: `ident-{tag}`\n⟨carried⟩ files changed: `src/{tag}.rs`",
            fat(tag)
        );
        let raw_id = format!("ra{}", n + 1);
        recs.push(synthetic(&id, &prev, &body, &raw, &[raw_id.as_str()], s));
        prev = id;
    }
    recs.push(user("u3", Some(&prev), "now write the report", s));
    recs.push(text("a3", "u3", &format!("REPORT {}", "verbose ".repeat(6000)), s));
    recs.push(user("u4", Some("a3"), "thanks", s));
    recs.push(text("a4", "u4", "done", s));
    recs.push(last_prompt("a4", "thanks", s));
    write_jsonl(&dir.join(format!("{s}.jsonl")), &recs);

    let latest = cont(&dir, s, &[]);
    let out = read_jsonl(&dir.join(format!("{latest}.jsonl")));
    let texts = synthetic_texts(&out);
    let epoch: Vec<&Value> = out.iter().filter(|r| r.get("recompactEpoch").is_some()).collect();
    assert_eq!(epoch.len(), 1, "one consolidation of the four");
    assert_eq!(epoch[0]["recompactEpoch"]["weight"], json!(4));
    let t = epoch[0].pointer("/message/content/0/text").and_then(|v| v.as_str()).unwrap();
    for tag in ["ALPHA", "BRAVO", "CHARLIE", "DELTA"] {
        assert!(t.contains(&format!("⟨carried⟩ error from Bash: ERROR-LINE-{tag} exit 1 at 05:09:55Z")), "error line {tag} kept:\n{t}");
        assert!(t.contains(&format!("`ident-{tag}`")), "used-later {tag} kept");
        assert!(t.contains(&format!("`src/{tag}.rs`")), "file {tag} kept");
    }
    assert!(!texts.iter().any(|x| x.contains("OLD-SUMMARY-ALPHA")), "merged summaries are gone");
    let prompts = fs::read_to_string(dir.join("prompts.log")).unwrap();
    assert!(prompts.contains("RAW-MARKER-1") && !prompts.contains("OLD-SUMMARY"), "re-derived from raw");
}

#[test]
fn a_lone_summary_keeps_its_carried_error_and_its_bytes() {
    let dir = tmp_dir();
    let raw = gen0(&dir);
    let s = "twin-b";
    let body = format!("{}\n⟨carried⟩ error from Bash: ERROR-LINE-LONE exit 1", fat("LONE"));
    let recs = vec![
        user("u1", None, "build the widget", s),
        synthetic("syn1", "u1", &body, &raw, &["ra1"], s),
        user("u3", Some("syn1"), "now write the report", s),
        text("a3", "u3", &format!("REPORT {}", "verbose ".repeat(6000)), s),
        user("u4", Some("a3"), "thanks", s),
        text("a4", "u4", "done", s),
        last_prompt("a4", "thanks", s),
    ];
    let before = recs[1].pointer("/message/content/0/text").unwrap().as_str().unwrap().to_string();
    write_jsonl(&dir.join(format!("{s}.jsonl")), &recs);
    let latest = cont(&dir, s, &[]);
    let out = read_jsonl(&dir.join(format!("{latest}.jsonl")));
    assert!(synthetic_texts(&out).contains(&before), "the lone summary is emitted byte-identical");
}

/// A turn that ran tools and got a message typed mid-turn, compacted twice: the message must stay
/// once, verbatim, and no summary may be made of it alone.
#[test]
fn a_message_typed_mid_turn_is_never_summarized_again() {
    let dir = tmp_dir();
    let s = "sess-c";
    let big = "output line\n".repeat(900);
    let recs = vec![
        user("u1", None, "check the export", s),
        assistant("a1", "u1", json!([{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "./export"}}]), s),
        result("r1", "a1", "t1", &big, false, s),
        queued("q1", "r1", "also check the totals please", s),
        text("a2", "q1", &format!("Checked. {}", "notes ".repeat(800)), s),
        user("u2", Some("a2"), "next part", s),
        text("a3", "u2", &format!("Working. {}", "notes ".repeat(800)), s),
        user("u3", Some("a3"), "thanks", s),
        text("a4", "u3", "done", s),
        last_prompt("a4", "thanks", s),
    ];
    write_jsonl(&dir.join(format!("{s}.jsonl")), &recs);
    let g1 = cont(&dir, s, &["--force"]);
    // Grow the twin with a new fat turn, then compact again.
    let mut grown = read_jsonl(&dir.join(format!("{g1}.jsonl")));
    grown.retain(|r| r.get("type").and_then(|v| v.as_str()) != Some("last-prompt"));
    let leaf = grown.iter().rev().find_map(|r| r.get("uuid").and_then(|v| v.as_str())).unwrap().to_string();
    grown.push(user("u5", Some(&leaf), "write the report", &g1));
    grown.push(text("a5", "u5", &format!("REPORT {}", "verbose ".repeat(6000)), &g1));
    grown.push(user("u6", Some("a5"), "ok", &g1));
    grown.push(text("a6", "u6", "done", &g1));
    grown.push(last_prompt("a6", "ok", &g1));
    write_jsonl(&dir.join(format!("{g1}.jsonl")), &grown);
    let g2 = cont(&dir, &g1, &["--force"]);
    for g in [&g1, &g2] {
        let out = read_jsonl(&dir.join(format!("{g}.jsonl")));
        let copies = out
            .iter()
            .filter(|r| r.pointer("/attachment/prompt").and_then(|v| v.as_str()) == Some("also check the totals please"))
            .count();
        assert_eq!(copies, 1, "the typed message stays exactly once in {g}");
        let alone = out.iter().filter(|r| {
            r.pointer("/recompactProvenance/coveredUuids")
                .and_then(|v| v.as_array())
                .is_some_and(|a| a.len() == 1 && a[0] == "q1")
        });
        assert_eq!(alone.count(), 0, "no summary of the typed message alone in {g}");
    }
}

#[test]
fn exact_copies_of_a_summary_collapse_to_one() {
    let dir = tmp_dir();
    let raw = gen0(&dir);
    let s = "twin-d";
    let body = "Session continuation marker with no new work reported.";
    let recs = vec![
        user("u1", None, "keep going", s),
        synthetic("syn1", "u1", body, &raw, &["ra1"], s),
        synthetic("syn2", "syn1", body, &raw, &["ra1"], s),
        synthetic("syn3", "syn2", body, &raw, &["ra1"], s),
        synthetic("synq", "syn3", "SUMMARY-OF-THE-TYPED-MESSAGE", &raw, &["q1"], s),
        queued("q1", "synq", "yes to 1", s),
        user("u3", Some("q1"), "now write the report", s),
        text("a3", "u3", &format!("REPORT {}", "verbose ".repeat(6000)), s),
        user("u4", Some("a3"), "thanks", s),
        text("a4", "u4", "done", s),
        last_prompt("a4", "thanks", s),
    ];
    write_jsonl(&dir.join(format!("{s}.jsonl")), &recs);
    let latest = cont(&dir, s, &[]);
    let out = read_jsonl(&dir.join(format!("{latest}.jsonl")));
    let n = synthetic_texts(&out).iter().filter(|t| t.starts_with(body)).count();
    assert_eq!(n, 1, "three copies collapse to one");
    assert!(
        !synthetic_texts(&out).iter().any(|t| t.contains("SUMMARY-OF-THE-TYPED-MESSAGE")),
        "a summary of a record still shown verbatim is dropped"
    );
    assert_eq!(
        out.iter().filter(|r| r.pointer("/attachment/prompt").and_then(|v| v.as_str()) == Some("yes to 1")).count(),
        1
    );
}

/// A task's end notice kept beneath a summary is carried with it next cycle, never summarized alone.
#[test]
fn a_kept_end_notice_is_never_summarized_alone() {
    let s = "t";
    let notice = |uuid: &str, parent: &str| -> Value {
        json!({
            "type": "user", "uuid": uuid, "parentUuid": parent, "sessionId": s,
            "timestamp": "2026-12-10T00:00:05.000Z", "userType": "external", "isSidechain": false,
            "message": {"role": "user", "content": "<task-notification>\n<task-id>b123</task-id>\n<status>completed</status>\n<summary>done</summary>\n</task-notification>"}
        })
    };
    let recs = vec![
        user("u1", None, "go", s),
        synthetic("s1", "u1", "unit one", "/x", &["a"], s),
        notice("n1", "s1"),
        synthetic("s2", "n1", "unit two", "/x", &["b"], s),
    ];
    let (_, segs) = segment(&recs);
    let parts = split_parts(&recs, &segs[0], 20_000);
    assert_eq!(parts, vec![vec![1, 2, 3]], "the notice stays with the summaries around it");
    assert!(carried_only(&recs, &[2]), "a part of only an end notice is never summarized");
}

/// Summaries group by tier: four of tier 0 make one of tier 1, which then stays put while the
/// next tier-0 group fills.
#[test]
fn summaries_group_by_consolidation_tier() {
    let s = "t";
    let mut recs = vec![user("u1", None, "go", s)];
    let mut heavy = synthetic("e1", "u1", "epoch", "/x", &["a"], s);
    heavy["recompactEpoch"] = json!({"weight": 4, "merged": 4});
    recs.push(heavy);
    for n in 0..3 {
        recs.push(synthetic(&format!("s{n}"), "e1", &format!("unit {n}"), "/x", &["b"], s));
    }
    recs.push(queued("q1", "s2", "typed", s));
    let (_, segs) = segment(&recs);
    let parts = split_parts(&recs, &segs[0], 20_000);
    assert_eq!(parts, vec![vec![1], vec![2, 3, 4, 5]], "tier 1 alone; tier 0 with its carried record");
    assert_eq!(synth_tier(1), 0);
    assert_eq!(synth_tier(3), 0);
    assert_eq!(synth_tier(4), 1);
    assert_eq!(synth_tier(16), 2);
    assert!(epoch_members(&recs, &parts[1]).is_some_and(|m| m.len() == 3));
}
