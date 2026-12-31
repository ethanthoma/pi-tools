use crate::discovery::{
    self, FindMode, FindRequest, PathMatchKind, Scope, SearchMode, SearchRequest,
};
use crate::patch::{self, PatchRequest};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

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

#[derive(Debug, Default, Deserialize)]
struct SearchArgs {
    #[serde(alias = "pattern")]
    query: String,
    #[serde(default, alias = "path")]
    root: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    mode: SearchMode,
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    context: u32,
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct FindArgs {
    #[serde(default, alias = "pattern")]
    query: String,
    #[serde(default, alias = "path")]
    root: Option<String>,
    #[serde(default)]
    include: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default)]
    hidden: bool,
    #[serde(default)]
    mode: Option<FindMode>,
    #[serde(default = "default_limit")]
    limit: u32,
    #[serde(default)]
    cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ApplyPatchArgs {
    patch: String,
    #[serde(default, alias = "path")]
    root: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_limit() -> u32 {
    20
}

fn resolve_root(raw: Option<&str>) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(path) => {
            let candidate = Path::new(path);
            if candidate.is_absolute() {
                candidate.to_path_buf()
            } else {
                cwd.join(candidate)
            }
        }
        None => cwd,
    }
}

fn match_kind_label(kind: PathMatchKind) -> &'static str {
    match kind {
        PathMatchKind::Glob => "glob",
        PathMatchKind::ExactPath => "exact_path",
        PathMatchKind::ExactFilename => "exact_filename",
        PathMatchKind::PathComponent => "path_component",
        PathMatchKind::Fuzzy => "fuzzy",
    }
}

fn tool_definitions() -> Value {
    json!({
        "tools": [
            {
                "name": "search",
                "description": "Search NUL-free UTF-8 files of any size in parallel across all cores using SIMD. `root` may be a directory or a single file path (pass an absolute workspace path when working across workspaces). Literal and case-sensitive by default; set mode='regex' for Rust regex syntax and case_sensitive=false for case-insensitive matching. Clips oversized lines around the match instead of failing. Follow next_cursor for pagination.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Literal text (default) or regex pattern when mode='regex'"
                        },
                        "root": {
                            "type": "string",
                            "description": "Absolute directory or single file path to search (defaults to process cwd)"
                        },
                        "include": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Root-relative glob patterns to include"
                        },
                        "exclude": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Root-relative glob patterns to exclude"
                        },
                        "hidden": {
                            "type": "boolean",
                            "description": "Include hidden files and directories (default false)"
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["literal", "regex"],
                            "description": "Search mode (default literal)"
                        },
                        "case_sensitive": {
                            "type": "boolean",
                            "description": "Case-sensitive matching (default true)"
                        },
                        "context": {
                            "type": "integer",
                            "minimum": 0,
                            "maximum": 20,
                            "description": "Context lines before and after each match (0..20)"
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 100,
                            "description": "Max matches per page (default 20, max 100)"
                        },
                        "cursor": {
                            "type": "string",
                            "description": "Pagination cursor from previous next_cursor"
                        }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "find",
                "description": "Find regular workspace files using inotify-cached fuzzy filename matching (default) or glob mode (auto-selected when query has '*' or '?'). Omit query to list files under root. Honors .gitignore and .ignore, excludes hidden files by default, and never follows symlinks or enters .git.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "Fuzzy filename query, glob pattern (auto-detected on '*' or '?'), or omit to list files under root"
                        },
                        "root": {
                            "type": "string",
                            "description": "Absolute root directory to search (defaults to process cwd)"
                        },
                        "include": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Root-relative glob patterns to include"
                        },
                        "exclude": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Root-relative glob patterns to exclude"
                        },
                        "hidden": {
                            "type": "boolean",
                            "description": "Include hidden files and directories (default false)"
                        },
                        "mode": {
                            "type": "string",
                            "enum": ["fuzzy", "glob"],
                            "description": "Matching mode (default fuzzy, or glob when query contains '*'/'?')"
                        },
                        "limit": {
                            "type": "integer",
                            "minimum": 1,
                            "maximum": 100,
                            "description": "Max matches per page (default 20, max 100)"
                        },
                        "cursor": {
                            "type": "string",
                            "description": "Pagination cursor from previous next_cursor"
                        }
                    },
                    "required": []
                }
            },
            {
                "name": "apply_patch",
                "description": "Atomically apply a Codex-style multi-file patch enclosed in '*** Begin Patch' and '*** End Patch' with '*** Update File:', '*** Add File:', '*** Delete File:', optional '*** Move to:', and '@@' anchor headers. Pre-validates every hunk before writing, preserves file modes, refuses hardlinks, and pinpoints the first diverging line on mismatch.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "patch": {
                            "type": "string",
                            "description": "Codex-style patch text starting with '*** Begin Patch' and ending with '*** End Patch'"
                        },
                        "root": {
                            "type": "string",
                            "description": "Absolute base directory for relative file paths in the patch (defaults to process cwd)"
                        }
                    },
                    "required": ["patch"]
                }
            }
        ]
    })
}

fn looks_like_regex(query: &str) -> bool {
    query.contains('|')
        || query.starts_with('^')
        || query.ends_with('$')
        || query.contains(".*")
        || query.contains(".+")
        || query.contains("\\w")
        || query.contains("\\d")
        || query.contains("\\s")
}

fn call_tool(name: &str, arguments: Value) -> Result<Value, (i32, String)> {
    let started = Instant::now();
    match name {
        "search" => {
            let args: SearchArgs = match serde_json::from_value(arguments) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(tool_error(&format!("invalid_request: {error}"))),
            };
            let is_literal = matches!(args.mode, SearchMode::Literal);
            let raw_query = args.query.clone();
            let request = SearchRequest {
                scope: Scope {
                    root: resolve_root(args.root.as_deref()),
                    include: args.include,
                    exclude: args.exclude,
                    hidden: args.hidden,
                },
                query: args.query,
                mode: args.mode,
                case_sensitive: args.case_sensitive,
                context: args.context.min(20),
                limit: args.limit,
                cursor: args.cursor,
            };
            match discovery::search(request) {
                Ok(page) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let mut out = format!(
                        "{}\ncomplete: {}, next_cursor: {}, elapsed_ms: {:.1}\nskipped binary: {}, oversized: {}",
                        page.root.display(),
                        page.complete,
                        page.next_cursor.as_deref().unwrap_or("null"),
                        elapsed_ms,
                        page.skipped.binary,
                        page.skipped.oversized,
                    );
                    if page.matches.is_empty() && is_literal && looks_like_regex(&raw_query) {
                        out.push_str("\nNote: mode is 'literal' by default. Retry with mode='regex' if you intended regex syntax.");
                    } else if !page.matches.is_empty() {
                        out.push_str("\n\n");
                        for (index, item) in page.matches.iter().enumerate() {
                            if index > 0 {
                                out.push_str("\n\n");
                            }
                            out.push_str(&format!(
                                "{}:{}\nlines: {}-{}\n{}",
                                item.path.display(),
                                item.line,
                                item.start_line,
                                item.end_line,
                                item.content.trim_end_matches('\n'),
                            ));
                        }
                    }
                    Ok(tool_ok(out))
                }
                Err(error) => Ok(tool_error(&error.to_string())),
            }
        }
        "find" => {
            let args: FindArgs = match serde_json::from_value(arguments) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(tool_error(&format!("invalid_request: {error}"))),
            };
            let trimmed = args.query.trim();
            let (query, mode) = if trimmed.is_empty() {
                ("**/*".to_owned(), FindMode::Glob)
            } else {
                let mode = args.mode.unwrap_or_else(|| {
                    if trimmed.contains(['*', '?', '[']) {
                        FindMode::Glob
                    } else {
                        FindMode::Fuzzy
                    }
                });
                (args.query, mode)
            };
            let request = FindRequest {
                scope: Scope {
                    root: resolve_root(args.root.as_deref()),
                    include: args.include,
                    exclude: args.exclude,
                    hidden: args.hidden,
                },
                query,
                mode,
                limit: args.limit,
                cursor: args.cursor,
            };
            match discovery::find(request) {
                Ok(page) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let mut out = format!(
                        "{}\ncomplete: {}, next_cursor: {}, elapsed_ms: {:.1}",
                        page.root.display(),
                        page.complete,
                        page.next_cursor.as_deref().unwrap_or("null"),
                        elapsed_ms,
                    );
                    for item in &page.matches {
                        out.push_str(&format!(
                            "\n{} [{}, score: {}]",
                            item.path.display(),
                            match_kind_label(item.match_kind),
                            item.score,
                        ));
                    }
                    Ok(tool_ok(out))
                }
                Err(error) => Ok(tool_error(&error.to_string())),
            }
        }
        "apply_patch" => {
            let args: ApplyPatchArgs = match serde_json::from_value(arguments) {
                Ok(parsed) => parsed,
                Err(error) => return Ok(tool_error(&format!("invalid_request: {error}"))),
            };
            let request = PatchRequest {
                root: resolve_root(args.root.as_deref()),
                patch: args.patch,
            };
            match patch::apply_patch(request) {
                Ok(files) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    let mut lines: Vec<String> = files
                        .iter()
                        .map(|file| match &file.revision {
                            Some(rev) => {
                                format!("{}: {} ({rev})", file.action, file.path.display())
                            }
                            None => format!("{}: {}", file.action, file.path.display()),
                        })
                        .collect();
                    lines.push(format!("elapsed_ms: {elapsed_ms:.1}"));
                    Ok(tool_ok(lines.join("\n")))
                }
                Err(error) => Ok(tool_error(&error.to_string())),
            }
        }
        other => Err((-32602, format!("Unknown tool: {other}"))),
    }
}

fn tool_ok(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": false,
    })
}

fn tool_error(text: &str) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }],
        "isError": true,
    })
}

pub(crate) fn handle_mcp_line(line: &[u8]) -> Option<Value> {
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
                        "name": "pi-files",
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
            let arguments = message
                .params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match call_tool(name, arguments) {
                Ok(result) => Some(json!({ "jsonrpc": "2.0", "id": id, "result": result })),
                Err((code, msg)) => Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": code, "message": msg }
                })),
            }
        }
        other => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": format!("Method not found: {other}") }
        })),
    }
}

pub(crate) fn serve_mcp() {
    let mut reader = BufReader::new(io::stdin().lock());
    let mut stdout = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                eprintln!("pi-files --mcp: {error}");
                std::process::exit(1);
            }
        }
        if let Some(reply) = handle_mcp_line(&line)
            && let Err(error) = serde_json::to_writer(&mut stdout, &reply)
                .and_then(|()| stdout.write_all(b"\n").map_err(serde_json::Error::io))
                .and_then(|()| stdout.flush().map_err(serde_json::Error::io))
        {
            eprintln!("pi-files --mcp: {error}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn mcp_files_initialize_list_and_call_all_three_tools()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let init = handle_mcp_line(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
        )
        .ok_or("missing init reply")?;
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], "pi-files");

        // Notifications must not emit a response.
        assert!(
            handle_mcp_line(br#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#).is_none()
        );

        let list = handle_mcp_line(br#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .ok_or("missing list reply")?;
        let names: Vec<&str> = list["result"]["tools"]
            .as_array()
            .ok_or("tools array")?
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        assert_eq!(names, vec!["search", "find", "apply_patch"]);

        let dir = tempfile::tempdir()?;
        let file = dir.path().join("hello.rs");
        fs::write(&file, "fn greet() {\n    println!(\"old\");\n}\n")?;

        let found = handle_mcp_line(
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "tools/call",
                "params": {
                    "name": "find",
                    "arguments": { "query": "hello", "root": dir.path(), "cursor": "" }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .ok_or("missing find reply")?;
        assert_eq!(found["result"]["isError"], false);
        assert!(
            found["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("hello.rs")
        );

        let searched = handle_mcp_line(
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "tools/call",
                "params": {
                    "name": "search",
                    "arguments": { "query": "println", "root": file }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .ok_or("missing search reply")?;
        assert_eq!(searched["result"]["isError"], false);
        assert!(
            searched["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("println!(\"old\")")
        );

        let patched = handle_mcp_line(
            json!({
                "jsonrpc": "2.0",
                "id": 5,
                "method": "tools/call",
                "params": {
                    "name": "apply_patch",
                    "arguments": {
                        "root": dir.path(),
                        "patch": "*** Begin Patch\n*** Update File: hello.rs\n@@\n fn greet() {\n-    println!(\"old\");\n+    println!(\"new\");\n }\n*** End Patch\n"
                    }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .ok_or("missing patch reply")?;
        assert_eq!(patched["result"]["isError"], false);
        assert!(fs::read_to_string(&file)?.contains("println!(\"new\")"));

        let alias_search = handle_mcp_line(
            json!({
                "jsonrpc": "2.0",
                "id": 6,
                "method": "tools/call",
                "params": {
                    "name": "search",
                    "arguments": { "pattern": "greet", "path": file, "context": 15 }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .ok_or("missing alias search reply")?;
        assert_eq!(alias_search["result"]["isError"], false);
        let alias_txt = alias_search["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(alias_txt.contains("fn greet()"));
        assert!(alias_txt.contains("elapsed_ms:"));

        let regex_hint = handle_mcp_line(
            json!({
                "jsonrpc": "2.0",
                "id": 7,
                "method": "tools/call",
                "params": {
                    "name": "search",
                    "arguments": { "query": "greet|println", "root": file }
                }
            })
            .to_string()
            .as_bytes(),
        )
        .ok_or("missing regex hint reply")?;
        assert_eq!(regex_hint["result"]["isError"], false);
        assert!(
            regex_hint["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("mode='regex'")
        );

        let list_dir = handle_mcp_line(
            json!({
                "jsonrpc": "2.0",
                "id": 8,
                "method": "tools/call",
                "params": { "name": "find", "arguments": { "root": dir.path() } }
            })
            .to_string()
            .as_bytes(),
        )
        .ok_or("missing list dir reply")?;
        assert_eq!(list_dir["result"]["isError"], false);
        assert!(
            list_dir["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("hello.rs")
        );

        let glob_auto = handle_mcp_line(
            json!({
                "jsonrpc": "2.0",
                "id": 9,
                "method": "tools/call",
                "params": { "name": "find", "arguments": { "pattern": "*hello*", "root": dir.path() } }
            })
            .to_string()
            .as_bytes(),
        )
        .ok_or("missing glob auto reply")?;
        assert_eq!(glob_auto["result"]["isError"], false);
        assert!(
            glob_auto["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or("")
                .contains("[glob,")
        );
        Ok(())
    }
}
