use crate::{Failure, Result, operational, revision};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PatchRequest {
    pub root: PathBuf,
    pub patch: String,
}

#[derive(Debug, Serialize)]
pub(crate) struct PatchedFile {
    pub path: PathBuf,
    pub action: String,
    pub revision: Option<String>,
}

enum FileOp {
    Add {
        path: PathBuf,
        content: String,
    },
    Delete {
        path: PathBuf,
    },
    Update {
        path: PathBuf,
        move_to: Option<PathBuf>,
        hunks: Vec<Hunk>,
    },
}

struct Hunk {
    old_lines: Vec<String>,
    new_lines: Vec<String>,
}

fn resolve_path(root: &Path, raw: &str) -> Result<PathBuf> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(Failure::new("invalid_patch", "Empty or invalid file path"));
    }
    let path = Path::new(trimmed);
    Ok(if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    })
}

fn parse_patch(root: &Path, input: &str) -> Result<Vec<FileOp>> {
    let lines: Vec<&str> = input.lines().collect();
    let mut i = 0;
    while i < lines.len() && lines[i].trim() != "*** Begin Patch" {
        i += 1;
    }
    if i >= lines.len() {
        return Err(Failure::new("invalid_patch", "Missing '*** Begin Patch'"));
    }
    i += 1;
    let mut ops = Vec::new();
    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "*** End Patch" {
            return Ok(ops);
        }
        if let Some(rest) = line.strip_prefix("*** Add File:") {
            let path = resolve_path(root, rest)?;
            i += 1;
            let mut out = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                if let Some(added) = lines[i].strip_prefix('+') {
                    out.push(added);
                } else {
                    return Err(Failure::new(
                        "invalid_patch",
                        format!("Add File lines must start with '+': {}", lines[i]),
                    ));
                }
                i += 1;
            }
            let content = if out.is_empty() {
                String::new()
            } else {
                format!("{}\n", out.join("\n"))
            };
            ops.push(FileOp::Add { path, content });
        } else if let Some(rest) = line.strip_prefix("*** Delete File:") {
            let path = resolve_path(root, rest)?;
            i += 1;
            ops.push(FileOp::Delete { path });
        } else if let Some(rest) = line.strip_prefix("*** Update File:") {
            let path = resolve_path(root, rest)?;
            i += 1;
            let mut move_to = None;
            if i < lines.len()
                && let Some(dest) = lines[i].strip_prefix("*** Move to:")
            {
                move_to = Some(resolve_path(root, dest)?);
                i += 1;
            }
            let mut hunks = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                if lines[i].starts_with("@@") {
                    i += 1;
                    let mut old_lines = Vec::new();
                    let mut new_lines = Vec::new();
                    while i < lines.len()
                        && !lines[i].starts_with("@@")
                        && !lines[i].starts_with("*** ")
                    {
                        let l = lines[i];
                        if let Some(ctx) = l.strip_prefix(' ') {
                            old_lines.push(ctx.to_owned());
                            new_lines.push(ctx.to_owned());
                        } else if let Some(rem) = l.strip_prefix('-') {
                            old_lines.push(rem.to_owned());
                        } else if let Some(add) = l.strip_prefix('+') {
                            new_lines.push(add.to_owned());
                        } else if l.is_empty() {
                            old_lines.push(String::new());
                            new_lines.push(String::new());
                        } else {
                            return Err(Failure::new(
                                "invalid_patch",
                                format!("Unexpected hunk line: {l}"),
                            ));
                        }
                        i += 1;
                    }
                    if !old_lines.is_empty() || !new_lines.is_empty() {
                        hunks.push(Hunk {
                            old_lines,
                            new_lines,
                        });
                    }
                } else {
                    i += 1;
                }
            }
            ops.push(FileOp::Update {
                path,
                move_to,
                hunks,
            });
        } else {
            return Err(Failure::new(
                "invalid_patch",
                format!("Unexpected directive: {line}"),
            ));
        }
    }
    Err(Failure::new("invalid_patch", "Missing '*** End Patch'"))
}

fn apply_hunks(path: &Path, content: &str, hunks: &[Hunk]) -> Result<String> {
    let trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    for hunk in hunks {
        if hunk.old_lines.is_empty() {
            lines.extend(hunk.new_lines.iter().cloned());
            continue;
        }
        let matches: Vec<usize> = (0..=lines.len().saturating_sub(hunk.old_lines.len()))
            .filter(|&start| lines[start..start + hunk.old_lines.len()] == hunk.old_lines[..])
            .collect();
        match matches.as_slice() {
            [] => {
                return Err(Failure::new(
                    "patch_not_found",
                    format!("{}: hunk context did not match", path.display()),
                ));
            }
            [pos] => {
                lines.splice(
                    *pos..*pos + hunk.old_lines.len(),
                    hunk.new_lines.iter().cloned(),
                );
            }
            _ => {
                return Err(Failure::new(
                    "patch_ambiguous",
                    format!(
                        "{}: hunk matched {} locations; add more context lines",
                        path.display(),
                        matches.len()
                    ),
                ));
            }
        }
    }
    let mut out = lines.join("\n");
    if trailing_nl && !out.is_empty() {
        out.push('\n');
    }
    Ok(out)
}

pub(crate) fn apply_patch(request: PatchRequest) -> Result<Vec<PatchedFile>> {
    let ops = parse_patch(&request.root, &request.patch)?;
    if ops.is_empty() {
        return Err(Failure::new(
            "invalid_patch",
            "Patch contains no file operations",
        ));
    }

    // Phase 1: pre-validate every operation before mutating disk.
    enum Planned {
        Add(PathBuf, String),
        Delete(PathBuf),
        Update(PathBuf, Option<PathBuf>, String),
    }
    let mut plan = Vec::with_capacity(ops.len());
    for op in ops {
        match op {
            FileOp::Add { path, content } => {
                if path.exists() {
                    return Err(Failure::new(
                        "file_exists",
                        format!("{}: already exists", path.display()),
                    ));
                }
                plan.push(Planned::Add(path, content));
            }
            FileOp::Delete { path } => {
                if !path.is_file() {
                    return Err(Failure::new(
                        "file_missing",
                        format!("{}: not found", path.display()),
                    ));
                }
                plan.push(Planned::Delete(path));
            }
            FileOp::Update {
                path,
                move_to,
                hunks,
            } => {
                let current = fs::read_to_string(&path).map_err(operational)?;
                let updated = apply_hunks(&path, &current, &hunks)?;
                plan.push(Planned::Update(path, move_to, updated));
            }
        }
    }

    // Phase 2: apply validated operations.
    let mut results = Vec::with_capacity(plan.len());
    for step in plan {
        match step {
            Planned::Add(path, content) => {
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(operational)?;
                }
                fs::write(&path, &content).map_err(operational)?;
                results.push(PatchedFile {
                    revision: Some(revision(&path, &content)),
                    path,
                    action: "added".to_owned(),
                });
            }
            Planned::Delete(path) => {
                fs::remove_file(&path).map_err(operational)?;
                results.push(PatchedFile {
                    path,
                    action: "deleted".to_owned(),
                    revision: None,
                });
            }
            Planned::Update(path, move_to, updated) => {
                let dest = move_to.unwrap_or_else(|| path.clone());
                if dest != path {
                    if let Some(parent) = dest.parent() {
                        fs::create_dir_all(parent).map_err(operational)?;
                    }
                    fs::write(&dest, &updated).map_err(operational)?;
                    fs::remove_file(&path).map_err(operational)?;
                } else {
                    fs::write(&dest, &updated).map_err(operational)?;
                }
                results.push(PatchedFile {
                    revision: Some(revision(&dest, &updated)),
                    path: dest,
                    action: "updated".to_owned(),
                });
            }
        }
    }
    Ok(results)
}
