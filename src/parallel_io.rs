use crate::{Failure, OUTPUT_BYTES_MAX, Result, operational, same_file_state};
use aho_corasick::AhoCorasick;
use memchr::memmem::Finder;
use regex::bytes::Regex as BytesRegex;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File, Metadata};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};

/// 1 MiB slabs align with Merkle SHA-256 leaves and minimize cross-CCD atomic contention.
pub(crate) const SLAB_BYTES: usize = 1024 * 1024;
const INLINE_THRESHOLD_BYTES: u64 = SLAB_BYTES as u64;
const INDEX_CACHE_FILES_MAX: usize = 128;
const INDEX_CACHE_SLABS_MAX: usize = 512 * 1024;
const MMAP_CACHE_FILES_MAX: usize = 8;
const MMAP_CACHE_BYTES_MAX: u64 = 1024 * 1024 * 1024;

static CACHES_ENABLED: AtomicBool = AtomicBool::new(true);

pub(crate) fn disable_caches() {
    CACHES_ENABLED.store(false, Ordering::Relaxed);
}

pub(crate) fn caches_enabled() -> bool {
    CACHES_ENABLED.load(Ordering::Relaxed)
}

pub(crate) fn worker_count() -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
}

// ============================================================================
// Persistent worker pool (zero thread-spawn overhead in `--serve` mode)
// ============================================================================

type PoolTaskPtr = *const (dyn Fn(usize) + Sync);

struct ActiveTask {
    func: PoolTaskPtr,
    active_workers: usize,
    generation: u64,
}

// SAFETY: `PoolTaskPtr` points to a `Sync` closure borrowed for the exact lifetime of
// `WorkerPool::run`, which strictly waits for all workers to finish before returning.
unsafe impl Send for ActiveTask {}

struct PoolState {
    task: Option<ActiveTask>,
    generation: u64,
    remaining: usize,
}

pub(crate) struct WorkerPool {
    total_workers: usize,
    in_use: AtomicBool,
    state: Mutex<PoolState>,
    wake_workers: Condvar,
    wake_caller: Condvar,
}

impl WorkerPool {
    fn new(total_workers: usize) -> Arc<Self> {
        let pool = Arc::new(Self {
            total_workers,
            in_use: AtomicBool::new(false),
            state: Mutex::new(PoolState {
                task: None,
                generation: 0,
                remaining: 0,
            }),
            wake_workers: Condvar::new(),
            wake_caller: Condvar::new(),
        });
        for worker_id in 1..total_workers {
            let shared = Arc::clone(&pool);
            let _ = std::thread::Builder::new()
                .name(format!("pi-io-{worker_id}"))
                .spawn(move || worker_loop(shared, worker_id));
        }
        pool
    }

    pub(crate) fn run<F>(&self, requested_workers: usize, f: F)
    where
        F: Fn(usize) + Sync,
    {
        let active = requested_workers.clamp(1, self.total_workers);
        if active <= 1
            || self
                .in_use
                .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
                .is_err()
        {
            f(0);
            return;
        }

        // SAFETY: `f` lives on the caller's stack for the entire duration of `run()`.
        // We block on `wake_caller` until `remaining == 0` before returning, and catch panics
        // in every worker so no worker ever accesses `func` after `run()` returns.
        let erased: &(dyn Fn(usize) + Sync) = &f;
        let ptr: PoolTaskPtr =
            unsafe { std::mem::transmute::<&(dyn Fn(usize) + Sync), PoolTaskPtr>(erased) };

        let bg_workers = active - 1;
        {
            let Ok(mut state) = self.state.lock() else {
                self.in_use.store(false, Ordering::Release);
                return;
            };
            state.generation = state.generation.wrapping_add(1);
            let generation = state.generation;
            state.remaining = bg_workers;
            state.task = Some(ActiveTask {
                func: ptr,
                active_workers: active,
                generation,
            });
            self.wake_workers.notify_all();
        }

        let caller_panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(0)));

        if let Ok(mut state) = self.state.lock() {
            while state.remaining > 0 {
                state = self
                    .wake_caller
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
            state.task = None;
        }
        self.in_use.store(false, Ordering::Release);
        if let Err(payload) = caller_panic {
            std::panic::resume_unwind(payload);
        }
    }
}

fn worker_loop(pool: Arc<WorkerPool>, worker_id: usize) {
    let mut seen_generation = 0_u64;
    loop {
        let func = {
            let Ok(mut state) = pool.state.lock() else {
                return;
            };
            loop {
                if let Some(ref task) = state.task
                    && task.generation != seen_generation
                {
                    seen_generation = task.generation;
                    if worker_id < task.active_workers {
                        break task.func;
                    }
                }
                let Ok(next) = pool.wake_workers.wait(state) else {
                    return;
                };
                state = next;
            }
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            // SAFETY: `func` is valid until we decrement `state.remaining` and notify `wake_caller`.
            let task = unsafe { &*func };
            task(worker_id);
        }));
        if let Ok(mut state) = pool.state.lock() {
            state.remaining = state.remaining.saturating_sub(1);
            if state.remaining == 0 {
                pool.wake_caller.notify_one();
            }
        }
    }
}

pub(crate) fn global_pool() -> &'static WorkerPool {
    static POOL: OnceLock<Arc<WorkerPool>> = OnceLock::new();
    POOL.get_or_init(|| WorkerPool::new(worker_count()))
}

// ============================================================================
// Zero-copy read-only `mmap` with bounded FileIdentity-validated cache
// ============================================================================

struct MappedFile {
    ptr: *mut libc::c_void,
    len: usize,
}

// SAFETY: `MappedFile` holds an immutable `PROT_READ | MAP_PRIVATE` mapping whose bytes
// are read-only for the lifetime of the `Arc<MappedFile>` until `Drop` calls `munmap`.
unsafe impl Send for MappedFile {}
unsafe impl Sync for MappedFile {}

impl MappedFile {
    fn map(file: &File, file_len: u64) -> Result<Self> {
        let len = usize::try_from(file_len)
            .map_err(|_| Failure::new("io_error", "File size exceeds virtual address space"))?;
        if len == 0 {
            return Ok(Self {
                ptr: std::ptr::null_mut(),
                len: 0,
            });
        }
        // SAFETY: `file.as_raw_fd()` is a valid open regular file descriptor; `MAP_PRIVATE` +
        // `PROT_READ` creates a read-only mapping of length `len > 0`.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return Err(operational(std::io::Error::last_os_error()));
        }
        // SAFETY: `ptr..ptr+len` is a valid mapping just returned by `mmap`.
        unsafe {
            libc::madvise(ptr, len, libc::MADV_SEQUENTIAL);
        }
        Ok(Self { ptr, len })
    }

    fn as_slice(&self) -> &[u8] {
        if self.len == 0 {
            &[]
        } else {
            // SAFETY: `self.ptr` is a valid non-null read-only mapping of `self.len` bytes.
            unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
        }
    }
}

impl Drop for MappedFile {
    fn drop(&mut self) {
        if self.len > 0 && !self.ptr.is_null() {
            // SAFETY: `self.ptr` and `self.len` come directly from a successful `mmap`.
            unsafe {
                libc::munmap(self.ptr, self.len);
            }
        }
    }
}

struct MmapCache {
    entries: HashMap<(PathBuf, FileIdentity), Arc<MappedFile>>,
    total_bytes: u64,
}

fn mmap_cache() -> &'static RwLock<MmapCache> {
    static CACHE: OnceLock<RwLock<MmapCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(MmapCache {
            entries: HashMap::new(),
            total_bytes: 0,
        })
    })
}

fn map_file_cached(path: &Path, file: &File, metadata: &Metadata) -> Result<Arc<MappedFile>> {
    let file_len = metadata.len();
    let key = (path.to_owned(), file_identity(metadata));
    if let Some(existing) = mmap_cache()
        .read()
        .ok()
        .and_then(|cache| cache.entries.get(&key).cloned())
    {
        return Ok(existing);
    }
    let mapped = Arc::new(MappedFile::map(file, file_len)?);
    if file_len > 0
        && file_len <= MMAP_CACHE_BYTES_MAX
        && let Ok(mut cache) = mmap_cache().write()
    {
        if cache.entries.len() >= MMAP_CACHE_FILES_MAX
            || cache.total_bytes + file_len > MMAP_CACHE_BYTES_MAX
        {
            cache.entries.clear();
            cache.total_bytes = 0;
        }
        cache.total_bytes += file_len;
        cache.entries.insert(key, Arc::clone(&mapped));
    }
    Ok(mapped)
}

// ============================================================================
// Single-pass AVX2 SIMD scanner (NUL + ASCII/UTF-8 + POPCNT newline counter)
// ============================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChunkStats {
    pub has_nul: bool,
    pub is_ascii: bool,
    pub newlines: u64,
}

/// Single-pass SIMD scan: checks for NUL bytes, checks 7-bit ASCII (proving UTF-8
/// validity in zero extra passes), and counts `\n` bytes with hardware POPCNT.
pub(crate) fn scan_chunk_simd(bytes: &[u8]) -> ChunkStats {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if std::is_x86_feature_detected!("avx2") {
            // SAFETY: AVX2 support was verified dynamically via is_x86_feature_detected!.
            return unsafe { scan_chunk_avx2(bytes) };
        }
    }
    scan_chunk_scalar(bytes)
}

fn scan_chunk_scalar(bytes: &[u8]) -> ChunkStats {
    let has_nul = memchr::memchr(0, bytes).is_some();
    let is_ascii = bytes.is_ascii();
    let newlines = memchr::memchr_iter(b'\n', bytes).count() as u64;
    ChunkStats {
        has_nul,
        is_ascii,
        newlines,
    }
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn scan_chunk_avx2(bytes: &[u8]) -> ChunkStats {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::*;
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::*;

    let zero = _mm256_setzero_si256();
    let lf = _mm256_set1_epi8(b'\n' as i8);
    let mut nul_acc = zero;
    let mut ascii_acc = zero;
    let mut newlines = 0_u64;

    let mut ptr = bytes.as_ptr();
    let len = bytes.len();
    let mut remaining = len;

    while remaining >= 128 {
        // SAFETY: remaining >= 128 guarantees ptr..ptr+128 is within `bytes`.
        let (v0, v1, v2, v3) = unsafe {
            (
                _mm256_loadu_si256(ptr.cast::<__m256i>()),
                _mm256_loadu_si256(ptr.add(32).cast::<__m256i>()),
                _mm256_loadu_si256(ptr.add(64).cast::<__m256i>()),
                _mm256_loadu_si256(ptr.add(96).cast::<__m256i>()),
            )
        };
        ascii_acc = _mm256_or_si256(
            ascii_acc,
            _mm256_or_si256(_mm256_or_si256(v0, v1), _mm256_or_si256(v2, v3)),
        );
        let z01 = _mm256_or_si256(_mm256_cmpeq_epi8(v0, zero), _mm256_cmpeq_epi8(v1, zero));
        let z23 = _mm256_or_si256(_mm256_cmpeq_epi8(v2, zero), _mm256_cmpeq_epi8(v3, zero));
        nul_acc = _mm256_or_si256(nul_acc, _mm256_or_si256(z01, z23));

        let m0 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v0, lf)) as u32;
        let m1 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v1, lf)) as u32;
        let m2 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v2, lf)) as u32;
        let m3 = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v3, lf)) as u32;
        newlines += (m0.count_ones() + m1.count_ones() + m2.count_ones() + m3.count_ones()) as u64;

        // SAFETY: remaining >= 128 guarantees ptr.add(128) is within or one past `bytes`.
        ptr = unsafe { ptr.add(128) };
        remaining -= 128;
    }

    while remaining >= 32 {
        // SAFETY: remaining >= 32 guarantees ptr..ptr+32 is within `bytes`.
        let v = unsafe { _mm256_loadu_si256(ptr.cast::<__m256i>()) };
        ascii_acc = _mm256_or_si256(ascii_acc, v);
        nul_acc = _mm256_or_si256(nul_acc, _mm256_cmpeq_epi8(v, zero));
        let mask = _mm256_movemask_epi8(_mm256_cmpeq_epi8(v, lf)) as u32;
        newlines += mask.count_ones() as u64;
        // SAFETY: remaining >= 32 guarantees ptr.add(32) is within or one past `bytes`.
        ptr = unsafe { ptr.add(32) };
        remaining -= 32;
    }

    let mut has_nul = _mm256_movemask_epi8(nul_acc) != 0;
    let mut is_ascii = _mm256_movemask_epi8(ascii_acc) == 0;

    let tail = &bytes[len - remaining..];
    for &byte in tail {
        has_nul |= byte == 0;
        is_ascii &= byte < 0x80;
        newlines += u64::from(byte == b'\n');
    }

    ChunkStats {
        has_nul,
        is_ascii,
        newlines,
    }
}

pub(crate) fn count_newlines_simd(bytes: &[u8]) -> u64 {
    scan_chunk_simd(bytes).newlines
}

#[derive(Clone, Copy, Default, Debug)]
pub(crate) struct Utf8Edges {
    lead: [u8; 3],
    lead_len: u8,
    trail: [u8; 3],
    trail_len: u8,
}

pub(crate) fn validate_slab_utf8(bytes: &[u8], stats: ChunkStats) -> Option<Utf8Edges> {
    if stats.has_nul {
        return None;
    }
    if stats.is_ascii {
        return Some(Utf8Edges::default());
    }
    let mut lead_len = 0_usize;
    while lead_len < bytes.len() && lead_len < 3 && (bytes[lead_len] & 0xC0) == 0x80 {
        lead_len += 1;
    }
    let mut edges = Utf8Edges {
        lead_len: lead_len as u8,
        ..Utf8Edges::default()
    };
    edges.lead[..lead_len].copy_from_slice(&bytes[..lead_len]);

    let rest = &bytes[lead_len..];
    match std::str::from_utf8(rest) {
        Ok(_) => Some(edges),
        Err(error) => {
            if error.error_len().is_some() {
                return None;
            }
            let tail = &rest[error.valid_up_to()..];
            debug_assert!(tail.len() <= 3);
            edges.trail[..tail.len()].copy_from_slice(tail);
            edges.trail_len = tail.len() as u8;
            Some(edges)
        }
    }
}

pub(crate) fn verify_utf8_boundaries(edges: &[Utf8Edges]) -> bool {
    let Some(first) = edges.first() else {
        return true;
    };
    if first.lead_len != 0 {
        return false;
    }
    let Some(last) = edges.last() else {
        return true;
    };
    if last.trail_len != 0 {
        return false;
    }
    let mut joined = [0_u8; 6];
    for pair in edges.windows(2) {
        let a = pair[0];
        let b = pair[1];
        let t = a.trail_len as usize;
        let l = b.lead_len as usize;
        if t == 0 && l == 0 {
            continue;
        }
        joined[..t].copy_from_slice(&a.trail[..t]);
        joined[t..t + l].copy_from_slice(&b.lead[..l]);
        if std::str::from_utf8(&joined[..t + l]).is_err() {
            return false;
        }
    }
    true
}

// ============================================================================
// Parallel Merkle SHA-256 revision & slab line-index cache
// ============================================================================

type SlabHashBucket = Mutex<Vec<(usize, [u8; 32])>>;

fn sha256_slab(bytes: &[u8]) -> [u8; 32] {
    let mut digest = Sha256::new();
    digest.update(bytes);
    digest.finalize().into()
}

fn finalize_merkle_revision(path: &Path, file_len: u64, leaves: &[[u8; 32]]) -> String {
    let mut root = Sha256::new();
    root.update(b"pi-merkle-v1\0");
    root.update(path.as_os_str().as_encoded_bytes());
    root.update([0]);
    root.update(file_len.to_le_bytes());
    for leaf in leaves {
        root.update(leaf);
    }
    format!("sha256:{:x}", root.finalize())
}

pub(crate) fn revision_bytes(path: &Path, bytes: &[u8]) -> String {
    if bytes.len() <= SLAB_BYTES {
        let mut digest = Sha256::new();
        digest.update(path.as_os_str().as_encoded_bytes());
        digest.update([0]);
        digest.update(bytes);
        return format!("sha256:{:x}", digest.finalize());
    }
    let slab_count = bytes.len().div_ceil(SLAB_BYTES);
    let workers = worker_count().min(slab_count);
    let next_slab = AtomicUsize::new(0);
    let results: Vec<SlabHashBucket> = (0..workers).map(|_| Mutex::new(Vec::new())).collect();
    global_pool().run(workers, |worker_id| {
        let mut local = Vec::new();
        loop {
            let idx = next_slab.fetch_add(1, Ordering::Relaxed);
            if idx >= slab_count {
                break;
            }
            let begin = idx * SLAB_BYTES;
            let end = (begin + SLAB_BYTES).min(bytes.len());
            local.push((idx, sha256_slab(&bytes[begin..end])));
        }
        if let Ok(mut slot) = results[worker_id].lock() {
            *slot = local;
        }
    });
    let mut leaves = vec![[0_u8; 32]; slab_count];
    for slot in results {
        if let Ok(part) = slot.into_inner() {
            for (idx, hash) in part {
                leaves[idx] = hash;
            }
        }
    }
    finalize_merkle_revision(path, bytes.len() as u64, &leaves)
}

pub(crate) type FileIdentity = (u64, u64, u64, i64, i64, i64, i64);

pub(crate) fn file_identity(metadata: &Metadata) -> FileIdentity {
    (
        metadata.dev(),
        metadata.ino(),
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.ctime(),
        metadata.ctime_nsec(),
    )
}

pub(crate) struct FileIndex {
    pub revision: String,
    pub total_lines: u64,
    pub prefix_newlines: Vec<u64>,
}

#[derive(Clone)]
enum CachedFileIndex {
    Binary,
    Text(Arc<FileIndex>),
}

struct IndexCache {
    entries: HashMap<(PathBuf, FileIdentity), CachedFileIndex>,
    total_slabs: usize,
}

fn index_cache() -> &'static RwLock<IndexCache> {
    static CACHE: OnceLock<RwLock<IndexCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        RwLock::new(IndexCache {
            entries: HashMap::new(),
            total_slabs: 0,
        })
    })
}

fn get_cached_entry(path: &Path, metadata: &Metadata) -> Option<CachedFileIndex> {
    if !caches_enabled() {
        return None;
    }
    let key = (path.to_owned(), file_identity(metadata));
    index_cache()
        .read()
        .ok()
        .and_then(|cache| cache.entries.get(&key).cloned())
}

fn store_cached_index(path: &Path, metadata: &Metadata, index: Arc<FileIndex>) {
    if !caches_enabled() {
        return;
    }
    let key = (path.to_owned(), file_identity(metadata));
    let slabs = index.prefix_newlines.len();
    if let Ok(mut cache) = index_cache().write() {
        if cache.entries.len() >= INDEX_CACHE_FILES_MAX
            || cache.total_slabs + slabs > INDEX_CACHE_SLABS_MAX
        {
            cache.entries.clear();
            cache.total_slabs = 0;
        }
        cache.total_slabs += slabs;
        cache.entries.insert(key, CachedFileIndex::Text(index));
    }
}

fn store_cached_binary(path: &Path, metadata: &Metadata) {
    if !caches_enabled() {
        return;
    }
    let key = (path.to_owned(), file_identity(metadata));
    if let Ok(mut cache) = index_cache().write() {
        if cache.entries.len() >= INDEX_CACHE_FILES_MAX {
            cache.entries.clear();
            cache.total_slabs = 0;
        }
        cache.entries.insert(key, CachedFileIndex::Binary);
    }
}

/// Zero-copy parallel indexing across all CPU cores over a `MAP_PRIVATE` mapping:
/// fused AVX2 NUL/ASCII/newline scan + parallel SHA-NI Merkle leaves in one memory pass.
fn index_mapped_file(
    path: &Path,
    bytes: &[u8],
    metadata: &Metadata,
) -> Result<Option<Arc<FileIndex>>> {
    match get_cached_entry(path, metadata) {
        Some(CachedFileIndex::Binary) => return Ok(None),
        Some(CachedFileIndex::Text(cached)) => return Ok(Some(cached)),
        None => {}
    }
    let file_len = bytes.len() as u64;
    if file_len == 0 {
        return Ok(Some(Arc::new(FileIndex {
            revision: revision_bytes(path, b""),
            total_lines: 0,
            prefix_newlines: vec![0],
        })));
    }
    if file_len <= INLINE_THRESHOLD_BYTES {
        let stats = scan_chunk_simd(bytes);
        if stats.has_nul || (!stats.is_ascii && std::str::from_utf8(bytes).is_err()) {
            return Ok(None);
        }
        let total_lines = if bytes.last() == Some(&b'\n') {
            stats.newlines
        } else {
            stats.newlines + 1
        };
        return Ok(Some(Arc::new(FileIndex {
            revision: revision_bytes(path, bytes),
            total_lines,
            prefix_newlines: vec![0, stats.newlines],
        })));
    }

    let slab_count = bytes.len().div_ceil(SLAB_BYTES);
    let workers = worker_count().min(slab_count);
    let next_slab = AtomicUsize::new(0);
    let invalid = AtomicBool::new(false);

    struct SlabIndexPart {
        slab_idx: usize,
        newlines: u64,
        edges: Utf8Edges,
        hash: [u8; 32],
    }

    let buckets: Vec<Mutex<Vec<SlabIndexPart>>> =
        (0..workers).map(|_| Mutex::new(Vec::new())).collect();

    global_pool().run(workers, |worker_id| {
        let mut local = Vec::new();
        loop {
            if invalid.load(Ordering::Relaxed) {
                break;
            }
            let slab_idx = next_slab.fetch_add(1, Ordering::Relaxed);
            if slab_idx >= slab_count {
                break;
            }
            let begin = slab_idx * SLAB_BYTES;
            let end = (begin + SLAB_BYTES).min(bytes.len());
            let slice = &bytes[begin..end];
            let stats = scan_chunk_simd(slice);
            let Some(edges) = validate_slab_utf8(slice, stats) else {
                invalid.store(true, Ordering::Relaxed);
                break;
            };
            let hash = sha256_slab(slice);
            local.push(SlabIndexPart {
                slab_idx,
                newlines: stats.newlines,
                edges,
                hash,
            });
        }
        if let Ok(mut bucket) = buckets[worker_id].lock() {
            *bucket = local;
        }
    });

    if invalid.load(Ordering::Relaxed) {
        let current_metadata = fs::metadata(path).map_err(operational)?;
        if same_file_state(metadata, &current_metadata) {
            store_cached_binary(path, metadata);
        }
        return Ok(None);
    }

    let mut slab_newlines = vec![0_u64; slab_count];
    let mut slab_edges = vec![Utf8Edges::default(); slab_count];
    let mut slab_hashes = vec![[0_u8; 32]; slab_count];
    for bucket in buckets {
        if let Ok(part) = bucket.into_inner() {
            for item in part {
                slab_newlines[item.slab_idx] = item.newlines;
                slab_edges[item.slab_idx] = item.edges;
                slab_hashes[item.slab_idx] = item.hash;
            }
        }
    }
    if !verify_utf8_boundaries(&slab_edges) {
        let current_metadata = fs::metadata(path).map_err(operational)?;
        if same_file_state(metadata, &current_metadata) {
            store_cached_binary(path, metadata);
        }
        return Ok(None);
    }

    let current_metadata = fs::metadata(path).map_err(operational)?;
    if !same_file_state(metadata, &current_metadata) {
        return Err(Failure::new(
            "file_changed",
            "File changed during the read. Retry the read.",
        ));
    }

    let mut prefix_newlines = Vec::with_capacity(slab_count + 1);
    prefix_newlines.push(0);
    let mut running = 0_u64;
    for count in slab_newlines {
        running += count;
        prefix_newlines.push(running);
    }
    let total_lines = if bytes.last() == Some(&b'\n') {
        running
    } else {
        running + 1
    };
    let revision = finalize_merkle_revision(path, file_len, &slab_hashes);
    let index = Arc::new(FileIndex {
        revision,
        total_lines,
        prefix_newlines,
    });
    store_cached_index(path, metadata, Arc::clone(&index));
    Ok(Some(index))
}

// ============================================================================
// Zero-copy O(1)-seek indexed window read
// ============================================================================

fn byte_offset_of_line(bytes: &[u8], index: &FileIndex, target_line: u64) -> Result<usize> {
    if target_line == 0 {
        return Ok(0);
    }
    if target_line >= index.total_lines {
        return Ok(bytes.len());
    }
    let idx = index.prefix_newlines.partition_point(|&c| c < target_line);
    debug_assert!(idx > 0 && idx < index.prefix_newlines.len());
    let slab_idx = idx - 1;
    let local_newline_rank = (target_line - index.prefix_newlines[slab_idx]) as usize;
    debug_assert!(local_newline_rank >= 1);

    let slab_start = slab_idx * SLAB_BYTES;
    let slab_end = (slab_start + SLAB_BYTES).min(bytes.len());
    let Some(pos) =
        memchr::memchr_iter(b'\n', &bytes[slab_start..slab_end]).nth(local_newline_rank - 1)
    else {
        return Err(Failure::new(
            "file_changed",
            "File changed during the read. Retry the read.",
        ));
    };
    Ok(slab_start + pos + 1)
}

pub(crate) struct WindowReadResult {
    pub revision: String,
    pub content: String,
    pub start_line: u64,
    pub end_line: Option<u64>,
    pub total_lines: u64,
    pub next_line: Option<u64>,
    pub byte_offset: Option<u64>,
    pub next_byte_offset: Option<u64>,
    pub line_truncated: bool,
    pub complete: bool,
}

pub(crate) fn read_window_indexed(
    path: &Path,
    file: &File,
    metadata: &Metadata,
    offset: u64,
    byte_offset: u64,
    limit: u32,
    max_bytes: usize,
) -> Result<WindowReadResult> {
    let mapped = map_file_cached(path, file, metadata)?;
    let bytes = mapped.as_slice();
    let index = index_mapped_file(path, bytes, metadata)?
        .ok_or_else(|| Failure::new("unsupported_encoding", "File is not NUL-free UTF-8 text"))?;
    if offset > index.total_lines + 1 {
        return Err(Failure::new(
            "invalid_range",
            format!(
                "offset is past EOF. File has {} lines, EOF is {}.",
                index.total_lines,
                index.total_lines + 1
            ),
        ));
    }
    if offset == index.total_lines + 1 {
        if byte_offset > 0 {
            return Err(Failure::new(
                "invalid_range",
                "byte_offset is non-zero at EOF",
            ));
        }
        let current_metadata = fs::metadata(path).map_err(operational)?;
        if !same_file_state(metadata, &current_metadata) {
            return Err(Failure::new(
                "file_changed",
                "File changed during the read. Retry the read.",
            ));
        }
        return Ok(WindowReadResult {
            revision: index.revision.clone(),
            content: String::new(),
            start_line: offset,
            end_line: None,
            total_lines: index.total_lines,
            next_line: None,
            byte_offset: None,
            next_byte_offset: None,
            line_truncated: false,
            complete: index.total_lines == 0,
        });
    }

    let start_byte = byte_offset_of_line(bytes, &index, offset - 1)?;
    let first_line_end = match memchr::memchr(b'\n', &bytes[start_byte..]) {
        Some(rel) => start_byte + rel + 1,
        None => bytes.len(),
    };
    let first_line_bytes = &bytes[start_byte..first_line_end];
    if byte_offset > 0 || first_line_bytes.len() > max_bytes {
        let (bo, chunk_end, truncated) =
            crate::slice_line_utf8(first_line_bytes, byte_offset, max_bytes)?;
        let current_metadata = fs::metadata(path).map_err(operational)?;
        if !same_file_state(metadata, &current_metadata) {
            return Err(Failure::new(
                "file_changed",
                "File changed during the read. Retry the read.",
            ));
        }
        let content = std::str::from_utf8(&first_line_bytes[bo..chunk_end])
            .map_err(|_| Failure::new("unsupported_encoding", "File is not NUL-free UTF-8 text"))?
            .to_owned();
        let next_line = if truncated {
            Some(offset)
        } else if offset < index.total_lines {
            Some(offset + 1)
        } else {
            None
        };
        return Ok(WindowReadResult {
            revision: index.revision.clone(),
            content,
            start_line: offset,
            end_line: Some(offset),
            total_lines: index.total_lines,
            next_line,
            byte_offset: (truncated || bo > 0).then_some(bo as u64),
            next_byte_offset: truncated.then_some(chunk_end as u64),
            line_truncated: truncated,
            complete: offset == 1 && bo == 0 && !truncated && index.total_lines == 1,
        });
    }

    let mut byte_end = start_byte;
    let mut captured_lines = 0_u64;
    let mut pos = start_byte;
    while captured_lines < u64::from(limit) && pos < bytes.len() {
        let line_end = match memchr::memchr(b'\n', &bytes[pos..]) {
            Some(rel) => pos + rel + 1,
            None => bytes.len(),
        };
        if line_end - start_byte > max_bytes {
            break;
        }
        byte_end = line_end;
        captured_lines += 1;
        pos = line_end;
    }

    let current_metadata = fs::metadata(path).map_err(operational)?;
    if !same_file_state(metadata, &current_metadata) {
        return Err(Failure::new(
            "file_changed",
            "File changed during the read. Retry the read.",
        ));
    }
    let content = std::str::from_utf8(&bytes[start_byte..byte_end])
        .map_err(|_| Failure::new("unsupported_encoding", "File is not NUL-free UTF-8 text"))?
        .to_owned();
    debug_assert!(content.len() <= max_bytes);
    let end = (offset - 1) + captured_lines;
    Ok(WindowReadResult {
        revision: index.revision.clone(),
        content,
        start_line: offset,
        end_line: (captured_lines > 0).then_some(end),
        total_lines: index.total_lines,
        next_line: (end < index.total_lines).then_some(end + 1),
        byte_offset: None,
        next_byte_offset: None,
        line_truncated: false,
        complete: offset == 1 && end == index.total_lines,
    })
}

/// Approximate upper bound on JSON-escaped byte length for a UTF-8 slice.
fn json_escaped_len(bytes: &[u8]) -> usize {
    let mut len = 0_usize;
    for &b in bytes {
        len += match b {
            b'"' | b'\\' | b'\x08' | b'\x0c' | b'\n' | b'\r' | b'\t' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        };
    }
    len
}

/// Clip an oversized search match/context slice to a UTF-8-safe window centered on `match_offset`
/// so long minified or transcript lines always return a clean snippet instead of failing.
pub(crate) fn clip_match_slice(
    slice: &[u8],
    match_offset: usize,
    max_bytes: usize,
) -> Option<String> {
    let safe_json_max = max_bytes.min(OUTPUT_BYTES_MAX) / 2;
    if slice.len() <= safe_json_max && json_escaped_len(slice) <= safe_json_max {
        return std::str::from_utf8(slice).ok().map(str::to_owned);
    }
    let mut budget = max_bytes.min(2048);
    let focus = match_offset.min(slice.len());
    let (start, end) = loop {
        let half = budget / 2;
        let mut s = focus.saturating_sub(half);
        let mut e = (s + budget).min(slice.len());
        if e == slice.len() {
            s = e.saturating_sub(budget);
        }
        while s < e && (slice[s] & 0b1100_0000) == 0b1000_0000 {
            s += 1;
        }
        while e > s && e < slice.len() && (slice[e] & 0b1100_0000) == 0b1000_0000 {
            e -= 1;
        }
        if json_escaped_len(&slice[s..e]) <= safe_json_max || budget <= 128 {
            break (s, e);
        }
        budget /= 2;
    };
    let text = std::str::from_utf8(&slice[start..end]).ok()?;
    let mut out = String::with_capacity(text.len() + 8);
    if start > 0 {
        out.push('…');
    }
    out.push_str(text);
    if end < slice.len() {
        if out.ends_with('\n') {
            out.pop();
            out.push('…');
            out.push('\n');
        } else {
            out.push('…');
            if slice.ends_with(b"\n") {
                out.push('\n');
            }
        }
    }
    Some(out)
}

// ============================================================================
// Zero-copy all-core SIMD parallel search over `mmap`
// ============================================================================

pub(crate) enum ByteMatcher<'a> {
    LiteralCs(Box<Finder<'a>>),
    LiteralCi(AhoCorasick),
    Regex(BytesRegex),
}

impl<'a> ByteMatcher<'a> {
    pub(crate) fn is_match(&self, haystack: &[u8]) -> bool {
        match self {
            Self::LiteralCs(finder) => finder.find(haystack).is_some(),
            Self::LiteralCi(ac) => ac.is_match(haystack),
            Self::Regex(regex) => regex.is_match(haystack),
        }
    }

    pub(crate) fn find_next(&self, haystack: &[u8], from: usize) -> Option<usize> {
        let slice = &haystack[from..];
        match self {
            Self::LiteralCs(finder) => finder.find(slice).map(|pos| from + pos),
            Self::LiteralCi(ac) => ac.find(slice).map(|m| from + m.start()),
            Self::Regex(regex) => regex.find(slice).map(|m| from + m.start()),
        }
    }
}

pub(crate) enum ParallelMatchContent {
    Text(String),
    TooLarge,
}

pub(crate) struct ParallelMatch {
    pub line_index: u64,
    pub start_line_index: u64,
    pub end_line_index: u64,
    pub content: ParallelMatchContent,
}

pub(crate) struct ParallelSearchFileResult {
    pub path: PathBuf,
    pub revision: String,
    pub total_lines: u64,
    pub matches: Vec<ParallelMatch>,
    pub truncated: bool,
}

pub(crate) enum ParallelFileOutcome {
    Binary,
    NoMatch,
    Matched(ParallelSearchFileResult),
}

struct SlabHit {
    local_line_index: u64,
    context_before: u64,
    context_after: u64,
    content: ParallelMatchContent,
}

struct SlabScanResult {
    slab_idx: usize,
    newlines: u64,
    prev_was_nl: bool,
    edges: Utf8Edges,
    hash: Option<[u8; 32]>,
    hits: Vec<SlabHit>,
    truncated: bool,
}

fn extract_mapped_hits(
    bytes: &[u8],
    owned_start: usize,
    owned_end: usize,
    matcher: &ByteMatcher<'_>,
    context: usize,
    max_matches: usize,
) -> (Vec<SlabHit>, bool) {
    let mut hits = Vec::new();
    let mut hits_bytes = 0_usize;
    let mut truncated = false;
    let mut search_pos = owned_start;
    let mut counted_byte = owned_start;
    let mut counted_lines = 0_u64;

    while search_pos < owned_end {
        let Some(match_pos) = matcher.find_next(&bytes[..owned_end], search_pos) else {
            break;
        };
        if match_pos >= owned_end {
            break;
        }
        let line_start = memchr::memrchr(b'\n', &bytes[owned_start..match_pos])
            .map_or(owned_start, |rel| owned_start + rel + 1);
        let line_end = memchr::memchr(b'\n', &bytes[match_pos..owned_end])
            .map_or(owned_end, |rel| match_pos + rel + 1);
        if line_end <= search_pos {
            break;
        }
        if matches!(matcher, ByteMatcher::Regex(_))
            && !matcher.is_match(&bytes[line_start..line_end])
        {
            search_pos = line_end;
            continue;
        }

        counted_lines += count_newlines_simd(&bytes[counted_byte..line_start]);
        counted_byte = line_start;
        let local_line_index = counted_lines;

        if hits.len() >= max_matches || hits_bytes >= OUTPUT_BYTES_MAX {
            truncated = true;
            break;
        }

        let mut ctx_start = line_start;
        let mut ctx_before = 0_u64;
        while (ctx_before as usize) < context && ctx_start > 0 {
            let prev_end = ctx_start - 1;
            ctx_start = memchr::memrchr(b'\n', &bytes[..prev_end]).map_or(0, |nl| nl + 1);
            ctx_before += 1;
        }

        let mut ctx_end = line_end;
        let mut ctx_after = 0_u64;
        while (ctx_after as usize) < context && ctx_end < bytes.len() {
            ctx_end = memchr::memchr(b'\n', &bytes[ctx_end..])
                .map_or(bytes.len(), |rel| ctx_end + rel + 1);
            ctx_after += 1;
        }

        let slice = &bytes[ctx_start..ctx_end];
        let match_rel = match_pos.saturating_sub(ctx_start);
        let content = match clip_match_slice(slice, match_rel, OUTPUT_BYTES_MAX) {
            Some(text) => {
                hits_bytes += text.len();
                ParallelMatchContent::Text(text)
            }
            None => ParallelMatchContent::TooLarge,
        };

        hits.push(SlabHit {
            local_line_index,
            context_before: ctx_before,
            context_after: ctx_after,
            content,
        });
        search_pos = line_end;
    }

    (hits, truncated)
}

#[allow(clippy::too_many_arguments)]
fn scan_mapped_slab(
    bytes: &[u8],
    slab_idx: usize,
    slab_count: usize,
    matcher: &ByteMatcher<'_>,
    context: usize,
    max_matches: usize,
    min_abs_byte: usize,
    skip_validation: bool,
    any_match: &AtomicBool,
    need_hash: bool,
) -> Option<SlabScanResult> {
    let slab_start = slab_idx * SLAB_BYTES;
    let slab_end = (slab_start + SLAB_BYTES).min(bytes.len());
    let slab = &bytes[slab_start..slab_end];

    let (newlines, edges) = if skip_validation {
        (0_u64, Utf8Edges::default())
    } else {
        let stats = scan_chunk_simd(slab);
        let edges = validate_slab_utf8(slab, stats)?;
        (stats.newlines, edges)
    };

    let prev_was_nl = slab_idx == 0 || bytes[slab_start - 1] == b'\n';
    let mut owned_start = if prev_was_nl {
        slab_start
    } else {
        match memchr::memchr(b'\n', slab) {
            Some(rel) => slab_start + rel + 1,
            None => slab_end,
        }
    };
    if min_abs_byte > owned_start {
        owned_start = min_abs_byte.min(slab_end);
    }

    let mut hits = Vec::new();
    let mut truncated = false;

    if owned_start < slab_end {
        let owned_end = if slab_idx + 1 == slab_count || bytes[slab_end - 1] == b'\n' {
            slab_end
        } else {
            match memchr::memchr(b'\n', &bytes[slab_end..]) {
                Some(rel) => slab_end + rel + 1,
                None => bytes.len(),
            }
        };
        if owned_start < owned_end && matcher.is_match(&bytes[owned_start..owned_end]) {
            any_match.store(true, Ordering::Relaxed);
            (hits, truncated) =
                extract_mapped_hits(bytes, owned_start, owned_end, matcher, context, max_matches);
        }
    }

    let hash = if need_hash && any_match.load(Ordering::Relaxed) {
        Some(sha256_slab(slab))
    } else {
        None
    };

    Some(SlabScanResult {
        slab_idx,
        newlines,
        prev_was_nl,
        edges,
        hash,
        hits,
        truncated,
    })
}

/// Zero-copy all-core SIMD search over a `MAP_PRIVATE` mapping of an arbitrarily large file.
#[allow(clippy::too_many_arguments)]
pub(crate) fn search_file_parallel(
    path: &Path,
    expected_metadata: &Metadata,
    start_line: u64,
    matcher: &ByteMatcher<'_>,
    _query_len: usize,
    context: usize,
    max_matches: usize,
) -> Result<ParallelFileOutcome> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(operational)?;
    let metadata = file.metadata().map_err(operational)?;
    if !metadata.is_file() {
        return Err(Failure::new("not_a_file", "Path is not a regular file"));
    }
    if !same_file_state(&metadata, expected_metadata) {
        return Err(Failure::new(
            "stale_inventory",
            "A file changed while searching. Restart without cursor.",
        ));
    }

    let file_len = metadata.len();
    if file_len == 0 {
        if start_line > 0 {
            return Err(Failure::new("invalid_cursor", "Cursor line is past EOF"));
        }
        return Ok(ParallelFileOutcome::NoMatch);
    }

    let cached_entry = get_cached_entry(path, &metadata);
    if matches!(cached_entry, Some(CachedFileIndex::Binary)) {
        return Ok(ParallelFileOutcome::Binary);
    }

    let mapped = map_file_cached(path, &file, &metadata)?;
    let bytes = mapped.as_slice();
    let slab_count = bytes.len().div_ceil(SLAB_BYTES);

    let cached_index = match cached_entry {
        Some(CachedFileIndex::Text(idx)) => Some(idx),
        Some(CachedFileIndex::Binary) => return Ok(ParallelFileOutcome::Binary),
        None if start_line > 0 => match index_mapped_file(path, bytes, &metadata)? {
            Some(idx) => Some(idx),
            None => return Ok(ParallelFileOutcome::Binary),
        },
        None => None,
    };

    // Warm/cursor fast path: UTF-8/NUL + revision + line offsets already verified.
    if let Some(index) = cached_index {
        if start_line > index.total_lines {
            return Err(Failure::new("invalid_cursor", "Cursor line is past EOF"));
        }
        if start_line == index.total_lines {
            return Ok(ParallelFileOutcome::NoMatch);
        }
        let start_byte = byte_offset_of_line(bytes, &index, start_line)?;
        let first_slab = start_byte / SLAB_BYTES;
        let remaining_slabs = slab_count - first_slab;
        let active_workers = worker_count().min(remaining_slabs);
        let next_slab = AtomicUsize::new(first_slab);
        let stop_slab = AtomicUsize::new(slab_count);
        let any_match = AtomicBool::new(false);
        let buckets: Vec<Mutex<Vec<SlabScanResult>>> = (0..active_workers)
            .map(|_| Mutex::new(Vec::new()))
            .collect();

        global_pool().run(active_workers, |worker_id| {
            let mut local = Vec::new();
            loop {
                let slab_idx = next_slab.fetch_add(1, Ordering::Relaxed);
                if slab_idx >= stop_slab.load(Ordering::Relaxed) {
                    break;
                }
                let min_abs = if slab_idx == first_slab {
                    start_byte
                } else {
                    0
                };
                if let Some(res) = scan_mapped_slab(
                    bytes,
                    slab_idx,
                    slab_count,
                    matcher,
                    context,
                    max_matches,
                    min_abs,
                    true,
                    &any_match,
                    false,
                ) {
                    if res.truncated || res.hits.len() >= max_matches {
                        stop_slab.fetch_min(slab_idx + 1, Ordering::Relaxed);
                    }
                    if !res.hits.is_empty() || res.truncated {
                        local.push(res);
                    }
                }
            }
            if let Ok(mut bucket) = buckets[worker_id].lock() {
                *bucket = local;
            }
        });

        let mut hit_slabs = Vec::new();
        for bucket in buckets {
            if let Ok(mut part) = bucket.into_inner() {
                hit_slabs.append(&mut part);
            }
        }
        hit_slabs.sort_unstable_by_key(|item| item.slab_idx);

        let mut matches = Vec::new();
        let mut collected_bytes = 0_usize;
        let mut truncated = false;
        for item in hit_slabs {
            let slab_base_line = if item.slab_idx == first_slab {
                start_line
            } else if item.prev_was_nl {
                index.prefix_newlines[item.slab_idx]
            } else {
                index.prefix_newlines[item.slab_idx] + 1
            };
            for hit in item.hits {
                let abs_line = slab_base_line + hit.local_line_index;
                if matches.len() >= max_matches || collected_bytes >= OUTPUT_BYTES_MAX {
                    truncated = true;
                    break;
                }
                if let ParallelMatchContent::Text(ref text) = hit.content {
                    collected_bytes += text.len();
                }
                matches.push(ParallelMatch {
                    line_index: abs_line,
                    start_line_index: abs_line.saturating_sub(hit.context_before),
                    end_line_index: abs_line + hit.context_after,
                    content: hit.content,
                });
            }
            if item.truncated {
                truncated = true;
            }
            if matches.len() >= max_matches || collected_bytes >= OUTPUT_BYTES_MAX {
                break;
            }
        }

        let current_metadata = fs::metadata(path).map_err(operational)?;
        if !same_file_state(&metadata, &current_metadata) {
            return Err(Failure::new(
                "stale_inventory",
                "A file changed while searching. Restart without cursor.",
            ));
        }
        if matches.is_empty() {
            return Ok(ParallelFileOutcome::NoMatch);
        }
        return Ok(ParallelFileOutcome::Matched(ParallelSearchFileResult {
            path: path.to_owned(),
            revision: index.revision.clone(),
            total_lines: index.total_lines,
            matches,
            truncated,
        }));
    }

    // Cold full-file zero-copy parallel scan (`start_line == 0`):
    let workers = worker_count().min(slab_count);
    let next_slab = AtomicUsize::new(0);
    let found_binary = AtomicBool::new(false);
    let any_match = AtomicBool::new(false);
    let buckets: Vec<Mutex<Vec<SlabScanResult>>> =
        (0..workers).map(|_| Mutex::new(Vec::new())).collect();

    global_pool().run(workers, |worker_id| {
        let mut local = Vec::new();
        loop {
            if found_binary.load(Ordering::Relaxed) {
                break;
            }
            let slab_idx = next_slab.fetch_add(1, Ordering::Relaxed);
            if slab_idx >= slab_count {
                break;
            }
            match scan_mapped_slab(
                bytes,
                slab_idx,
                slab_count,
                matcher,
                context,
                max_matches,
                0,
                false,
                &any_match,
                true,
            ) {
                Some(res) => local.push(res),
                None => {
                    found_binary.store(true, Ordering::Relaxed);
                    break;
                }
            }
        }
        if let Ok(mut bucket) = buckets[worker_id].lock() {
            *bucket = local;
        }
    });

    if found_binary.load(Ordering::Relaxed) {
        let current_metadata = fs::metadata(path).map_err(operational)?;
        if same_file_state(&metadata, &current_metadata) {
            store_cached_binary(path, &metadata);
        }
        return Ok(ParallelFileOutcome::Binary);
    }

    let mut ordered: Vec<Option<SlabScanResult>> = (0..slab_count).map(|_| None).collect();
    for bucket in buckets {
        if let Ok(part) = bucket.into_inner() {
            for item in part {
                let idx = item.slab_idx;
                ordered[idx] = Some(item);
            }
        }
    }

    let mut all_edges = Vec::with_capacity(slab_count);
    let mut prefix_newlines = Vec::with_capacity(slab_count + 1);
    prefix_newlines.push(0);
    let mut running_newlines = 0_u64;
    let mut matches = Vec::new();
    let mut collected_bytes = 0_usize;
    let mut truncated = false;
    let mut slab_hashes: Vec<Option<[u8; 32]>> = Vec::with_capacity(slab_count);

    for slot in ordered {
        let Some(item) = slot else {
            return Err(Failure::new(
                "discovery_failed",
                "Missing slab result during parallel search",
            ));
        };
        let prev_newlines = running_newlines;
        running_newlines += item.newlines;
        prefix_newlines.push(running_newlines);
        all_edges.push(item.edges);
        slab_hashes.push(item.hash);

        if item.hits.is_empty() && !item.truncated {
            continue;
        }
        let slab_base_line = if item.prev_was_nl {
            prev_newlines
        } else {
            prev_newlines + 1
        };
        for hit in item.hits {
            let abs_line = slab_base_line + hit.local_line_index;
            if matches.len() >= max_matches || collected_bytes >= OUTPUT_BYTES_MAX {
                truncated = true;
                break;
            }
            if let ParallelMatchContent::Text(ref text) = hit.content {
                collected_bytes += text.len();
            }
            matches.push(ParallelMatch {
                line_index: abs_line,
                start_line_index: abs_line.saturating_sub(hit.context_before),
                end_line_index: abs_line + hit.context_after,
                content: hit.content,
            });
        }
        if item.truncated {
            truncated = true;
        }
    }

    if !verify_utf8_boundaries(&all_edges) {
        let current_metadata = fs::metadata(path).map_err(operational)?;
        if same_file_state(&metadata, &current_metadata) {
            store_cached_binary(path, &metadata);
        }
        return Ok(ParallelFileOutcome::Binary);
    }
    let total_lines = if bytes.last() == Some(&b'\n') {
        running_newlines
    } else {
        running_newlines + 1
    };

    let current_metadata = fs::metadata(path).map_err(operational)?;
    if !same_file_state(&metadata, &current_metadata) {
        return Err(Failure::new(
            "stale_inventory",
            "A file changed while searching. Restart without cursor.",
        ));
    }
    if matches.is_empty() {
        return Ok(ParallelFileOutcome::NoMatch);
    }

    // Zero-copy parallel SHA-NI backfill for slabs scanned before the first match.
    let missing_slabs: Vec<usize> = slab_hashes
        .iter()
        .enumerate()
        .filter_map(|(idx, hash)| hash.is_none().then_some(idx))
        .collect();
    if !missing_slabs.is_empty() {
        let backfill_workers = worker_count().min(missing_slabs.len());
        let next_missing = AtomicUsize::new(0);
        let hash_buckets: Vec<SlabHashBucket> = (0..backfill_workers)
            .map(|_| Mutex::new(Vec::new()))
            .collect();
        global_pool().run(backfill_workers, |worker_id| {
            let mut local = Vec::new();
            loop {
                let pos = next_missing.fetch_add(1, Ordering::Relaxed);
                if pos >= missing_slabs.len() {
                    break;
                }
                let slab_idx = missing_slabs[pos];
                let begin = slab_idx * SLAB_BYTES;
                let end = (begin + SLAB_BYTES).min(bytes.len());
                local.push((slab_idx, sha256_slab(&bytes[begin..end])));
            }
            if let Ok(mut bucket) = hash_buckets[worker_id].lock() {
                *bucket = local;
            }
        });
        for bucket in hash_buckets {
            if let Ok(part) = bucket.into_inner() {
                for (slab_idx, hash) in part {
                    slab_hashes[slab_idx] = Some(hash);
                }
            }
        }
    }

    let final_leaves: Vec<[u8; 32]> = slab_hashes
        .into_iter()
        .map(|slot| slot.unwrap_or([0_u8; 32]))
        .collect();
    let revision = if file_len <= SLAB_BYTES as u64 {
        revision_bytes(path, bytes)
    } else {
        finalize_merkle_revision(path, file_len, &final_leaves)
    };

    let current_metadata_after = fs::metadata(path).map_err(operational)?;
    if !same_file_state(&metadata, &current_metadata_after) {
        return Err(Failure::new(
            "stale_inventory",
            "A file changed while searching. Restart without cursor.",
        ));
    }

    store_cached_index(
        path,
        &metadata,
        Arc::new(FileIndex {
            revision: revision.clone(),
            total_lines,
            prefix_newlines,
        }),
    );

    Ok(ParallelFileOutcome::Matched(ParallelSearchFileResult {
        path: path.to_owned(),
        revision,
        total_lines,
        matches,
        truncated,
    }))
}
