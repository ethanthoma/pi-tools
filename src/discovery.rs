use crate::{
    Failure, OUTPUT_BYTES_MAX, Result, Utf8StreamValidator, finalize_revision, operational,
    revision_digest, same_file_state, text_snapshot,
};
use aho_corasick::{AhoCorasick, AhoCorasickBuilder};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use neo_frizbee::{CaseMatching, Config, Matcher, UnicodeMatching};
use regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const CACHE_ROOTS_MAX: usize = 8;

struct InotifyGuard {
    fd: i32,
}

impl InotifyGuard {
    fn new(directories: &[PathBuf]) -> Option<Self> {
        // SAFETY: Linux inotify_init1 with valid flags returns a new fd or -1.
        let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
        if fd < 0 {
            return None;
        }
        let guard = Self { fd };
        let mask = libc::IN_MODIFY
            | libc::IN_ATTRIB
            | libc::IN_MOVED_FROM
            | libc::IN_MOVED_TO
            | libc::IN_CREATE
            | libc::IN_DELETE
            | libc::IN_DELETE_SELF
            | libc::IN_MOVE_SELF;
        for dir in directories {
            let Ok(path) = CString::new(dir.as_os_str().as_bytes()) else {
                return None;
            };
            // SAFETY: fd is valid and path is a NUL-terminated C string.
            if unsafe { libc::inotify_add_watch(guard.fd, path.as_ptr(), mask) } < 0 {
                return None;
            }
        }
        Some(guard)
    }

    fn is_clean(&self) -> bool {
        let mut buffer = [0_u8; 64];
        // SAFETY: fd is valid and non-blocking; buffer is writable for 64 bytes.
        let read = unsafe { libc::read(self.fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        read < 0 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::WouldBlock
    }
}

impl Drop for InotifyGuard {
    fn drop(&mut self) {
        // SAFETY: fd is owned exclusively by this InotifyGuard.
        unsafe {
            libc::close(self.fd);
        }
    }
}

struct CachedWalk {
    files: Vec<Entry>,
    guard: InotifyGuard,
}

thread_local! {
    static WALK_CACHE: RefCell<HashMap<(PathBuf, bool), CachedWalk>> =
        RefCell::new(HashMap::new());
}

const ENTRIES_MAX: usize = 100_000;
const PAGE_FILES_BYTES_MAX: u64 = 128 * 1024 * 1024;
const PAGE_ENVELOPE_BYTES: usize = 128;
const STREAM_CHUNK_BYTES: usize = 64 * 1024;

const _: () = assert!(crate::STREAM_FILE_BYTES_MAX <= PAGE_FILES_BYTES_MAX);

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Scope {
    pub root: PathBuf,
    #[serde(default)]
    pub include: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FindMode {
    #[default]
    Fuzzy,
    Glob,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct FindRequest {
    pub scope: Scope,
    pub query: String,
    #[serde(default)]
    pub mode: FindMode,
    #[serde(default = "page_default")]
    pub limit: u32,
    #[serde(default)]
    pub cursor: Option<String>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SearchMode {
    #[default]
    Literal,
    Regex,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct SearchRequest {
    pub scope: Scope,
    pub query: String,
    #[serde(default)]
    pub mode: SearchMode,
    #[serde(default = "case_sensitive_default")]
    pub case_sensitive: bool,
    #[serde(default)]
    pub context: u32,
    #[serde(default = "page_default")]
    pub limit: u32,
    #[serde(default)]
    pub cursor: Option<String>,
}

fn page_default() -> u32 {
    20
}
fn case_sensitive_default() -> bool {
    true
}

#[derive(Debug, Serialize)]
pub(crate) struct FindPage {
    pub root: PathBuf,
    pub matches: Vec<FoundPath>,
    pub next_cursor: Option<String>,
    pub complete: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct FoundPath {
    pub path: PathBuf,
    pub match_kind: PathMatchKind,
    pub score: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PathMatchKind {
    Glob,
    ExactPath,
    ExactFilename,
    PathComponent,
    Fuzzy,
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct Skipped {
    pub binary: u32,
    pub oversized: u32,
}

#[derive(Debug, Serialize)]
pub(crate) struct SearchPage {
    pub root: PathBuf,
    pub matches: Vec<ContentMatch>,
    pub skipped: Skipped,
    pub next_cursor: Option<String>,
    pub complete: bool,
}

#[derive(Debug, Serialize)]
pub(crate) struct ContentMatch {
    pub path: PathBuf,
    pub revision: String,
    pub line: u32,
    pub start_line: u32,
    pub end_line: u32,
    pub content: String,
}

#[derive(Clone)]
struct Entry {
    path: PathBuf,
    relative: String,
    metadata: Metadata,
}

struct Inventory {
    root: PathBuf,
    /// Hot contiguous relative paths for cache-friendly fuzzy/glob ranking in `find`.
    relatives: Vec<String>,
    /// Cold file paths and metadata used only for final output and `search`.
    files: Vec<Entry>,
    fingerprint: String,
}

fn validate(query: &str, limit: u32) -> Result<()> {
    if query.is_empty() || query.len() > 1024 || query.contains(['\n', '\r', '\0']) {
        return Err(Failure::new(
            "invalid_query",
            "Query must be 1..1024 UTF-8 bytes without newlines or NUL",
        ));
    }
    if !(1..=100).contains(&limit) {
        return Err(Failure::new("invalid_limit", "limit must be 1..100"));
    }
    Ok(())
}

fn globs(patterns: &[String]) -> Result<GlobSet> {
    if patterns.len() > 32 || patterns.iter().any(|pattern| pattern.len() > 1024) {
        return Err(Failure::new(
            "invalid_glob",
            "Use at most 32 glob patterns, each at most 1024 bytes",
        ));
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(
            Glob::new(pattern).map_err(|error| Failure::new("invalid_glob", error.to_string()))?,
        );
    }
    builder
        .build()
        .map_err(|error| Failure::new("invalid_glob", error.to_string()))
}

#[derive(Clone, Copy)]
enum RootKind {
    DirectoryOnly,
    DirectoryOrFile,
}

fn include_literal_prefixes(patterns: &[String]) -> Option<Vec<String>> {
    if patterns.is_empty() {
        return None;
    }
    let mut prefixes = Vec::with_capacity(patterns.len());
    for pattern in patterns {
        let meta = pattern
            .as_bytes()
            .iter()
            .position(|byte| matches!(byte, b'*' | b'?' | b'[' | b']' | b'{' | b'}' | b'\\'))
            .unwrap_or(pattern.len());
        if meta == 0 {
            return None;
        }
        prefixes.push(pattern[..meta].to_owned());
    }
    Some(prefixes)
}

fn directory_may_match_prefixes(relative_dir: &str, prefixes: &[String]) -> bool {
    let dir_bytes = relative_dir.as_bytes();
    prefixes.iter().any(|prefix| {
        let prefix_bytes = prefix.as_bytes();
        if prefix_bytes.len() <= dir_bytes.len() {
            dir_bytes.starts_with(prefix_bytes)
        } else {
            prefix_bytes.starts_with(dir_bytes) && prefix_bytes[dir_bytes.len()] == b'/'
        }
    })
}

fn is_ignorable_walk_error(error: &ignore::Error) -> bool {
    error.io_error().is_some_and(|io| {
        matches!(
            io.kind(),
            std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::NotFound
        )
    })
}

fn build_inventory(
    root: PathBuf,
    files: Vec<Entry>,
    scope: &Scope,
    identity: &[u8],
) -> Result<Inventory> {
    let mut digest = Sha256::new();
    digest.update(b"pi-files-discovery\0");
    digest.update(root.as_os_str().as_encoded_bytes());
    digest.update(b"\0");
    digest.update(identity);
    digest.update(b"\0");
    digest.update(
        serde_json::to_vec(scope)
            .map_err(|error| Failure::new("invalid_request", error.to_string()))?,
    );
    digest.update(b"\0");
    for entry in &files {
        digest.update((entry.relative.len() as u64).to_le_bytes());
        digest.update(entry.relative.as_bytes());
        for value in [
            entry.metadata.dev(),
            entry.metadata.ino(),
            entry.metadata.len(),
            entry.metadata.mtime() as u64,
            entry.metadata.mtime_nsec() as u64,
            entry.metadata.ctime() as u64,
            entry.metadata.ctime_nsec() as u64,
        ] {
            digest.update(value.to_le_bytes());
        }
    }
    let relatives: Vec<String> = files.iter().map(|entry| entry.relative.clone()).collect();
    Ok(Inventory {
        root,
        relatives,
        files,
        fingerprint: format!("{:x}", digest.finalize()),
    })
}

fn inventory(scope: &Scope, identity: &[u8], root_kind: RootKind) -> Result<Inventory> {
    let root = std::fs::canonicalize(&scope.root).map_err(operational)?;
    let root_metadata = std::fs::metadata(&root).map_err(operational)?;
    if root.to_str().is_none() {
        return Err(Failure::new("unsupported_path", "Root is not valid UTF-8"));
    }
    let include = globs(&scope.include)?;
    let exclude = globs(&scope.exclude)?;
    if root_metadata.is_file() {
        return match root_kind {
            RootKind::DirectoryOnly => Err(Failure::new(
                "invalid_root",
                "root must be a directory. Use include to select a file.",
            )),
            RootKind::DirectoryOrFile => {
                let name = root
                    .file_name()
                    .and_then(|value| value.to_str())
                    .ok_or_else(|| {
                        Failure::new("unsupported_path", "Root filename is not valid UTF-8")
                    })?;
                let mut files = Vec::new();
                if (include.is_empty() || include.is_match(name)) && !exclude.is_match(name) {
                    files.push(Entry {
                        path: root.clone(),
                        relative: name.to_owned(),
                        metadata: root_metadata,
                    });
                }
                build_inventory(root, files, scope, identity)
            }
        };
    }
    if !root_metadata.is_dir() {
        return Err(Failure::new(
            "invalid_root",
            match root_kind {
                RootKind::DirectoryOnly => {
                    "root must be a directory. Use include to select a file."
                }
                RootKind::DirectoryOrFile => "root must be a directory or regular file.",
            },
        ));
    }
    let cache_key = (root.clone(), scope.hidden);
    let cached_files = WALK_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(entry) = cache.get(&cache_key)
            && entry.guard.is_clean()
        {
            return Some(entry.files.clone());
        }
        cache.remove(&cache_key);
        None
    });
    let all_files = match cached_files {
        Some(files) => files,
        None => {
            let pruned_prefixes = include_literal_prefixes(&scope.include);
            let cacheable = pruned_prefixes.is_none();
            let filter_root = root.clone();
            let mut builder = WalkBuilder::new(&root);
            builder
                .hidden(!scope.hidden)
                .follow_links(false)
                .require_git(false)
                .git_global(false)
                .filter_entry(move |entry| {
                    if entry.file_name() == ".git" {
                        return false;
                    }
                    if let Some(prefixes) = &pruned_prefixes
                        && entry.depth() > 0
                        && entry.file_type().is_some_and(|kind| kind.is_dir())
                        && let Ok(relative) = entry.path().strip_prefix(&filter_root)
                        && let Some(relative_str) = relative.to_str()
                    {
                        return directory_may_match_prefixes(relative_str, prefixes);
                    }
                    true
                });
            let mut walked = Vec::new();
            let mut directories = Vec::new();
            for (index, entry) in builder.build().enumerate() {
                if index >= ENTRIES_MAX {
                    return Err(Failure::new(
                        "scope_too_large",
                        "Traversal exceeds 100000 entries. Narrow root.",
                    ));
                }
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(error) if index > 0 && is_ignorable_walk_error(&error) => continue,
                    Err(error) => return Err(Failure::new("discovery_failed", error.to_string())),
                };
                if let Some(error) = entry.error() {
                    if index > 0 && is_ignorable_walk_error(error) {
                        continue;
                    }
                    return Err(Failure::new("discovery_failed", error.to_string()));
                }
                if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    directories.push(entry.path().to_owned());
                    continue;
                }
                if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                    continue;
                }
                let relative = entry
                    .path()
                    .strip_prefix(&root)
                    .map_err(|error| Failure::new("invalid_path", error.to_string()))?;
                let relative = relative.to_str().ok_or_else(|| {
                    Failure::new("unsupported_path", "A discovered path is not valid UTF-8")
                })?;
                let metadata = match entry.metadata() {
                    Ok(metadata) => metadata,
                    Err(error) if is_ignorable_walk_error(&error) => continue,
                    Err(error) => return Err(Failure::new("discovery_failed", error.to_string())),
                };
                walked.push(Entry {
                    path: entry.path().to_owned(),
                    relative: relative.to_owned(),
                    metadata,
                });
            }
            walked.sort_by(|first, second| first.relative.cmp(&second.relative));
            if cacheable && let Some(guard) = InotifyGuard::new(&directories) {
                WALK_CACHE.with(|cache| {
                    let mut cache = cache.borrow_mut();
                    if cache.len() >= CACHE_ROOTS_MAX {
                        cache.clear();
                    }
                    cache.insert(
                        cache_key,
                        CachedWalk {
                            files: walked.clone(),
                            guard,
                        },
                    );
                });
            }
            walked
        }
    };
    let files: Vec<Entry> = all_files
        .into_iter()
        .filter(|entry| {
            (include.is_empty() || include.is_match(&entry.relative))
                && !exclude.is_match(&entry.relative)
        })
        .collect();
    build_inventory(root, files, scope, identity)
}

fn cursor_parts<'a>(cursor: &'a str, fingerprint: &str, count: usize) -> Result<Vec<&'a str>> {
    if cursor.len() > 256 {
        return Err(Failure::new("invalid_cursor", "Cursor exceeds 256 bytes"));
    }
    let parts: Vec<_> = cursor.split(':').collect();
    if parts.len() != count {
        return Err(Failure::new("invalid_cursor", "Malformed cursor"));
    }
    if parts[0] != fingerprint {
        return Err(Failure::new(
            "stale_cursor",
            "Query, scope, or file inventory changed. Restart without cursor.",
        ));
    }
    Ok(parts)
}

fn cursor_number(value: &str) -> Result<usize> {
    value
        .parse::<usize>()
        .map_err(|error| Failure::new("invalid_cursor", error.to_string()))
}

fn fits(page: &impl Serialize) -> Result<bool> {
    // Reserve the response discriminator and bounded cursor/skip-counter growth.
    Ok(serde_json::to_vec(page)
        .map_err(|error| Failure::new("invalid_response", error.to_string()))?
        .len()
        + PAGE_ENVELOPE_BYTES
        <= OUTPUT_BYTES_MAX)
}

pub(crate) fn find(request: FindRequest) -> Result<FindPage> {
    validate(&request.query, request.limit)?;
    let identity = serde_json::to_vec(&("find", &request.query, &request.mode))
        .map_err(|error| Failure::new("invalid_request", error.to_string()))?;
    let query_glob = match request.mode {
        FindMode::Glob => Some(globs(std::slice::from_ref(&request.query))?),
        FindMode::Fuzzy => None,
    };
    let inventory = inventory(&request.scope, &identity, RootKind::DirectoryOnly)?;
    let names: Vec<&str> = inventory.relatives.iter().map(String::as_str).collect();
    let candidates: Vec<(usize, u16)> = match &query_glob {
        Some(glob) => names
            .iter()
            .enumerate()
            .filter(|(_, name)| glob.is_match(name))
            .map(|(index, _)| (index, 0))
            .collect(),
        None => Matcher::new(
            request.query.as_str(),
            &Config::default()
                .casing(CaseMatching::Ignore)
                .unicode(UnicodeMatching::Always),
        )
        .match_list(&names)
        .into_iter()
        .map(|found| (found.index as usize, found.score))
        .collect(),
    };
    let query_lower = request.query.to_lowercase();
    let mut ranked: Vec<_> = candidates
        .into_iter()
        .map(|(index, score)| {
            let lower = inventory.relatives[index].to_lowercase();
            let kind = if query_glob.is_some() {
                PathMatchKind::Glob
            } else if lower == query_lower {
                PathMatchKind::ExactPath
            } else if lower.rsplit('/').next() == Some(query_lower.as_str()) {
                PathMatchKind::ExactFilename
            } else if lower.split('/').any(|part| part == query_lower) {
                PathMatchKind::PathComponent
            } else {
                PathMatchKind::Fuzzy
            };
            (kind, Reverse(score), index)
        })
        .collect();
    ranked.sort_unstable();
    let start = match &request.cursor {
        Some(cursor) => cursor_number(cursor_parts(cursor, &inventory.fingerprint, 2)?[1])?,
        None => 0,
    };
    if start > ranked.len() {
        return Err(Failure::new(
            "invalid_cursor",
            "Cursor is past the result list",
        ));
    }
    let mut page = FindPage {
        root: inventory.root,
        matches: Vec::new(),
        next_cursor: None,
        complete: false,
    };
    for (position, &(kind, Reverse(score), index)) in ranked
        .iter()
        .enumerate()
        .skip(start)
        .take(request.limit as usize)
    {
        let next = format!("{}:{}", inventory.fingerprint, position + 1);
        page.next_cursor = Some(next);
        page.matches.push(FoundPath {
            path: inventory.files[index].path.clone(),
            score,
            match_kind: kind,
        });
        if !fits(&page)? {
            page.matches.pop();
            if page.matches.is_empty() {
                return Err(Failure::new(
                    "result_too_large",
                    "A path result exceeds the output budget",
                ));
            }
            page.next_cursor = Some(format!("{}:{position}", inventory.fingerprint));
            return Ok(page);
        }
    }
    if start + page.matches.len() == ranked.len() {
        page.next_cursor = None;
        page.complete = true;
    }
    Ok(page)
}

struct SearchPosition {
    file: usize,
    line: usize,
    skipped: Skipped,
}

impl SearchPosition {
    fn parse(cursor: Option<&str>, fingerprint: &str, file_count: usize) -> Result<Self> {
        let position = match cursor {
            Some(cursor) => {
                let parts = cursor_parts(cursor, fingerprint, 5)?;
                Self {
                    file: cursor_number(parts[1])?,
                    line: cursor_number(parts[2])?,
                    skipped: Skipped {
                        binary: cursor_number(parts[3])?
                            .try_into()
                            .map_err(|_| Failure::new("invalid_cursor", "Invalid skip count"))?,
                        oversized: cursor_number(parts[4])?
                            .try_into()
                            .map_err(|_| Failure::new("invalid_cursor", "Invalid skip count"))?,
                    },
                }
            }
            None => Self {
                file: 0,
                line: 0,
                skipped: Skipped::default(),
            },
        };
        let skipped = u64::from(position.skipped.binary) + u64::from(position.skipped.oversized);
        if position.file > file_count
            || (position.file == file_count && position.line != 0)
            || skipped > position.file as u64
        {
            return Err(Failure::new(
                "invalid_cursor",
                "Cursor is outside the inventory",
            ));
        }
        Ok(position)
    }
}

fn search_cursor(fingerprint: &str, file: usize, line: usize, skipped: &Skipped) -> String {
    format!(
        "{fingerprint}:{file}:{line}:{}:{}",
        skipped.binary, skipped.oversized
    )
}

const CONTENT_CACHE_FILE_MAX: usize = 256 * 1024;
const CONTENT_CACHE_TOTAL_MAX: usize = 64 * 1024 * 1024;

type FileKey = (u64, u64, u64, i64, i64);

struct ContentCache {
    entries: HashMap<FileKey, std::sync::Arc<str>>,
    total_bytes: usize,
}

fn content_cache() -> &'static std::sync::RwLock<ContentCache> {
    static CACHE: std::sync::OnceLock<std::sync::RwLock<ContentCache>> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| {
        std::sync::RwLock::new(ContentCache {
            entries: HashMap::new(),
            total_bytes: 0,
        })
    })
}

fn file_key(metadata: &Metadata) -> FileKey {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
    )
}

fn binary_prefix(path: &Path) -> std::io::Result<bool> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("Not a regular file"));
    }
    let mut prefix = [0; 8192];
    let count = file.read(&mut prefix)?;
    Ok(memchr::memchr(0, &prefix[..count]).is_some())
}

fn search_file_error(entry: &Entry, mut failure: Failure) -> Failure {
    failure.message = format!("{}: {}", entry.path.display(), failure.message);
    failure
}

struct MatchedFile {
    path: PathBuf,
    content: String,
    revision: String,
}

enum StoredLine {
    Text(String),
    TooLarge,
}

enum StreamMatchContent {
    Text(String),
    TooLarge,
}

struct StreamMatch {
    line_index: usize,
    start_line_index: usize,
    end_line_index: usize,
    content: StreamMatchContent,
}

struct PendingMatch {
    line_index: usize,
    start_line_index: usize,
    end_line_index: usize,
    content: StreamMatchContent,
    trailing_needed: usize,
}

struct StreamMatchedFile {
    path: PathBuf,
    revision: String,
    total_lines: usize,
    matches: Vec<StreamMatch>,
    truncated: bool,
}

enum ScanOutcome {
    Binary,
    Oversized,
    NoMatch,
    Matched(MatchedFile),
    StreamMatched(StreamMatchedFile),
}

#[derive(Clone, Copy)]
struct StreamSearchParams<'a> {
    start_line: usize,
    literal_prefilter: Option<&'a AhoCorasick>,
    literal_query_len: usize,
    matcher: &'a regex::Regex,
    context: usize,
    max_matches: usize,
}

enum CompleteLine<'a> {
    Fits(&'a str),
    Oversized { matched: bool },
}

fn literal_chunk_matches(
    ac: &AhoCorasick,
    overlap: &mut Vec<u8>,
    segment: &[u8],
    overlap_max: usize,
) -> bool {
    let matched = if overlap.is_empty() {
        ac.is_match(segment)
    } else {
        let mut window = Vec::with_capacity(overlap.len() + segment.len());
        window.extend_from_slice(overlap);
        window.extend_from_slice(segment);
        ac.is_match(&window)
    };
    if !matched && overlap_max > 0 {
        if segment.len() >= overlap_max {
            overlap.clear();
            overlap.extend_from_slice(&segment[segment.len() - overlap_max..]);
        } else {
            let keep = overlap_max.saturating_sub(segment.len());
            if overlap.len() > keep {
                let drop = overlap.len() - keep;
                overlap.drain(..drop);
            }
            overlap.extend_from_slice(segment);
        }
    }
    matched
}

struct StreamScanner<'a> {
    params: StreamSearchParams<'a>,
    overlap_max: usize,
    context_start: usize,
    line_buffer: Vec<u8>,
    line_oversized: bool,
    oversized_matched: bool,
    literal_overlap: Vec<u8>,
    ring_before: VecDeque<StoredLine>,
    pending: VecDeque<PendingMatch>,
    collected: Vec<StreamMatch>,
    collected_bytes: usize,
    stop_new_matches: bool,
    truncated: bool,
}

impl<'a> StreamScanner<'a> {
    fn new(params: StreamSearchParams<'a>) -> Self {
        Self {
            params,
            overlap_max: params.literal_query_len.saturating_sub(1),
            context_start: params.start_line.saturating_sub(params.context),
            line_buffer: Vec::new(),
            line_oversized: false,
            oversized_matched: false,
            literal_overlap: Vec::new(),
            ring_before: VecDeque::with_capacity(params.context),
            pending: VecDeque::new(),
            collected: Vec::new(),
            collected_bytes: 0,
            stop_new_matches: false,
            truncated: false,
        }
    }

    fn fast_tail(&self) -> bool {
        self.stop_new_matches && self.pending.is_empty()
    }

    fn wants_line(&self, line_index: usize) -> bool {
        line_index >= self.context_start && !self.fast_tail()
    }

    fn append_segment(&mut self, segment: &[u8], line_index: usize) {
        if !self.line_oversized {
            if self.line_buffer.len() + segment.len() <= OUTPUT_BYTES_MAX {
                self.line_buffer.extend_from_slice(segment);
                return;
            }
            self.line_oversized = true;
            if line_index >= self.params.start_line && !self.stop_new_matches {
                if let Some(prefilter) = self.params.literal_prefilter {
                    if prefilter.is_match(self.line_buffer.as_slice()) {
                        self.oversized_matched = true;
                    } else {
                        if self.overlap_max > 0 {
                            let tail_start =
                                self.line_buffer.len().saturating_sub(self.overlap_max);
                            self.literal_overlap.clear();
                            self.literal_overlap
                                .extend_from_slice(&self.line_buffer[tail_start..]);
                        }
                        if literal_chunk_matches(
                            prefilter,
                            &mut self.literal_overlap,
                            segment,
                            self.overlap_max,
                        ) {
                            self.oversized_matched = true;
                        }
                    }
                    self.line_buffer.clear();
                } else if self.line_buffer.len() + segment.len() <= crate::FILE_BYTES_MAX as usize {
                    self.line_buffer.extend_from_slice(segment);
                } else {
                    self.line_buffer.clear();
                }
            } else {
                self.line_buffer.clear();
            }
        } else if line_index >= self.params.start_line
            && !self.stop_new_matches
            && !self.oversized_matched
        {
            if let Some(prefilter) = self.params.literal_prefilter {
                if literal_chunk_matches(
                    prefilter,
                    &mut self.literal_overlap,
                    segment,
                    self.overlap_max,
                ) {
                    self.oversized_matched = true;
                }
            } else if self.line_buffer.len() + segment.len() <= crate::FILE_BYTES_MAX as usize {
                self.line_buffer.extend_from_slice(segment);
            }
        }
    }

    fn finish_line(&mut self, line_index: usize) -> std::result::Result<(), ()> {
        let payload = if !self.line_oversized {
            let text = std::str::from_utf8(&self.line_buffer).map_err(|_| ())?;
            CompleteLine::Fits(text)
        } else {
            if self.params.literal_prefilter.is_none()
                && !self.oversized_matched
                && !self.line_buffer.is_empty()
                && line_index >= self.params.start_line
                && !self.stop_new_matches
                && let Ok(text) = std::str::from_utf8(&self.line_buffer)
            {
                self.oversized_matched = self.params.matcher.is_match(text);
            }
            CompleteLine::Oversized {
                matched: self.oversized_matched,
            }
        };
        for item in &mut self.pending {
            item.end_line_index = line_index;
            item.trailing_needed -= 1;
            match (&mut item.content, &payload) {
                (StreamMatchContent::Text(buffer), CompleteLine::Fits(text))
                    if buffer.len() + text.len() <= OUTPUT_BYTES_MAX =>
                {
                    buffer.push_str(text);
                }
                _ => item.content = StreamMatchContent::TooLarge,
            }
        }
        while self
            .pending
            .front()
            .is_some_and(|item| item.trailing_needed == 0)
        {
            if let Some(done) = self.pending.pop_front() {
                if let StreamMatchContent::Text(ref text) = done.content {
                    self.collected_bytes += text.len();
                }
                self.collected.push(StreamMatch {
                    line_index: done.line_index,
                    start_line_index: done.start_line_index,
                    end_line_index: done.end_line_index,
                    content: done.content,
                });
            }
        }
        if line_index >= self.params.start_line && !self.stop_new_matches {
            let matched = match payload {
                CompleteLine::Fits(text) => match self.params.literal_prefilter {
                    Some(prefilter) => prefilter.is_match(text.as_bytes()),
                    None => self.params.matcher.is_match(text),
                },
                CompleteLine::Oversized { matched } => matched,
            };
            if matched {
                let start_line_index = line_index.saturating_sub(self.params.context);
                let content = match payload {
                    CompleteLine::Oversized { .. } => StreamMatchContent::TooLarge,
                    CompleteLine::Fits(text) => {
                        let mut assembled = String::new();
                        let mut ok = true;
                        for previous in &self.ring_before {
                            match previous {
                                StoredLine::Text(previous_text)
                                    if assembled.len() + previous_text.len()
                                        <= OUTPUT_BYTES_MAX =>
                                {
                                    assembled.push_str(previous_text);
                                }
                                _ => {
                                    ok = false;
                                    break;
                                }
                            }
                        }
                        if ok && assembled.len() + text.len() <= OUTPUT_BYTES_MAX {
                            assembled.push_str(text);
                            StreamMatchContent::Text(assembled)
                        } else {
                            StreamMatchContent::TooLarge
                        }
                    }
                };
                if self.params.context == 0 {
                    if let StreamMatchContent::Text(ref text) = content {
                        self.collected_bytes += text.len();
                    }
                    self.collected.push(StreamMatch {
                        line_index,
                        start_line_index,
                        end_line_index: line_index,
                        content,
                    });
                } else {
                    self.pending.push_back(PendingMatch {
                        line_index,
                        start_line_index,
                        end_line_index: line_index,
                        content,
                        trailing_needed: self.params.context,
                    });
                }
                let pending_bytes: usize = self
                    .pending
                    .iter()
                    .map(|item| match &item.content {
                        StreamMatchContent::Text(text) => text.len(),
                        StreamMatchContent::TooLarge => 0,
                    })
                    .sum();
                if self.collected.len() + self.pending.len() >= self.params.max_matches
                    || self.collected_bytes + pending_bytes >= OUTPUT_BYTES_MAX
                {
                    self.stop_new_matches = true;
                    self.truncated = true;
                }
            }
        }
        if self.params.context > 0 && !self.stop_new_matches && line_index >= self.context_start {
            if self.ring_before.len() == self.params.context {
                self.ring_before.pop_front();
            }
            self.ring_before.push_back(match payload {
                CompleteLine::Fits(text) => StoredLine::Text(text.to_owned()),
                CompleteLine::Oversized { .. } => StoredLine::TooLarge,
            });
        }
        self.line_buffer.clear();
        self.literal_overlap.clear();
        self.line_oversized = false;
        self.oversized_matched = false;
        Ok(())
    }
}

fn scan_large_file(entry: &Entry, params: &StreamSearchParams<'_>) -> Result<ScanOutcome> {
    let mut file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&entry.path)
        .map_err(|error| search_file_error(entry, operational(error)))?;
    let metadata = file
        .metadata()
        .map_err(|error| search_file_error(entry, operational(error)))?;
    if !metadata.is_file() {
        return Err(search_file_error(
            entry,
            Failure::new("not_a_file", "Path is not a regular file"),
        ));
    }
    if !same_file_state(&metadata, &entry.metadata) {
        return Err(Failure::new(
            "stale_inventory",
            "A file changed while searching. Restart without cursor.",
        ));
    }
    if metadata.len() > crate::STREAM_FILE_BYTES_MAX {
        if binary_prefix(&entry.path)
            .map_err(|error| search_file_error(entry, operational(error)))?
        {
            return Ok(ScanOutcome::Binary);
        }
        return Ok(ScanOutcome::Oversized);
    }

    let mut digest = revision_digest(&entry.path);
    let mut utf8 = Utf8StreamValidator::default();
    let mut scanner = StreamScanner::new(*params);
    let mut chunk_buffer = [0_u8; STREAM_CHUNK_BYTES];
    let mut total_bytes = 0_u64;
    let mut total_lines = 0_usize;
    let mut line_index = 0_usize;
    let mut current_line_has_bytes = false;

    loop {
        let count = file
            .read(&mut chunk_buffer)
            .map_err(|error| search_file_error(entry, operational(error)))?;
        if count == 0 {
            break;
        }
        total_bytes += count as u64;
        if total_bytes > crate::STREAM_FILE_BYTES_MAX {
            return Ok(ScanOutcome::Oversized);
        }
        let chunk = &chunk_buffer[..count];
        if !utf8.push(chunk) {
            return Ok(ScanOutcome::Binary);
        }
        digest.update(chunk);

        if scanner.fast_tail() {
            let newlines = memchr::memchr_iter(b'\n', chunk).count();
            total_lines += newlines;
            line_index += newlines;
            current_line_has_bytes = chunk.last() != Some(&b'\n');
            continue;
        }

        let mut position = 0_usize;
        for newline in memchr::memchr_iter(b'\n', chunk) {
            if scanner.wants_line(line_index) {
                scanner.append_segment(&chunk[position..=newline], line_index);
                if scanner.finish_line(line_index).is_err() {
                    return Ok(ScanOutcome::Binary);
                }
            }
            total_lines += 1;
            line_index += 1;
            current_line_has_bytes = false;
            position = newline + 1;
        }
        if position < chunk.len() {
            if scanner.wants_line(line_index) {
                scanner.append_segment(&chunk[position..], line_index);
            }
            current_line_has_bytes = true;
        }
    }

    if !utf8.finish() {
        return Ok(ScanOutcome::Binary);
    }
    if current_line_has_bytes {
        if scanner.wants_line(line_index) && scanner.finish_line(line_index).is_err() {
            return Ok(ScanOutcome::Binary);
        }
        total_lines += 1;
    }
    while let Some(done) = scanner.pending.pop_front() {
        scanner.collected.push(StreamMatch {
            line_index: done.line_index,
            start_line_index: done.start_line_index,
            end_line_index: done.end_line_index,
            content: done.content,
        });
    }

    let current_metadata = std::fs::metadata(&entry.path)
        .map_err(|error| search_file_error(entry, operational(error)))?;
    if !same_file_state(&metadata, &current_metadata) {
        return Err(Failure::new(
            "stale_inventory",
            "A file changed while searching. Restart without cursor.",
        ));
    }
    if params.start_line > total_lines {
        return Err(Failure::new("invalid_cursor", "Cursor line is past EOF"));
    }
    if scanner.collected.is_empty() {
        return Ok(ScanOutcome::NoMatch);
    }
    Ok(ScanOutcome::StreamMatched(StreamMatchedFile {
        path: entry.path.clone(),
        revision: finalize_revision(digest),
        total_lines,
        matches: scanner.collected,
        truncated: scanner.truncated,
    }))
}

fn scan_file(entry: &Entry, params: &StreamSearchParams<'_>) -> Result<ScanOutcome> {
    if entry.metadata.len() > crate::STREAM_FILE_BYTES_MAX {
        if binary_prefix(&entry.path)
            .map_err(|error| search_file_error(entry, operational(error)))?
        {
            return Ok(ScanOutcome::Binary);
        }
        return Ok(ScanOutcome::Oversized);
    }
    if entry.metadata.len() > crate::FILE_BYTES_MAX {
        return scan_large_file(entry, params);
    }
    let literal_prefilter = params.literal_prefilter;
    let matcher = params.matcher;
    let key = file_key(&entry.metadata);
    let cached = content_cache()
        .read()
        .ok()
        .and_then(|cache| cache.entries.get(&key).cloned());
    let content: String = if let Some(cached) = cached {
        // Re-verify metadata via stat (fast) to preserve stale_inventory detection.
        let metadata = std::fs::symlink_metadata(&entry.path)
            .map_err(|error| search_file_error(entry, operational(error)))?;
        if !same_file_state(&metadata, &entry.metadata) {
            return Err(Failure::new(
                "stale_inventory",
                "A file changed while searching. Restart without cursor.",
            ));
        }
        let has_match = match literal_prefilter {
            Some(prefilter) => prefilter.is_match(cached.as_bytes()),
            None => matcher.is_match(&cached),
        };
        if !has_match {
            return Ok(ScanOutcome::NoMatch);
        }
        cached.to_string()
    } else {
        let mut file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&entry.path)
            .map_err(|error| search_file_error(entry, operational(error)))?;
        let metadata = file
            .metadata()
            .map_err(|error| search_file_error(entry, operational(error)))?;
        if !metadata.is_file() {
            return Err(search_file_error(
                entry,
                Failure::new("not_a_file", "Path is not a regular file"),
            ));
        }
        if !same_file_state(&metadata, &entry.metadata) {
            return Err(Failure::new(
                "stale_inventory",
                "A file changed while searching. Restart without cursor.",
            ));
        }
        let mut bytes = Vec::with_capacity(metadata.len().min(crate::FILE_BYTES_MAX) as usize);
        file.by_ref()
            .take(crate::FILE_BYTES_MAX + 1)
            .read_to_end(&mut bytes)
            .map_err(|error| search_file_error(entry, operational(error)))?;
        if bytes.len() as u64 > crate::FILE_BYTES_MAX {
            return Ok(ScanOutcome::Oversized);
        }
        if memchr::memchr(0, &bytes).is_some() {
            return Ok(ScanOutcome::Binary);
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Ok(ScanOutcome::Binary);
        };
        if text.len() <= CONTENT_CACHE_FILE_MAX
            && let Ok(mut cache) = content_cache().write()
        {
            if cache.total_bytes + text.len() > CONTENT_CACHE_TOTAL_MAX {
                cache.entries.clear();
                cache.total_bytes = 0;
            }
            cache.total_bytes += text.len();
            cache
                .entries
                .insert(key, std::sync::Arc::<str>::from(text.as_str()));
        }
        // SIMD whole-file prefilter: skip SHA-256 hashing and line splitting on non-matching files.
        let has_match = match literal_prefilter {
            Some(prefilter) => prefilter.is_match(text.as_bytes()),
            None => matcher.is_match(&text),
        };
        if !has_match {
            return Ok(ScanOutcome::NoMatch);
        }
        text
    };
    let revision = crate::revision(&entry.path, &content);
    Ok(ScanOutcome::Matched(MatchedFile {
        path: entry.path.clone(),
        content,
        revision,
    }))
}

fn push_search_match(
    page: &mut SearchPage,
    fingerprint: &str,
    file_count: usize,
    file_index: usize,
    total_lines: usize,
    limit: usize,
    item: ContentMatch,
) -> Result<bool> {
    let line_index = item.line as usize - 1;
    let (next_file, next_line) = if line_index + 1 == total_lines {
        (file_index + 1, 0)
    } else {
        (file_index, line_index + 1)
    };
    page.next_cursor = Some(search_cursor(
        fingerprint,
        next_file,
        next_line,
        &page.skipped,
    ));
    page.matches.push(item);
    if !fits(page)? {
        page.matches.pop();
        if page.matches.is_empty() {
            return Err(Failure::new(
                "result_too_large",
                "A matching line/context exceeds the output budget. Reduce context or inspect that file separately.",
            ));
        }
        page.next_cursor = Some(search_cursor(
            fingerprint,
            file_index,
            line_index,
            &page.skipped,
        ));
        return Ok(true);
    }
    if page.matches.len() >= limit {
        if next_file == file_count {
            page.next_cursor = None;
            page.complete = page.skipped.oversized == 0;
        }
        return Ok(true);
    }
    Ok(false)
}

fn search_file_budget_bytes(metadata: &Metadata) -> u64 {
    let len = metadata.len();
    if len > crate::STREAM_FILE_BYTES_MAX {
        // Oversized files only inspect an 8 KiB prefix; keep the 16 MiB weight
        // so oversized directory pages paginate predictably.
        crate::FILE_BYTES_MAX
    } else {
        len
    }
}

pub(crate) fn search(request: SearchRequest) -> Result<SearchPage> {
    validate(&request.query, request.limit)?;
    if request.context > 5 {
        return Err(Failure::new("invalid_context", "context must be 0..5"));
    }
    let literal_prefilter = match request.mode {
        SearchMode::Literal => Some(
            AhoCorasickBuilder::new()
                .ascii_case_insensitive(!request.case_sensitive)
                .build([request.query.as_str()])
                .map_err(|error| Failure::new("invalid_query", error.to_string()))?,
        ),
        SearchMode::Regex => None,
    };
    let pattern = match request.mode {
        SearchMode::Literal => regex::escape(&request.query),
        SearchMode::Regex => request.query.clone(),
    };
    let matcher = RegexBuilder::new(&pattern)
        .case_insensitive(!request.case_sensitive)
        .multi_line(true)
        .crlf(true)
        .size_limit(1024 * 1024)
        .dfa_size_limit(2 * 1024 * 1024)
        .nest_limit(64)
        .build()
        .map_err(|error| Failure::new("invalid_regex", error.to_string()))?;
    let identity = serde_json::to_vec(&(
        "search",
        &request.query,
        &request.mode,
        request.case_sensitive,
        request.context,
    ))
    .map_err(|error| Failure::new("invalid_request", error.to_string()))?;
    let inventory = inventory(&request.scope, &identity, RootKind::DirectoryOrFile)?;
    let position = SearchPosition::parse(
        request.cursor.as_deref(),
        &inventory.fingerprint,
        inventory.files.len(),
    )?;
    let mut page = SearchPage {
        root: inventory.root,
        matches: Vec::new(),
        skipped: position.skipped,
        next_cursor: None,
        complete: false,
    };
    let mut bytes = 0_u64;
    let mut cursor_file = position.file;
    let workers = std::thread::available_parallelism()
        .map(|n| n.get().min(8))
        .unwrap_or(1);
    const FRONTIER_BATCH: usize = 32;

    while cursor_file < inventory.files.len() {
        let mut batch_end = cursor_file;
        let mut batch_bytes = bytes;
        while batch_end < inventory.files.len() && batch_end - cursor_file < FRONTIER_BATCH {
            let file_bytes = search_file_budget_bytes(&inventory.files[batch_end].metadata);
            if batch_bytes + file_bytes > PAGE_FILES_BYTES_MAX {
                break;
            }
            batch_bytes += file_bytes;
            batch_end += 1;
        }
        if batch_end == cursor_file {
            page.next_cursor = Some(search_cursor(
                &inventory.fingerprint,
                cursor_file,
                0,
                &page.skipped,
            ));
            return Ok(page);
        }
        let slice = &inventory.files[cursor_file..batch_end];
        let remaining_limit = (request.limit as usize)
            .saturating_sub(page.matches.len())
            .max(1);
        let base_params = StreamSearchParams {
            start_line: 0,
            literal_prefilter: literal_prefilter.as_ref(),
            literal_query_len: request.query.len(),
            matcher: &matcher,
            context: request.context as usize,
            max_matches: remaining_limit,
        };
        let params_for = |file_index: usize| StreamSearchParams {
            start_line: if file_index == position.file {
                position.line
            } else {
                0
            },
            ..base_params
        };
        // Parallel scan into a bounded reorder frontier, drained strictly in sorted path order.
        let frontier: Vec<Result<ScanOutcome>> = if workers > 1 && slice.len() >= 4 {
            let chunk_size = slice.len().div_ceil(workers);
            std::thread::scope(|scope| {
                let handles: Vec<_> = slice
                    .chunks(chunk_size)
                    .enumerate()
                    .map(|(chunk_idx, chunk)| {
                        let base_index = cursor_file + chunk_idx * chunk_size;
                        let pos_file = position.file;
                        let pos_line = position.line;
                        scope.spawn(move || {
                            chunk
                                .iter()
                                .enumerate()
                                .map(|(offset, entry)| {
                                    let file_index = base_index + offset;
                                    let params = StreamSearchParams {
                                        start_line: if file_index == pos_file {
                                            pos_line
                                        } else {
                                            0
                                        },
                                        ..base_params
                                    };
                                    scan_file(entry, &params)
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                let mut results = Vec::with_capacity(slice.len());
                for handle in handles {
                    match handle.join() {
                        Ok(part) => results.extend(part),
                        Err(_) => results.push(Err(Failure::new(
                            "discovery_failed",
                            "Search worker thread panicked",
                        ))),
                    }
                }
                results
            })
        } else {
            slice
                .iter()
                .enumerate()
                .map(|(offset, entry)| scan_file(entry, &params_for(cursor_file + offset)))
                .collect()
        };

        for (offset, outcome) in frontier.into_iter().enumerate() {
            let file_index = cursor_file + offset;
            let entry = &inventory.files[file_index];
            bytes += search_file_budget_bytes(&entry.metadata);
            match outcome? {
                ScanOutcome::Binary => {
                    page.skipped.binary += 1;
                    continue;
                }
                ScanOutcome::Oversized => {
                    page.skipped.oversized += 1;
                    continue;
                }
                ScanOutcome::NoMatch => {
                    if file_index == position.file
                        && position.line > 0
                        && entry.metadata.len() <= crate::FILE_BYTES_MAX
                    {
                        let observed = text_snapshot(&entry.path)
                            .map_err(|error| search_file_error(entry, error))?;
                        if let Some(observed) = observed
                            && position.line > crate::line_ranges(&observed.content).len()
                        {
                            return Err(Failure::new("invalid_cursor", "Cursor line is past EOF"));
                        }
                    }
                    continue;
                }
                ScanOutcome::StreamMatched(observed) => {
                    for found in observed.matches {
                        let content = match found.content {
                            StreamMatchContent::Text(text) => text,
                            StreamMatchContent::TooLarge => {
                                return Err(Failure::new(
                                    "result_too_large",
                                    "A matching line/context exceeds 32 KiB. Reduce context or inspect that file separately.",
                                ));
                            }
                        };
                        let item = ContentMatch {
                            path: observed.path.clone(),
                            revision: observed.revision.clone(),
                            line: found.line_index as u32 + 1,
                            start_line: found.start_line_index as u32 + 1,
                            end_line: found.end_line_index as u32 + 1,
                            content,
                        };
                        if push_search_match(
                            &mut page,
                            &inventory.fingerprint,
                            inventory.files.len(),
                            file_index,
                            observed.total_lines,
                            request.limit as usize,
                            item,
                        )? {
                            return Ok(page);
                        }
                    }
                    debug_assert!(!observed.truncated);
                }
                ScanOutcome::Matched(observed) => {
                    let lines = crate::line_ranges(&observed.content);
                    let start = if file_index == position.file {
                        position.line
                    } else {
                        0
                    };
                    if start > lines.len() {
                        return Err(Failure::new("invalid_cursor", "Cursor line is past EOF"));
                    }
                    // Match-first SIMD fast path for literal queries: jump straight to matching lines.
                    let matching_lines: Vec<usize> = if let Some(ac) = literal_prefilter.as_ref() {
                        let start_byte = if start < lines.len() {
                            lines[start].start
                        } else {
                            observed.content.len()
                        };
                        let mut hits = Vec::new();
                        let mut last_line: Option<usize> = None;
                        for m in ac.find_iter(&observed.content.as_bytes()[start_byte..]) {
                            let abs = start_byte + m.start();
                            let line_idx = lines.partition_point(|r| r.end <= abs);
                            if line_idx < lines.len() && last_line != Some(line_idx) {
                                hits.push(line_idx);
                                last_line = Some(line_idx);
                            }
                        }
                        hits
                    } else {
                        (start..lines.len())
                            .filter(|&line_index| {
                                matcher.is_match(&observed.content[lines[line_index].clone()])
                            })
                            .collect()
                    };
                    for line_index in matching_lines {
                        let first = line_index.saturating_sub(request.context as usize);
                        let end = (line_index + request.context as usize + 1).min(lines.len());
                        let content = &observed.content[lines[first].start..lines[end - 1].end];
                        if content.len() > OUTPUT_BYTES_MAX {
                            return Err(Failure::new(
                                "result_too_large",
                                "A matching line/context exceeds 32 KiB. Reduce context or inspect that file separately.",
                            ));
                        }
                        let item = ContentMatch {
                            path: observed.path.clone(),
                            revision: observed.revision.clone(),
                            line: line_index as u32 + 1,
                            start_line: first as u32 + 1,
                            end_line: end as u32,
                            content: content.to_owned(),
                        };
                        if push_search_match(
                            &mut page,
                            &inventory.fingerprint,
                            inventory.files.len(),
                            file_index,
                            lines.len(),
                            request.limit as usize,
                            item,
                        )? {
                            return Ok(page);
                        }
                    }
                }
            }
        }
        cursor_file = batch_end;
    }
    page.next_cursor = None;
    page.complete = page.skipped.oversized == 0;
    Ok(page)
}

#[cfg(test)]
#[path = "discovery_tests.rs"]
mod tests;
