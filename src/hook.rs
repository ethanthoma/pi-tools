use serde_json::{Value, json};
use std::io::{self, Read, Write};

const INPUT_BYTES_MAX: u64 = 512 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuardKind {
    Search,
    Find,
}

fn unquote_arg(value: Option<&Value>) -> Option<String> {
    let raw = value?.as_str()?;
    let trimmed = raw.trim();
    if trimmed.len() >= 2
        && trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && let Ok(parsed) = serde_json::from_str::<String>(trimmed)
    {
        return Some(parsed);
    }
    Some(raw.to_owned())
}

fn split_shell_words(input: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut in_single = false;
    let mut in_double = false;
    let mut saw_token = false;

    while let Some(ch) = chars.next() {
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
            continue;
        }
        if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                }
                '$' | '`' => return None,
                _ => current.push(ch),
            }
            continue;
        }
        match ch {
            '\'' => {
                in_single = true;
                saw_token = true;
            }
            '"' => {
                in_double = true;
                saw_token = true;
            }
            '\\' => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    saw_token = true;
                }
            }
            c if c.is_ascii_whitespace() => {
                if saw_token {
                    words.push(std::mem::take(&mut current));
                    saw_token = false;
                }
            }
            ';' | '&' | '|' | '>' | '<' | '(' | ')' | '`' | '$' | '\n' => return None,
            _ => {
                current.push(ch);
                saw_token = true;
            }
        }
    }
    if in_single || in_double {
        return None;
    }
    if saw_token {
        words.push(current);
    }
    Some(words)
}

fn strip_leading_cd(cmd: &str) -> &str {
    let trimmed = cmd.trim();
    if let Some(rest) = trimmed.strip_prefix("cd ")
        && let Some((cd_part, after)) = rest.split_once("&&")
        && !cd_part.contains([';', '|', '&', '\n', '`', '$'])
    {
        return after.trim();
    }
    trimmed
}

fn strip_trailing_truncation_pipe(cmd: &str) -> &str {
    let trimmed = cmd.trim();
    let Some((left, right)) = trimmed.rsplit_once('|') else {
        return trimmed;
    };
    if left.ends_with('|') || right.starts_with('|') {
        return trimmed;
    }
    let right_trimmed = right.trim();
    let first = right_trimmed.split_ascii_whitespace().next().unwrap_or("");
    if matches!(first, "head" | "tail")
        && !right_trimmed.contains([';', '&', '|', '>', '<', '`', '$', '\n'])
    {
        left.trim()
    } else {
        trimmed
    }
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

fn strip_trailing_stderr_redirect(cmd: &str) -> &str {
    let mut current = cmd.trim();
    loop {
        if let Some(before) = current.strip_suffix("2>/dev/null") {
            current = before.trim_end();
        } else if let Some(before) = current.strip_suffix("2>&1") {
            current = before.trim_end();
        } else {
            break;
        }
    }
    current
}

fn classify_search_or_find(command_line: &str) -> Option<GuardKind> {
    if command_line.contains("# allow-shell") || command_line.contains('\n') {
        return None;
    }
    let stripped = strip_trailing_stderr_redirect(strip_trailing_truncation_pipe(
        strip_trailing_stderr_redirect(strip_leading_cd(command_line)),
    ));
    let words = split_shell_words(stripped)?;
    let mut index = 0;
    while index < words.len() && is_env_assignment(&words[index]) {
        index += 1;
    }
    let tool = words.get(index)?.as_str();
    let args = &words[index + 1..];

    match tool {
        "rg" | "grep" | "egrep" | "fgrep" => {
            // Allow flags that pi-files search does not replace directly.
            for arg in args {
                if arg == "--" {
                    break;
                }
                if matches!(
                    arg.as_str(),
                    "-v" | "--invert-match"
                        | "-c"
                        | "--count"
                        | "--count-matches"
                        | "-o"
                        | "--only-matching"
                        | "--files"
                        | "--stats"
                        | "--json"
                        | "-P"
                        | "--pcre2"
                        | "-z"
                        | "--search-zip"
                        | "-U"
                        | "--multiline"
                        | "-r"
                        | "--replace"
                        | "--passthru"
                ) || arg.starts_with("--replace=")
                {
                    // Note: `-r` on grep is recursive (replaceable), on rg it's `--replace`.
                    if arg == "-r" && tool != "rg" {
                        continue;
                    }
                    return None;
                }
                // Combined short flags like `-vc`, `-rn` (skip `-v`, `-c`, `-o`, `-P`, `-z`, `-U`).
                if arg.starts_with('-')
                    && !arg.starts_with("--")
                    && arg.len() > 2
                    && arg[1..].bytes().any(|b| {
                        matches!(b, b'v' | b'c' | b'o' | b'P' | b'z' | b'U')
                            || (b == b'r' && tool == "rg")
                    })
                {
                    return None;
                }
            }
            if args.is_empty() {
                return None;
            }
            Some(GuardKind::Search)
        }
        "fd" => {
            for arg in args {
                if arg == "--" {
                    break;
                }
                if matches!(
                    arg.as_str(),
                    "-x" | "--exec"
                        | "-X"
                        | "--exec-batch"
                        | "-l"
                        | "--list-details"
                        | "--changed-within"
                        | "--changed-before"
                        | "-S"
                        | "--size"
                ) {
                    return None;
                }
            }
            Some(GuardKind::Find)
        }
        "find" => {
            for arg in args {
                if matches!(
                    arg.as_str(),
                    "-exec"
                        | "-execdir"
                        | "-delete"
                        | "-ok"
                        | "-okdir"
                        | "-print0"
                        | "-printf"
                        | "-ls"
                        | "-mtime"
                        | "-mmin"
                        | "-ctime"
                        | "-atime"
                        | "-size"
                        | "-perm"
                        | "-newer"
                        | "-empty"
                        | "-user"
                        | "-group"
                        | "-links"
                ) {
                    return None;
                }
            }
            Some(GuardKind::Find)
        }
        _ => None,
    }
}

pub fn evaluate_hook(payload: &Value) -> Value {
    let event = payload
        .get("hookEventName")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !event.is_empty() && event != "PreToolUse" {
        return json!({});
    }
    let Some(tool_call) = payload.get("toolCall").and_then(Value::as_object) else {
        return json!({ "decision": "allow" });
    };
    let name = tool_call.get("name").and_then(Value::as_str).unwrap_or("");
    if name != "run_command" {
        return json!({ "decision": "allow" });
    }
    let command = tool_call
        .get("args")
        .and_then(Value::as_object)
        .and_then(|args| unquote_arg(args.get("CommandLine")));
    let Some(command_line) = command else {
        return json!({ "decision": "allow" });
    };

    match classify_search_or_find(&command_line) {
        Some(GuardKind::Search) => json!({
            "decision": "deny",
            "reason": "Use `pi-tools_pi-files` -> `search` via `call_mcp_tool` instead of shell `rg`/`grep` (SIMD parallel, ~1 ms). Prefix with `command ` if shell grep/rg is genuinely needed."
        }),
        Some(GuardKind::Find) => json!({
            "decision": "deny",
            "reason": "Use `pi-tools_pi-files` -> `find` via `call_mcp_tool` instead of shell `fd`/`find`. Prefix with `command ` if shell find/fd is genuinely needed."
        }),
        None => json!({ "decision": "allow" }),
    }
}

pub fn run_hook() {
    let mut raw = Vec::new();
    let result = match io::stdin()
        .lock()
        .take(INPUT_BYTES_MAX + 1)
        .read_to_end(&mut raw)
    {
        Ok(_) if raw.len() as u64 <= INPUT_BYTES_MAX => match serde_json::from_slice::<Value>(&raw)
        {
            Ok(payload) => evaluate_hook(&payload),
            Err(_) => json!({ "decision": "allow" }),
        },
        _ => json!({ "decision": "allow" }),
    };
    let mut stdout = io::stdout().lock();
    let _ = serde_json::to_writer(&mut stdout, &result);
    let _ = stdout.write_all(b"\n");
    let _ = stdout.flush();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hook_cmd(cmd: &str) -> Value {
        evaluate_hook(&json!({
            "hookEventName": "PreToolUse",
            "toolCall": {
                "id": "call_1",
                "name": "run_command",
                "args": { "CommandLine": cmd }
            }
        }))
    }

    #[test]
    fn denies_bare_search_and_find_commands() {
        for cmd in [
            "rg foo src/",
            "rg -n \"fn main\" /home/ethanthoma/projects/pi-tools",
            "cd /home/ethanthoma/projects/pi-tools && rg foo src/ | head -n 20",
            "grep -rn 'needle' /tmp/dir",
            "fd '*.rs' src/",
            "find /home/ethanthoma/projects/pi-tools -name '*.rs'",
            "find . -maxdepth 2 -type f",
        ] {
            let reply = hook_cmd(cmd);
            assert_eq!(reply["decision"], "deny", "expected deny for: {cmd}");
        }
    }

    #[test]
    fn allows_pipelines_remote_actions_and_escape_hatch() {
        for cmd in [
            "command rg foo src/",
            "rg foo src/ # allow-shell",
            "rg -v foo src/",
            "rg -c foo src/",
            "rg --files src/",
            "rg -r bar foo src/",
            "rg -l foo src/ | xargs sed -i 's/foo/bar/g'",
            "grep -rn foo src/ | sort -u | wc -l",
            "find . -name '*.tmp' -delete",
            "find . -type f -exec chmod 644 {} +",
            "find . -mtime -1 -ls",
            "fd -e rs -x rustfmt {}",
            "ssh atlas 'rg foo /srv/app'",
            "git status --short",
            "ls -la /etc/nixos",
            "cargo test --locked",
            "nix-shell -p rg --run 'rg foo'",
            "echo 'rg foo' && cargo check",
        ] {
            let reply = hook_cmd(cmd);
            assert_eq!(reply["decision"], "allow", "expected allow for: {cmd}");
        }
    }

    #[test]
    fn handles_protojson_quoted_args_and_non_run_command() {
        let quoted = evaluate_hook(&json!({
            "hookEventName": "PreToolUse",
            "toolCall": {
                "name": "run_command",
                "args": { "CommandLine": "\"rg foo src/\"" }
            }
        }));
        assert_eq!(quoted["decision"], "deny");

        let other_tool = evaluate_hook(&json!({
            "hookEventName": "PreToolUse",
            "toolCall": {
                "name": "read_file",
                "args": { "Path": "/etc/hosts" }
            }
        }));
        assert_eq!(other_tool["decision"], "allow");
    }
}
