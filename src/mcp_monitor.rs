use crate::store::{self, Reservation};
use crate::types::{Completion, Condition, Event, EventKind, Metadata};
use crate::{Request, supervise};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PROTOCOL_DEFAULT: &str = "2025-03-26";
const REQUEST_BYTES_MAX: usize = 512 * 1024;
const LOG_SLICE_MAX: usize = 64 * 1024;
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
const WAIT_TIMEOUT_MAX_MS: u64 = 120_000;
const YIELD_MAX_MS: u64 = 30_000;

static JOB_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Deserialize)]
struct RpcMessage {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum MonitorToolArgs {
    Run {
        command: String,
        #[serde(default)]
        cwd: Option<String>,
        #[serde(default = "default_yield_ms")]
        yield_ms: u64,
        #[serde(default = "default_timeout_seconds")]
        timeout_seconds: u32,
        #[serde(default)]
        conditions: Vec<Condition>,
        #[serde(default)]
        service: bool,
    },
    Wait {
        id: String,
        #[serde(default = "default_wait_ms")]
        timeout_ms: u64,
        #[serde(default)]
        after_sequence: u32,
        #[serde(default)]
        until: WaitTarget,
        #[serde(default = "default_tail_bytes")]
        tail_bytes: usize,
    },
    Status {
        id: String,
        #[serde(default = "default_tail_bytes")]
        tail_bytes: usize,
    },
    ReadLog {
        id: String,
        #[serde(default)]
        offset: u64,
        #[serde(default = "default_read_bytes")]
        max_bytes: usize,
        #[serde(default)]
        tail: bool,
    },
    Cancel {
        id: String,
    },
    List {},
}

#[derive(Debug, Default, Clone, Copy, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WaitTarget {
    #[default]
    AnyEvent,
    Ready,
    Failure,
    Completed,
}

fn default_yield_ms() -> u64 {
    2_000
}

fn default_timeout_seconds() -> u32 {
    1_800
}

fn default_wait_ms() -> u64 {
    30_000
}

fn default_tail_bytes() -> usize {
    4_096
}

fn default_read_bytes() -> usize {
    16_384
}

struct ManagedJob {
    id: String,
    directory: PathBuf,
    command_preview: String,
    service: bool,
    handle: Option<JoinHandle<()>>,
}

struct MonitorSession {
    state_root: PathBuf,
    shell: PathBuf,
    owner: String,
    jobs: HashMap<String, ManagedJob>,
    order: Vec<String>,
}

impl MonitorSession {
    fn new(state_root: PathBuf, shell: PathBuf) -> Self {
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut hasher = Sha256::new();
        hasher.update(format!("pi-monitor-mcp:{}:{now_ns}", std::process::id()));
        let owner = hex_lower(&hasher.finalize());
        Self {
            state_root,
            shell,
            owner,
            jobs: HashMap::new(),
            order: Vec::new(),
        }
    }

    fn next_job_id(&self) -> String {
        let seq = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let now_ns = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let mut hasher = Sha256::new();
        hasher.update(format!("{}:{seq}:{now_ns}", self.owner));
        let hex = hex_lower(&hasher.finalize());
        format!(
            "{}-{}-{}-{}-{}",
            &hex[0..8],
            &hex[8..12],
            &hex[12..16],
            &hex[16..20],
            &hex[20..32]
        )
    }

    fn shutdown(&mut self) {
        for job in self.jobs.values() {
            let _ = fs::write(job.directory.join("cancel"), b"shutdown\n");
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        for job in self.jobs.values_mut() {
            if let Some(handle) = job.handle.take() {
                while !handle.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(20));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl Drop for MonitorSession {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

fn default_state_root() -> PathBuf {
    if let Ok(path) = std::env::var("PI_MONITOR_STATE_DIR")
        && !path.trim().is_empty()
    {
        return PathBuf::from(path);
    }
    if let Ok(xdg) = std::env::var("XDG_STATE_HOME")
        && !xdg.trim().is_empty()
    {
        return PathBuf::from(xdg).join("pi-monitor");
    }
    if let Ok(home) = std::env::var("HOME")
        && !home.trim().is_empty()
    {
        return PathBuf::from(home).join(".local/state/pi-monitor");
    }
    PathBuf::from("/tmp/pi-monitor")
}

fn default_shell() -> PathBuf {
    if let Ok(shell) = std::env::var("PI_MONITOR_SHELL")
        && !shell.trim().is_empty()
    {
        return PathBuf::from(shell);
    }
    PathBuf::from("/bin/sh")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn command_preview(command: &str) -> String {
    command.chars().take(240).collect()
}

fn read_ring_log(directory: &Path, offset: u64, max_bytes: usize, tail: bool) -> io::Result<Value> {
    let clamped_max = max_bytes.clamp(1, LOG_SLICE_MAX);
    let ring_path = directory.join("log_ring.json");
    let (base_offset, split_offset) = if ring_path.is_file() {
        let ring: Value = store::read_json(&ring_path)?;
        (
            ring.get("base_offset").and_then(Value::as_u64).unwrap_or(0),
            ring.get("split_offset")
                .and_then(Value::as_u64)
                .unwrap_or(0),
        )
    } else {
        (0, 0)
    };

    let active_path = directory.join("output.log");
    let prev_path = directory.join("output.log.prev");
    let active_len = fs::metadata(&active_path).map_or(0, |m| m.len());
    let prev_len = fs::metadata(&prev_path).map_or(0, |m| m.len());
    let total_bytes = if split_offset > 0 {
        split_offset.saturating_add(active_len)
    } else {
        active_len
    };
    let effective_base = if split_offset > 0 && prev_len > 0 {
        base_offset
    } else if split_offset > 0 {
        split_offset
    } else {
        0
    };

    let start = if tail {
        total_bytes
            .saturating_sub(clamped_max as u64)
            .max(effective_base)
    } else {
        offset.max(effective_base).min(total_bytes)
    };
    let end = start.saturating_add(clamped_max as u64).min(total_bytes);
    let mut buf = Vec::with_capacity((end - start) as usize);

    if split_offset > 0 && prev_len > 0 && start < split_offset {
        let prev_start = start.saturating_sub(base_offset);
        let prev_end = end.min(split_offset).saturating_sub(base_offset);
        if prev_end > prev_start
            && let Ok(mut file) = File::open(&prev_path)
            && file.seek(SeekFrom::Start(prev_start)).is_ok()
        {
            let mut part = vec![0u8; (prev_end - prev_start) as usize];
            if let Ok(n) = file.read(&mut part) {
                buf.extend_from_slice(&part[..n]);
            }
        }
    }
    if end > split_offset {
        let act_start = start.saturating_sub(split_offset);
        let act_end = end.saturating_sub(split_offset);
        if act_end > act_start
            && let Ok(mut file) = File::open(&active_path)
            && file.seek(SeekFrom::Start(act_start)).is_ok()
        {
            let mut part = vec![0u8; (act_end - act_start) as usize];
            if let Ok(n) = file.read(&mut part) {
                buf.extend_from_slice(&part[..n]);
            }
        }
    }

    let next_offset = start.saturating_add(buf.len() as u64);
    let text = String::from_utf8_lossy(&buf).into_owned();
    Ok(json!({
        "offset": start,
        "next_offset": next_offset,
        "total_bytes": total_bytes,
        "earliest_available_offset": effective_base,
        "truncated_before": effective_base > 0 && offset < effective_base && !tail,
        "text": text
    }))
}

fn event_matches_target(event: &Event, target: WaitTarget) -> bool {
    match target {
        WaitTarget::AnyEvent => event.kind != EventKind::Started,
        WaitTarget::Ready => matches!(event.kind, EventKind::Ready | EventKind::Completed),
        WaitTarget::Failure => matches!(event.kind, EventKind::Failure | EventKind::Completed),
        WaitTarget::Completed => event.kind == EventKind::Completed,
    }
}

fn read_events_jsonl(directory: &Path) -> io::Result<Vec<Event>> {
    let path = directory.join("events.jsonl");
    if !path.is_file() {
        return Ok(Vec::new());
    }
    let mut bytes = Vec::new();
    File::open(&path)?
        .take(store::JOURNAL_BYTES_MAX + 1)
        .read_to_end(&mut bytes)?;
    let committed = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |index| index + 1);
    let mut events = Vec::new();
    for line in bytes[..committed]
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.is_empty())
    {
        if let Ok(event) = serde_json::from_slice::<Event>(line) {
            events.push(event);
        }
    }
    Ok(events)
}

fn inspect_summary(
    job: &ManagedJob,
    after_sequence: u32,
    tail_bytes: usize,
) -> io::Result<(bool, Vec<Event>, Option<Completion>, Value)> {
    let all_events = read_events_jsonl(&job.directory)?;
    let comp_path = job.directory.join("completion.json");
    let completion = if comp_path.is_file() {
        store::read_json::<Completion>(&comp_path).ok()
    } else {
        all_events.last().and_then(|e| e.completion.clone())
    };
    let events: Vec<Event> = all_events
        .into_iter()
        .filter(|e| e.sequence > after_sequence)
        .collect();
    let thread_alive = job.handle.as_ref().is_some_and(|h| !h.is_finished());
    let running = thread_alive && completion.is_none();
    let tail_val = if tail_bytes > 0 {
        read_ring_log(&job.directory, 0, tail_bytes, true).unwrap_or_else(|_| json!({"text": ""}))
    } else {
        json!({"text": ""})
    };
    Ok((running, events, completion, tail_val))
}

fn tool_definitions() -> Value {
    let schema: Value = serde_json::from_str(
        r#"{
          "type": "object",
          "properties": {
            "operation": {
              "type": "string",
              "enum": ["run", "wait", "status", "read_log", "cancel", "list"],
              "description": "Operation to perform."
            },
            "command": { "type": "string", "description": "Shell command to execute (for run)." },
            "cwd": { "type": "string", "description": "Working directory (for run, defaults to cwd)." },
            "yield_ms": { "type": "integer", "minimum": 0, "maximum": 30000, "description": "Milliseconds to wait for completion or a condition event before returning (default 2000)." },
            "timeout_seconds": { "type": "integer", "minimum": 1, "maximum": 86400, "description": "Hard command timeout in seconds (default 1800)." },
            "service": { "type": "boolean", "description": "Use a dedicated service slot for a long-running server/daemon (default false)." },
            "conditions": {
              "type": "array",
              "description": "Optional streaming regex/literal ready or failure conditions that wake wait immediately.",
              "items": {
                "type": "object",
                "properties": {
                  "id": { "type": "string" },
                  "kind": { "type": "string", "enum": ["ready", "failure"] },
                  "pattern": { "type": "string" },
                  "mode": { "type": "string", "enum": ["literal", "regex"] },
                  "stream": { "type": "string", "enum": ["either", "stdout", "stderr"] },
                  "reset": { "type": "string" }
                },
                "required": ["id", "kind", "pattern"]
              }
            },
            "id": { "type": "string", "description": "Job id returned by run (for wait/status/read_log/cancel)." },
            "timeout_ms": { "type": "integer", "minimum": 0, "maximum": 120000, "description": "Max wait duration in ms (default 30000)." },
            "after_sequence": { "type": "integer", "minimum": 0, "description": "Wait for events strictly after this sequence number." },
            "until": { "type": "string", "enum": ["any_event", "ready", "failure", "completed"], "description": "Condition to wake wait on (default any_event)." },
            "tail_bytes": { "type": "integer", "minimum": 0, "maximum": 65536, "description": "Trailing log bytes to include in status/wait (default 4096)." },
            "offset": { "type": "integer", "minimum": 0, "description": "Byte offset for read_log." },
            "max_bytes": { "type": "integer", "minimum": 1, "maximum": 65536, "description": "Max bytes for read_log (default 16384)." },
            "tail": { "type": "boolean", "description": "If true, read the last max_bytes of the rolling log." }
          },
          "required": ["operation"]
        }"#,
    )
    .unwrap_or_else(|_| json!({ "type": "object" }));

    json!({
        "tools": [
            {
                "name": "monitor",
                "description": "Supervise long-running commands, builds, tests, and dev servers with condition-driven regex/literal ready/failure waiting, durable 8 MiB rolling ring-buffered logs, and clean process-group teardown. Prefer over manage_task status polling loops.",
                "inputSchema": schema
            }
        ]
    })
}

fn dispatch_tool(session: &mut MonitorSession, args: Value) -> Result<Value, String> {
    let parsed: MonitorToolArgs = serde_json::from_value(args)
        .map_err(|error| format!("Invalid monitor arguments: {error}"))?;
    match parsed {
        MonitorToolArgs::Run {
            command,
            cwd,
            yield_ms,
            timeout_seconds,
            conditions,
            service,
        } => {
            if command.trim().is_empty() || command.len() > 8192 {
                return Err("command must be 1..8192 bytes".into());
            }
            let cwd_path = match cwd.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                Some(path) => PathBuf::from(path),
                None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            };
            let id = session.next_job_id();
            let preview = command_preview(&command);
            let metadata = Metadata {
                service,
                format_version: 1,
                id: id.clone(),
                owner: session.owner.clone(),
                command_preview: preview.clone(),
                created_ms: now_ms(),
                conditions: conditions.clone(),
            };
            let acked: Vec<String> = session.order.clone();
            let reserved = store::reserve(Reservation {
                root: session.state_root.clone(),
                metadata,
                acknowledged: acked,
            })
            .map_err(|error| format!("Reserve failed: {error}"))?;
            if reserved.get("kind").and_then(Value::as_str) != Some("reserved") {
                return Err(reserved
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("Monitor slot/retention reservation failed")
                    .to_owned());
            }
            let directory = PathBuf::from(
                reserved
                    .get("directory")
                    .and_then(Value::as_str)
                    .ok_or_else(|| "Missing reserved directory".to_owned())?,
            );
            let request = Request {
                shell: session.shell.clone(),
                command,
                cwd: cwd_path,
                log_path: directory.join("output.log"),
                timeout_seconds: timeout_seconds.clamp(1, 86_400),
                conditions,
                service,
                slots_dir: session.state_root.join("slots"),
            };
            let handle = thread::spawn(move || {
                let _ = supervise(request);
            });
            session.jobs.insert(
                id.clone(),
                ManagedJob {
                    id: id.clone(),
                    directory,
                    command_preview: preview,
                    service,
                    handle: Some(handle),
                },
            );
            session.order.push(id.clone());

            let job = session
                .jobs
                .get(&id)
                .ok_or_else(|| "Missing newly created job".to_owned())?;
            let deadline = Instant::now() + Duration::from_millis(yield_ms.min(YIELD_MAX_MS));
            loop {
                if let Ok((running, events, completion, tail)) = inspect_summary(job, 0, 4_096) {
                    let triggered = completion.is_some()
                        || events
                            .iter()
                            .any(|e| event_matches_target(e, WaitTarget::AnyEvent));
                    if triggered || Instant::now() >= deadline {
                        let last_seq = events.last().map_or(0, |e| e.sequence);
                        return Ok(json!({
                            "id": id,
                            "running": running,
                            "service": job.service,
                            "command_preview": job.command_preview,
                            "last_sequence": last_seq,
                            "events": events,
                            "completion": completion,
                            "log_total_bytes": tail.get("total_bytes").and_then(Value::as_u64).unwrap_or(0),
                            "log_tail": tail.get("text").and_then(Value::as_str).unwrap_or("")
                        }));
                    }
                }
                thread::sleep(WAIT_POLL_INTERVAL);
            }
        }
        MonitorToolArgs::Wait {
            id,
            timeout_ms,
            after_sequence,
            until,
            tail_bytes,
        } => {
            let job = session
                .jobs
                .get(&id)
                .ok_or_else(|| format!("Unknown monitor job id: {id}"))?;
            let deadline =
                Instant::now() + Duration::from_millis(timeout_ms.min(WAIT_TIMEOUT_MAX_MS));
            loop {
                let (running, events, completion, tail) =
                    inspect_summary(job, after_sequence, tail_bytes)
                        .map_err(|error| format!("Inspect failed: {error}"))?;
                let matched =
                    completion.is_some() || events.iter().any(|e| event_matches_target(e, until));
                let timed_out = !matched && Instant::now() >= deadline;
                if matched || timed_out {
                    let last_seq = events.last().map_or(after_sequence, |e| e.sequence);
                    return Ok(json!({
                        "id": id,
                        "running": running,
                        "timed_out": timed_out,
                        "last_sequence": last_seq,
                        "events": events,
                        "completion": completion,
                        "log_total_bytes": tail.get("total_bytes").and_then(Value::as_u64).unwrap_or(0),
                        "log_tail": tail.get("text").and_then(Value::as_str).unwrap_or("")
                    }));
                }
                thread::sleep(WAIT_POLL_INTERVAL);
            }
        }
        MonitorToolArgs::Status { id, tail_bytes } => {
            let job = session
                .jobs
                .get(&id)
                .ok_or_else(|| format!("Unknown monitor job id: {id}"))?;
            let (running, events, completion, tail) = inspect_summary(job, 0, tail_bytes)
                .map_err(|error| format!("Inspect failed: {error}"))?;
            let last_seq = events.last().map_or(0, |e| e.sequence);
            Ok(json!({
                "id": id,
                "running": running,
                "service": job.service,
                "command_preview": job.command_preview,
                "last_sequence": last_seq,
                "events": events,
                "completion": completion,
                "log_total_bytes": tail.get("total_bytes").and_then(Value::as_u64).unwrap_or(0),
                "log_tail": tail.get("text").and_then(Value::as_str).unwrap_or("")
            }))
        }
        MonitorToolArgs::ReadLog {
            id,
            offset,
            max_bytes,
            tail,
        } => {
            let job = session
                .jobs
                .get(&id)
                .ok_or_else(|| format!("Unknown monitor job id: {id}"))?;
            read_ring_log(&job.directory, offset, max_bytes, tail)
                .map_err(|error| format!("Read log failed: {error}"))
        }
        MonitorToolArgs::Cancel { id } => {
            let job = session
                .jobs
                .get(&id)
                .ok_or_else(|| format!("Unknown monitor job id: {id}"))?;
            fs::write(job.directory.join("cancel"), b"cancel\n")
                .map_err(|error| format!("Cancel failed: {error}"))?;
            let deadline = Instant::now() + Duration::from_millis(1_500);
            loop {
                let (running, events, completion, tail) = inspect_summary(job, 0, 2_048)
                    .map_err(|error| format!("Inspect failed: {error}"))?;
                if !running || completion.is_some() || Instant::now() >= deadline {
                    return Ok(json!({
                        "id": id,
                        "running": running,
                        "events": events,
                        "completion": completion,
                        "log_tail": tail.get("text").and_then(Value::as_str).unwrap_or("")
                    }));
                }
                thread::sleep(WAIT_POLL_INTERVAL);
            }
        }
        MonitorToolArgs::List {} => {
            let mut items = Vec::with_capacity(session.order.len());
            for id in &session.order {
                if let Some(job) = session.jobs.get(id)
                    && let Ok((running, events, completion, tail)) = inspect_summary(job, 0, 0)
                {
                    items.push(json!({
                        "id": job.id,
                        "running": running,
                        "service": job.service,
                        "command_preview": job.command_preview,
                        "last_sequence": events.last().map_or(0, |e| e.sequence),
                        "last_event": events.last().map(|e| e.kind),
                        "completion": completion,
                        "log_total_bytes": tail.get("total_bytes").and_then(Value::as_u64).unwrap_or(0)
                    }));
                }
            }
            Ok(json!({ "jobs": items }))
        }
    }
}

fn handle_mcp_line(session: &mut MonitorSession, line: &[u8]) -> Option<Value> {
    let trimmed = line
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .map_or(&[][..], |start| &line[start..]);
    if trimmed.is_empty() {
        return None;
    }
    let message: RpcMessage = match serde_json::from_slice(trimmed) {
        Ok(msg) => msg,
        Err(error) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {error}") }
            }));
        }
    };
    let id = message.id?;
    let method = message.method.as_deref().unwrap_or("");
    let reply = match method {
        "initialize" => {
            let protocol = message
                .params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(PROTOCOL_DEFAULT);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": protocol,
                    "capabilities": { "tools": {} },
                    "serverInfo": { "name": "pi-monitor", "version": env!("CARGO_PKG_VERSION") }
                }
            })
        }
        "ping" => json!({ "jsonrpc": "2.0", "id": id, "result": {} }),
        "tools/list" => json!({ "jsonrpc": "2.0", "id": id, "result": tool_definitions() }),
        "tools/call" => {
            let name = message
                .params
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("");
            if name != "monitor" {
                json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": format!("Unknown tool: {name}") }
                })
            } else {
                let args = message
                    .params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let started = Instant::now();
                match dispatch_tool(session, args) {
                    Ok(mut value) => {
                        let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                        if let Some(obj) = value.as_object_mut() {
                            obj.insert(
                                "elapsed_ms".into(),
                                json!((elapsed_ms * 10.0).round() / 10.0),
                            );
                        }
                        let text = serde_json::to_string_pretty(&value)
                            .unwrap_or_else(|_| value.to_string());
                        json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "content": [{ "type": "text", "text": text }],
                                "isError": false
                            }
                        })
                    }
                    Err(error) => json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": error }],
                            "isError": true
                        }
                    }),
                }
            }
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {method}") }
        }),
    };
    Some(reply)
}

pub(crate) fn serve_mcp() -> io::Result<()> {
    let mut session = MonitorSession::new(default_state_root(), default_shell());
    let mut reader = BufReader::new(io::stdin().lock());
    let mut stdout = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let read = reader
            .by_ref()
            .take((REQUEST_BYTES_MAX + 1) as u64)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            break;
        }
        let reply = if read > REQUEST_BYTES_MAX || line.last() != Some(&b'\n') {
            Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32600, "message": "Request exceeds 512 KiB" }
            }))
        } else {
            handle_mcp_line(&mut session, &line)
        };
        if let Some(reply) = reply {
            serde_json::to_writer(&mut stdout, &reply)?;
            stdout.write_all(b"\n")?;
            stdout.flush()?;
        }
    }
    session.shutdown();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_monitor_run_condition_wait_read_log_and_cancel()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let mut session = MonitorSession::new(dir.path().to_path_buf(), default_shell());

        let init = handle_mcp_line(
            &mut session,
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        )
        .ok_or("missing init")?;
        assert_eq!(init["result"]["serverInfo"]["name"], "pi-monitor");

        let list = handle_mcp_line(
            &mut session,
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .ok_or("missing list")?;
        assert_eq!(list["result"]["tools"][0]["name"], "monitor");

        // Run a command with a ready condition and wait for it to trigger cleanly.
        let run_res = dispatch_tool(
            &mut session,
            json!({
                "operation": "run",
                "command": "echo 'booting'; sleep 0.05; echo 'READY:8080'; sleep 5",
                "yield_ms": 2000,
                "conditions": [
                    { "id": "ready", "kind": "ready", "pattern": "READY:[0-9]+", "mode": "regex" }
                ]
            }),
        )?;
        let id = run_res["id"].as_str().ok_or("missing job id")?.to_owned();
        assert_eq!(run_res["running"], true);
        assert!(
            run_res["events"]
                .as_array()
                .ok_or("events")?
                .iter()
                .any(|e| e["kind"] == "ready")
        );

        let log = dispatch_tool(
            &mut session,
            json!({ "operation": "read_log", "id": id, "offset": 0, "max_bytes": 1024 }),
        )?;
        assert!(log["text"].as_str().unwrap_or("").contains("READY:8080"));

        let cancelled = dispatch_tool(&mut session, json!({ "operation": "cancel", "id": id }))?;
        assert_eq!(cancelled["running"], false);

        let jobs = dispatch_tool(&mut session, json!({ "operation": "list" }))?;
        assert_eq!(jobs["jobs"].as_array().ok_or("jobs")?.len(), 1);
        Ok(())
    }
}
