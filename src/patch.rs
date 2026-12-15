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
    anchor: Option<String>,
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
                if let Some(header) = lines[i].strip_prefix("@@") {
                    let anchor = header.trim().trim_end_matches("@@").trim();
                    let anchor = if anchor.is_empty() {
                        None
                    } else {
                        Some(anchor.to_owned())
                    };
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
                            anchor,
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

fn find_matches(
    lines: &[String],
    needle: &[String],
    from: usize,
    trim_trailing: bool,
) -> Vec<usize> {
    if needle.is_empty() || lines.len() < from + needle.len() {
        return Vec::new();
    }
    (from..=lines.len() - needle.len())
        .filter(|&start| {
            if trim_trailing {
                lines[start..start + needle.len()]
                    .iter()
                    .zip(needle.iter())
                    .all(|(a, b)| a.trim_end() == b.trim_end())
            } else {
                lines[start..start + needle.len()] == needle[..]
            }
        })
        .collect()
}

/// Myers bit-parallel Levenshtein distance with common prefix/suffix trimming.
fn myers_levenshtein<'a>(mut a: &'a [u8], mut b: &'a [u8]) -> usize {
    if a.len() > b.len() {
        std::mem::swap(&mut a, &mut b);
    }
    let prefix = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    a = &a[prefix..];
    b = &b[prefix..];
    let suffix = a
        .iter()
        .rev()
        .zip(b.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    a = &a[..a.len() - suffix];
    b = &b[..b.len() - suffix];
    if a.is_empty() {
        return b.len();
    }
    if a.len() <= 64 {
        let mut peq = [0_u64; 256];
        for (i, &byte) in a.iter().enumerate() {
            peq[byte as usize] |= 1_u64 << i;
        }
        let mask = if a.len() == 64 {
            !0_u64
        } else {
            (1_u64 << a.len()) - 1
        };
        let mut pv = !0_u64;
        let mut mv = 0_u64;
        for &byte in b {
            let eq = peq[byte as usize];
            let xv = eq | mv;
            let xh = (((eq & pv).wrapping_add(pv)) ^ pv) | eq;
            let nph = ((xh | pv) & !mv) << 1;
            let mh = (pv & xh) << 1;
            pv = (xv & mh) | (!xv & nph);
            mv = xv & !nph;
        }
        return b.len() + (pv & mask).count_ones() as usize - (mv & mask).count_ones() as usize;
    }
    // Bounded fallback for patterns > 64 bytes: compare first 64 bytes.
    myers_levenshtein(&a[..64], &b[..b.len().min(96)]) + b.len().saturating_sub(a.len())
}

fn closest_hunk_hint(lines: &[String], needle: &[String]) -> Option<(usize, usize)> {
    let first = needle.iter().find(|l| !l.trim().is_empty())?;
    let target = first.trim().as_bytes();
    let mut best: Option<(usize, usize)> = None;
    for (idx, line) in lines.iter().enumerate() {
        let candidate = line.trim().as_bytes();
        if candidate.is_empty() {
            continue;
        }
        let dist = myers_levenshtein(target, candidate);
        if best.is_none_or(|(_, d)| dist < d) {
            best = Some((idx + 1, dist));
        }
    }
    best.filter(|(_, dist)| *dist <= (target.len() / 2).max(4))
}

#[test]
fn ambiguity_shows_distinguishing_lines_outside_repeated_hunks() {
    let hunk = Hunk {
        anchor: None,
        old_lines: vec!["a".into(), "b".into(), "c".into(), "d".into()],
        new_lines: Vec::new(),
    };
    let Err(err) = apply_hunks(
        Path::new("file"),
        "a\nb\nc\nd\nfirst\na\nb\nc\nd\nsecond",
        &[hunk],
    ) else {
        panic!("ambiguous hunk was accepted")
    };
    assert_eq!(err.error, "patch_ambiguous");
    assert!(err.message.contains("lines 1, 6"));
    assert!(err.message.contains("5 | first"));
    assert!(err.message.contains("10 | second"));
}

fn apply_hunks(path: &Path, content: &str, hunks: &[Hunk]) -> Result<String> {
    let trailing_nl = content.ends_with('\n');
    let mut lines: Vec<String> = content.lines().map(str::to_owned).collect();
    for hunk in hunks {
        if hunk.old_lines.is_empty() {
            lines.extend(hunk.new_lines.iter().cloned());
            continue;
        }
        let search_from = match &hunk.anchor {
            Some(anchor) => lines
                .iter()
                .position(|l| l.contains(anchor.as_str()))
                .map(|idx| idx + 1)
                .unwrap_or(0),
            None => 0,
        };
        // Exact match first; fall back to trailing-whitespace-tolerant match only if 0 exact hits.
        let mut matches = find_matches(&lines, &hunk.old_lines, search_from, false);
        if matches.is_empty() {
            matches = find_matches(&lines, &hunk.old_lines, search_from, true);
        }
        if matches.is_empty() && search_from > 0 {
            matches = find_matches(&lines, &hunk.old_lines, 0, false);
            if matches.is_empty() {
                matches = find_matches(&lines, &hunk.old_lines, 0, true);
            }
        }
        let context = |index: usize| {
            // The hunk itself is identical at every candidate. Show the lines
            // immediately outside both ends, even for a long repeated block.
            let end = index.saturating_add(hunk.old_lines.len()).min(lines.len());
            let mut preview = Vec::new();
            let mut previous = None;
            for i in [
                index.checked_sub(2),
                index.checked_sub(1),
                Some(index),
                end.checked_sub(1),
                Some(end),
                Some(end + 1),
            ]
            .into_iter()
            .flatten()
            {
                let Some(line) = lines.get(i) else { continue };
                if previous == Some(i) {
                    continue;
                }
                if previous.is_some_and(|p| i > p + 1) {
                    preview.push("…".to_owned());
                }
                preview.push(format!(
                    "{} | {}",
                    i + 1,
                    line.chars().take(120).collect::<String>()
                ));
                previous = Some(i);
            }
            preview.join("\n")
        };
        match matches.as_slice() {
            [] => {
                let hint = closest_hunk_hint(&lines, &hunk.old_lines)
                    .map(|(line_no, dist)| {
                        format!(
                            " (closest match near line {line_no}, edit distance {dist})\n{}",
                            context(line_no.saturating_sub(1))
                        )
                    })
                    .unwrap_or_default();
                return Err(Failure::new(
                    "patch_not_found",
                    format!("{}: hunk context did not match{hint}", path.display()),
                ));
            }
            [pos] => {
                lines.splice(
                    *pos..*pos + hunk.old_lines.len(),
                    hunk.new_lines.iter().cloned(),
                );
            }
            _ => {
                let line_list = matches
                    .iter()
                    .take(8)
                    .map(|idx| (idx + 1).to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(Failure::new(
                    "patch_ambiguous",
                    format!(
                        "{}: hunk matched {} locations (lines {}); add a @@ anchor or more context\n{}",
                        path.display(),
                        matches.len(),
                        line_list,
                        matches
                            .iter()
                            .take(3)
                            .map(|idx| context(*idx))
                            .collect::<Vec<_>>()
                            .join("\n...\n")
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
