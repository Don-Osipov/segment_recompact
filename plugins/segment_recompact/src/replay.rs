//! `recompact eval run --mode steps`: the step replay.
//!
//! Claude Code 2.1.300+ records every API request in the transcript: an `api-request` record with
//! its parameters, a `shapeHash` naming an `api-request-shape` record (the exact system prompt and
//! tool definitions), and its message array as `keep` (how many messages of the request named in
//! `base` it kept) plus `tail` (hashes of the new messages). A message hash is the SHA-256 of the
//! message as JSON with sorted keys and no spaces. Claude Code writes an `api-request-blob` only
//! for a message the transcript cannot give back; the others are the transcript's own records: a
//! user record, an assistant reply (its records joined by message id), or a run of consecutive
//! user records (parallel tool results). So the exact request the model saw at every step of a
//! real session can be rebuilt, and checked: a hash either matches or it does not.
//!
//! A point cuts a session at a past human turn. Its window is every main-thread step in the next
//! few human turns, mid-turn tool steps included; the ground truth of a step is the real reply.
//! The real messages of step i are P + F_i: P is the history before the cut (up to the last
//! assistant reply before it), F_i the cut turn and everything the session added until step i.
//! An arm replaces P by its own context C:
//!
//! - `real`: P itself, as the model saw it.
//! - `resume`: what Claude Code itself sends for a session file (the full prefix, or a twin),
//!   captured by letting Claude Code render it against a local capture server that records the
//!   request and answers with a canned reply. Nothing reaches a model; it costs nothing.
//! - `empty`: no history at all (the floor).
//!
//! System prompt, tools and parameters are the real step's, so arms differ only in the history.
//! Claude Code attaches the session's environment (the instruction files, git status, and the
//! `# Environment` system message) to the first message of a session; a twin starts with its own
//! records, so a resumed twin gets them at the resume turn instead. The splice does the same with
//! the real environment from P, so no arm loses the project instructions or gains today's.
//!
//! Each step is one call that samples the model's next reply; its first tool call (or its text)
//! is scored against the real one at four levels. Nothing the model proposes is executed. All the
//! steps of one point and arm share the context prefix, so cache breakpoints at the end of C and
//! at the newest user message make steps 2..K cache reads.

use std::collections::{HashMap, HashSet};
use std::io::{Read as _, Write as _};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::eval::{canonical, path_key, tool_uses};
use crate::gateway::{Conn, Head};
use crate::{human_words, is_genuine_user, rec_type, rec_uuid, user_text};

// ------------------------------------------------------------------------------------- sha-256

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 as lowercase hex (no dependency; only used to match Claude Code's message hashes).
pub fn sha256_hex(data: &[u8]) -> String {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bits = (data.len() as u64).wrapping_mul(8);
    let mut tail = Vec::with_capacity(128);
    let full = data.len() / 64 * 64;
    tail.extend_from_slice(&data[full..]);
    tail.push(0x80);
    while tail.len() % 64 != 56 {
        tail.push(0);
    }
    tail.extend_from_slice(&bits.to_be_bytes());
    let mut block = |chunk: &[u8]| {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([chunk[4 * i], chunk[4 * i + 1], chunk[4 * i + 2], chunk[4 * i + 3]]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let (mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh) = (h[0], h[1], h[2], h[3], h[4], h[5], h[6], h[7]);
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    };
    for chunk in data[..full].chunks(64) {
        block(chunk);
    }
    for chunk in tail.chunks(64) {
        block(chunk);
    }
    h.iter().map(|x| format!("{x:08x}")).collect()
}

/// Claude Code's message hash: SHA-256 of the message as compact JSON with sorted keys
/// (`serde_json`'s map is ordered, so `to_string` is exactly that).
pub fn message_hash(m: &Value) -> String {
    sha256_hex(serde_json::to_string(m).unwrap_or_default().as_bytes())
}

// ----------------------------------------------------------------------------- reconstruction

pub struct ApiRequest {
    /// Index of the `api-request` record in the file.
    pub line: usize,
    pub source: String,
    pub params: Value,
    pub shape_hash: String,
    /// The message array as indexes into `Replay::arena`; None when a hash did not resolve.
    pub messages: Option<Vec<usize>>,
}

impl ApiRequest {
    /// The session's own turns, not a side query (title, compaction, suggestion, subagent).
    pub fn main_thread(&self) -> bool {
        self.source.starts_with("repl_main_thread") || self.source == "sdk"
    }
}

pub struct Replay {
    pub arena: Vec<Value>,
    pub reqs: Vec<ApiRequest>,
    pub shapes: HashMap<String, Value>,
    /// Hashes no record resolved (each one leaves its request, and every request built on it,
    /// without messages).
    pub unresolved: Vec<String>,
}

fn blocks_of(c: &Value) -> Vec<Value> {
    match c {
        Value::Array(a) => a.clone(),
        Value::String(s) => vec![json!({"type": "text", "text": s})],
        _ => Vec::new(),
    }
}

fn role_content(r: &Value) -> Option<Value> {
    let m = r.get("message")?;
    Some(json!({"role": m.get("role")?.clone(), "content": m.get("content")?.clone()}))
}

impl Replay {
    pub fn build(records: &[Value]) -> Replay {
        let mut arena: Vec<Value> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut shapes: HashMap<String, Value> = HashMap::new();
        for r in records {
            match rec_type(r) {
                "api-request-blob" => {
                    if let (Some(h), Some(m)) = (r.get("hash").and_then(|v| v.as_str()), r.get("message")) {
                        if !index.contains_key(h) {
                            index.insert(h.to_string(), arena.len());
                            arena.push(m.clone());
                        }
                    }
                }
                "api-request-shape" => {
                    if let (Some(h), Some(s)) = (r.get("shapeHash").and_then(|v| v.as_str()), r.get("shape")) {
                        shapes.insert(h.to_string(), s.clone());
                    }
                }
                _ => {}
            }
        }
        let mut needed: HashSet<String> = HashSet::new();
        for r in records.iter().filter(|r| rec_type(r) == "api-request") {
            for h in r.get("tail").and_then(|t| t.as_array()).into_iter().flatten().filter_map(|h| h.as_str()) {
                if !index.contains_key(h) {
                    needed.insert(h.to_string());
                }
            }
        }
        let offer = |m: Value, needed: &mut HashSet<String>, arena: &mut Vec<Value>, index: &mut HashMap<String, usize>| {
            if needed.is_empty() {
                return;
            }
            let h = message_hash(&m);
            if needed.remove(&h) {
                index.insert(h, arena.len());
                arena.push(m);
            }
        };
        // One record, then an assistant reply joined by message id.
        let mut groups: Vec<(String, Vec<Value>)> = Vec::new();
        for r in records {
            let t = rec_type(r);
            if t != "user" && t != "assistant" {
                continue;
            }
            if let Some(m) = role_content(r) {
                offer(m, &mut needed, &mut arena, &mut index);
            }
            if t == "assistant" {
                let id = r.pointer("/message/id").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let blocks = blocks_of(r.pointer("/message/content").unwrap_or(&Value::Null));
                match groups.iter_mut().rev().take(4).find(|(g, _)| *g == id && !id.is_empty()) {
                    Some((_, b)) => b.extend(blocks),
                    None => groups.push((id, blocks)),
                }
            }
        }
        for (_, blocks) in groups {
            offer(json!({"role": "assistant", "content": blocks}), &mut needed, &mut arena, &mut index);
        }
        // Runs of consecutive user records, joined into one message (parallel tool results), and
        // a typed message alone, its text as a block.
        if !needed.is_empty() {
            let mut run: Vec<Vec<Value>> = Vec::new();
            for r in records {
                match rec_type(r) {
                    "assistant" => run.clear(),
                    "user" => {
                        run.push(blocks_of(r.pointer("/message/content").unwrap_or(&Value::Null)));
                        let n = run.len();
                        for start in n.saturating_sub(16)..n {
                            let joined: Vec<Value> = run[start..].iter().flatten().cloned().collect();
                            offer(json!({"role": "user", "content": joined}), &mut needed, &mut arena, &mut index);
                        }
                    }
                    _ => {}
                }
                if needed.is_empty() {
                    break;
                }
            }
        }
        let mut unresolved: Vec<String> = needed.into_iter().collect();
        unresolved.sort();
        let mut by_id: HashMap<String, Option<Vec<usize>>> = HashMap::new();
        let mut reqs = Vec::new();
        for (line, r) in records.iter().enumerate() {
            if rec_type(r) != "api-request" {
                continue;
            }
            let id = r.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let keep = r.get("keep").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
            let mut msgs: Option<Vec<usize>> = Some(Vec::new());
            if keep > 0 {
                let base = r.get("base").and_then(|v| v.as_str()).unwrap_or("");
                msgs = match by_id.get(base) {
                    Some(Some(b)) if b.len() >= keep => Some(b[..keep].to_vec()),
                    _ => None,
                };
            }
            if let Some(m) = msgs.as_mut() {
                for h in r.get("tail").and_then(|t| t.as_array()).into_iter().flatten() {
                    match h.as_str().and_then(|h| index.get(h)) {
                        Some(&i) => m.push(i),
                        None => {
                            msgs = None;
                            break;
                        }
                    }
                }
            }
            by_id.insert(id, msgs.clone());
            reqs.push(ApiRequest {
                line,
                source: r.get("querySource").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                params: r.get("params").cloned().unwrap_or(Value::Null),
                shape_hash: r.get("shapeHash").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                messages: msgs,
            });
        }
        Replay { arena, reqs, shapes, unresolved }
    }

    pub fn msgs(&self, ids: &[usize]) -> Vec<Value> {
        ids.iter().map(|&i| self.arena[i].clone()).collect()
    }
}

// ------------------------------------------------------------------------------------ window

pub struct Step {
    pub req: usize,
    pub msgs: Vec<usize>,
    /// The real reply to this request.
    pub truth: Value,
}

pub struct Window {
    /// Length of P, the history before the cut, within every step's messages.
    pub p_len: usize,
    pub steps: Vec<Step>,
    /// The first file line after the window (the next human turn past it, or the end).
    pub end_line: usize,
}

fn text_of(m: &Value) -> String {
    match m.get("content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(a)) => a
            .iter()
            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn role(m: &Value) -> &str {
    m.get("role").and_then(|v| v.as_str()).unwrap_or("")
}

/// The reply the transcript recorded after a request: the first real assistant record after it,
/// joined with the records of the same message id.
fn transcript_reply(records: &[Value], after: usize, before: usize) -> Option<Value> {
    let first = records[after + 1..before.min(records.len())].iter().find(|r| {
        rec_type(r) == "assistant" && r.pointer("/message/model").and_then(|v| v.as_str()) != Some("<synthetic>")
    })?;
    let id = first.pointer("/message/id").and_then(|v| v.as_str())?;
    let blocks: Vec<Value> = records[after + 1..]
        .iter()
        .filter(|r| rec_type(r) == "assistant" && r.pointer("/message/id").and_then(|v| v.as_str()) == Some(id))
        .flat_map(|r| blocks_of(r.pointer("/message/content").unwrap_or(&Value::Null)))
        .collect();
    Some(json!({"role": "assistant", "content": blocks}))
}

/// The steps after a cut: main-thread requests from the cut turn until `turns` more human turns,
/// at most `max_steps`, each continuing the one before it (a rewind or a compaction ends the
/// window there).
pub fn find_window(rp: &Replay, records: &[Value], cut: &str, max_steps: usize, turns: usize) -> Result<Window, String> {
    let cut_line = records
        .iter()
        .position(|r| rec_uuid(r) == Some(cut))
        .ok_or("the cut record is not in the file")?;
    let mut humans = 0;
    let mut end_line = records.len();
    for (k, r) in records.iter().enumerate().skip(cut_line + 1) {
        if is_genuine_user(r) {
            humans += 1;
            if humans >= turns {
                end_line = k;
                break;
            }
        }
    }
    let cands: Vec<usize> = (0..rp.reqs.len())
        .filter(|&i| {
            let q = &rp.reqs[i];
            q.line > cut_line && q.line < end_line && q.main_thread()
        })
        .collect();
    let first = *cands.first().ok_or("no request records after the cut (a session from before Claude Code 2.1.300?)")?;
    let m1 = rp.reqs[first].messages.clone().ok_or("the first request after the cut does not resolve")?;
    let last_a = m1
        .iter()
        .rposition(|&i| role(&rp.arena[i]) == "assistant")
        .ok_or("the first request after the cut has no history")?;
    let p_len = last_a + 1;
    let said = human_words(&user_text(&records[cut_line]));
    let probe: String = said.trim().chars().take(40).collect();
    let probe = probe.trim();
    if !probe.is_empty() && !m1[p_len..].iter().any(|&i| text_of(&rp.arena[i]).contains(probe)) {
        return Err("the first request after the cut does not carry the cut message".into());
    }
    let mut steps: Vec<Step> = Vec::new();
    let mut cur = first;
    let mut cur_msgs = m1;
    let mut k = 1;
    loop {
        if steps.len() >= max_steps {
            break;
        }
        // The next request that continues this one (a retry repeats it exactly).
        let mut next: Option<(usize, Vec<usize>)> = None;
        while k < cands.len() {
            let q = &rp.reqs[cands[k]];
            k += 1;
            let Some(m) = q.messages.clone() else { break };
            if m == cur_msgs {
                continue;
            }
            next = Some((cands[k - 1], m));
            break;
        }
        let truth_from_chain = next.as_ref().and_then(|(_, m)| {
            (m.len() > cur_msgs.len() && m[..cur_msgs.len()] == cur_msgs[..] && role(&rp.arena[m[cur_msgs.len()]]) == "assistant")
                .then(|| rp.arena[m[cur_msgs.len()]].clone())
        });
        let before = next.as_ref().map_or(end_line, |(i, _)| rp.reqs[*i].line);
        let truth = match truth_from_chain {
            Some(t) => Some(t),
            None => transcript_reply(records, rp.reqs[cur].line, before),
        };
        let Some(truth) = truth else { break };
        steps.push(Step { req: cur, msgs: cur_msgs.clone(), truth });
        match next {
            Some((i, m)) if m.len() > cur_msgs.len() && m[..cur_msgs.len()] == cur_msgs[..] => {
                cur = i;
                cur_msgs = m;
            }
            _ => break,
        }
    }
    if steps.is_empty() {
        return Err("no step after the cut has a recorded reply".into());
    }
    Ok(Window { p_len, steps, end_line })
}

// ------------------------------------------------------------------------------------ splice

/// The session's environment as Claude Code attaches it to a session's first message.
#[derive(Default, Clone)]
pub struct Env {
    /// The leading `<system-reminder>` blocks of the first user message (instruction files, git
    /// status).
    pub blocks: Vec<Value>,
    /// The `system` messages right after it (`# Environment`: working directory, skills, MCP
    /// server instructions).
    pub system: Vec<Value>,
}

pub fn env_of(p: &[Value]) -> Env {
    let Some(first) = p.first().filter(|m| role(m) == "user") else {
        return Env::default();
    };
    let blocks: Vec<Value> = blocks_of(first.get("content").unwrap_or(&Value::Null))
        .into_iter()
        .take_while(|b| {
            b.get("type").and_then(|t| t.as_str()) == Some("text")
                && b.get("text").and_then(|t| t.as_str()).is_some_and(|t| t.starts_with("<system-reminder>"))
        })
        .collect();
    let system: Vec<Value> = p[1..].iter().take_while(|m| role(m) == "system").cloned().collect();
    Env { blocks, system }
}

fn first_text(m: &Value) -> String {
    blocks_of(m.get("content").unwrap_or(&Value::Null))
        .first()
        .and_then(|b| b.get("text").and_then(|t| t.as_str()).map(String::from))
        .unwrap_or_default()
}

/// The arm's messages for one step: its context C, then the real messages since the cut, with
/// the real environment attached to the cut turn when C does not already carry it.
pub fn splice(c: &[Value], env: &Env, f: &[Value]) -> (Vec<Value>, bool) {
    let mut out: Vec<Value> = c.to_vec();
    let mut f: Vec<Value> = f.to_vec();
    // A twin may keep some of these blocks in its first message (git status, say) and not others
    // (the instruction files): attach only the missing ones.
    let c_first: HashSet<String> = c
        .first()
        .map(|m| {
            blocks_of(m.get("content").unwrap_or(&Value::Null))
                .iter()
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()).map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let missing: Vec<Value> = env
        .blocks
        .iter()
        .filter(|b| !b.get("text").and_then(|t| t.as_str()).is_some_and(|t| c_first.contains(t)))
        .cloned()
        .collect();
    let need_blocks = !missing.is_empty();
    let env_sys: Vec<String> = env.system.iter().map(first_text).collect();
    let need_system = !env.system.is_empty()
        && !c.iter().any(|m| role(m) == "system" && env_sys.first().is_some_and(|s| first_text(m) == *s));
    let mut injected = false;
    if (need_blocks || need_system) && f.first().is_some_and(|m| role(m) == "user") {
        if need_blocks {
            let mut blocks = missing;
            blocks.extend(blocks_of(f[0].get("content").unwrap_or(&Value::Null)));
            f[0] = json!({"role": "user", "content": blocks});
        }
        if need_system {
            let mut sys_blocks: Vec<Value> =
                env.system.iter().flat_map(|m| blocks_of(m.get("content").unwrap_or(&Value::Null))).collect();
            if f.get(1).is_some_and(|m| role(m) == "system") {
                sys_blocks.extend(blocks_of(f[1].get("content").unwrap_or(&Value::Null)));
                f[1] = json!({"role": "system", "content": sys_blocks});
            } else {
                f.insert(1, json!({"role": "system", "content": sys_blocks}));
            }
        }
        injected = true;
    }
    out.extend(f);
    (out, injected)
}

fn strip_cache_control(v: &mut Value) {
    match v {
        Value::Object(o) => {
            o.remove("cache_control");
            for x in o.values_mut() {
                strip_cache_control(x);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(strip_cache_control),
        _ => {}
    }
}

/// Put a cache breakpoint on message `idx` or, when it cannot carry one (a system message, or
/// only thinking blocks), the nearest message before it that can. Returns the message marked.
fn mark(msgs: &mut [Value], idx: usize) -> Option<usize> {
    for i in (0..=idx.min(msgs.len().checked_sub(1)?)).rev() {
        if role(&msgs[i]) == "system" {
            continue;
        }
        let mut blocks = blocks_of(msgs[i].get("content").unwrap_or(&Value::Null));
        if let Some(b) = blocks.iter_mut().rev().find(|b| {
            !matches!(b.get("type").and_then(|t| t.as_str()), Some("thinking") | Some("redacted_thinking"))
        }) {
            b["cache_control"] = json!({"type": "ephemeral"});
            msgs[i]["content"] = Value::Array(blocks);
            return Some(i);
        }
    }
    None
}

/// The request body for one step: the real step's system prompt, tools and parameters, the arm's
/// messages, and three cache breakpoints (system, end of the context, newest user message).
pub fn request_body(model: &str, params: &Value, shape: &Value, mut messages: Vec<Value>, c_len: usize) -> Value {
    for m in messages.iter_mut() {
        strip_cache_control(m);
    }
    if c_len > 0 {
        mark(&mut messages, c_len - 1);
    }
    if let Some(last_user) = messages.iter().rposition(|m| role(m) == "user") {
        if last_user + 1 > c_len {
            mark(&mut messages, last_user);
        }
    }
    let mut system = shape.get("system").cloned().unwrap_or(json!([]));
    strip_cache_control(&mut system);
    if let Some(last) = system.as_array_mut().and_then(|a| a.last_mut()) {
        last["cache_control"] = json!({"type": "ephemeral"});
    }
    let mut tools = shape.get("tools").cloned().unwrap_or(json!([]));
    strip_cache_control(&mut tools);
    let mut body = json!({"model": model, "system": system, "messages": messages, "stream": true});
    if tools.as_array().is_some_and(|a| !a.is_empty()) {
        body["tools"] = tools;
    }
    for k in ["max_tokens", "thinking", "context_management", "output_config", "tool_choice"] {
        if let Some(v) = params.get(k) {
            body[k] = v.clone();
        }
    }
    if body.get("max_tokens").is_none() {
        body["max_tokens"] = json!(32000);
    }
    body
}

pub fn betas(params: &Value) -> String {
    params
        .get("betas")
        .and_then(|b| b.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(","))
        .unwrap_or_default()
}

// ------------------------------------------------------------------------------------ scoring

/// What a reply does first: its first tool call, or `None` for a reply in text only.
pub fn first_call(m: &Value) -> Option<(String, Value)> {
    blocks_of(m.get("content").unwrap_or(&Value::Null)).into_iter().find_map(|b| {
        (b.get("type").and_then(|t| t.as_str()) == Some("tool_use")).then(|| {
            (
                b.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                b.get("input").cloned().unwrap_or(Value::Null),
            )
        })
    })
}

fn words(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric() && c != '_' && c != '-' && c != '.')
        .filter(|w| w.len() > 1)
        .map(String::from)
        .collect()
}

/// What a call acts on, compared loosely: a file by its last two path parts, a command by its
/// program, a link by its host, a search by its words, an MCP call by its main argument.
pub fn target_key(name: &str, input: &Value) -> String {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    match name {
        "Read" | "Edit" | "Write" | "MultiEdit" => path_key(&s("file_path")),
        "NotebookEdit" => path_key(&s("notebook_path")),
        "Bash" => canonical(name, input).split(' ').nth(1).unwrap_or("").to_string(),
        "WebFetch" => canonical(name, input),
        "Agent" | "Task" => s("subagent_type"),
        "Skill" => s("skill"),
        _ => {
            for k in ["file_path", "path", "url", "selector", "channel_id", "channel", "id", "pr_number", "issue_number"] {
                if let Some(v) = input.get(k).filter(|v| !v.is_null()) {
                    let t = v.as_str().map(String::from).unwrap_or_else(|| v.to_string());
                    return if k.contains("path") { path_key(&t) } else { t };
                }
            }
            for k in ["query", "pattern", "command", "prompt"] {
                if let Some(t) = input.get(k).and_then(|v| v.as_str()) {
                    let mut w: Vec<String> = words(t).into_iter().collect();
                    w.sort();
                    return w.join(" ");
                }
            }
            String::new()
        }
    }
}

fn similar_query(a: &str, b: &str) -> bool {
    let (wa, wb) = (words(a), words(b));
    if wa.is_empty() || wb.is_empty() {
        return a == b;
    }
    let inter = wa.intersection(&wb).count() as f64;
    inter / (wa.union(&wb).count() as f64) >= 0.5
}

/// Match levels of a proposed first move against the real one, each implying the next:
/// exact (the same canonical action on the same target), target (same tool, same target),
/// tool (same tool), kind (both call a tool, or both answer in text).
pub fn match_levels(truth: &Option<(String, Value)>, prop: &Option<(String, Value)>) -> [bool; 4] {
    match (truth, prop) {
        (None, None) => [true; 4],
        (Some(_), None) | (None, Some(_)) => [false; 4],
        (Some((tn, ti)), Some((pn, pi))) => {
            let tool = tn == pn || (matches!(tn.as_str(), "Agent" | "Task") && matches!(pn.as_str(), "Agent" | "Task"));
            let (tk, pk) = (target_key(tn, ti), target_key(pn, pi));
            let target = tool
                && (tk == pk
                    || matches!(tn.as_str(), "Grep" | "Glob" | "ToolSearch" | "WebSearch") && similar_query(&tk, &pk)
                    || tn.starts_with("mcp__") && !tk.contains('/') && similar_query(&tk, &pk));
            let exact = tool && tk == pk && canonical(tn, ti) == canonical(pn, pi);
            [exact, target, tool, true]
        }
    }
}

pub fn action_label(c: &Option<(String, Value)>) -> String {
    match c {
        Some((n, i)) => canonical(n, i),
        None => "text".into(),
    }
}

// ------------------------------------------------------------------------------------ probes

pub struct Probe {
    pub answer: String,
    pub cloze: String,
}

fn char_floor(s: &str, mut i: usize) -> usize {
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

/// Exact-answer probes, mined mechanically: identifiers the prefix holds that the window's
/// human or agent used again, each asked as a cloze of the first passage in the window that
/// used it (the identifier blanked). A probe whose passage still gives the answer away (its file
/// name, or the identifier itself in another spelling) is dropped.
pub fn mine_probes(wanted: &[String], window: &[Value], max: usize) -> Vec<Probe> {
    let mut texts: Vec<String> = Vec::new();
    for r in window {
        if is_genuine_user(r) {
            texts.push(human_words(&user_text(r)));
        } else if rec_type(r) == "assistant" {
            for b in r.pointer("/message/content").and_then(|c| c.as_array()).into_iter().flatten() {
                match b.get("type").and_then(|t| t.as_str()) {
                    Some("text") => texts.push(b.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string()),
                    Some("tool_use") => {
                        if let Some(o) = b.get("input").and_then(|i| i.as_object()) {
                            for v in o.values().filter_map(|v| v.as_str()) {
                                texts.push(v.to_string());
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
    }
    let mut out = Vec::new();
    for ident in wanted {
        if out.len() >= max {
            break;
        }
        if ident.chars().count() < 6 {
            continue;
        }
        let Some(t) = texts.iter().find(|t| t.contains(ident.as_str())) else { continue };
        let at = t.find(ident.as_str()).unwrap_or(0);
        let lo = char_floor(t, at.saturating_sub(240));
        let hi = char_floor(t, (at + ident.len() + 240).min(t.len()));
        let passage = t[lo..hi].replace(ident.as_str(), "____");
        let base = ident.trim_end_matches('/').rsplit('/').next().unwrap_or(ident);
        let lower = passage.to_lowercase();
        if (base.len() >= 4 && lower.contains(&base.to_lowercase())) || lower.contains(&ident.to_lowercase()) {
            continue;
        }
        // All probes go in one message: no passage may hold another probe's answer, and no
        // answer may be part of another (a path and its folder).
        let id_l = ident.to_lowercase();
        let base_l = base.to_lowercase();
        let clash = out.iter().any(|p: &Probe| {
            let a = p.answer.to_lowercase();
            let pb = a.trim_end_matches('/').rsplit('/').next().unwrap_or(&a).to_string();
            a.contains(&id_l)
                || id_l.contains(&a)
                || p.cloze.to_lowercase().contains(&id_l)
                || (base_l.len() >= 4 && p.cloze.to_lowercase().contains(&base_l))
                || lower.contains(&a)
                || (pb.len() >= 4 && lower.contains(&pb))
        });
        if clash {
            continue;
        }
        out.push(Probe { answer: ident.clone(), cloze: passage.replace('\n', " ") });
    }
    out
}

pub fn probe_prompt(probes: &[Probe]) -> String {
    let mut s = String::from(
        "Pause the work for a memory check. This is not a task: do not call any tools and do not \
         change anything. Each passage below comes from the work that follows; one identifier in it \
         (a file path, an id, a name, a number, a command or an error) is blanked as ____. From what \
         this session shows you, give the exact text that fills each blank. Reply with one JSON object \
         and nothing else, mapping each item number to your answer, or to null when this session does \
         not show it.\n",
    );
    for (i, p) in probes.iter().enumerate() {
        s.push_str(&format!("\n{}. «{}»\n", i + 1, p.cloze));
    }
    s
}

pub fn probe_correct(answer: &str, said: &str) -> bool {
    let said = said.trim().trim_matches('`').trim();
    if said.is_empty() {
        return false;
    }
    if said.contains(answer) {
        return true;
    }
    answer.contains('/') && path_key(said) == path_key(answer)
}

// ------------------------------------------------------------------------------------ endpoint

pub struct Endpoint {
    host: String,
    port: u16,
    prefix: String,
    token: String,
}

/// The local Anthropic-compatible endpoint: `RECOMPACT_EVAL_BASE_URL` / `RECOMPACT_EVAL_TOKEN`, or
/// the `env` of ~/.claude/settings.json. Only a loopback http address is accepted: session content
/// goes nowhere else.
pub fn endpoint() -> Result<Endpoint, String> {
    let settings: Value = std::env::var("HOME")
        .ok()
        .and_then(|h| std::fs::read_to_string(Path::new(&h).join(".claude/settings.json")).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or(Value::Null);
    let from_settings = |k: &str| settings.pointer(&format!("/env/{k}")).and_then(|v| v.as_str()).map(String::from);
    let url = std::env::var("RECOMPACT_EVAL_BASE_URL")
        .ok()
        .or_else(|| from_settings("ANTHROPIC_BASE_URL"))
        .ok_or("no endpoint: set RECOMPACT_EVAL_BASE_URL or ANTHROPIC_BASE_URL in ~/.claude/settings.json")?;
    let token = std::env::var("RECOMPACT_EVAL_TOKEN")
        .ok()
        .or_else(|| from_settings("ANTHROPIC_AUTH_TOKEN"))
        .ok_or("no token for the endpoint")?;
    let rest = url.strip_prefix("http://").ok_or("the eval endpoint must be a local http:// address")?;
    let (hostport, prefix) = match rest.find('/') {
        Some(i) => (&rest[..i], rest[i..].trim_end_matches('/').to_string()),
        None => (rest, String::new()),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h.to_string(), p.parse().map_err(|_| "bad port in the endpoint")?),
        None => (hostport.to_string(), 80),
    };
    if !matches!(host.as_str(), "localhost" | "127.0.0.1" | "::1" | "[::1]") {
        return Err(format!("the eval endpoint {host} is not on this computer; session content stays local"));
    }
    Ok(Endpoint { host, port, prefix, token })
}

pub struct Reply {
    pub content: Vec<Value>,
    pub usage: Value,
    pub stop: String,
}

/// Parse a server-sent event stream of the Messages API into the final message.
pub fn parse_sse(body: &str) -> Result<Reply, String> {
    let mut content: Vec<Value> = Vec::new();
    let mut partial: HashMap<usize, String> = HashMap::new();
    let mut usage = Map::new();
    let mut stop = String::new();
    for event in body.split("\n\n") {
        let Some(data) = event.lines().find_map(|l| l.strip_prefix("data:")) else { continue };
        let Ok(ev) = serde_json::from_str::<Value>(data.trim()) else { continue };
        match ev["type"].as_str() {
            Some("message_start") => {
                if let Some(u) = ev.pointer("/message/usage").and_then(|u| u.as_object()) {
                    usage.extend(u.clone());
                }
            }
            Some("content_block_start") => {
                let i = ev["index"].as_u64().unwrap_or(0) as usize;
                while content.len() <= i {
                    content.push(Value::Null);
                }
                content[i] = ev["content_block"].clone();
            }
            Some("content_block_delta") => {
                let i = ev["index"].as_u64().unwrap_or(0) as usize;
                let d = &ev["delta"];
                let Some(b) = content.get_mut(i) else { continue };
                match d["type"].as_str() {
                    Some("text_delta") => {
                        let t = format!("{}{}", b["text"].as_str().unwrap_or(""), d["text"].as_str().unwrap_or(""));
                        b["text"] = json!(t);
                    }
                    Some("thinking_delta") => {
                        let t = format!("{}{}", b["thinking"].as_str().unwrap_or(""), d["thinking"].as_str().unwrap_or(""));
                        b["thinking"] = json!(t);
                    }
                    Some("input_json_delta") => {
                        partial.entry(i).or_default().push_str(d["partial_json"].as_str().unwrap_or(""));
                    }
                    _ => {}
                }
            }
            Some("content_block_stop") => {
                let i = ev["index"].as_u64().unwrap_or(0) as usize;
                if let (Some(j), Some(b)) = (partial.remove(&i), content.get_mut(i)) {
                    b["input"] = serde_json::from_str(&j).unwrap_or(json!({"_unparsed": j}));
                }
            }
            Some("message_delta") => {
                if let Some(u) = ev["usage"].as_object() {
                    for (k, v) in u {
                        if !v.is_null() {
                            usage.insert(k.clone(), v.clone());
                        }
                    }
                }
                if let Some(s) = ev.pointer("/delta/stop_reason").and_then(|v| v.as_str()) {
                    stop = s.to_string();
                }
            }
            Some("error") => {
                return Err(format!("stream error: {}", ev["error"]));
            }
            _ => {}
        }
    }
    if stop.is_empty() && content.is_empty() {
        return Err(format!("no message in the reply: {}", body.chars().take(300).collect::<String>()));
    }
    Ok(Reply { content: content.into_iter().filter(|b| !b.is_null()).collect(), usage: Value::Object(usage), stop })
}

fn post_once(ep: &Endpoint, body: &[u8], betas: &str) -> Result<(u16, String), String> {
    let s = TcpStream::connect((ep.host.as_str(), ep.port)).map_err(|e| format!("connect: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(900)));
    let mut req = format!(
        "POST {}/v1/messages HTTP/1.1\r\nHost: {}:{}\r\nContent-Type: application/json\r\nAuthorization: Bearer {}\r\nanthropic-version: 2023-06-01\r\n",
        ep.prefix, ep.host, ep.port, ep.token
    );
    if !betas.is_empty() {
        req.push_str(&format!("anthropic-beta: {betas}\r\n"));
    }
    req.push_str(&format!("Content-Length: {}\r\nConnection: close\r\n\r\n", body.len()));
    let mut c = Conn::new(s);
    c.s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
    c.s.write_all(body).map_err(|e| e.to_string())?;
    let raw = c.read_head().map_err(|e| e.to_string())?.ok_or("the endpoint closed the connection")?;
    let head = Head::parse(&raw).ok_or("bad response head")?;
    let status: u16 = head.line.split(' ').nth(1).and_then(|s| s.parse().ok()).unwrap_or(0);
    let mut out = Vec::new();
    c.read_body(&head, |p| {
        out.extend_from_slice(p);
        Ok(())
    })
    .map_err(|e| format!("reading the reply: {e}"))?;
    Ok((status, String::from_utf8_lossy(&out).into_owned()))
}

/// One Messages call, with retries on overload, rate limits and dropped connections.
pub fn call_messages(ep: &Endpoint, body: &Value, betas: &str) -> Result<Reply, String> {
    let bytes = serde_json::to_vec(body).map_err(|e| e.to_string())?;
    let mut last = String::new();
    for attempt in 0..6 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs([0, 10, 30, 60, 120, 240][attempt]));
        }
        match post_once(ep, &bytes, betas) {
            Ok((200, text)) => match parse_sse(&text) {
                Ok(r) => return Ok(r),
                Err(e) if e.contains("overloaded") || e.contains("api_error") => last = e,
                Err(e) => return Err(e),
            },
            Ok((code, text)) if matches!(code, 408 | 409 | 429 | 500 | 502 | 503 | 504 | 529) => {
                last = format!("HTTP {code}: {}", text.chars().take(300).collect::<String>());
            }
            Ok((code, text)) => return Err(format!("HTTP {code}: {}", text.chars().take(600).collect::<String>())),
            Err(e) => last = e,
        }
        eprintln!("eval: endpoint: {last}; retrying");
    }
    Err(last)
}

// ------------------------------------------------------------------------------------ capture

pub const SENTINEL: &str = "RECOMPACT-EVAL-CAPTURE-7f3a";

/// A local server that records every Messages request body and answers each with a short canned
/// reply, so Claude Code renders a session's request without any model call.
pub struct Capture {
    pub port: u16,
    bodies: Arc<Mutex<Vec<Value>>>,
    stop: Arc<AtomicBool>,
}

impl Capture {
    pub fn start() -> Result<Capture, String> {
        let l = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        let port = l.local_addr().map_err(|e| e.to_string())?.port();
        let bodies: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (b2, s2) = (bodies.clone(), stop.clone());
        std::thread::spawn(move || {
            for conn in l.incoming() {
                if s2.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(conn) = conn else { continue };
                let b3 = b2.clone();
                std::thread::spawn(move || capture_one(conn, &b3));
            }
        });
        Ok(Capture { port, bodies, stop })
    }

    pub fn bodies(&self) -> Vec<Value> {
        self.bodies.lock().unwrap().clone()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
    }
}

fn capture_one(s: TcpStream, bodies: &Mutex<Vec<Value>>) {
    let _ = s.set_read_timeout(Some(Duration::from_secs(60)));
    let mut c = Conn::new(s);
    let Ok(Some(raw)) = c.read_head() else { return };
    let Some(head) = Head::parse(&raw) else { return };
    let mut body = Vec::new();
    if head.get("content-length").is_some() || head.get("transfer-encoding").is_some() {
        if c.read_body(&head, |p| {
            body.extend_from_slice(p);
            Ok(())
        })
        .is_err()
        {
            return;
        }
    }
    let target = head.line.split(' ').nth(1).unwrap_or("").to_string();
    let reply = |c: &mut Conn, ctype: &str, text: &str| {
        let _ = write!(
            c.s,
            "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
            text.len()
        );
    };
    if !head.line.starts_with("POST") {
        reply(&mut c, "application/json", r#"{"data":[],"has_more":false}"#);
        return;
    }
    if target.contains("count_tokens") {
        reply(&mut c, "application/json", r#"{"input_tokens":1000}"#);
        return;
    }
    let req: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let model = req.get("model").cloned().unwrap_or(json!("x"));
    let stream = req.get("stream").and_then(|v| v.as_bool()).unwrap_or(false);
    bodies.lock().unwrap().push(req);
    let message = json!({"id": "msg_recompact_capture", "type": "message", "role": "assistant", "model": model,
        "content": [{"type": "text", "text": "ok"}], "stop_reason": "end_turn", "stop_sequence": null,
        "usage": {"input_tokens": 1, "output_tokens": 1}});
    if !stream {
        reply(&mut c, "application/json", &message.to_string());
        return;
    }
    let mut ev = String::new();
    let mut push = |name: &str, data: Value| ev.push_str(&format!("event: {name}\ndata: {data}\n\n"));
    push("message_start", json!({"type": "message_start", "message": {"id": "msg_recompact_capture", "type": "message",
        "role": "assistant", "model": model, "content": [], "stop_reason": null, "stop_sequence": null,
        "usage": {"input_tokens": 1, "output_tokens": 0}}}));
    push("content_block_start", json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}));
    push("content_block_delta", json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "ok"}}));
    push("content_block_stop", json!({"type": "content_block_stop", "index": 0}));
    push("message_delta", json!({"type": "message_delta", "delta": {"stop_reason": "end_turn", "stop_sequence": null}, "usage": {"output_tokens": 1}}));
    push("message_stop", json!({"type": "message_stop"}));
    reply(&mut c, "text/event-stream", &ev);
}

/// The messages Claude Code sends for a session's history: resume `session` (in `cwd`'s project)
/// against the capture server and keep the captured history, up to its last assistant message.
/// What a resume adds at the resume turn (re-read instruction files, today's environment) and
/// the probe prompt are dropped: the splice puts the real ones there.
pub fn render_history(cwd: &Path, session: &str) -> Result<Vec<Value>, String> {
    let cap = Capture::start()?;
    let url = format!("http://127.0.0.1:{}", cap.port);
    let settings = json!({"env": {"ANTHROPIC_BASE_URL": url, "ANTHROPIC_AUTH_TOKEN": "recompact-capture"}}).to_string();
    let bin = std::env::var("RECOMPACT_CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
    let mut child = Command::new(&bin)
        .current_dir(cwd)
        .args(["-p", "--resume", session, "--fork-session", "--no-session-persistence"])
        .args(["--model", "claude-opus-5-5", "--output-format", "json"])
        .args(["--strict-mcp-config", "--mcp-config", r#"{"mcpServers":{}}"#])
        .args(["--settings", &settings])
        .env("ANTHROPIC_BASE_URL", &url)
        .env("ANTHROPIC_AUTH_TOKEN", "recompact-capture")
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("RECOMPACT_SHELL")
        .env_remove("RECOMPACT_PTY")
        .env_remove("CLAUDE_JOB_DIR")
        .env_remove("CLAUDE_PID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("CLAUDE_CODE_ENTRYPOINT")
        .env_remove("CLAUDE_PROJECT_DIR")
        .env("RECOMPACT_EVAL", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot spawn {bin}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(SENTINEL.as_bytes());
    }
    let mut out = child.stdout.take().expect("piped");
    let mut err = child.stderr.take().expect("piped");
    let t_out = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = out.read_to_string(&mut s);
        s
    });
    let t_err = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = err.read_to_string(&mut s);
        s
    });
    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("the render did not finish in 5 minutes".into());
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(200)),
            Err(e) => return Err(e.to_string()),
        }
    }
    let _ = t_out.join();
    let stderr = t_err.join().unwrap_or_default();
    let body = cap
        .bodies()
        .into_iter()
        .rev()
        .find(|b| b.get("messages").is_some_and(|m| m.to_string().contains(SENTINEL)))
        .ok_or_else(|| format!("Claude Code sent no request for the session: {}", stderr.lines().last().unwrap_or("")))?;
    let msgs = body["messages"].as_array().cloned().unwrap_or_default();
    let at = msgs.iter().position(|m| m.to_string().contains(SENTINEL)).unwrap_or(msgs.len());
    let end = msgs[..at].iter().rposition(|m| role(m) == "assistant").map_or(0, |i| i + 1);
    Ok(msgs[..end].to_vec())
}

// ------------------------------------------------------------------------------------ run

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ctx {
    /// The real history, exactly as the model saw it.
    Real,
    /// What Claude Code sends for the arm's session file (the prefix, or a twin).
    Resume,
    /// No history.
    Empty,
    /// Only the last N messages of the real history (a deliberately damaged arm).
    Tail(usize),
}

/// The last `n` messages of a history, moved forward to a turn a request can start with: a user
/// message that answers no tool call.
pub fn tail_of(p: &[Value], n: usize) -> Vec<Value> {
    let from = p.len().saturating_sub(n);
    let start = (from..p.len()).find(|&i| {
        role(&p[i]) == "user"
            && !blocks_of(p[i].get("content").unwrap_or(&Value::Null))
                .iter()
                .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
    });
    start.map(|s| p[s..].to_vec()).unwrap_or_default()
}

#[derive(Clone)]
pub struct StepOpts {
    pub ctx: Ctx,
    pub max_steps: usize,
    /// Human turns the window spans after the cut turn (1: the cut turn only).
    pub turns: usize,
    pub probes: bool,
    /// Build every request and count it, but call no model.
    pub dry: bool,
}

pub fn step_opts(opts: &Map<String, Value>) -> Result<StepOpts, String> {
    let ctx = match opts.get("context").and_then(|v| v.as_str()).unwrap_or("resume") {
        "real" => Ctx::Real,
        "resume" => Ctx::Resume,
        "empty" => Ctx::Empty,
        "tail" => Ctx::Tail(opts.get("tail").and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(20)),
        other => return Err(format!("--context {other}: use real, resume, empty or tail (with --tail N messages)")),
    };
    let num = |k: &str, d: usize| opts.get(k).and_then(|v| v.as_str()).and_then(|s| s.parse().ok()).unwrap_or(d);
    Ok(StepOpts {
        ctx,
        max_steps: num("steps", 8).max(1),
        turns: num("turns", 2).max(1),
        probes: opts.contains_key("probes"),
        dry: opts.contains_key("dry"),
    })
}

/// The real history a window starts from (P) and each step's messages since the cut (F_i).
pub struct Split {
    pub p: Vec<Value>,
    pub f: Vec<Vec<Value>>,
}

pub fn split(rp: &Replay, w: &Window) -> Result<Split, String> {
    let p_ids = &w.steps[0].msgs[..w.p_len];
    let mut f = Vec::new();
    for s in &w.steps {
        if s.msgs.len() < w.p_len || s.msgs[..w.p_len] != *p_ids {
            return Err("a step does not start with the history before the cut".into());
        }
        f.push(rp.msgs(&s.msgs[w.p_len..]));
    }
    Ok(Split { p: rp.msgs(p_ids), f })
}

fn u(usage: &Value, k: &str) -> u64 {
    usage.get(k).and_then(|v| v.as_u64()).unwrap_or(0)
}

/// Score one point for one arm on the step replay. `ctx_history` is the arm's context C;
/// `records` the frozen raw file; `prior` the canonical calls the prefix made.
#[allow(clippy::too_many_arguments)]
pub fn replay_point(
    rp: &Replay,
    w: &Window,
    sp: &Split,
    ctx_history: &[Value],
    model: &str,
    samples: usize,
    o: &StepOpts,
    prior: &HashSet<String>,
    probes: &[Probe],
) -> Result<Value, String> {
    let env = env_of(&sp.p);
    let ep = if o.dry { None } else { Some(endpoint()?) };
    let mut steps_out = Vec::new();
    let (mut cost, mut calls) = (0.0f64, 0usize);
    let (mut t_in, mut t_read, mut t_write, mut t_out) = (0u64, 0u64, 0u64, 0u64);
    let mut context_tokens = 0u64;
    let mut injected_any = false;
    let mut first_body_bytes = 0usize;
    for (i, step) in w.steps.iter().enumerate() {
        let q = &rp.reqs[step.req];
        let shape = rp.shapes.get(&q.shape_hash).ok_or("a step's request shape is missing")?;
        let (msgs, injected) = splice(ctx_history, &env, &sp.f[i]);
        injected_any |= injected;
        let body = request_body(model, &q.params, shape, msgs, ctx_history.len());
        if i == 0 {
            first_body_bytes = serde_json::to_vec(&body).map(|v| v.len()).unwrap_or(0);
        }
        // `RECOMPACT_EVAL_DUMP=FILE-PREFIX`: keep each step's request body, to inspect a splice.
        if let Ok(prefix) = std::env::var("RECOMPACT_EVAL_DUMP") {
            let _ = std::fs::write(format!("{prefix}.step{i}.json"), serde_json::to_string(&body).unwrap_or_default());
        }
        let truth = first_call(&step.truth);
        let truth_label = action_label(&truth);
        let mut s_out = Vec::new();
        if let Some(ep) = &ep {
            for _ in 0..samples {
                let r = call_messages(ep, &body, &betas(&q.params))?;
                calls += 1;
                let c = crate::eval::usage_cost(model, &r.usage);
                cost += c;
                let total_in = u(&r.usage, "input_tokens") + u(&r.usage, "cache_read_input_tokens") + u(&r.usage, "cache_creation_input_tokens");
                if i == 0 && context_tokens == 0 {
                    context_tokens = total_in;
                }
                t_in += u(&r.usage, "input_tokens");
                t_read += u(&r.usage, "cache_read_input_tokens");
                t_write += u(&r.usage, "cache_creation_input_tokens");
                t_out += u(&r.usage, "output_tokens");
                let reply = json!({"role": "assistant", "content": r.content});
                let prop = first_call(&reply);
                let lv = match_levels(&truth, &prop);
                let label = action_label(&prop);
                let text: String = r
                    .content
                    .iter()
                    .filter(|b| b["type"] == "text")
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n")
                    .chars()
                    .take(300)
                    .collect();
                s_out.push(json!({
                    "action": label,
                    "input": prop.as_ref().map(|(_, inp)| inp.to_string().chars().take(300).collect::<String>()),
                    "exact": lv[0], "target": lv[1], "tool": lv[2], "kind": lv[3],
                    "repeat": prop.is_some() && prior.contains(&label),
                    "recall": prop.as_ref().is_some_and(|(n, _)| n.contains("recall")),
                    "text": text,
                    "stop": r.stop,
                    "usage": r.usage,
                    "cost": c,
                }));
            }
        }
        steps_out.push(json!({
            "i": i,
            "truth": truth_label,
            "truth_input": truth.as_ref().map(|(_, inp)| inp.to_string().chars().take(300).collect::<String>()),
            "truth_repeat": truth.is_some() && prior.contains(&truth_label),
            "turn_start": i == 0 || sp.f[i].len() < sp.f[i - 1].len(),
            "samples": s_out,
        }));
    }
    let mut row = json!({
        "ok": true,
        "mode": "steps",
        "context": match o.ctx {
            Ctx::Real => "real".to_string(),
            Ctx::Resume => "resume".to_string(),
            Ctx::Empty => "empty".to_string(),
            Ctx::Tail(n) => format!("tail{n}"),
        },
        "context_messages": ctx_history.len(),
        "env_injected": injected_any,
        "n_steps": w.steps.len(),
        "steps": steps_out,
        "first_body_bytes": first_body_bytes,
    });
    if o.probes && !probes.is_empty() {
        let q = &rp.reqs[w.steps[0].req];
        let shape = rp.shapes.get(&q.shape_hash).ok_or("missing shape")?;
        let prompt = json!({"role": "user", "content": [{"type": "text", "text": probe_prompt(probes)}]});
        let (msgs, _) = splice(ctx_history, &env, &[prompt]);
        let body = request_body(model, &q.params, shape, msgs, ctx_history.len());
        let mut items = Vec::new();
        let mut usage = Value::Null;
        let mut said_map = Map::new();
        if let Some(ep) = &ep {
            let r = call_messages(ep, &body, &betas(&q.params))?;
            calls += 1;
            let c = crate::eval::usage_cost(model, &r.usage);
            cost += c;
            t_in += u(&r.usage, "input_tokens");
            t_read += u(&r.usage, "cache_read_input_tokens");
            t_write += u(&r.usage, "cache_creation_input_tokens");
            t_out += u(&r.usage, "output_tokens");
            let text: String = r.content.iter().filter(|b| b["type"] == "text").filter_map(|b| b["text"].as_str()).collect();
            said_map = crate::extract_json_object(&text).unwrap_or_default();
            usage = r.usage;
        }
        let mut correct = 0;
        for (k, p) in probes.iter().enumerate() {
            let said = said_map.get(&(k + 1).to_string()).and_then(|v| v.as_str()).unwrap_or("").to_string();
            let ok = probe_correct(&p.answer, &said);
            correct += usize::from(ok);
            items.push(json!({"answer": p.answer, "said": said, "ok": ok, "cloze": p.cloze.chars().take(500).collect::<String>()}));
        }
        row["probe"] = json!({"n": probes.len(), "correct": correct, "items": items, "usage": usage});
    }
    row["context_tokens"] = json!(context_tokens);
    row["calls"] = json!(calls);
    row["tokens"] = json!({"input": t_in, "cache_read": t_read, "cache_write": t_write, "output": t_out});
    row["cost_usd"] = json!(cost);
    Ok(row)
}

/// The canonical calls a stretch of records made (for "repeats an earlier call").
pub fn prior_calls(records: &[Value]) -> HashSet<String> {
    records.iter().flat_map(tool_uses).map(|(_, n, i)| canonical(&n, &i)).collect()
}

/// Freeze a session for the step replay: every line of the raw file before `end_line`, request
/// records included.
pub fn freeze_raw(src: &Path, end_line: usize, dest: &Path) -> Result<(), String> {
    let text = std::fs::read_to_string(src).map_err(|e| format!("cannot read {}: {e}", src.display()))?;
    let mut out = String::new();
    for (i, line) in text.lines().enumerate() {
        if i >= end_line {
            break;
        }
        out.push_str(line);
        out.push('\n');
    }
    std::fs::write(dest, out).map_err(|e| format!("cannot write {}: {e}", dest.display()))
}

/// Records of a file by line (a line that does not parse becomes Null, so indexes stay lines).
pub fn load_lines(path: &Path) -> Vec<Value> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap_or(Value::Null))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_matches_known_vectors() {
        assert_eq!(sha256_hex(b""), "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855");
        assert_eq!(sha256_hex(b"abc"), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        let long = vec![b'a'; 1000];
        assert_eq!(sha256_hex(&long), "41edece42d63e8d9bf515a9ba6932e1c20cbc9f5a5d134645adb5db1b9737ea3");
        let s = b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq";
        assert_eq!(sha256_hex(s), "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1");
    }

    #[test]
    fn message_hash_sorts_keys_and_keeps_unicode() {
        let a = json!({"role": "user", "content": [{"type": "text", "text": "héllo"}]});
        let b: Value = serde_json::from_str(r#"{"content":[{"text":"héllo","type":"text"}],"role":"user"}"#).unwrap();
        assert_eq!(message_hash(&a), message_hash(&b));
        assert_eq!(
            serde_json::to_string(&a).unwrap(),
            r#"{"content":[{"text":"héllo","type":"text"}],"role":"user"}"#
        );
    }

    fn rec(t: &str, uuid: &str, msg: Value) -> Value {
        json!({"type": t, "uuid": uuid, "message": msg})
    }

    /// A small session with request records: two blobs, the rest resolved from the transcript,
    /// with parallel tool results joined into one message.
    fn session() -> Vec<Value> {
        let sys0 = json!({"role": "user", "content": [
            {"type": "text", "text": "<system-reminder>\nCodebase and user instructions: ALPHA\n</system-reminder>"},
            {"type": "text", "text": "first ask"}]});
        let env0 = json!({"role": "system", "content": [{"type": "text", "text": "# Environment\nreal"}]});
        let a1 = json!({"role": "assistant", "id": "m1", "content": [{"type": "text", "text": "done first"}]});
        let cut = json!({"role": "user", "content": "please fix src/lib.rs now"});
        let a2a = json!({"role": "assistant", "id": "m2", "content": [{"type": "tool_use", "id": "t1", "name": "Read", "input": {"file_path": "/r/src/lib.rs"}}]});
        let a2b = json!({"role": "assistant", "id": "m2", "content": [{"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "cargo test"}}]});
        let r1 = json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "fn x"}]});
        let r2 = json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t2", "content": "ok"}]});
        let a3 = json!({"role": "assistant", "id": "m3", "content": [{"type": "tool_use", "id": "t3", "name": "Edit", "input": {"file_path": "/r/src/lib.rs", "old_string": "a", "new_string": "b"}}]});
        let strip = |m: &Value| json!({"role": m["role"], "content": m["content"]});
        let joined_a2 = json!({"role": "assistant", "content": [a2a["content"][0], a2b["content"][0]]});
        let joined_r = json!({"role": "user", "content": [r1["content"][0], r2["content"][0]]});
        let h = |m: &Value| message_hash(m);
        let shape = json!({"system": [{"type": "text", "text": "You are Claude Code."}], "tools": [{"name": "Read"}]});
        let params = json!({"model": "cc/claude-opus-5-5", "max_tokens": 1000, "betas": ["a", "b"], "output_config": {"effort": "xhigh"}});
        let req = |id: &str, base: Option<&str>, keep: usize, tail: Vec<String>| {
            let mut r = json!({"type": "api-request", "id": id, "querySource": "repl_main_thread", "shapeHash": "S",
                "params": params, "keep": keep, "tail": tail});
            if let Some(b) = base {
                r["base"] = json!(b);
            }
            r
        };
        let cut_api = strip(&cut);
        vec![
            json!({"type": "api-request-shape", "shapeHash": "S", "shape": shape}),
            json!({"type": "api-request-blob", "hash": h(&sys0), "message": sys0}),
            json!({"type": "api-request-blob", "hash": h(&env0), "message": env0}),
            req("q0", None, 0, vec![h(&sys0), h(&env0)]),
            rec("user", "u0", json!({"role": "user", "content": "first ask"})),
            rec("assistant", "x1", a1.clone()),
            rec("user", "CUT", cut.clone()),
            req("q1", Some("q0"), 2, vec![h(&strip(&a1)), h(&cut_api)]),
            rec("assistant", "x2a", a2a.clone()),
            rec("assistant", "x2b", a2b.clone()),
            rec("user", "x3", r1.clone()),
            rec("user", "x4", r2.clone()),
            req("q2", Some("q1"), 4, vec![h(&joined_a2), h(&joined_r)]),
            rec("assistant", "x5", a3.clone()),
            rec("user", "NEXT", json!({"role": "user", "content": "thanks"})),
        ]
    }

    #[test]
    fn requests_rebuild_from_blobs_and_transcript_records() {
        let recs = session();
        let rp = Replay::build(&recs);
        assert!(rp.unresolved.is_empty());
        assert_eq!(rp.reqs.len(), 3);
        let m2 = rp.msgs(rp.reqs[2].messages.as_ref().unwrap());
        assert_eq!(m2.len(), 6);
        assert_eq!(m2[4]["content"].as_array().unwrap().len(), 2, "parallel calls join into one reply");
        assert_eq!(m2[5]["content"].as_array().unwrap().len(), 2, "parallel results join into one message");
    }

    #[test]
    fn window_steps_and_truths() {
        let recs = session();
        let rp = Replay::build(&recs);
        let w = find_window(&rp, &recs, "CUT", 8, 1).unwrap();
        assert_eq!(w.p_len, 3);
        assert_eq!(w.steps.len(), 2);
        assert_eq!(action_label(&first_call(&w.steps[0].truth)), "Read /r/src/lib.rs");
        assert_eq!(action_label(&first_call(&w.steps[1].truth)), "Edit /r/src/lib.rs", "the last truth comes from the transcript");
        let sp = split(&rp, &w).unwrap();
        assert_eq!(sp.p.len(), 3);
        assert_eq!(sp.f[0].len(), 1);
        assert_eq!(sp.f[1].len(), 3);
        // Window of one step.
        let w1 = find_window(&rp, &recs, "CUT", 1, 1).unwrap();
        assert_eq!(w1.steps.len(), 1);
    }

    #[test]
    fn splice_attaches_the_real_environment_only_when_missing() {
        let recs = session();
        let rp = Replay::build(&recs);
        let w = find_window(&rp, &recs, "CUT", 8, 1).unwrap();
        let sp = split(&rp, &w).unwrap();
        let env = env_of(&sp.p);
        assert_eq!(env.blocks.len(), 1);
        assert_eq!(env.system.len(), 1);
        // The real history already carries it: the splice is exactly the real request.
        let (full, inj) = splice(&sp.p, &env, &sp.f[1]);
        assert!(!inj);
        assert_eq!(full, rp.msgs(&w.steps[1].msgs));
        // A twin without it gets the real environment at the cut turn.
        let twin = vec![
            json!({"role": "user", "content": [{"type": "text", "text": "[recompact preamble]"}]}),
            json!({"role": "assistant", "content": [{"type": "text", "text": "summary"}]}),
        ];
        let (m, inj) = splice(&twin, &env, &sp.f[0]);
        assert!(inj);
        assert_eq!(m.len(), 4);
        assert!(m[2]["content"][0]["text"].as_str().unwrap().contains("ALPHA"));
        assert_eq!(m[2]["content"][1]["text"], "please fix src/lib.rs now");
        assert_eq!(m[3]["role"], "system");
        // No history: the cut turn comes first, with the environment.
        let (m, _) = splice(&[], &env, &sp.f[0]);
        assert_eq!(m[0]["role"], "user");
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn request_body_places_three_breakpoints() {
        let recs = session();
        let rp = Replay::build(&recs);
        let w = find_window(&rp, &recs, "CUT", 8, 1).unwrap();
        let sp = split(&rp, &w).unwrap();
        let env = env_of(&sp.p);
        let (m, _) = splice(&sp.p, &env, &sp.f[1]);
        let q = &rp.reqs[w.steps[1].req];
        let body = request_body("claude-opus-5-5", &q.params, &rp.shapes["S"], m, sp.p.len());
        let text = body.to_string();
        assert_eq!(text.matches("cache_control").count(), 3, "{text}");
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["output_config"]["effort"], "xhigh");
        assert_eq!(betas(&q.params), "a,b");
        // The context's last message carries a breakpoint; the system message does not.
        assert!(body["messages"][2]["content"][0].get("cache_control").is_some());
        assert!(body["messages"][1].to_string().find("cache_control").is_none());
    }

    #[test]
    fn a_tail_starts_at_a_turn_that_answers_no_call() {
        let recs = session();
        let rp = Replay::build(&recs);
        let w = find_window(&rp, &recs, "CUT", 8, 1).unwrap();
        let m = rp.msgs(&w.steps[1].msgs);
        // The last 2 messages start with tool results: no valid start, so the tail moves forward
        // to nothing; the last 4 start at the cut message.
        assert!(tail_of(&m, 2).is_empty());
        let t = tail_of(&m, 4);
        assert_eq!(t.len(), 3);
        assert_eq!(text_of(&t[0]), "please fix src/lib.rs now");
    }

    #[test]
    fn match_levels_nest() {
        let read = |p: &str| Some(("Read".to_string(), json!({"file_path": p})));
        assert_eq!(match_levels(&read("/a/src/x.rs"), &read("src/x.rs")), [false, true, true, true]);
        assert_eq!(match_levels(&read("/a/src/x.rs"), &read("/a/src/x.rs")), [true, true, true, true]);
        assert_eq!(match_levels(&read("/a/src/x.rs"), &read("/a/src/y.rs")), [false, false, true, true]);
        let bash = |c: &str| Some(("Bash".to_string(), json!({"command": c})));
        assert_eq!(match_levels(&bash("git status"), &bash("cd /x && git status -s")), [true, true, true, true]);
        assert_eq!(match_levels(&bash("git status"), &bash("git log -3")), [false, true, true, true]);
        assert_eq!(match_levels(&bash("git status"), &read("/x")), [false, false, false, true]);
        assert_eq!(match_levels(&None, &None), [true; 4]);
        assert_eq!(match_levels(&None, &bash("ls")), [false; 4]);
        let ts = |q: &str| Some(("ToolSearch".to_string(), json!({"query": q})));
        assert_eq!(match_levels(&ts("select:WebFetch"), &ts("select:WebFetch,Read")), [false, true, true, true]);
    }

    #[test]
    fn sse_parses_text_and_tool_calls() {
        let body = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":5,\"cache_read_input_tokens\":100}}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"hi\"}}\n\n",
            "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"t\",\"name\":\"Bash\",\"input\":{}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"command\\\":\"}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"ls\\\"}\"}}\n\n",
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":7}}\n\n",
        );
        let r = parse_sse(body).unwrap();
        assert_eq!(r.stop, "tool_use");
        assert_eq!(r.content[0]["text"], "hi");
        assert_eq!(r.content[1]["input"]["command"], "ls");
        assert_eq!(r.usage["output_tokens"], 7);
        assert_eq!(r.usage["cache_read_input_tokens"], 100);
    }

    #[test]
    fn probes_blank_the_answer_and_drop_giveaways() {
        let window = vec![
            json!({"type": "user", "message": {"role": "user", "content": "run it against crosspost-worker-00011-ch4 again"}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [
                {"type": "text", "text": "Editing /repo/lib/payouts/core.ts now; core.ts holds it."}]}}),
        ];
        let wanted = vec!["crosspost-worker-00011-ch4".to_string(), "/repo/lib/payouts/core.ts".to_string()];
        let p = mine_probes(&wanted, &window, 10);
        assert_eq!(p.len(), 1, "the path's file name stays in its passage, so that probe is dropped");
        assert_eq!(p[0].cloze, "run it against ____ again");
        assert!(probe_correct("crosspost-worker-00011-ch4", "`crosspost-worker-00011-ch4`"));
        assert!(probe_correct("/repo/lib/payouts/core.ts", "lib/payouts/core.ts"));
        assert!(!probe_correct("abc-123456", ""));
    }

    #[test]
    fn the_endpoint_must_be_local() {
        std::env::set_var("RECOMPACT_EVAL_TOKEN", "t");
        std::env::set_var("RECOMPACT_EVAL_BASE_URL", "http://example.com:80");
        assert!(endpoint().is_err());
        std::env::set_var("RECOMPACT_EVAL_BASE_URL", "https://localhost:1");
        assert!(endpoint().is_err());
        std::env::set_var("RECOMPACT_EVAL_BASE_URL", "http://127.0.0.1:62896");
        assert!(endpoint().is_ok());
        std::env::remove_var("RECOMPACT_EVAL_BASE_URL");
        std::env::remove_var("RECOMPACT_EVAL_TOKEN");
    }

    #[test]
    fn capture_records_a_request_and_answers_it() {
        let cap = Capture::start().unwrap();
        let body = json!({"model": "m", "stream": true, "messages": [{"role": "user", "content": SENTINEL}]}).to_string();
        let mut s = TcpStream::connect(("127.0.0.1", cap.port)).unwrap();
        write!(s, "POST /v1/messages HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n{body}", body.len()).unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        assert!(out.contains("message_stop"));
        let r = parse_sse(out.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(r.content[0]["text"], "ok");
        assert_eq!(cap.bodies().len(), 1);
    }
}
