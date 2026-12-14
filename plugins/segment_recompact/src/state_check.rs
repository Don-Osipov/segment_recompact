//! `recompact state --points`: score the working-state block against the full prefix at each
//! frozen eval point, with the old brief beside it. Free and exact: no model call. The truth
//! detectors here are written apart from state.rs's own (simpler, stricter regex-free tests), and
//! live work is checked against the future: a task the transcript later hears from was live.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::brief::{constraint_lane, last_check, state_brief};
use crate::state::{self, human_text};
use crate::{content, rec_type, rec_uuid, select_active, load_jsonl, user_text};

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn head(s: &str, n: usize) -> String {
    norm(s).chars().take(n).collect()
}

/// Strong normative markers at word edges: the truth set for "rules the human typed".
fn strong_rule(s: &str) -> bool {
    let raw = s.trim_start();
    // Pasted lists, quotes and logs are not typed rules.
    if raw.starts_with(['-', '*', '#', '>', '|']) || raw.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    let l = format!(" {} ", norm(s));
    if l.trim_end().ends_with('?') || l.split_whitespace().count() < 5 {
        return false;
    }
    let t = l.trim_start();
    let opens = |w: &str| t.starts_with(w) || t.starts_with(&format!("like {w}")) || t.starts_with(&format!("so {w}"));
    if ["i don't know", "i dont know", "i don't understand", "i dont understand", "dont we", "don't we", "what", "how ", "why ", "is ", "are ", "can ", "could ", "do we", "did "]
        .iter()
        .any(|w| opens(w))
    {
        return false;
    }
    [" never ", " don't ", " dont ", " do not ", " always ", " must ", " from now on ", " no need to ", " without asking ", " only "]
        .iter()
        .any(|m| l.contains(m))
}

fn split_sentences(text: &str) -> Vec<String> {
    crate::brief::sentences(text).into_iter().map(|(s, e)| if e == '?' { format!("{s}?") } else { s }).collect()
}

/// A displayed rule line that is not a rule: a question, an interrogative opening, a fragment, or
/// a bare reply shown without what it answered.
fn wrong_rule_line(q: &str, has_context: bool) -> bool {
    let l = norm(q);
    let stripped = l.trim_start_matches(|c: char| !c.is_alphanumeric());
    let words = stripped.split_whitespace().count();
    let interrogative = ["what", "whats", "how ", "why ", "where ", "which ", "can you", "could you", "do you", "is it", "are we", "should we", "so given"]
        .iter()
        .any(|w| stripped.starts_with(w));
    let bare_reply = ["yes", "yeah", "ok", "okay", "sure", "no ", "yep"].iter().any(|w| stripped.starts_with(w)) && words <= 8 && !has_context;
    l.ends_with('?') || interrogative || words < 4 || bare_reply
}

/// Quoted texts of lines "- …: \"…\"" in a section of text.
fn quoted_lines(section: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    for line in section.lines() {
        let l = line.trim_start();
        if !l.starts_with("- ") {
            continue;
        }
        let Some(i) = l.find('"') else { continue };
        let rest = &l[i + 1..];
        let end = rest.find("\" (given").or_else(|| rest.find("\" — in reply")).or_else(|| rest.rfind('"')).unwrap_or(rest.len());
        out.push((rest[..end].to_string(), l.contains("in reply to")));
    }
    out
}

fn section<'a>(block: &'a str, title: &str) -> &'a str {
    let Some(i) = block.find(title) else { return "" };
    let rest = &block[i..];
    let end = rest[title.len()..].find("\n\n").map_or(rest.len(), |j| j + title.len());
    &rest[..end]
}

fn tool_uses(r: &Value) -> Vec<(String, String, Value)> {
    content(r)
        .and_then(|c| c.as_array())
        .map(|a| {
            a.iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_use"))
                .map(|b| {
                    (
                        b.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                        b.get("input").cloned().unwrap_or(Value::Null),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

fn notice_ids(text: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for blk in text.split("<task-notification>").skip(1) {
        let id = blk.split("<task-id>").nth(1).and_then(|x| x.split("</task-id>").next()).unwrap_or("").trim().to_string();
        let st = blk.split("<status>").nth(1).and_then(|x| x.split("</status>").next()).unwrap_or("event").trim().to_string();
        if !id.is_empty() {
            out.push((id, st));
        }
    }
    out
}

fn record_notices(r: &Value) -> Vec<(String, String)> {
    if rec_type(r) == "attachment" {
        let p = r.pointer("/attachment/prompt").and_then(|v| v.as_str()).unwrap_or("");
        return notice_ids(p);
    }
    if rec_type(r) == "user" {
        return notice_ids(&user_text(r));
    }
    Vec::new()
}

/// Background work launched in `prefix` and not ended there (by notice, stop, delete, fire or
/// expiry): (id, kind).
fn live_truth(prefix: &[Value]) -> (Vec<(String, String)>, HashSet<String>) {
    let mut pending: HashMap<String, (String, Value)> = HashMap::new();
    let mut launched: Vec<(String, String, i64)> = Vec::new();
    let mut ended: HashSet<String> = HashSet::new();
    let mut expires: HashMap<String, i64> = HashMap::new();
    let mut oneshot: HashSet<String> = HashSet::new();
    let mut last_ts = 0;
    for r in prefix {
        if let Some(t) = r.get("timestamp").and_then(|v| v.as_str()).and_then(crate::brief::parse_ts) {
            last_ts = t;
        }
        if rec_type(r) == "assistant" {
            for (id, name, input) in tool_uses(r) {
                pending.insert(id, (name, input));
            }
        }
        if rec_type(r) == "system" && r.get("subtype").and_then(|v| v.as_str()) == Some("scheduled_task_fire") {
            if let Some(id) = r.get("taskId").and_then(|v| v.as_str()) {
                if oneshot.contains(id) {
                    ended.insert(id.to_string());
                }
            }
        }
        for (id, st) in record_notices(r) {
            if st != "event" {
                ended.insert(id);
            }
        }
        let tur = r.get("toolUseResult").cloned().unwrap_or(Value::Null);
        for (tid, text, err) in crate::brief::tool_result_texts(r) {
            let Some((name, input)) = pending.remove(&tid) else { continue };
            if err {
                continue;
            }
            let get = |k: &str| tur.get(k).and_then(|v| v.as_str()).map(str::to_string);
            match name.as_str() {
                "Bash" => {
                    if let Some(id) = get("backgroundTaskId") {
                        launched.push((id, "shell".into(), last_ts));
                    }
                }
                "Monitor" => {
                    if let Some(id) = get("taskId") {
                        let ms = tur.get("timeoutMs").and_then(|v| v.as_i64()).unwrap_or(1_800_000);
                        if tur.get("persistent").and_then(|v| v.as_bool()) != Some(true) {
                            expires.insert(id.clone(), last_ts + ms / 1000);
                        }
                        launched.push((id, "monitor".into(), last_ts));
                    }
                }
                "Agent" | "Task" => {
                    if tur.get("isAsync").and_then(|v| v.as_bool()) == Some(true) {
                        if let Some(id) = get("agentId") {
                            launched.push((id, "agent".into(), last_ts));
                        }
                    }
                }
                "CronCreate" => {
                    if let Some(id) = get("id") {
                        if tur.get("recurring").and_then(|v| v.as_bool()) == Some(false) {
                            oneshot.insert(id.clone());
                        }
                        launched.push((id, "cron".into(), last_ts));
                    }
                }
                "CronDelete" => {
                    if let Some(id) = input.get("id").and_then(|v| v.as_str()) {
                        ended.insert(id.to_string());
                    }
                }
                "TaskStop" | "KillShell" => {
                    if let Some(id) = input.get("task_id").or_else(|| input.get("shell_id")).and_then(|v| v.as_str()) {
                        ended.insert(id.to_string());
                    }
                }
                "SendMessage" => {
                    // A message resumes a stopped helper.
                    if let Some(id) = get("resumedAgentId") {
                        ended.remove(&id);
                    }
                }
                _ => {}
            }
            let _ = text;
        }
    }
    let live: Vec<(String, String)> = launched
        .into_iter()
        .filter(|(id, _, _)| !ended.contains(id))
        .filter(|(id, _, _)| expires.get(id).map_or(true, |e| *e >= last_ts))
        .map(|(id, k, _)| (id, k))
        .collect();
    (live, ended)
}

/// Ids the future window hears from (a notice or an event), or lists as live.
fn heard_in_future(future: &[Value]) -> HashSet<String> {
    let mut out = HashSet::new();
    for r in future {
        for (id, _) in record_notices(r) {
            out.insert(id);
        }
        if let Some(jobs) = r.pointer("/toolUseResult/jobs").and_then(|v| v.as_array()) {
            for j in jobs {
                if let Some(id) = j.get("id").and_then(|v| v.as_str()) {
                    out.insert(id.to_string());
                }
            }
        }
    }
    out
}

fn last_real_text(records: &[Value]) -> Option<String> {
    records.iter().rev().filter(|r| crate::brief::is_real_assistant(r)).find_map(|r| {
        content(r).and_then(|c| c.as_array()).and_then(|a| {
            a.iter()
                .rev()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("text"))
                .find_map(|b| b.get("text").and_then(|v| v.as_str()).map(str::to_string))
        })
    })
}

/// Human replies to an agent question in `prefix` (truth for decisions), newest last: (answer).
fn reply_truth(prefix: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    let mut last_q = false;
    let mut pending_ask: HashSet<String> = HashSet::new();
    for r in prefix {
        if crate::brief::is_real_assistant(r) {
            for b in content(r).and_then(|c| c.as_array()).cloned().unwrap_or_default() {
                if b.get("type").and_then(|v| v.as_str()) == Some("text") {
                    let t = b.get("text").and_then(|v| v.as_str()).unwrap_or("");
                    let tail: String = t.chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
                    last_q = tail.contains('?');
                }
                if b.get("name").and_then(|v| v.as_str()) == Some("AskUserQuestion") {
                    pending_ask.insert(b.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string());
                }
            }
        }
        for (id, text, err) in crate::brief::tool_result_texts(r) {
            if pending_ask.remove(&id) && !err {
                if let Some(i) = text.find("\"=\"") {
                    let a: String = text[i + 3..].chars().take_while(|c| *c != '"').collect();
                    out.push(a);
                }
            }
        }
        if let Some(t) = human_text(r) {
            let words = t.split_whitespace().count();
            let l = norm(&t);
            let asks_back = ["what", "whats", "how ", "why ", "so what", "so how", "wait what", "is ", "are ", "can ", "could "]
                .iter()
                .any(|w| l.starts_with(w));
            if last_q && words <= 25 && !t.trim_end().ends_with('?') && !asks_back {
                out.push(t.clone());
            }
            last_q = false;
        }
    }
    out
}

pub fn run_points(points: &Path, opts: &Map<String, Value>) -> i32 {
    let doc: Value = match fs::read_to_string(points).ok().and_then(|s| serde_json::from_str(&s).ok()) {
        Some(v) => v,
        None => {
            eprintln!("state: cannot read points {}", points.display());
            return 1;
        }
    };
    let only: Option<HashSet<String>> = opts
        .get("only")
        .and_then(|v| v.as_str())
        .map(|s| s.split(',').map(|x| x.trim().to_string()).collect());
    let show = opts.get("show").and_then(|v| v.as_str()).map(std::path::PathBuf::from);
    if let Some(d) = &show {
        let _ = fs::create_dir_all(d);
    }
    let contexts = opts.get("contexts").and_then(|v| v.as_str()).map(std::path::PathBuf::from);
    let mut out_file = opts
        .get("out")
        .and_then(|v| v.as_str())
        .and_then(|p| fs::OpenOptions::new().create(true).write(true).truncate(true).open(p).ok());
    std::env::set_var("RECOMPACT_EVAL", "1");
    let mut rows: Vec<Value> = Vec::new();
    for p in doc["points"].as_array().cloned().unwrap_or_default() {
        let id = p["id"].as_str().unwrap_or("").to_string();
        if only.as_ref().is_some_and(|o| !o.contains(&id)) {
            continue;
        }
        let Some(src) = p["source"].as_str() else { continue };
        let Some(cut) = p["cut"].as_str() else { continue };
        let (active, _) = select_active(load_jsonl(Path::new(src)));
        let Some(at) = active.iter().position(|r| rec_uuid(r) == Some(cut)) else {
            eprintln!("state: {id}: cut not on the active path");
            continue;
        };
        let (prefix, future) = active.split_at(at);
        let row = score_point(&id, prefix, future, show.as_deref(), contexts.as_deref());
        eprintln!("state: {id}: {}", brief_line(&row));
        if let Some(f) = out_file.as_mut() {
            let _ = writeln!(f, "{row}");
        }
        rows.push(row);
    }
    println!("{}", report(&rows));
    0
}

fn score_point(id: &str, prefix: &[Value], future: &[Value], show: Option<&Path>, contexts: Option<&Path>) -> Value {
    let built = state::build(prefix);
    let block = built.block.clone().unwrap_or_default();
    let old_brief = state_brief(prefix);
    let old_lane = constraint_lane(prefix);
    let old_check = last_check(prefix);
    let mut old_text = old_brief.iter().map(|l| format!("- {l}\n")).collect::<String>();
    if let Some(c) = &old_check {
        old_text.push_str(&format!("- Last check run: {c}\n"));
    }
    if !old_lane.is_empty() {
        old_text.push_str("\nStanding instructions from the user, verbatim, oldest first:\n");
        for c in &old_lane {
            old_text.push_str(&format!("- {c}\n"));
        }
    }
    let calib = crate::calibrate_lineage(prefix);

    // Rules typed by the human.
    let mut typed: Vec<String> = Vec::new();
    for r in prefix {
        if let Some(t) = human_text(r) {
            for s in split_sentences(&t) {
                if strong_rule(&s) {
                    typed.retain(|x| norm(x) != norm(&s));
                    typed.push(s);
                }
            }
        }
    }
    let rules_sec = section(&block, "Rules in force:");
    let decisions_sec = section(&block, "Decisions the human made");
    let shown_in = |hay: &str, s: &str| norm(hay).contains(&head(s, 60));
    let newest: Vec<&String> = typed.iter().rev().take(10).collect();
    let new_hits = newest.iter().filter(|s| shown_in(rules_sec, s) || shown_in(decisions_sec, s)).count();
    let old_hits = newest.iter().filter(|s| old_lane.iter().any(|l| shown_in(l, s))).count();
    let typed_part = section(rules_sec, "The human's instructions");
    let typed_part = typed_part.split("Documents of record").next().unwrap_or("");
    let new_lines = quoted_lines(typed_part);
    let new_rule_lines: Vec<&(String, bool)> = new_lines.iter().collect();
    let new_wrong = new_rule_lines.iter().filter(|(q, c)| wrong_rule_line(q, *c)).count();
    let old_wrong = old_lane.iter().filter(|l| wrong_rule_line(l.trim_matches('"'), false)).count();

    // Decisions: human replies to agent questions.
    let replies = reply_truth(prefix);
    let recent: Vec<&String> = replies.iter().rev().take(5).collect();
    let dec_new = recent.iter().filter(|a| shown_in(decisions_sec, a) || shown_in(rules_sec, a)).count();
    let dec_new_paired = recent.iter().filter(|a| shown_in(decisions_sec, a)).count();
    let dec_old = recent.iter().filter(|a| old_lane.iter().any(|l| shown_in(l, a))).count();

    // Live work at the cut.
    let (live, _ended) = live_truth(prefix);
    let heard = heard_in_future(future);
    let live_sec = section(&block, "Live work at the cut");
    let running_part: &str = live_sec;
    let confirmed: Vec<&(String, String)> = live.iter().filter(|(i, _)| heard.contains(i)).collect();
    let listed_live = live.iter().filter(|(i, _)| running_part.contains(i.as_str())).count();
    let listed_confirmed = confirmed.iter().filter(|(i, _)| running_part.contains(i.as_str())).count();
    let old_live = live.iter().filter(|(i, _)| old_text.contains(i.as_str())).count();
    // Listed as running although the prefix holds its end.
    let running_lines: Vec<&str> = live_sec
        .lines()
        .skip_while(|l| !l.starts_with("Running at the cut"))
        .skip(1)
        .take_while(|l| l.starts_with("- "))
        .collect();
    let live_ids: HashSet<&str> = live.iter().map(|(i, _)| i.as_str()).collect();
    let false_running = running_lines
        .iter()
        .filter(|l| {
            let id = l.split_whitespace().nth(2).unwrap_or("").trim_end_matches(':');
            !id.is_empty() && !live_ids.contains(id)
        })
        .count();

    // Open loop: the last agent message asked something and the next human message answers it.
    let last = last_real_text(prefix).unwrap_or_default();
    let last_after_human = {
        let lh = prefix.iter().rposition(|r| human_text(r).is_some()).unwrap_or(0);
        prefix[lh..].iter().any(crate::brief::is_real_assistant)
    };
    let tail: String = last.chars().rev().take(600).collect::<Vec<_>>().into_iter().rev().collect();
    let next_human = future.first().and_then(human_text).unwrap_or_default();
    let expect_open = last_after_human && tail.contains('?') && next_human.split_whitespace().count() <= 40 && !next_human.is_empty();
    let found_open = expect_open && block.contains("Open question to the human");

    let row = json!({
        "point": id,
        "basis": built.basis,
        "new_chars": block.len(),
        "new_tokens": calib.tokens(block.len()),
        "old_chars": old_text.len(),
        "old_tokens": calib.tokens(old_text.len()),
        "rules_typed": typed.len(),
        "rules_truth_texts": newest.iter().map(|s| s.chars().take(300).collect::<String>()).collect::<Vec<_>>(),
        "rule_lines_wrong_texts": new_rule_lines.iter().filter(|(q, c)| wrong_rule_line(q, *c)).map(|(q, _)| q.clone()).collect::<Vec<_>>(),
        "rule_lines_texts": new_rule_lines.iter().map(|(q, _)| q.clone()).collect::<Vec<_>>(),
        "old_lane_texts": old_lane.clone(),
        "rules_missed": newest.iter().filter(|s| !(shown_in(rules_sec, s) || shown_in(decisions_sec, s))).map(|s| s.chars().take(200).collect::<String>()).collect::<Vec<_>>(),
        "replies_missed": recent.iter().filter(|a| !(shown_in(decisions_sec, a) || shown_in(rules_sec, a))).map(|s| s.chars().take(200).collect::<String>()).collect::<Vec<_>>(),
        "rules_newest": newest.len(),
        "rules_new_shown": new_hits,
        "rules_old_shown": old_hits,
        "rule_lines_new": new_rule_lines.len(),
        "rule_lines_new_wrong": new_wrong,
        "rule_lines_old": old_lane.len(),
        "rule_lines_old_wrong": old_wrong,
        "replies": replies.len(),
        "replies_recent": recent.len(),
        "replies_new_shown": dec_new,
        "replies_new_paired": dec_new_paired,
        "replies_old_shown": dec_old,
        "live_truth": live.len(),
        "live_confirmed": confirmed.len(),
        "live_listed": listed_live,
        "live_confirmed_listed": listed_confirmed,
        "live_old_listed": old_live,
        "live_false_running": false_running,
        "open_expected": expect_open,
        "open_found": found_open,
        "docs_of_record": rules_sec.matches("\n- `").count(),
        "context": contexts.map(|d| context_check(&d.join(format!("{id}.context.jsonl")), &block)),
    });
    if let Some(d) = show {
        let _ = fs::write(d.join(format!("{id}.new.txt")), &block);
        let _ = fs::write(d.join(format!("{id}.old.txt")), &old_text);
    }
    row
}

/// In a saved eval context: is the block the end of the twin's last record?
fn context_check(path: &Path, block: &str) -> Value {
    let recs = load_jsonl(path);
    let Some(pre) = recs.iter().rev().find(|r| crate::truthy(r, "recompactPreamble")) else {
        return json!({"found": false});
    };
    let text = pre.pointer("/message/content/0/text").and_then(|v| v.as_str()).unwrap_or("");
    let last_uuid_rec = recs.iter().rev().find(|r| rec_uuid(r).is_some());
    let preamble_last = last_uuid_rec.is_some_and(|r| crate::truthy(r, "recompactPreamble"));
    let calib = crate::calibrate_lineage(&recs);
    json!({
        "found": true,
        "preamble_is_last_record": preamble_last,
        // The twin's copy can differ in an age ("9m" against "10m before the cut") when the scratch
        // prefix ends a record earlier; placement is what is checked: the block's last line closes
        // the preamble, and the block's header opens its final part.
        "block_ends_preamble": !block.is_empty()
            && text.trim_end().ends_with(block.trim_end().lines().last().unwrap_or("").trim_end())
            && text.contains("Working state at the cut"),
        "block_identical": text.ends_with(block.trim_end()),
        "block_in_preamble": text.contains("Working state at the cut"),
        "twin_tokens": calib.context_tokens(&recs),
    })
}

fn brief_line(r: &Value) -> String {
    format!(
        "new {}t old {}t; rules {}/{} vs {}/{} (wrong {} vs {}); replies {}/{} paired {} vs old {}; live {}/{} confirmed {}/{} false {}; open {}",
        r["new_tokens"], r["old_tokens"], r["rules_new_shown"], r["rules_newest"], r["rules_old_shown"], r["rules_newest"],
        r["rule_lines_new_wrong"], r["rule_lines_old_wrong"], r["replies_new_shown"], r["replies_recent"], r["replies_new_paired"],
        r["replies_old_shown"], r["live_listed"], r["live_truth"], r["live_confirmed_listed"], r["live_confirmed"],
        r["live_false_running"], if r["open_expected"] == json!(true) { if r["open_found"] == json!(true) { "found" } else { "MISSED" } } else { "-" }
    )
}

fn report(rows: &[Value]) -> String {
    let sum = |k: &str| rows.iter().map(|r| r[k].as_u64().unwrap_or(0)).sum::<u64>();
    let n = rows.len().max(1) as u64;
    let mut sizes_new: Vec<u64> = rows.iter().map(|r| r["new_tokens"].as_u64().unwrap_or(0)).collect();
    let mut sizes_old: Vec<u64> = rows.iter().map(|r| r["old_tokens"].as_u64().unwrap_or(0)).collect();
    sizes_new.sort();
    sizes_old.sort();
    let pick = |v: &Vec<u64>, q: f64| v.get(((v.len() as f64 - 1.0) * q).round() as usize).copied().unwrap_or(0);
    let pct = |a: u64, b: u64| if b == 0 { "-".to_string() } else { format!("{:.0}%", 100.0 * a as f64 / b as f64) };
    let open_exp = rows.iter().filter(|r| r["open_expected"] == json!(true)).count() as u64;
    let open_found = rows.iter().filter(|r| r["open_found"] == json!(true)).count() as u64;
    let ctx: Vec<&Value> = rows.iter().filter_map(|r| r.get("context").filter(|c| c.is_object())).collect();
    let mut s = format!("points: {}\n", rows.len());
    s.push_str(&format!(
        "size (tokens)            new p50 {} p90 {} max {}   old p50 {} p90 {} max {}\n",
        pick(&sizes_new, 0.5), pick(&sizes_new, 0.9), sizes_new.last().copied().unwrap_or(0),
        pick(&sizes_old, 0.5), pick(&sizes_old, 0.9), sizes_old.last().copied().unwrap_or(0)
    ));
    s.push_str(&format!(
        "rules typed (newest 10)  new shows {} of {} ({})   old shows {} ({})\n",
        sum("rules_new_shown"), sum("rules_newest"), pct(sum("rules_new_shown"), sum("rules_newest")),
        sum("rules_old_shown"), pct(sum("rules_old_shown"), sum("rules_newest"))
    ));
    s.push_str(&format!(
        "rule lines not rules     new {} of {} lines ({})   old {} of {} ({})\n",
        sum("rule_lines_new_wrong"), sum("rule_lines_new"), pct(sum("rule_lines_new_wrong"), sum("rule_lines_new")),
        sum("rule_lines_old_wrong"), sum("rule_lines_old"), pct(sum("rule_lines_old_wrong"), sum("rule_lines_old"))
    ));
    s.push_str(&format!(
        "replies (newest 5)       new shows {} of {}, {} paired with the question ({})   old shows {} unpaired\n",
        sum("replies_new_shown"), sum("replies_recent"), sum("replies_new_paired"), pct(sum("replies_new_paired"), sum("replies_recent")), sum("replies_old_shown")
    ));
    s.push_str(&format!(
        "live work at the cut     new lists {} of {} ({}); of those the future hears from: {} of {} ({}); false 'running': {}   old lists {}\n",
        sum("live_listed"), sum("live_truth"), pct(sum("live_listed"), sum("live_truth")),
        sum("live_confirmed_listed"), sum("live_confirmed"), pct(sum("live_confirmed_listed"), sum("live_confirmed")),
        sum("live_false_running"), sum("live_old_listed")
    ));
    s.push_str(&format!("open loops               new finds {open_found} of {open_exp}   old 0 (no such line)\n"));
    s.push_str(&format!("documents of record      {} listed over {} points\n", sum("docs_of_record"), n));
    if !ctx.is_empty() {
        let ok = ctx.iter().filter(|c| c["block_ends_preamble"] == json!(true) && c["preamble_is_last_record"] == json!(true)).count();
        s.push_str(&format!("twins checked            block is the end of the last record in {} of {}\n", ok, ctx.len()));
    }
    s
}
