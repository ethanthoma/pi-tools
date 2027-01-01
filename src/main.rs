use serde::{Deserialize, Serialize};
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, chown};
use std::path::{Path, PathBuf};
use std::time::Duration;
use xattr::FileExt;

mod discovery;
mod hook;
mod mcp_files;
mod parallel_io;
mod patch;

const OUTPUT_BYTES_MAX: usize = 32 * 1024;
const COMPLETE_BYTES_MAX: usize = 256 * 1024;
const WINDOW_LINES_MAX: u32 = 1000;

#[derive(Debug, Deserialize)]
struct Envelope {
    id: u64,
    request: serde_json::Value,
}

#[derive(Debug, Serialize)]
struct Reply {
    id: u64,
    response: Response,
}

fn serve() {
    let mut reader = BufReader::new(io::stdin().lock());
    let mut stdout = io::stdout().lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(error) => {
                eprintln!("pi-files: {error}");
                std::process::exit(1);
            }
        }
        let reply = match serde_json::from_slice::<Envelope>(&line) {
            Ok(envelope) => Reply {
                id: envelope.id,
                response: match serde_json::from_value::<Request>(envelope.request)
                    .map_err(|error| Failure::new("invalid_request", error.to_string()))
                    .and_then(execute)
                {
                    Ok(response) => response,
                    Err(error) => Response::Error(error),
                },
            },
            Err(error) => Reply {
                id: 0,
                response: Response::Error(Failure::new("invalid_request", error.to_string())),
            },
        };
        if let Err(error) = serde_json::to_writer(&mut stdout, &reply)
            .and_then(|()| stdout.write_all(b"\n").map_err(serde_json::Error::io))
            .and_then(|()| stdout.flush().map_err(serde_json::Error::io))
        {
            eprintln!("pi-files: {error}");
            std::process::exit(1);
        }
    }
}

fn main() {
    if std::env::args().any(|arg| arg == "--hook") {
        hook::run_hook();
        return;
    }
    if std::env::args().any(|arg| arg == "--mcp") {
        mcp_files::serve_mcp();
        return;
    }
    if std::env::args().any(|arg| arg == "--serve") {
        serve();
        return;
    }
    parallel_io::disable_caches();
    let response = match read_request().and_then(execute) {
        Ok(response) => response,
        Err(error) => Response::Error(error),
    };
    if let Err(error) = serde_json::to_writer(io::stdout().lock(), &response) {
        eprintln!("pi-files: {error}");
        std::process::exit(1);
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Read {
        path: PathBuf,
        #[serde(default)]
        mode: ReadMode,
        #[serde(default = "one")]
        offset: u64,
        #[serde(default)]
        byte_offset: u64,
        #[serde(default = "window_lines_default")]
        limit: u32,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    Edit {
        path: PathBuf,
        revision: String,
        changes: Vec<Change>,
    },
    Create {
        path: PathBuf,
        content: String,
    },
    Find(discovery::FindRequest),
    Search(discovery::SearchRequest),
    ApplyPatch(patch::PatchRequest),
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ReadMode {
    #[default]
    Window,
    Complete,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
enum Change {
    Replace {
        start_line: u64,
        end_line: u64,
        content: String,
    },
    InsertBefore {
        line: u64,
        content: String,
    },
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Response {
    Read {
        path: PathBuf,
        revision: String,
        content: String,
        start_line: u64,
        end_line: Option<u64>,
        total_lines: u64,
        next_line: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byte_offset: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_byte_offset: Option<u64>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        line_truncated: bool,
        complete: bool,
    },
    Edited {
        path: PathBuf,
        revision: String,
        diff: String,
        diff_complete: bool,
        changed: bool,
    },
    Found(discovery::FindPage),
    Searched(discovery::SearchPage),
    Patched {
        files: Vec<patch::PatchedFile>,
    },
    Error(Failure),
}

#[derive(Debug, Serialize)]
struct Failure {
    error: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_revision: Option<String>,
}

type Result<T> = std::result::Result<T, Failure>;

impl std::fmt::Display for Failure {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}: {}", self.error, self.message)
    }
}

impl std::error::Error for Failure {}

impl Failure {
    fn new(error: &'static str, message: impl Into<String>) -> Self {
        Self {
            error,
            message: message.into(),
            current_revision: None,
        }
    }
}

fn operational(error: io::Error) -> Failure {
    let kind = match error.kind() {
        io::ErrorKind::NotFound => "file_missing",
        io::ErrorKind::AlreadyExists => "file_exists",
        io::ErrorKind::PermissionDenied => "permission_denied",
        _ => "io_error",
    };
    Failure::new(kind, error.to_string())
}

fn one() -> u64 {
    1
}

fn window_lines_default() -> u32 {
    200
}

fn read_request() -> Result<Request> {
    let mut bytes = Vec::new();
    io::stdin().read_to_end(&mut bytes).map_err(operational)?;
    serde_json::from_slice(&bytes)
        .map_err(|error| Failure::new("invalid_request", error.to_string()))
}

fn execute(request: Request) -> Result<Response> {
    match request {
        Request::Read {
            path,
            mode,
            offset,
            byte_offset,
            limit,
            max_bytes,
        } => {
            let budget = max_bytes.unwrap_or(match mode {
                ReadMode::Window => OUTPUT_BYTES_MAX,
                ReadMode::Complete => COMPLETE_BYTES_MAX,
            });
            read_file_chunked(&path, mode, offset, byte_offset, limit, budget)
        }
        Request::Edit {
            path,
            revision,
            changes,
        } => edit_file(&path, &revision, &changes),
        Request::Create { path, content } => create_file(&path, &content),
        Request::Find(request) => discovery::find(request).map(Response::Found),
        Request::Search(request) => discovery::search(request).map(Response::Searched),
        Request::ApplyPatch(request) => Ok(Response::Patched {
            files: patch::apply_patch(request)?,
        }),
    }
}

pub(crate) struct Snapshot {
    pub(crate) path: PathBuf,
    pub(crate) content: String,
    pub(crate) revision: String,
    pub(crate) metadata: Metadata,
    pub(crate) file: File,
}

fn revision(path: &Path, content: &str) -> String {
    parallel_io::revision_bytes(path, content.as_bytes())
}

fn open_regular_file(path: &Path) -> Result<(PathBuf, File, Metadata)> {
    let path = fs::canonicalize(path).map_err(operational)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .map_err(operational)?;
    let metadata = file.metadata().map_err(operational)?;
    if !metadata.is_file() {
        return Err(Failure::new(
            "not_regular_file",
            "Only regular files are supported",
        ));
    }
    Ok((path, file, metadata))
}

pub(crate) fn snapshot(path: &Path) -> Result<Snapshot> {
    text_snapshot(path)?
        .ok_or_else(|| Failure::new("unsupported_encoding", "File is not NUL-free UTF-8 text"))
}

fn text_snapshot(path: &Path) -> Result<Option<Snapshot>> {
    let (path, file, metadata) = open_regular_file(path)?;
    text_snapshot_from_open(path, file, metadata)
}

fn text_snapshot_from_open(
    path: PathBuf,
    file: File,
    metadata: Metadata,
) -> Result<Option<Snapshot>> {
    let expected_len = usize::try_from(metadata.len())
        .map_err(|_| Failure::new("io_error", "File size exceeds addressable memory"))?;
    let mut bytes = Vec::with_capacity(expected_len);
    (&file).read_to_end(&mut bytes).map_err(operational)?;
    let current_metadata = fs::metadata(&path).map_err(operational)?;
    if !same_file_state(&metadata, &current_metadata) {
        return Err(Failure::new(
            "file_changed",
            "File changed during the read. Retry the read.",
        ));
    }
    let stats = parallel_io::scan_chunk_simd(&bytes);
    if stats.has_nul {
        return Ok(None);
    }
    let content = match String::from_utf8(bytes) {
        Ok(content) => content,
        Err(_) => return Ok(None),
    };
    let revision = revision(&path, &content);
    Ok(Some(Snapshot {
        path,
        content,
        revision,
        metadata,
        file,
    }))
}

fn same_file_state(first: &Metadata, second: &Metadata) -> bool {
    first.dev() == second.dev()
        && first.ino() == second.ino()
        && first.len() == second.len()
        && first.mtime() == second.mtime()
        && first.mtime_nsec() == second.mtime_nsec()
        && first.ctime() == second.ctime()
        && first.ctime_nsec() == second.ctime_nsec()
}

fn line_ranges(content: &str) -> Vec<std::ops::Range<usize>> {
    let bytes = content.as_bytes();
    let mut ranges = Vec::new();
    let mut start = 0;
    for end in memchr::memchr_iter(b'\n', bytes) {
        ranges.push(start..end + 1);
        start = end + 1;
    }
    if start < bytes.len() {
        ranges.push(start..bytes.len());
    }
    ranges
}

fn read_budget_hint_for(size: usize, ceiling: usize, fallback: &str) -> String {
    if size <= ceiling {
        format!("Retry with max_bytes={size}.")
    } else {
        format!("The limit is {ceiling} bytes. {fallback}")
    }
}

pub(crate) fn slice_line_utf8(
    line: &[u8],
    byte_offset: u64,
    max_bytes: usize,
) -> Result<(usize, usize, bool)> {
    let bo = usize::try_from(byte_offset)
        .map_err(|_| Failure::new("invalid_range", "byte_offset exceeds line length"))?;
    if bo > line.len() {
        return Err(Failure::new(
            "invalid_range",
            format!(
                "byte_offset {byte_offset} exceeds line length {} bytes",
                line.len()
            ),
        ));
    }
    if bo < line.len() && (line[bo] & 0b1100_0000) == 0b1000_0000 {
        return Err(Failure::new(
            "invalid_range",
            "byte_offset must fall on a UTF-8 character boundary",
        ));
    }
    let remaining = &line[bo..];
    if remaining.len() <= max_bytes {
        return Ok((bo, line.len(), false));
    }
    let mut end = max_bytes;
    while end > 0 && (remaining[end] & 0b1100_0000) == 0b1000_0000 {
        end -= 1;
    }
    if end == 0 {
        return Err(Failure::new(
            "invalid_budget",
            "max_bytes is smaller than a single UTF-8 character",
        ));
    }
    Ok((bo, bo + end, true))
}

#[cfg(test)]
fn read_file(
    path: &Path,
    mode: ReadMode,
    offset: u64,
    limit: u32,
    max_bytes: usize,
) -> Result<Response> {
    read_file_chunked(path, mode, offset, 0, limit, max_bytes)
}

fn read_file_chunked(
    path: &Path,
    mode: ReadMode,
    offset: u64,
    byte_offset: u64,
    limit: u32,
    max_bytes: usize,
) -> Result<Response> {
    let ceiling = match mode {
        ReadMode::Window => OUTPUT_BYTES_MAX,
        ReadMode::Complete => COMPLETE_BYTES_MAX,
    };
    if max_bytes == 0 || max_bytes > ceiling {
        return Err(Failure::new(
            "invalid_budget",
            format!("max_bytes must be 1..{ceiling}"),
        ));
    }
    let (canonical_path, file, metadata) = open_regular_file(path)?;
    if matches!(mode, ReadMode::Complete) && metadata.len() > max_bytes as u64 {
        let size = metadata.len();
        let hint = read_budget_hint_for(
            usize::try_from(size).unwrap_or(usize::MAX),
            COMPLETE_BYTES_MAX,
            "Use window mode for text or select fields with jq for JSON.",
        );
        return Err(Failure::new(
            "read_too_large",
            format!("File is {size} bytes, exceeding max_bytes={max_bytes}. {hint}"),
        ));
    }
    if matches!(mode, ReadMode::Window) {
        if offset == 0 || limit == 0 || limit > WINDOW_LINES_MAX {
            return Err(Failure::new(
                "invalid_range",
                "offset must be positive and limit must be 1..1000",
            ));
        }
        if metadata.len() > parallel_io::SLAB_BYTES as u64 {
            let window = parallel_io::read_window_indexed(
                &canonical_path,
                &file,
                &metadata,
                offset,
                byte_offset,
                limit,
                max_bytes,
            )?;
            return Ok(Response::Read {
                path: canonical_path,
                revision: window.revision,
                content: window.content,
                start_line: window.start_line,
                end_line: window.end_line,
                total_lines: window.total_lines,
                next_line: window.next_line,
                byte_offset: window.byte_offset,
                next_byte_offset: window.next_byte_offset,
                line_truncated: window.line_truncated,
                complete: window.complete,
            });
        }
    }
    let snapshot = text_snapshot_from_open(canonical_path, file, metadata)?
        .ok_or_else(|| Failure::new("unsupported_encoding", "File is not NUL-free UTF-8 text"))?;
    let size = snapshot.content.len();
    if matches!(mode, ReadMode::Complete) && size > max_bytes {
        let hint = read_budget_hint_for(
            size,
            COMPLETE_BYTES_MAX,
            "Use window mode for text or select fields with jq for JSON.",
        );
        return Err(Failure::new(
            "read_too_large",
            format!("File is {size} bytes, exceeding max_bytes={max_bytes}. {hint}"),
        ));
    }
    let lines = line_ranges(&snapshot.content);
    let total_lines = lines.len() as u64;
    let (start, end) = match mode {
        ReadMode::Complete => (0, lines.len()),
        ReadMode::Window => {
            let start = (offset - 1) as usize;
            if start > lines.len() {
                return Err(Failure::new(
                    "invalid_range",
                    format!(
                        "offset is past EOF. File has {total_lines} lines, EOF is {}.",
                        total_lines + 1
                    ),
                ));
            }
            if start == lines.len() {
                if byte_offset > 0 {
                    return Err(Failure::new(
                        "invalid_range",
                        "byte_offset is non-zero at EOF",
                    ));
                }
                (start, start)
            } else {
                let first_line = &lines[start];
                let first_bytes = &snapshot.content.as_bytes()[first_line.clone()];
                if byte_offset > 0 || first_bytes.len() > max_bytes {
                    let (bo, chunk_end, truncated) =
                        slice_line_utf8(first_bytes, byte_offset, max_bytes)?;
                    let chunk =
                        &snapshot.content[first_line.start + bo..first_line.start + chunk_end];
                    let next_line = if truncated {
                        Some(offset)
                    } else if offset < total_lines {
                        Some(offset + 1)
                    } else {
                        None
                    };
                    return Ok(Response::Read {
                        path: snapshot.path,
                        revision: snapshot.revision,
                        content: chunk.to_owned(),
                        start_line: offset,
                        end_line: Some(offset),
                        total_lines,
                        next_line,
                        byte_offset: (truncated || bo > 0).then_some(bo as u64),
                        next_byte_offset: truncated.then_some(chunk_end as u64),
                        line_truncated: truncated,
                        complete: offset == 1 && bo == 0 && !truncated && total_lines == 1,
                    });
                }
                let mut end = start;
                let byte_start = first_line.start;
                for line in lines.iter().skip(start).take(limit as usize) {
                    if line.end - byte_start > max_bytes {
                        break;
                    }
                    end += 1;
                }
                (start, end)
            }
        }
    };
    let byte_start = lines
        .get(start)
        .map_or(snapshot.content.len(), |line| line.start);
    let byte_end = if end > start {
        lines[end - 1].end
    } else {
        byte_start
    };
    debug_assert!(start <= end && end <= lines.len());
    debug_assert!(end > start || start == lines.len());
    debug_assert!(byte_end - byte_start <= max_bytes);
    Ok(Response::Read {
        path: snapshot.path,
        revision: snapshot.revision,
        content: snapshot.content[byte_start..byte_end].to_owned(),
        start_line: start as u64 + 1,
        end_line: (end > start).then_some(end as u64),
        total_lines,
        next_line: (end < lines.len()).then_some(end as u64 + 1),
        byte_offset: None,
        next_byte_offset: None,
        line_truncated: false,
        complete: start == 0 && end == lines.len(),
    })
}

struct Replacement<'a> {
    start: usize,
    end: usize,
    content: &'a str,
}

fn apply_changes(content: &str, changes: &[Change]) -> Result<String> {
    if changes.is_empty() {
        return Err(Failure::new(
            "invalid_changes",
            "Provide at least one change",
        ));
    }
    let lines = line_ranges(content);
    let boundary = |line: u64| -> Result<usize> {
        if line == 0 || line > (lines.len() as u64) + 1 {
            return Err(Failure::new(
                "invalid_range",
                format!("Line {line} is outside 1..{}", lines.len() + 1),
            ));
        }
        Ok(lines
            .get((line - 1) as usize)
            .map_or(content.len(), |range| range.start))
    };
    let mut replacements = Vec::with_capacity(changes.len());
    for change in changes {
        let replacement = match change {
            Change::Replace {
                start_line,
                end_line,
                content,
            } => {
                if start_line > end_line || *end_line > lines.len() as u64 {
                    return Err(Failure::new(
                        "invalid_range",
                        "Replacement must name existing inclusive lines",
                    ));
                }
                Replacement {
                    start: boundary(*start_line)?,
                    end: boundary(end_line + 1)?,
                    content,
                }
            }
            Change::InsertBefore { line, content } => {
                if content.is_empty() {
                    return Err(Failure::new(
                        "invalid_changes",
                        "Insertion content must not be empty",
                    ));
                }
                let start = boundary(*line)?;
                Replacement {
                    start,
                    end: start,
                    content,
                }
            }
        };
        if replacement.content.contains('\0') {
            return Err(Failure::new(
                "unsupported_encoding",
                "Replacement content must not contain NUL",
            ));
        }
        replacements.push(replacement);
    }
    replacements.sort_by_key(|replacement| (replacement.start, replacement.end));
    for pair in replacements.windows(2) {
        if pair[1].start < pair[0].end || pair[1].start == pair[0].start {
            return Err(Failure::new(
                "overlapping_changes",
                "Changes overlap or share an insertion boundary. Merge them.",
            ));
        }
    }
    let mut output = String::with_capacity(content.len());
    let mut cursor = 0;
    for replacement in replacements {
        output.push_str(&content[cursor..replacement.start]);
        output.push_str(replacement.content);
        cursor = replacement.end;
    }
    output.push_str(&content[cursor..]);
    Ok(output)
}

fn edit_file(path: &Path, expected_revision: &str, changes: &[Change]) -> Result<Response> {
    let original = snapshot(path)?;
    original
        .file
        .try_lock()
        .map_err(|error| Failure::new("file_locked", error.to_string()))?;
    if original.revision != expected_revision {
        return Err(Failure {
            error: "stale_revision",
            message: {
                let line = match changes.first() {
                    Some(Change::Replace { start_line, .. }) => *start_line,
                    Some(Change::InsertBefore { line, .. }) => *line,
                    None => 1,
                };
                let start = line.saturating_sub(2) as usize;
                let excerpt = original
                    .content
                    .lines()
                    .enumerate()
                    .skip(start)
                    .take(3)
                    .map(|(i, text)| {
                        format!("{} | {}", i + 1, text.chars().take(160).collect::<String>())
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!(
                    "File changed since your read. Read it again before editing. Current context near line {line}:\n{excerpt}"
                )
            },
            current_revision: Some(original.revision),
        });
    }
    if original.metadata.nlink() != 1 {
        return Err(Failure::new(
            "hardlinked_file",
            "Atomic replacement would break hard links. Edit refused.",
        ));
    }
    let updated = apply_changes(&original.content, changes)?;
    let response = edit_response(&original.path, Some(&original.content), &updated);
    if updated == original.content {
        return Ok(response);
    }
    replace_file_atomic(path, &original, updated.as_bytes())?;
    Ok(response)
}

pub(crate) fn replace_file_atomic(
    requested_path: &Path,
    original: &Snapshot,
    updated: &[u8],
) -> Result<()> {
    if original.metadata.nlink() != 1 {
        return Err(Failure::new(
            "hardlinked_file",
            "Atomic replacement would break hard links. Edit refused.",
        ));
    }
    let parent = original
        .path
        .parent()
        .ok_or_else(|| Failure::new("invalid_path", "File has no parent"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent).map_err(operational)?;
    temporary.write_all(updated).map_err(operational)?;
    chown(
        temporary.path(),
        Some(original.metadata.uid()),
        Some(original.metadata.gid()),
    )
    .map_err(operational)?;
    match temporary.as_file().list_xattr() {
        Ok(names) => {
            for name in names {
                temporary
                    .as_file()
                    .remove_xattr(&name)
                    .map_err(operational)?;
            }
        }
        Err(error)
            if error.kind() == io::ErrorKind::Unsupported
                || error.raw_os_error() == Some(libc::EOPNOTSUPP) => {}
        Err(error) => return Err(operational(error)),
    }
    match original.file.list_xattr() {
        Ok(names) => {
            for name in names {
                let value = original
                    .file
                    .get_xattr(&name)
                    .map_err(operational)?
                    .ok_or_else(|| {
                        Failure::new(
                            "file_changed",
                            "An extended attribute changed during the edit",
                        )
                    })?;
                temporary
                    .as_file()
                    .set_xattr(&name, &value)
                    .map_err(operational)?;
            }
        }
        Err(error)
            if error.kind() == io::ErrorKind::Unsupported
                || error.raw_os_error() == Some(libc::EOPNOTSUPP) => {}
        Err(error) => return Err(operational(error)),
    }
    temporary
        .as_file()
        .set_permissions(original.metadata.permissions())
        .map_err(operational)?;
    temporary.as_file().sync_all().map_err(operational)?;
    let current = snapshot(requested_path)?;
    if current.path != original.path
        || current.revision != original.revision
        || !same_file_state(&current.metadata, &original.metadata)
    {
        return Err(Failure::new(
            "file_changed",
            "File changed while preparing the edit. Nothing was written.",
        ));
    }
    temporary
        .persist(&original.path)
        .map_err(|error| operational(error.error))?;
    Ok(())
}

pub(crate) fn create_file_atomic(
    path: &Path,
    content: &[u8],
    permissions: Option<fs::Permissions>,
    create_parents: bool,
) -> Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| Failure::new("invalid_path", "Path must name a file"))?;
    let raw_parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    if create_parents {
        fs::create_dir_all(raw_parent).map_err(operational)?;
    }
    let parent = fs::canonicalize(raw_parent).map_err(operational)?;
    let target = parent.join(name);
    let mut temporary = tempfile::NamedTempFile::new_in(&parent).map_err(operational)?;
    temporary.write_all(content).map_err(operational)?;
    if let Some(perms) = permissions {
        temporary
            .as_file()
            .set_permissions(perms)
            .map_err(operational)?;
    }
    temporary.as_file().sync_all().map_err(operational)?;
    temporary
        .persist_noclobber(&target)
        .map_err(|error| operational(error.error))?;
    Ok(target)
}

fn create_file(path: &Path, content: &str) -> Result<Response> {
    if content.contains('\0') {
        return Err(Failure::new(
            "invalid_content",
            "New file must be NUL-free UTF-8",
        ));
    }
    let target = create_file_atomic(path, content.as_bytes(), None, false)?;
    Ok(edit_response(&target, None, content))
}

fn edit_response(path: &Path, original: Option<&str>, updated: &str) -> Response {
    let changed = original.is_none_or(|original| original != updated);
    let original = original.unwrap_or_default();
    let diff = similar::TextDiff::configure()
        .timeout(Duration::from_millis(100))
        .diff_lines(original, updated)
        .unified_diff()
        .context_radius(3)
        .header(&path.to_string_lossy(), &path.to_string_lossy())
        .to_string();
    let mut end = diff.len().min(OUTPUT_BYTES_MAX);
    while !diff.is_char_boundary(end) {
        end -= 1;
    }
    Response::Edited {
        path: path.to_owned(),
        revision: revision(path, updated),
        diff: diff[..end].to_owned(),
        diff_complete: end == diff.len(),
        changed,
    }
}

#[cfg(test)]
mod tests;
