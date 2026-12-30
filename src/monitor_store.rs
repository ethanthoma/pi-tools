use crate::types::{Completion, Event, EventKind, Metadata, Outcome};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const COMMANDS: usize = 8;
const SERVICES: usize = 2;
pub const EVENTS_MAX: usize = 256;
pub const JOURNAL_BYTES_MAX: u64 = 1024 * 1024;
const LOG_BUDGET: u64 = 256 * 1024 * 1024;
const RETAINED_MAX: usize = 1024;
const RETAINED_PER_OWNER_MAX: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reservation {
    pub root: PathBuf,
    pub metadata: Metadata,
    #[serde(default)]
    pub acknowledged: Vec<String>,
}

pub fn private_file(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
}

pub fn directory(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

pub fn atomic_json(path: &Path, data: &impl Serialize) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::other("Missing artifact parent"))?;
    let mut temporary = tempfile::NamedTempFile::new_in(parent)?;
    serde_json::to_writer(&mut temporary, data)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    File::open(parent)?.sync_all()
}

pub fn log_size(path: &Path) -> io::Result<u64> {
    let active = match fs::metadata(path) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    let prev = path.with_file_name("output.log.prev");
    let rotated = match fs::metadata(&prev) {
        Ok(metadata) => metadata.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => return Err(error),
    };
    Ok(active.saturating_add(rotated))
}

pub fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take(JOURNAL_BYTES_MAX + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > JOURNAL_BYTES_MAX {
        return Err(io::Error::other("Artifact exceeds 1 MiB"));
    }
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

struct Inventory {
    retained: usize,
    bytes: u64,
    owned: HashSet<std::ffi::OsString>,
    candidates: Vec<(std::time::SystemTime, std::path::PathBuf, u64)>,
}

// Callers hold registry.lock throughout the scan and any subsequent eviction.
fn inventory(root: &Path, current: &str) -> io::Result<Inventory> {
    let mut owned = HashSet::new();
    let mut candidates = Vec::new();
    let mut retained = 0;
    let mut bytes = 0_u64;
    for owner in fs::read_dir(root)? {
        let owner = owner?;
        if owner.file_name().len() != 64 || !owner.file_type()?.is_dir() {
            continue;
        }
        for job in fs::read_dir(owner.path())? {
            let job = job?;
            if job.file_type()?.is_dir() && job.path().join("metadata.json").try_exists()? {
                retained += 1;
                let path = job.path();
                let size = log_size(&path.join("output.log"))?;
                bytes = bytes.saturating_add(size);
                if owner.file_name() == current {
                    owned.insert(job.file_name());
                } else if !current.is_empty() && path.join("delivered").is_file() {
                    candidates.push((job.metadata()?.modified()?, path, size));
                }
            }
        }
    }
    Ok(Inventory {
        retained,
        bytes,
        owned,
        candidates,
    })
}

fn pressure(pool: &Path, limit: usize) -> io::Result<serde_json::Value> {
    let mut busy = 0;
    for index in 0..limit {
        let lock = pool.join(format!("{index}.lock"));
        if !lock.try_exists()? {
            continue;
        }
        match File::open(lock)?.try_lock() {
            Err(TryLockError::WouldBlock) => busy += 1,
            Err(TryLockError::Error(error)) => return Err(error),
            Ok(()) => {}
        }
    }
    let path = pool.join("queue.json");
    let waiting = if path.try_exists()? {
        read_json::<Vec<Ticket>>(&path)?.len()
    } else {
        0
    };
    Ok(serde_json::json!({"running":busy,"queued":waiting,"limit":limit}))
}

pub fn capacity(root: &Path) -> io::Result<serde_json::Value> {
    let registry = private_file(&root.join("registry.lock"))?;
    registry.lock()?;
    let Inventory {
        retained, bytes, ..
    } = inventory(root, "")?;
    Ok(
        serde_json::json!({"retained":retained,"limit":RETAINED_MAX,"log_bytes":bytes,"log_budget":LOG_BUDGET,"session_limit":RETAINED_PER_OWNER_MAX,
            "commands":pressure(&root.join("slots"),COMMANDS)?,"services":pressure(&root.join("slots/services"),SERVICES)?}),
    )
}

pub fn reserve(request: Reservation) -> io::Result<serde_json::Value> {
    let metadata = &request.metadata;
    if metadata.format_version != 1
        || metadata.owner.len() != 64
        || !metadata.owner.bytes().all(|byte| byte.is_ascii_hexdigit())
        || metadata.id.len() != 36
        || !metadata
            .id
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() || byte == b'-')
        || metadata.command_preview.len() > 1024
    {
        return Err(io::Error::other("Invalid monitor identity"));
    }
    crate::conditions::Engine::new(&metadata.conditions)?;
    directory(&request.root)?;
    let registry = private_file(&request.root.join("registry.lock"))?;
    registry.lock()?;
    let Inventory {
        retained: mut count,
        mut bytes,
        owned,
        mut candidates,
    } = inventory(&request.root, &metadata.owner)?;
    let owner = request.root.join(&metadata.owner);
    let path = owner.join(&metadata.id);
    if path.try_exists()? {
        return Err(io::Error::other("Monitor id already exists"));
    }
    // Global FIFO ring eviction: any completed, delivered job can roll off when
    // global count or disk budget is exceeded, even if its owner session is open.
    // Running jobs and unacknowledged completions remain protected by
    // `remove_completed()` (supervisor.lock + completion.json) and the `delivered` marker.
    candidates.sort_unstable();
    for (_, path, size) in candidates {
        if count < RETAINED_MAX && bytes <= LOG_BUDGET {
            break;
        }
        if remove_completed(&path)? {
            count -= 1;
            bytes = bytes.saturating_sub(size);
        }
    }
    let mut evicted_ids: Vec<String> = Vec::new();
    if count >= RETAINED_MAX || owned.len() >= RETAINED_PER_OWNER_MAX || bytes > LOG_BUDGET {
        let mut owned_count = owned.len();
        for id in &request.acknowledged {
            if count < RETAINED_MAX && owned_count < RETAINED_PER_OWNER_MAX && bytes <= LOG_BUDGET {
                break;
            }
            if !owned.contains(OsStr::new(id)) {
                continue;
            }
            let candidate = owner.join(id);
            let size = log_size(&candidate.join("output.log"))?;
            if remove_completed(&candidate)? {
                count = count.saturating_sub(1);
                owned_count = owned_count.saturating_sub(1);
                bytes = bytes.saturating_sub(size);
                evicted_ids.push(id.clone());
            }
        }
        if count >= RETAINED_MAX || owned_count >= RETAINED_PER_OWNER_MAX || bytes > LOG_BUDGET {
            let guidance = if owned_count > 0 {
                "Use status, then forget a completed job."
            } else {
                "Active or unacknowledged jobs in other sessions hold the budget; prune or finish them."
            };
            return Ok(serde_json::json!({
                "kind": "error", "error": "monitor_limit",
                "message": format!("No acknowledged completion can be reclaimed. Retained {count}/{RETAINED_MAX} globally, {owned_count}/{RETAINED_PER_OWNER_MAX} here. {guidance}")
            }));
        }
    }
    let evicted = evicted_ids.first().cloned();
    directory(&owner)?;
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    if let Err(error) = atomic_json(&path.join("metadata.json"), metadata) {
        fs::remove_dir(&path)?;
        return Err(error);
    }
    File::open(owner)?.sync_all()?;
    Ok(
        serde_json::json!({"kind": "reserved", "directory": path, "evicted": evicted, "evicted_ids": evicted_ids}),
    )
}

pub struct Journal {
    root: PathBuf,
    _lease: File,
    file: File,
    poisoned: bool,
    pub events: Vec<Event>,
}

impl Journal {
    pub fn open(root: &Path) -> io::Result<Self> {
        let lease = private_file(&root.join("supervisor.lock"))?;
        lease.try_lock().map_err(io::Error::other)?;
        Self::with_lease(root, lease)
    }

    fn with_lease(root: &Path, lease: File) -> io::Result<Self> {
        let mut file = private_file(&root.join("events.jsonl"))?;
        let size = file.metadata()?.len();
        if size > JOURNAL_BYTES_MAX {
            return Err(io::Error::other("Monitor event journal exceeds 1 MiB"));
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let committed = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |index| index + 1);
        let mut events: Vec<Event> = Vec::new();
        for line in bytes[..committed]
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            let event: Event = serde_json::from_slice(line).map_err(io::Error::other)?;
            if event.sequence as usize != events.len() + 1
                || events.len() >= EVENTS_MAX + 2
                || (event.kind == EventKind::Completed) != event.completion.is_some()
            {
                return Err(io::Error::other("Invalid monitor event sequence"));
            }
            events.push(event);
        }
        // Only an uncommitted trailing record can be removed after a crash.
        file.set_len(committed as u64)?;
        file.seek(SeekFrom::End(0))?;
        Ok(Self {
            root: root.to_owned(),
            _lease: lease,
            file,
            poisoned: false,
            events,
        })
    }

    pub fn append(&mut self, mut event: Event) -> io::Result<()> {
        if self.poisoned {
            return Err(io::Error::other(
                "Monitor journal requires recovery after a write failure",
            ));
        }
        debug_assert_eq!(
            event.kind == EventKind::Completed,
            event.completion.is_some()
        );
        if self.events.len() >= EVENTS_MAX + 2 {
            return Err(io::Error::other("Monitor event limit reached"));
        }
        event.sequence = self.events.len() as u32 + 1;
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        if line.len() > 8192 || self.file.metadata()?.len() + line.len() as u64 > JOURNAL_BYTES_MAX
        {
            return Err(io::Error::other("Monitor event size limit reached"));
        }
        if let Err(error) = self
            .file
            .write_all(&line)
            .and_then(|()| self.file.sync_data())
        {
            // Never append another record after a possibly partial write.
            self.poisoned = true;
            return Err(error);
        }
        self.events.push(event);
        Ok(())
    }

    pub fn complete(&mut self, completion: &Completion) -> io::Result<()> {
        if self
            .events
            .last()
            .is_none_or(|event| event.kind != EventKind::Completed)
        {
            let mut event = Event::lifecycle(EventKind::Completed, completion.log_bytes);
            event.completion = Some(completion.clone());
            self.append(event)?;
        }
        atomic_json(&self.root.join("completion.json"), completion)
    }
}

pub fn inspect(root: &Path) -> io::Result<serde_json::Value> {
    if root.join("completion.json").exists() {
        return Ok(
            serde_json::json!({"completion": read_json::<Completion>(&root.join("completion.json"))?}),
        );
    }
    let lease = private_file(&root.join("supervisor.lock"))?;
    match lease.try_lock() {
        Err(TryLockError::WouldBlock) => return Ok(serde_json::json!({"running": true})),
        Err(TryLockError::Error(error)) => return Err(error),
        Ok(()) => {}
    }
    let mut journal = Journal::with_lease(root, lease)?;
    if let Some(completion) = journal
        .events
        .last()
        .and_then(|event| event.completion.clone())
    {
        atomic_json(&root.join("completion.json"), &completion)?;
        return Ok(serde_json::json!({"completion": completion}));
    }
    // A missing supervisor is never restarted and no numeric pid is signalled.
    let completion = Completion {
        outcome: if root.join("cancel").exists() {
            Outcome::Cancelled
        } else {
            Outcome::Interrupted
        },
        elapsed_ms: 0,
        log_bytes: log_size(&root.join("output.log"))?,
        log_complete: false,
    };
    journal.complete(&completion)?;
    Ok(serde_json::json!({"completion": completion}))
}

// Each supervisor owns its ticket through supervisor.lock. Keep only identities
// here: a crashed supervisor must never cause an old command to be replayed.
#[derive(Serialize, Deserialize, Clone, PartialEq, Eq)]
struct Ticket {
    owner: String,
    id: String,
}

fn advance(queue: &mut Vec<Ticket>) {
    let served = queue.remove(0);
    // Rotate all remaining jobs for the served owner to the back, preserving FIFO.
    queue.sort_by_key(|ticket| ticket.owner == served.owner);
}

#[test]
fn queued_owners_alternate_without_reordering_their_jobs() {
    let mut queue: Vec<_> = ["a", "a", "b", "c", "b"]
        .into_iter()
        .enumerate()
        .map(|(id, owner)| Ticket {
            owner: owner.into(),
            id: id.to_string(),
        })
        .collect();
    for expected in ["0", "2", "3", "1", "4"] {
        assert_eq!(queue[0].id, expected);
        advance(&mut queue);
    }
    assert!(queue.is_empty());
}

fn available(root: &Path, capacity: usize) -> io::Result<Option<File>> {
    for index in 0..capacity {
        let file = private_file(&root.join(format!("{index}.lock")))?;
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) => {}
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(None)
}

pub fn acquire(slots: &Path, job: &Path, service: bool) -> io::Result<Option<File>> {
    let pool = if service {
        slots.join("services")
    } else {
        slots.to_owned()
    };
    directory(&pool)?;
    let owner = job
        .parent()
        .ok_or_else(|| io::Error::other("missing owner"))?;
    let registry = owner
        .parent()
        .ok_or_else(|| io::Error::other("missing registry"))?;
    let name = |p: &Path| {
        p.file_name()
            .and_then(OsStr::to_str)
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("invalid queue identity"))
    };
    let ticket = Ticket {
        owner: name(owner)?,
        id: name(job)?,
    };
    let path = pool.join("queue.json");
    let mutex = private_file(&pool.join("queue.lock"))?;
    loop {
        mutex.lock()?;
        let mut queue: Vec<Ticket> = if path.try_exists()? {
            read_json(&path)?
        } else {
            Vec::new()
        };
        let cancelled = job.join("cancel").try_exists()?;
        let mut changed = false;
        if cancelled {
            queue.retain(|entry| entry != &ticket);
            atomic_json(&path, &queue)?;
            return Ok(None);
        }
        // Only the head can block progress. Discard abandoned head tickets.
        while let Some(head) = queue.first() {
            if head == &ticket {
                break;
            }
            if [&head.owner, &head.id]
                .iter()
                .any(|s| s.is_empty() || !s.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-'))
            {
                return Err(io::Error::other("invalid monitor queue identity"));
            }
            let lock = registry
                .join(&head.owner)
                .join(&head.id)
                .join("supervisor.lock");
            if lock.try_exists()? {
                match File::open(lock).and_then(|f| f.try_lock().map_err(Into::into)) {
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
                    _ => {}
                }
            }
            queue.remove(0);
            changed = true;
        }
        if !queue.contains(&ticket) {
            queue.push(ticket.clone());
            changed = true;
        }
        if queue.first() == Some(&ticket)
            && let Some(slot) = available(&pool, if service { SERVICES } else { COMMANDS })?
        {
            advance(&mut queue);
            atomic_json(&path, &queue)?;
            return Ok(Some(slot));
        }
        if changed {
            atomic_json(&path, &queue)?;
        }
        mutex.unlock()?;
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
}

pub fn forget(root: &Path, path: &Path) -> io::Result<()> {
    let registry = private_file(&root.join("registry.lock"))?;
    registry.lock()?;
    let lease = private_file(&path.join("supervisor.lock"))?;
    lease.lock()?;
    let journal = Journal::with_lease(path, lease)?;
    if !path.join("completion.json").exists()
        && journal
            .events
            .last()
            .and_then(|event| event.completion.as_ref())
            .is_none()
    {
        return Err(io::Error::other("Only completed jobs can be forgotten"));
    }
    fs::remove_dir_all(path)
}

fn remove_completed(path: &Path) -> io::Result<bool> {
    if !path.join("completion.json").try_exists()? {
        return Ok(false);
    }
    let lease = private_file(&path.join("supervisor.lock"))?;
    match lease.try_lock() {
        Ok(()) => {
            fs::remove_dir_all(path)?;
            Ok(true)
        }
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub fn prune(root: &Path, before_ms: u64) -> io::Result<u32> {
    let registry = private_file(&root.join("registry.lock"))?;
    registry.lock()?;
    let mut removed = 0;
    for owner in fs::read_dir(root)? {
        let owner = owner?;
        if !owner.file_type()?.is_dir() || owner.file_name().len() != 64 {
            continue;
        }
        for job in fs::read_dir(owner.path())? {
            let job = job?;
            if !job.file_type()?.is_dir() || !job.path().join("completion.json").exists() {
                continue;
            }
            let metadata: Metadata = read_json(&job.path().join("metadata.json"))?;
            if metadata.created_ms < before_ms && remove_completed(&job.path())? {
                removed += 1;
            }
        }
    }
    Ok(removed)
}
