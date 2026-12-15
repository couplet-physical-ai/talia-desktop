//! Shared link protocol primitives used by the TALIA Band transport.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

const MAX_LINE: usize = 4096;

fn ids_base() -> String {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis());
    format!("{ms:x}")
}

static COUNTER: Mutex<u64> = Mutex::new(0);

pub(crate) fn fresh_id(prefix: &str) -> String {
    let mut n = COUNTER.lock().unwrap();
    *n += 1;
    format!("{prefix}-{}-{}", ids_base(), *n)
}

/// Whether an event has the expected protocol, device and boot identity and a newer sequence.
pub(crate) fn is_fresh_event(contract: &str, device_id: &str, boot_id: &str, last_seq: u64, event: &Value) -> bool {
    let text = |k: &str| event.get(k).and_then(Value::as_str);
    let same = |field: Option<&str>, known: &str| known.is_empty() || field == Some(known);
    let Some(seq) = event.get("event_seq").and_then(Value::as_u64) else { return false };
    text("contract") == Some(contract)
        && same(text("device_id"), device_id)
        && same(text("boot_id"), boot_id)
        && seq > last_seq
}

/// One connection's Band command channel and reply routing.
pub(crate) struct Link {
    pub(crate) outbox: Sender<String>,
    pub(crate) waiting: Arc<Mutex<HashMap<String, Sender<Value>>>>,
    pub(crate) device_id: String,
    pub(crate) connection_id: String,
    pub(crate) next_seq: u64,
    pub(crate) out_of_sync: bool,
}

pub(crate) struct LinkNames {
    pub(crate) name: &'static str,
    pub(crate) reconnect: &'static str,
}

pub(crate) enum RawReply {
    Accepted(Value),
    Denied(String),
}

/// Sends one ordered command on a Band link and waits for its response.
pub(crate) fn round_trip(
    link: &Mutex<Option<Link>>,
    contract: &str,
    names: &LinkNames,
    op: &str,
    session_id: Option<&str>,
    body: Value,
    timeout: Duration,
) -> anyhow::Result<RawReply> {
    let (rx, request_id) = {
        let mut guard = link.lock().unwrap();
        let current = guard.as_mut().ok_or_else(|| anyhow::anyhow!("{} is not connected", names.name))?;
        if current.out_of_sync {
            anyhow::bail!("{} link is out of sync after an unanswered command; {}", names.name, names.reconnect);
        }
        let request_id = fresh_id("talia");
        let command = json!({
            "contract": contract,
            "device_id": current.device_id,
            "connection_id": current.connection_id,
            "request_id": request_id,
            "seq": current.next_seq,
            "session_id": session_id,
            "op": op,
            "body": body,
        });
        let (tx, rx) = std::sync::mpsc::channel();
        current.waiting.lock().unwrap().insert(request_id.clone(), tx);
        current.outbox.send(json!({"type":"command", "command":command}).to_string())
            .map_err(|_| anyhow::anyhow!("{} link closed", names.name))?;
        (rx, request_id)
    };
    let reply = rx.recv_timeout(timeout);
    let mut guard = link.lock().unwrap();
    if let Some(current) = guard.as_mut() { current.waiting.lock().unwrap().remove(&request_id); }
    let Ok(reply) = reply else {
        if let Some(current) = guard.as_mut() { current.out_of_sync = true; }
        anyhow::bail!("{} did not answer {op}; its state is unresolved", names.name);
    };
    if reply.get("accepted").and_then(Value::as_bool) == Some(true) {
        if let Some(current) = guard.as_mut() { current.next_seq += 1; }
        Ok(RawReply::Accepted(reply.get("event").cloned().unwrap_or(Value::Null)))
    } else {
        Ok(RawReply::Denied(reply.get("code").and_then(Value::as_str).unwrap_or("denied").to_string()))
    }
}

/// Splits a byte stream into JSON lines, dropping oversized or malformed lines.
pub(crate) struct LineParser {
    buf: Vec<u8>,
    overflow: bool,
    limit: usize,
}

impl Default for LineParser {
    fn default() -> Self { Self::with_limit(MAX_LINE) }
}

impl LineParser {
    pub(crate) fn with_limit(limit: usize) -> Self { Self { buf: Vec::new(), overflow: false, limit } }

    pub(crate) fn push(&mut self, bytes: &[u8]) -> Vec<Value> {
        let mut out = Vec::new();
        for &byte in bytes {
            if byte == b'\n' {
                if !self.overflow {
                    if let Ok(value) = serde_json::from_slice::<Value>(&self.buf) { out.push(value); }
                }
                self.buf.clear();
                self.overflow = false;
            } else if self.buf.len() < self.limit {
                self.buf.push(byte);
            } else {
                self.overflow = true;
            }
        }
        out
    }
}

