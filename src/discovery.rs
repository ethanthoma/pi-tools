use crate::parallel_io::{
    self, ByteMatcher, ParallelFileOutcome, ParallelMatchContent, ParallelSearchFileResult,
    SLAB_BYTES,
};
use crate::{Failure, OUTPUT_BYTES_MAX, Result, operational, same_file_state, text_snapshot};
use aho_corasick::AhoCorasickBuilder;
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::{WalkBuilder, WalkState};
use memchr::memmem::Finder;
use neo_frizbee::{CaseMatching, Config, Matcher, UnicodeMatching};
use regex::bytes::RegexBuilder as BytesRegexBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::CString;
use std::fs::{File, Metadata};
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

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

const PAGE_ENVELOPE_BYTES: usize = 128;
const PARALLEL_FIND_THRESHOLD: usize = 4096;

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
    pub line: u64,
    pub start_line: u64,
    pub end_line: u64,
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
                .threads(parallel_io::worker_count())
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
            let shared_walked: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
            let shared_dirs: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
            let shared_error: Mutex<Option<Failure>> = Mutex::new(None);
            let root_ref = &root;
            let walked_ref = &shared_walked;
            let dirs_ref = &shared_dirs;
            let error_ref = &shared_error;

            struct LocalCollector<'a> {
                root: &'a Path,
                files: Vec<Entry>,
                dirs: Vec<PathBuf>,
                shared_files: &'a Mutex<Vec<Entry>>,
                shared_dirs: &'a Mutex<Vec<PathBuf>>,
                shared_error: &'a Mutex<Option<Failure>>,
                cacheable: bool,
            }

            impl Drop for LocalCollector<'_> {
                fn drop(&mut self) {
                    if !self.files.is_empty()
                        && let Ok(mut guard) = self.shared_files.lock()
                    {
                        guard.append(&mut self.files);
                    }
                    if self.cacheable
                        && !self.dirs.is_empty()
                        && let Ok(mut guard) = self.shared_dirs.lock()
                    {
                        guard.append(&mut self.dirs);
                    }
                }
            }

            impl<'a> ignore::ParallelVisitor for LocalCollector<'a> {
                fn visit(
                    &mut self,
                    entry: std::result::Result<ignore::DirEntry, ignore::Error>,
                ) -> WalkState {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(error) if is_ignorable_walk_error(&error) => {
                            return WalkState::Continue;
                        }
                        Err(error) => {
                            if let Ok(mut guard) = self.shared_error.lock()
                                && guard.is_none()
                            {
                                *guard = Some(Failure::new("discovery_failed", error.to_string()));
                            }
                            return WalkState::Quit;
                        }
                    };
                    if let Some(error) = entry.error() {
                        if entry.depth() > 0 && is_ignorable_walk_error(error) {
                            return WalkState::Continue;
                        }
                        if let Ok(mut guard) = self.shared_error.lock()
                            && guard.is_none()
                        {
                            *guard = Some(Failure::new("discovery_failed", error.to_string()));
                        }
                        return WalkState::Quit;
                    }
                    if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                        if self.cacheable {
                            self.dirs.push(entry.path().to_owned());
                        }
                        return WalkState::Continue;
                    }
                    if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                        return WalkState::Continue;
                    }
                    let relative = match entry.path().strip_prefix(self.root) {
                        Ok(rel) => rel,
                        Err(error) => {
                            if let Ok(mut guard) = self.shared_error.lock()
                                && guard.is_none()
                            {
                                *guard = Some(Failure::new("invalid_path", error.to_string()));
                            }
                            return WalkState::Quit;
                        }
                    };
                    let Some(relative) = relative.to_str() else {
                        if let Ok(mut guard) = self.shared_error.lock()
                            && guard.is_none()
                        {
                            *guard = Some(Failure::new(
                                "unsupported_path",
                                "A discovered path is not valid UTF-8",
                            ));
                        }
                        return WalkState::Quit;
                    };
                    let metadata = match entry.metadata() {
                        Ok(metadata) => metadata,
                        Err(error) if is_ignorable_walk_error(&error) => {
                            return WalkState::Continue;
                        }
                        Err(error) => {
                            if let Ok(mut guard) = self.shared_error.lock()
                                && guard.is_none()
                            {
                                *guard = Some(Failure::new("discovery_failed", error.to_string()));
                            }
                            return WalkState::Quit;
                        }
                    };
                    self.files.push(Entry {
                        path: entry.path().to_owned(),
                        relative: relative.to_owned(),
                        metadata,
                    });
                    WalkState::Continue
                }
            }

            struct CollectorBuilder<'a> {
                root: &'a Path,
                shared_files: &'a Mutex<Vec<Entry>>,
                shared_dirs: &'a Mutex<Vec<PathBuf>>,
                shared_error: &'a Mutex<Option<Failure>>,
                cacheable: bool,
            }

            impl<'s, 'a> ignore::ParallelVisitorBuilder<'s> for CollectorBuilder<'a>
            where
                'a: 's,
            {
                fn build(&mut self) -> Box<dyn ignore::ParallelVisitor + 's> {
                    Box::new(LocalCollector {
                        root: self.root,
                        files: Vec::new(),
                        dirs: Vec::new(),
                        shared_files: self.shared_files,
                        shared_dirs: self.shared_dirs,
                        shared_error: self.shared_error,
                        cacheable: self.cacheable,
                    })
                }
            }

            let mut visitor_builder = CollectorBuilder {
                root: root_ref,
                shared_files: walked_ref,
                shared_dirs: dirs_ref,
                shared_error: error_ref,
                cacheable,
            };
            builder.build_parallel().visit(&mut visitor_builder);

            if let Ok(mut guard) = shared_error.lock()
                && let Some(failure) = guard.take()
            {
                return Err(failure);
            }
            let mut walked = shared_walked
                .into_inner()
                .map_err(|_| Failure::new("discovery_failed", "Walk collector lock poisoned"))?;
            let directories = shared_dirs
                .into_inner()
                .map_err(|_| Failure::new("discovery_failed", "Walk directory lock poisoned"))?;
            walked.sort_unstable_by(|first, second| first.relative.cmp(&second.relative));
            if parallel_io::caches_enabled()
                && cacheable
                && directories.len() <= 8192
                && let Some(guard) = InotifyGuard::new(&directories)
            {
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
    let workers = parallel_io::worker_count();
    let candidates: Vec<(usize, u16)> = if workers > 1 && names.len() >= PARALLEL_FIND_THRESHOLD {
        let chunk_size = names.len().div_ceil(workers);
        let chunks: Vec<(usize, &[&str])> = names
            .chunks(chunk_size)
            .enumerate()
            .map(|(chunk_idx, chunk)| (chunk_idx * chunk_size, chunk))
            .collect();
        let active_workers = workers.min(chunks.len());
        debug_assert_eq!(active_workers, chunks.len());
        let buckets: Vec<Mutex<Vec<(usize, u16)>>> = (0..active_workers)
            .map(|_| Mutex::new(Vec::new()))
            .collect();
        let glob_ref = query_glob.as_ref();
        let query_ref = request.query.as_str();
        parallel_io::global_pool().run(active_workers, |worker_id| {
            let (base, chunk) = chunks[worker_id];
            let local: Vec<(usize, u16)> = match glob_ref {
                Some(glob) => chunk
                    .iter()
                    .enumerate()
                    .filter(|(_, name)| glob.is_match(name))
                    .map(|(offset, _)| (base + offset, 0))
                    .collect(),
                None => Matcher::new(
                    query_ref,
                    &Config::default()
                        .casing(CaseMatching::Ignore)
                        .unicode(UnicodeMatching::Always),
                )
                .match_list(chunk)
                .into_iter()
                .map(|found| (base + found.index as usize, found.score))
                .collect(),
            };
            if let Ok(mut bucket) = buckets[worker_id].lock() {
                *bucket = local;
            }
        });
        let mut merged = Vec::new();
        for bucket in buckets {
            if let Ok(mut part) = bucket.into_inner() {
                merged.append(&mut part);
            }
        }
        merged
    } else {
        match &query_glob {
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
        }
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
    let start = match request
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|cursor| !cursor.is_empty())
    {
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
    line: u64,
    skipped: Skipped,
}

impl SearchPosition {
    fn parse(cursor: Option<&str>, fingerprint: &str, file_count: usize) -> Result<Self> {
        let position = match cursor.map(str::trim).filter(|cursor| !cursor.is_empty()) {
            Some(cursor) => {
                let parts = cursor_parts(cursor, fingerprint, 5)?;
                Self {
                    file: cursor_number(parts[1])?,
                    line: parts[2]
                        .parse::<u64>()
                        .map_err(|error| Failure::new("invalid_cursor", error.to_string()))?,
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

fn search_cursor(fingerprint: &str, file: usize, line: u64, skipped: &Skipped) -> String {
    format!(
        "{fingerprint}:{file}:{line}:{}:{}",
        skipped.binary, skipped.oversized
    )
}

const CONTENT_CACHE_FILE_MAX: usize = SLAB_BYTES;
const CONTENT_CACHE_TOTAL_MAX: usize = 128 * 1024 * 1024;

type FileKey = (u64, u64, u64, i64, i64);

#[derive(Clone)]
enum CachedSmallFile {
    Binary,
    Text(std::sync::Arc<str>),
}

impl CachedSmallFile {
    fn byte_len(&self) -> usize {
        match self {
            Self::Binary => 0,
            Self::Text(text) => text.len(),
        }
    }
}

struct ContentCache {
    entries: HashMap<FileKey, CachedSmallFile>,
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

fn merge_content_cache(pending: Vec<(FileKey, CachedSmallFile)>) {
    if pending.is_empty() || !parallel_io::caches_enabled() {
        return;
    }
    if let Ok(mut cache) = content_cache().write() {
        for (key, value) in pending {
            let bytes = value.byte_len();
            if cache.total_bytes + bytes > CONTENT_CACHE_TOTAL_MAX {
                cache.entries.clear();
                cache.total_bytes = 0;
            }
            cache.total_bytes += bytes;
            cache.entries.insert(key, value);
        }
    }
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

fn search_file_error(entry: &Entry, mut failure: Failure) -> Failure {
    failure.message = format!("{}: {}", entry.path.display(), failure.message);
    failure
}

struct MatchedFile {
    path: PathBuf,
    content: String,
    revision: String,
}

enum ScanOutcome {
    Binary,
    NoMatch,
    Matched(MatchedFile),
    ParallelMatched(ParallelSearchFileResult),
}

fn scan_small_file(
    entry: &Entry,
    matcher: &ByteMatcher<'_>,
    pending_cache: &mut Vec<(FileKey, CachedSmallFile)>,
) -> Result<ScanOutcome> {
    let key = file_key(&entry.metadata);
    let cache_enabled = parallel_io::caches_enabled();
    let cached = if cache_enabled {
        content_cache()
            .read()
            .ok()
            .and_then(|cache| cache.entries.get(&key).cloned())
    } else {
        None
    };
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
        match cached {
            CachedSmallFile::Binary => return Ok(ScanOutcome::Binary),
            CachedSmallFile::Text(text) => {
                if !matcher.is_match(text.as_bytes()) {
                    return Ok(ScanOutcome::NoMatch);
                }
                text.to_string()
            }
        }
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
        let mut bytes = Vec::with_capacity(metadata.len() as usize);
        file.read_to_end(&mut bytes)
            .map_err(|error| search_file_error(entry, operational(error)))?;
        let stats = parallel_io::scan_chunk_simd(&bytes);
        if stats.has_nul || (!stats.is_ascii && std::str::from_utf8(&bytes).is_err()) {
            if cache_enabled {
                pending_cache.push((key, CachedSmallFile::Binary));
            }
            return Ok(ScanOutcome::Binary);
        }
        let matched = matcher.is_match(&bytes);
        if !matched {
            if cache_enabled
                && bytes.len() <= CONTENT_CACHE_FILE_MAX
                && let Ok(text_str) = std::str::from_utf8(&bytes)
            {
                pending_cache.push((key, CachedSmallFile::Text(std::sync::Arc::from(text_str))));
            }
            return Ok(ScanOutcome::NoMatch);
        }
        let Ok(text) = String::from_utf8(bytes) else {
            return Ok(ScanOutcome::Binary);
        };
        if cache_enabled && text.len() <= CONTENT_CACHE_FILE_MAX {
            pending_cache.push((
                key,
                CachedSmallFile::Text(std::sync::Arc::from(text.as_str())),
            ));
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
    total_lines: u64,
    limit: usize,
    item: ContentMatch,
) -> Result<bool> {
    let line_index = item.line - 1;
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

pub(crate) fn search(request: SearchRequest) -> Result<SearchPage> {
    validate(&request.query, request.limit)?;
    if request.context > 20 {
        return Err(Failure::new("invalid_context", "context must be 0..20"));
    }
    let matcher = match request.mode {
        SearchMode::Literal if request.case_sensitive => {
            ByteMatcher::LiteralCs(Box::new(Finder::new(request.query.as_bytes())))
        }
        SearchMode::Literal => ByteMatcher::LiteralCi(
            AhoCorasickBuilder::new()
                .ascii_case_insensitive(true)
                .build([request.query.as_str()])
                .map_err(|error| Failure::new("invalid_query", error.to_string()))?,
        ),
        SearchMode::Regex => ByteMatcher::Regex(
            BytesRegexBuilder::new(&request.query)
                .case_insensitive(!request.case_sensitive)
                .multi_line(true)
                .crlf(true)
                .size_limit(1024 * 1024)
                .dfa_size_limit(2 * 1024 * 1024)
                .nest_limit(64)
                .build()
                .map_err(|error| Failure::new("invalid_regex", error.to_string()))?,
        ),
    };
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
    let mut cursor_file = position.file;
    let workers = parallel_io::worker_count();
    let frontier_batch = (workers * 8).max(128);

    while cursor_file < inventory.files.len() {
        let remaining_limit = (request.limit as usize)
            .saturating_sub(page.matches.len())
            .max(1);

        // Large files (> 1 MiB) parallelize internally across ALL CPU cores via line-aligned slabs.
        // Consecutive small files (<= 1 MiB) fan out across ALL CPU cores with work-stealing.
        let (batch_end, frontier): (usize, Vec<Result<ScanOutcome>>) =
            if inventory.files[cursor_file].metadata.len() > SLAB_BYTES as u64 {
                let entry = &inventory.files[cursor_file];
                let start_line = if cursor_file == position.file {
                    position.line
                } else {
                    0
                };
                let outcome = parallel_io::search_file_parallel(
                    &entry.path,
                    &entry.metadata,
                    start_line,
                    &matcher,
                    request.query.len(),
                    request.context as usize,
                    remaining_limit,
                )
                .map_err(|error| search_file_error(entry, error))
                .map(|res| match res {
                    ParallelFileOutcome::Binary => ScanOutcome::Binary,
                    ParallelFileOutcome::NoMatch => ScanOutcome::NoMatch,
                    ParallelFileOutcome::Matched(found) => ScanOutcome::ParallelMatched(found),
                });
                (cursor_file + 1, vec![outcome])
            } else {
                let mut batch_end = cursor_file;
                while batch_end < inventory.files.len()
                    && batch_end - cursor_file < frontier_batch
                    && inventory.files[batch_end].metadata.len() <= SLAB_BYTES as u64
                {
                    batch_end += 1;
                }
                let slice = &inventory.files[cursor_file..batch_end];
                let results = if workers > 1 && slice.len() >= 4 {
                    let thread_count = workers.min(slice.len());
                    let next_idx = AtomicUsize::new(0);
                    type SmallFileBucket = Mutex<(
                        Vec<(usize, Result<ScanOutcome>)>,
                        Vec<(FileKey, CachedSmallFile)>,
                    )>;
                    let buckets: Vec<SmallFileBucket> = (0..thread_count)
                        .map(|_| Mutex::new((Vec::new(), Vec::new())))
                        .collect();
                    parallel_io::global_pool().run(thread_count, |worker_id| {
                        let mut local_outcomes = Vec::new();
                        let mut local_cache = Vec::new();
                        loop {
                            let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                            if idx >= slice.len() {
                                break;
                            }
                            let outcome = scan_small_file(&slice[idx], &matcher, &mut local_cache);
                            local_outcomes.push((idx, outcome));
                        }
                        if let Ok(mut bucket) = buckets[worker_id].lock() {
                            *bucket = (local_outcomes, local_cache);
                        }
                    });
                    let mut ordered: Vec<Option<Result<ScanOutcome>>> =
                        (0..slice.len()).map(|_| None).collect();
                    let mut pending_cache = Vec::new();
                    for bucket in buckets {
                        if let Ok((outcomes, mut cache_items)) = bucket.into_inner() {
                            for (idx, outcome) in outcomes {
                                ordered[idx] = Some(outcome);
                            }
                            pending_cache.append(&mut cache_items);
                        }
                    }
                    merge_content_cache(pending_cache);
                    ordered
                        .into_iter()
                        .map(|slot| {
                            slot.unwrap_or_else(|| {
                                Err(Failure::new(
                                    "discovery_failed",
                                    "Search worker thread failed to produce a result",
                                ))
                            })
                        })
                        .collect()
                } else {
                    let mut pending_cache = Vec::new();
                    let results = slice
                        .iter()
                        .map(|entry| scan_small_file(entry, &matcher, &mut pending_cache))
                        .collect();
                    merge_content_cache(pending_cache);
                    results
                };
                (batch_end, results)
            };

        for (offset, outcome) in frontier.into_iter().enumerate() {
            let file_index = cursor_file + offset;
            let entry = &inventory.files[file_index];
            match outcome? {
                ScanOutcome::Binary => {
                    page.skipped.binary += 1;
                    continue;
                }
                ScanOutcome::NoMatch => {
                    if file_index == position.file
                        && position.line > 0
                        && entry.metadata.len() <= SLAB_BYTES as u64
                    {
                        let observed = text_snapshot(&entry.path)
                            .map_err(|error| search_file_error(entry, error))?;
                        if let Some(observed) = observed
                            && position.line > crate::line_ranges(&observed.content).len() as u64
                        {
                            return Err(Failure::new("invalid_cursor", "Cursor line is past EOF"));
                        }
                    }
                    continue;
                }
                ScanOutcome::ParallelMatched(observed) => {
                    for found in observed.matches {
                        let content = match found.content {
                            ParallelMatchContent::Text(text) => text,
                            ParallelMatchContent::TooLarge => {
                                return Err(Failure::new(
                                    "result_too_large",
                                    "A matching line/context exceeds 32 KiB. Reduce context or inspect that file separately.",
                                ));
                            }
                        };
                        let item = ContentMatch {
                            path: observed.path.clone(),
                            revision: observed.revision.clone(),
                            line: found.line_index + 1,
                            start_line: found.start_line_index + 1,
                            end_line: found.end_line_index + 1,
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
                        position.line as usize
                    } else {
                        0
                    };
                    if start > lines.len() {
                        return Err(Failure::new("invalid_cursor", "Cursor line is past EOF"));
                    }
                    // Match-first SIMD fast path: jump straight to matching lines.
                    let matching_lines: Vec<(usize, usize)> = match &matcher {
                        ByteMatcher::LiteralCs(_) | ByteMatcher::LiteralCi(_) => {
                            let bytes = observed.content.as_bytes();
                            let mut pos = if start < lines.len() {
                                lines[start].start
                            } else {
                                bytes.len()
                            };
                            let mut hits = Vec::new();
                            while pos < bytes.len() {
                                let Some(found_at) = matcher.find_next(bytes, pos) else {
                                    break;
                                };
                                let line_idx = lines.partition_point(|r| r.end <= found_at);
                                if line_idx >= lines.len() {
                                    break;
                                }
                                hits.push((line_idx, found_at));
                                pos = lines[line_idx].end;
                            }
                            hits
                        }
                        ByteMatcher::Regex(regex) => (start..lines.len())
                            .filter_map(|line_index| {
                                let range = &lines[line_index];
                                regex
                                    .find(observed.content[range.clone()].as_bytes())
                                    .map(|m| (line_index, range.start + m.start()))
                            })
                            .collect(),
                    };
                    for (line_index, found_at) in matching_lines {
                        let first = line_index.saturating_sub(request.context as usize);
                        let end = (line_index + request.context as usize + 1).min(lines.len());
                        let ctx_start = lines[first].start;
                        let raw_slice = &observed.content.as_bytes()[ctx_start..lines[end - 1].end];
                        let content = parallel_io::clip_match_slice(
                            raw_slice,
                            found_at.saturating_sub(ctx_start),
                            OUTPUT_BYTES_MAX,
                        )
                        .ok_or_else(|| {
                            Failure::new(
                                "result_too_large",
                                "A matching line/context could not be sliced cleanly.",
                            )
                        })?;
                        let item = ContentMatch {
                            path: observed.path.clone(),
                            revision: observed.revision.clone(),
                            line: line_index as u64 + 1,
                            start_line: first as u64 + 1,
                            end_line: end as u64,
                            content,
                        };
                        if push_search_match(
                            &mut page,
                            &inventory.fingerprint,
                            inventory.files.len(),
                            file_index,
                            lines.len() as u64,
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
