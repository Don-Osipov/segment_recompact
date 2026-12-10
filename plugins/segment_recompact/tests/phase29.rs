//! Originals outlive Claude Code's transcript cleanup. A twin's summaries point at the original
//! they replaced; Claude Code deletes transcripts after 30 days, and then recall found nothing (36
//! of 135 twins on 2026-11-09). Each compaction now keeps its original, and its subagent
//! transcripts, in recompact's own folder, and recall reads them from there.

use std::fs;
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use recompact::*;
use serde_json::{json, Value};

const S: &str = "0e000000-0000-4000-8000-000000000001";

fn rec(kind: &str, uuid: &str, parent: Option<&str>, content: Value) -> Value {
    let mut r = json!({
        "type": kind, "uuid": uuid, "parentUuid": parent, "sessionId": S,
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

fn u(n: u32) -> String {
    format!("0f000000-0000-4000-8000-{n:012}")
}

fn session() -> Vec<Value> {
    let out = format!("RESULT-HEAD {} the failing row is 48213 RESULT-TAIL", "row ok\n".repeat(400));
    vec![
        rec("user", &u(1), None, json!("find the bad export row")),
        rec("assistant", &u(2), Some(&u(1)), json!([{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "./export --check"}}])),
        rec("user", &u(3), Some(&u(2)), json!([{"type": "tool_result", "tool_use_id": "b1", "content": out}])),
        rec("assistant", &u(4), Some(&u(3)), json!([{"type": "text", "text": "Found the bad row."}])),
        rec("user", &u(5), Some(&u(4)), json!("fix it")),
        rec("assistant", &u(6), Some(&u(5)), json!([{"type": "text", "text": "Fixed."}])),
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

#[test]
fn a_deleted_original_is_still_recalled_from_the_archive() {
    let root = std::env::temp_dir().join(format!("recompact-phase29-{}", uuid_v4()));
    let home = root.join("home");
    std::env::set_var("RECOMPACT_HOME", &home);
    let proj = root.join("projects").join("-tmp-p");
    fs::create_dir_all(proj.join(S).join("subagents")).unwrap();
    let orig = proj.join(format!("{S}.jsonl"));
    write(&orig, &session());
    fs::write(proj.join(S).join("subagents").join("agent-a1.jsonl"), "{\"type\":\"user\"}\n").unwrap();

    let sums = root.join("sums.json");
    fs::write(&sums, json!({"0": "I ran the export check and found the bad row.", "1": "Fixed it."}).to_string()).unwrap();
    let out = proj.join("0e000000-0000-4000-8000-000000000002.jsonl");
    let args: Vec<String> = vec![
        orig.to_string_lossy().into(),
        sums.to_string_lossy().into(),
        "--out".into(),
        out.to_string_lossy().into(),
    ];
    assert_eq!(cmd_assemble(&args), 0);

    // The original and its subagent transcript are kept, as hard links (no extra disk).
    let kept: PathBuf = home.join("archive").join("-tmp-p").join(format!("{S}.jsonl"));
    assert!(kept.is_file(), "the original is archived");
    assert_eq!(fs::metadata(&kept).unwrap().ino(), fs::metadata(&orig).unwrap().ino(), "a hard link");
    assert!(home.join("archive/-tmp-p").join(S).join("subagents/agent-a1.jsonl").is_file());
    // Archiving again changes nothing.
    assert_eq!(archive_lineage_dir(&proj), 0);

    // Claude Code's cleanup deletes the original. The twin's summary still recalls it verbatim.
    fs::remove_file(&orig).unwrap();
    fs::remove_dir_all(proj.join(S)).unwrap();
    let twin: Vec<Value> = fs::read_to_string(&out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let got = rehydrate_select(&twin, "0").expect("the summary still resolves");
    let text = got.iter().map(|r| r.to_string()).collect::<String>();
    assert!(text.contains("the failing row is 48213"), "the exact figure comes back");

    // The archive is now the only copy: it is gzipped, and recall reads it the same.
    // The subagent file is still linked from the twin's own folder, so only the original is.
    assert_eq!(compress_orphans(std::time::Duration::from_secs(30)), 1, "the original alone");
    assert!(!kept.exists());
    assert!(home.join("archive/-tmp-p").join(format!("{S}.jsonl.gz")).is_file());
    let got = rehydrate_select(&twin, "0").expect("the summary resolves from the gzipped original");
    assert!(got.iter().map(|r| r.to_string()).collect::<String>().contains("the failing row is 48213"));
    // A later pass does not archive or compress it again.
    assert_eq!(compress_orphans(std::time::Duration::from_secs(30)), 0);
    let _ = fs::remove_dir_all(&root);
}
