use super::{CdpSession, IDLE_REAP_SECONDS, REQUEST_BYTES_MAX, Request, StdinMsg, dispatch};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

const PROTOCOL_DEFAULT: &str = "2025-03-26";

#[derive(Debug, Deserialize)]
struct RpcMessage {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Value,
}

const ALL_SCHEMA_FIELDS: &[&str] = &[
    "operation",
    "url",
    "wait_ms",
    "wait_until",
    "snapshot",
    "format",
    "main_only",
    "include_images",
    "max_chars",
    "chromium",
    "cdp_url",
    "profile_dir",
    "block_ads",
    "auto_dismiss_dialogs",
    "humanize",
    "enable_console",
    "allow_file",
    "block_private_networks",
    "allowed_origins",
    "ignore_https_errors",
    "spec",
    "limit",
    "ref",
    "selector",
    "force",
    "observe",
    "text",
    "secret_env",
    "submit",
    "value",
    "label",
    "checked",
    "key",
    "delta_x",
    "delta_y",
    "ms",
    "timeout_ms",
    "expression",
    "full_page",
    "annotate",
    "path",
    "landscape",
    "print_background",
    "scale",
    "page_ranges",
    "clear",
    "action",
    "url_pattern",
    "mode",
    "status",
    "body",
    "content_type",
    "headers",
    "request_id",
    "max_bytes",
    "urls",
    "cookies",
    "name",
    "domain",
    "files",
    "accept",
    "prompt_text",
    "target_id",
    "ignore_cache",
    "width",
    "height",
    "mobile",
    "steps",
];

const OPTIONAL_NONEMPTY_STRINGS: &[&str] = &[
    "cdp_url",
    "profile_dir",
    "ref",
    "selector",
    "secret_env",
    "value",
    "label",
    "prompt_text",
    "page_ranges",
    "url_pattern",
    "content_type",
    "name",
    "domain",
    "format",
    "wait_until",
    "action",
    "mode",
];

fn allowed_fields(operation: &str) -> Option<&'static [&'static str]> {
    Some(match operation {
        "navigate" => &[
            "operation",
            "url",
            "wait_ms",
            "wait_until",
            "snapshot",
            "format",
            "main_only",
            "max_chars",
            "chromium",
            "cdp_url",
            "profile_dir",
            "block_ads",
            "auto_dismiss_dialogs",
            "humanize",
            "enable_console",
            "allow_file",
            "block_private_networks",
            "allowed_origins",
            "ignore_https_errors",
        ],
        "snapshot" => &[
            "operation",
            "max_chars",
            "format",
            "main_only",
            "include_images",
        ],
        "extract" => &["operation", "spec"],
        "links" | "tables" => &["operation", "limit"],
        "metadata" | "tabs" | "back" | "forward" | "frames" | "close" => &["operation"],
        "click" => &["operation", "ref", "selector", "force", "observe"],
        "hover" => &["operation", "ref", "selector"],
        "type" | "fill" => &[
            "operation",
            "ref",
            "selector",
            "text",
            "secret_env",
            "submit",
            "observe",
        ],
        "select" => &["operation", "ref", "selector", "value", "label", "observe"],
        "check" => &[
            "operation",
            "ref",
            "selector",
            "checked",
            "force",
            "observe",
        ],
        "press_key" => &["operation", "key", "observe"],
        "scroll" => &["operation", "ref", "selector", "delta_x", "delta_y"],
        "wait" => &["operation", "selector", "text", "ms", "timeout_ms"],
        "eval" => &["operation", "expression", "timeout_ms"],
        "screenshot" => &["operation", "full_page", "ref", "selector", "annotate"],
        "pdf" => &[
            "operation",
            "path",
            "landscape",
            "print_background",
            "scale",
            "page_ranges",
        ],
        "downloads" => &["operation", "wait_ms", "clear"],
        "route" => &[
            "operation",
            "action",
            "url_pattern",
            "mode",
            "status",
            "body",
            "content_type",
            "headers",
        ],
        "console" | "network" => &["operation", "clear"],
        "network_body" => &["operation", "request_id", "max_bytes"],
        "cookies" => &[
            "operation",
            "action",
            "urls",
            "cookies",
            "name",
            "url",
            "domain",
            "path",
        ],
        "upload" => &["operation", "ref", "selector", "files", "observe"],
        "dialog" => &["operation", "accept", "prompt_text"],
        "new_tab" => &["operation", "url"],
        "switch_tab" | "close_tab" => &["operation", "target_id"],
        "reload" => &["operation", "ignore_cache"],
        "viewport" => &["operation", "width", "height", "mobile"],
        "actions" => &["operation", "steps"],
        _ => return None,
    })
}

fn resolve_local_path(raw: &str) -> String {
    let path = Path::new(raw);
    if path.is_absolute() {
        raw.to_owned()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
            .to_string_lossy()
            .into_owned()
    }
}

/// Normalize flat-schema tool arguments: strip sibling-operation defaults while preserving
/// truly unknown typo fields so `Request` deserialization still rejects typos.
pub(crate) fn normalize_browser_args(raw: Value) -> Value {
    let Value::Object(map) = raw else {
        return raw;
    };
    let op = map
        .get("operation")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let allowed = allowed_fields(&op);
    let mut out = Map::new();
    for (key, value) in map {
        if value.is_null() {
            continue;
        }
        if let Some(allowed) = allowed
            && ALL_SCHEMA_FIELDS.contains(&key.as_str())
            && !allowed.contains(&key.as_str())
        {
            continue;
        }
        if value.as_str() == Some("") && OPTIONAL_NONEMPTY_STRINGS.contains(&key.as_str()) {
            continue;
        }
        if op == "wait" && key == "text" && value.as_str() == Some("") {
            continue;
        }
        if op == "cookies" && (key == "url" || key == "path") && value.as_str() == Some("") {
            continue;
        }
        if (op == "navigate" || op == "snapshot") && key == "max_chars" && value.as_u64() == Some(0)
        {
            continue;
        }
        out.insert(key, value);
    }
    if op == "wait"
        && out.get("ms").and_then(Value::as_u64) == Some(0)
        && (out.contains_key("selector") || out.contains_key("text"))
    {
        out.remove("ms");
    }
    if op == "upload"
        && let Some(Value::Array(files)) = out.get_mut("files")
    {
        for item in files.iter_mut() {
            if let Some(s) = item.as_str() {
                *item = Value::String(resolve_local_path(s));
            }
        }
    }
    if op == "pdf"
        && let Some(path) = out.get("path").and_then(Value::as_str).map(str::to_owned)
    {
        out.insert("path".to_owned(), Value::String(resolve_local_path(&path)));
    }
    if op == "actions"
        && let Some(Value::Array(steps)) = out.get_mut("steps")
    {
        for step in steps.iter_mut() {
            let taken = std::mem::replace(step, Value::Null);
            *step = normalize_browser_args(taken);
        }
    }
    Value::Object(out)
}

fn format_mcp_browser_result(mut value: Value, elapsed_ms: f64) -> Value {
    let kind = value
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    if kind == "screenshot" {
        let mut content = Vec::new();
        let summary = match value.get("annotated").and_then(Value::as_u64) {
            Some(annotated) => {
                format!("Annotated {annotated} interactive refs on screenshot ({elapsed_ms:.1}ms).")
            }
            None => format!("Captured screenshot ({elapsed_ms:.1}ms)."),
        };
        content.push(json!({ "type": "text", "text": summary }));
        content.push(json!({
            "type": "image",
            "data": value.get("data").and_then(Value::as_str).unwrap_or(""),
            "mimeType": value.get("mimeType").and_then(Value::as_str).unwrap_or("image/png"),
        }));
        return json!({ "content": content, "isError": false });
    }
    if kind == "actions"
        && value.pointer("/result/kind").and_then(Value::as_str) == Some("screenshot")
    {
        let completed = value.get("completed").and_then(Value::as_u64).unwrap_or(0);
        return json!({
            "content": [
                { "type": "text", "text": format!("Completed {completed} actions ({elapsed_ms:.1}ms).") },
                {
                    "type": "image",
                    "data": value.pointer("/result/data").and_then(Value::as_str).unwrap_or(""),
                    "mimeType": value.pointer("/result/mimeType").and_then(Value::as_str).unwrap_or("image/png"),
                }
            ],
            "isError": false,
        });
    }
    let text = if kind == "snapshot" {
        let body = value.get("text").and_then(Value::as_str).unwrap_or("");
        let suffix = if value.get("truncated").and_then(Value::as_bool) == Some(true) {
            "\n\n[truncated]"
        } else {
            ""
        };
        format!("[elapsed_ms: {elapsed_ms:.1}]\n{body}{suffix}")
    } else if kind == "navigated"
        && let Some(snap) = value.get("snapshot")
    {
        let body = snap.get("text").and_then(Value::as_str).unwrap_or("");
        let suffix = if snap.get("truncated").and_then(Value::as_bool) == Some(true) {
            "\n\n[truncated]"
        } else {
            ""
        };
        format!("[elapsed_ms: {elapsed_ms:.1}]\n{body}{suffix}")
    } else if kind == "actions"
        && value.pointer("/result/kind").and_then(Value::as_str) == Some("snapshot")
    {
        let completed = value.get("completed").and_then(Value::as_u64).unwrap_or(0);
        let body = value
            .pointer("/result/text")
            .and_then(Value::as_str)
            .unwrap_or("");
        let suffix = if value.pointer("/result/truncated").and_then(Value::as_bool) == Some(true) {
            "\n\n[truncated]"
        } else {
            ""
        };
        format!("Completed {completed} actions ({elapsed_ms:.1}ms).\n\n{body}{suffix}")
    } else {
        if let Some(obj) = value.as_object_mut() {
            obj.insert(
                "elapsed_ms".to_owned(),
                json!((elapsed_ms * 10.0).round() / 10.0),
            );
        }
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| value.to_string())
    };
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
}

fn tool_definitions() -> Value {
    serde_json::from_str(
        r#"{
  "tools": [
    {
      "name": "browser",
      "description": "Control headless Chromium over Chrome DevTools Protocol (CDP) with isolated-world Markdown/main_only snapshots, accessibility refs (e1, e2...) across main page and cross-origin iframes, element-clipped and Set-of-Mark annotated screenshots (returned as images), PDF export, downloads, Fetch request routing (block/mock/headers), declarative JSON extract, links/tables/metadata, settled SPA waits, click hit-testing, action DOM/network deltas, form controls (fill/select/check/upload), cookies, secret_env redaction, compound actions, network response bodies, ignore_https_errors for self-signed dev certs, tabs, and iframes. Call close when finished.",
      "inputSchema": {
        "type": "object",
        "properties": {
          "operation": {
            "type": "string",
            "enum": [
              "navigate", "snapshot", "extract", "links", "tables", "metadata",
              "click", "hover", "type", "fill", "select", "check", "press_key",
              "scroll", "wait", "eval", "screenshot", "pdf", "downloads", "route",
              "console", "network", "network_body", "cookies", "upload", "dialog",
              "tabs", "new_tab", "switch_tab", "close_tab", "back", "forward",
              "reload", "viewport", "frames", "actions", "close"
            ],
            "description": "navigate: url, wait_ms, wait_until, snapshot, format, main_only, max_chars, ignore_https_errors, cdp_url, profile_dir, block_ads, auto_dismiss_dialogs, humanize, enable_console, allow_file, block_private_networks, allowed_origins. snapshot: format, main_only, include_images, max_chars. extract: spec. links/tables: limit. click/hover/check: ref/selector, force, observe, checked. type/fill: ref/selector, text or secret_env, submit, observe. select: ref/selector, value or label, observe. upload: ref/selector, files, observe. press_key: key, observe. scroll: ref/selector, delta_x, delta_y. wait: selector, text, ms, timeout_ms. eval: expression, timeout_ms. screenshot: full_page, ref/selector, annotate. pdf: path, landscape, print_background, scale, page_ranges. downloads: wait_ms, clear. route: action (add|list|clear), url_pattern, mode (block|mock|headers), status, body, content_type, headers. console/network: clear. network_body: request_id, max_bytes. cookies: action (get|set|delete|clear), urls, cookies, name, url, domain, path. dialog: accept, prompt_text. new_tab: url. switch_tab/close_tab: target_id. reload: ignore_cache. viewport: width, height, mobile. actions: steps. metadata/tabs/back/forward/frames/close: no extra fields."
          },
          "url": { "type": "string" },
          "wait_ms": { "type": "integer", "minimum": 0, "maximum": 30000 },
          "wait_until": { "type": "string", "enum": ["settled", "load", "domcontentloaded", "none"] },
          "snapshot": { "type": "boolean" },
          "format": { "type": "string", "enum": ["markdown", "text"] },
          "main_only": { "type": "boolean" },
          "include_images": { "type": "boolean" },
          "cdp_url": { "type": "string" },
          "profile_dir": { "type": "string" },
          "block_ads": { "type": "boolean" },
          "auto_dismiss_dialogs": { "type": "boolean" },
          "humanize": { "type": "boolean" },
          "enable_console": { "type": "boolean" },
          "allow_file": { "type": "boolean" },
          "block_private_networks": { "type": "boolean" },
          "allowed_origins": { "type": "array", "items": { "type": "string" } },
          "ignore_https_errors": { "type": "boolean", "description": "Ignore TLS certificate errors (self-signed/local/Tailscale HTTPS)" },
          "max_chars": { "type": "integer", "minimum": 256, "maximum": 32000 },
          "max_bytes": { "type": "integer", "minimum": 256, "maximum": 65536 },
          "limit": { "type": "integer", "minimum": 1, "maximum": 1000 },
          "spec": { "description": "Declarative CSS selector JSON spec for extract" },
          "ref": { "type": "string", "description": "Accessibility ref from snapshot (e.g. e1)" },
          "selector": { "type": "string" },
          "text": { "type": "string" },
          "secret_env": { "type": "string" },
          "value": { "type": "string" },
          "label": { "type": "string" },
          "checked": { "type": "boolean" },
          "force": { "type": "boolean" },
          "observe": { "type": "boolean" },
          "submit": { "type": "boolean" },
          "key": { "type": "string" },
          "ignore_cache": { "type": "boolean" },
          "width": { "type": "integer", "minimum": 320, "maximum": 3840 },
          "height": { "type": "integer", "minimum": 240, "maximum": 2160 },
          "mobile": { "type": "boolean" },
          "delta_x": { "type": "number" },
          "delta_y": { "type": "number" },
          "ms": { "type": "integer", "minimum": 0, "maximum": 30000 },
          "timeout_ms": { "type": "integer", "minimum": 100, "maximum": 120000 },
          "expression": { "type": "string" },
          "full_page": { "type": "boolean" },
          "annotate": { "type": "boolean" },
          "landscape": { "type": "boolean" },
          "print_background": { "type": "boolean" },
          "scale": { "type": "number", "minimum": 0.1, "maximum": 2.0 },
          "page_ranges": { "type": "string" },
          "url_pattern": { "type": "string" },
          "mode": { "type": "string", "enum": ["block", "mock", "headers"] },
          "status": { "type": "integer", "minimum": 100, "maximum": 599 },
          "body": { "type": "string" },
          "content_type": { "type": "string" },
          "headers": { "type": "object", "additionalProperties": { "type": "string" } },
          "clear": { "type": "boolean" },
          "request_id": { "type": "string" },
          "action": { "type": "string", "enum": ["get", "set", "delete", "clear", "add", "list"] },
          "urls": { "type": "array", "items": { "type": "string" } },
          "cookies": { "type": "array", "items": { "type": "object" } },
          "name": { "type": "string" },
          "domain": { "type": "string" },
          "path": { "type": "string" },
          "files": { "type": "array", "items": { "type": "string" } },
          "accept": { "type": "boolean" },
          "prompt_text": { "type": "string" },
          "target_id": { "type": "string" },
          "steps": { "type": "array", "items": { "type": "object" } }
        },
        "required": ["operation"]
      }
    }
  ]
}"#,
    )
    .unwrap_or_else(|_| json!({ "tools": [] }))
}

pub(crate) fn handle_mcp_line(session: &mut Option<CdpSession>, line: &[u8]) -> Option<Value> {
    let trimmed = std::str::from_utf8(line).ok()?.trim();
    if trimmed.is_empty() {
        return None;
    }
    let message: RpcMessage = match serde_json::from_str(trimmed) {
        Ok(msg) => msg,
        Err(error) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("Parse error: {error}") }
            }));
        }
    };
    let id = match message.id {
        Some(id) if !id.is_null() => id,
        _ => return None,
    };
    let Some(method) = message.method.as_deref() else {
        return Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32600, "message": "Invalid Request: missing method" }
        }));
    };
    match method {
        "initialize" => {
            let negotiated = message
                .params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
                .unwrap_or(PROTOCOL_DEFAULT);
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": negotiated,
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "pi-browser",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }
            }))
        }
        "ping" => Some(json!({ "jsonrpc": "2.0", "id": id, "result": {} })),
        "tools/list" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": tool_definitions(),
        })),
        "tools/call" => {
            let Some(name) = message.params.get("name").and_then(Value::as_str) else {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": "Missing tool name" }
                }));
            };
            if name != "browser" {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32602, "message": format!("Unknown tool: {name}") }
                }));
            }
            let raw_args = message
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let started = Instant::now();
            let normalized = normalize_browser_args(raw_args);
            let result = serde_json::from_value::<Request>(normalized)
                .map_err(io::Error::other)
                .and_then(|request| dispatch(session, request, 0));
            let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
            match result {
                Ok(mut value) => {
                    if let Some(active) = session.as_ref() {
                        active.redact_value(&mut value);
                    }
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": format_mcp_browser_result(value, elapsed_ms),
                    }))
                }
                Err(error) => {
                    if matches!(
                        error.kind(),
                        io::ErrorKind::BrokenPipe
                            | io::ErrorKind::UnexpectedEof
                            | io::ErrorKind::ConnectionReset
                            | io::ErrorKind::ConnectionAborted
                            | io::ErrorKind::NotConnected
                            | io::ErrorKind::WouldBlock
                    ) {
                        session.take();
                    }
                    let mut msg = error.to_string();
                    if let Some(active) = session.as_ref() {
                        msg = active.redactor.redact_str(&msg);
                    }
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "content": [{ "type": "text", "text": format!("browser_failed: {msg}") }],
                            "isError": true,
                        }
                    }))
                }
            }
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {other}") }
        })),
    }
}

pub(crate) fn serve_mcp() -> io::Result<()> {
    let (tx, rx) = mpsc::channel::<StdinMsg>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(io::stdin().lock());
        loop {
            let mut line = Vec::new();
            match reader
                .by_ref()
                .take((REQUEST_BYTES_MAX + 1) as u64)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => break,
                Ok(read) => {
                    let msg = if read > REQUEST_BYTES_MAX || line.last() != Some(&b'\n') {
                        StdinMsg::TooLarge
                    } else {
                        StdinMsg::Line(line)
                    };
                    if tx.send(msg).is_err() {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(StdinMsg::Error(error));
                    break;
                }
            }
        }
    });

    let mut stdout = io::stdout().lock();
    let mut session: Option<CdpSession> = None;
    let mut last_activity = Instant::now();

    loop {
        match rx.recv_timeout(Duration::from_secs(60)) {
            Ok(StdinMsg::Line(line)) => {
                last_activity = Instant::now();
                if let Some(reply) = handle_mcp_line(&mut session, &line) {
                    serde_json::to_writer(&mut stdout, &reply)?;
                    stdout.write_all(b"\n")?;
                    stdout.flush()?;
                }
            }
            Ok(StdinMsg::TooLarge) => {
                last_activity = Instant::now();
                let reply = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": "Request exceeds 1 MiB" }
                });
                serde_json::to_writer(&mut stdout, &reply)?;
                stdout.write_all(b"\n")?;
                stdout.flush()?;
            }
            Ok(StdinMsg::Error(error)) => return Err(error),
            Err(RecvTimeoutError::Timeout) => {
                if session.is_some()
                    && last_activity.elapsed() >= Duration::from_secs(IDLE_REAP_SECONDS)
                {
                    session.take();
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_browser_initialize_list_normalization_and_image_formatting()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let mut session = None;
        let init = handle_mcp_line(
            &mut session,
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        )
        .ok_or("missing init reply")?;
        assert_eq!(init["result"]["serverInfo"]["name"], "pi-browser");

        assert!(
            handle_mcp_line(
                &mut session,
                br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
            )
            .is_none()
        );

        let list = handle_mcp_line(
            &mut session,
            br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .ok_or("missing list reply")?;
        assert_eq!(list["result"]["tools"][0]["name"], "browser");

        // Flat-schema sibling defaults are stripped; genuine typos remain for serde rejection.
        let cleaned = normalize_browser_args(json!({
            "operation": "wait",
            "selector": "#ready",
            "text": "",
            "ms": 0,
            "accept": false,
            "cdp_url": "",
            "timeout_ms": 5000
        }));
        assert_eq!(cleaned["selector"], "#ready");
        assert!(cleaned.get("ms").is_none());
        assert!(cleaned.get("accept").is_none());
        assert!(cleaned.get("text").is_none());

        let typo = handle_mcp_line(
            &mut session,
            br#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"browser","arguments":{"operation":"tabs","bogus_field":1}}}"#,
        )
        .ok_or("missing typo reply")?;
        assert_eq!(typo["result"]["isError"], true);
        assert!(
            typo["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("unknown field `bogus_field`")
        );

        let img = format_mcp_browser_result(
            json!({
                "kind": "screenshot",
                "mimeType": "image/png",
                "data": "iVBORw0KGgo=",
                "annotated": 5
            }),
            12.3,
        );
        assert_eq!(img["isError"], false);
        assert_eq!(img["content"][0]["type"], "text");
        assert_eq!(img["content"][1]["type"], "image");
        assert_eq!(img["content"][1]["mimeType"], "image/png");
        assert_eq!(img["content"][1]["data"], "iVBORw0KGgo=");
        Ok(())
    }
}
