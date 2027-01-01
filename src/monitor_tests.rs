use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn request(directory: &std::path::Path, command: &str) -> Request {
    Request {
        shell: std::env::var_os("PI_MONITOR_SHELL")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/bin/sh")),
        command: command.into(),
        cwd: directory.into(),
        log_path: directory.join("output.log"),
        timeout_seconds: 10,
        conditions: Vec::new(),
        service: false,
        slots_dir: directory.join("slots"),
    }
}

#[test]
fn completion_preserves_bytes_exit_status_and_private_logs() -> TestResult {
    let directory = tempfile::tempdir()?;
    let completion = supervise(request(
        directory.path(),
        "printf 'λ\\r\\n'; printf 'problem\\n' >&2; exit 7",
    ))?;
    assert!(matches!(
        completion.outcome,
        Outcome::Exited {
            exit_code: Some(7),
            signal: None
        }
    ));
    assert!(completion.log_complete);
    let content = fs::read_to_string(directory.path().join("output.log"))?;
    assert!(content.contains("λ\r\n"));
    assert!(content.contains("problem\n"));
    assert_eq!(completion.log_bytes, content.len() as u64);
    assert_eq!(
        fs::metadata(directory.path().join("output.log"))?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    Ok(())
}

#[test]
fn exit_and_cancellation_clean_up_descendants_even_when_term_is_ignored() -> TestResult {
    let directory = tempfile::tempdir()?;
    let completion = supervise(request(
        directory.path(),
        "(sleep 0.8; printf leaked > marker) & printf done",
    ))?;
    assert!(matches!(
        completion.outcome,
        Outcome::Exited {
            exit_code: Some(0),
            ..
        }
    ));
    thread::sleep(Duration::from_millis(900));
    assert!(!directory.path().join("marker").exists());

    let directory = tempfile::tempdir()?;
    let ready = directory.path().join("ready");
    let cancel_path = directory.path().join("cancel");
    let control = thread::spawn(move || -> Result<(), String> {
        for _ in 0..2000 {
            if ready.try_exists().map_err(|error| error.to_string())? {
                fs::write(&cancel_path, b"").map_err(|error| error.to_string())?;
                return Ok(());
            }
            thread::sleep(Duration::from_millis(1));
        }
        Err("Command never became ready".into())
    });
    let completion = supervise(request(
        directory.path(),
        "trap '' TERM; : > ready; (sleep 0.8; printf leaked > marker) & wait",
    ))?;
    control.join().map_err(|_| "Control thread panicked")??;
    assert!(matches!(completion.outcome, Outcome::Cancelled));
    assert!(completion.elapsed_ms >= STOP_GRACE.as_millis() as u64);
    thread::sleep(Duration::from_millis(900));
    assert!(!directory.path().join("marker").exists());
    Ok(())
}

#[test]
fn timeout_is_terminal_and_large_output_rolls_through_ring_buffer() -> TestResult {
    let directory = tempfile::tempdir()?;
    let mut timed = request(directory.path(), "sleep 30");
    timed.timeout_seconds = 1;
    let completion = supervise(timed)?;
    assert!(matches!(completion.outcome, Outcome::TimedOut));

    // Emit > 9 MiB of output (> 2x 4 MiB segments): command must finish cleanly
    // without being killed, total log_bytes reflects all emitted bytes, and disk
    // usage stays bounded to <= 2 segments (8 MiB).
    let directory = tempfile::tempdir()?;
    let completion = supervise(request(
        directory.path(),
        "i=0; while [ $i -lt 580 ]; do printf '%16384s' x; i=$((i+1)); done; printf 'TAIL_MARKER\\n'",
    ))?;
    assert!(matches!(
        completion.outcome,
        Outcome::Exited {
            exit_code: Some(0),
            ..
        }
    ));
    assert!(!completion.log_complete);
    assert!(completion.log_bytes > LOG_SEGMENT_BYTES * 2);
    let on_disk = store::log_size(&directory.path().join("output.log"))?;
    assert!(on_disk <= LOG_SEGMENT_BYTES * 2);
    let active = fs::read_to_string(directory.path().join("output.log"))?;
    assert!(active.ends_with("TAIL_MARKER\n"));
    assert!(directory.path().join("output.log.prev").exists());
    assert!(directory.path().join("log_ring.json").exists());
    Ok(())
}

fn condition(
    id: &str,
    kind: types::ConditionKind,
    pattern: &str,
    reset: Option<&str>,
) -> Condition {
    Condition {
        id: id.into(),
        kind,
        pattern: pattern.into(),
        reset: reset.map(str::to_owned),
        mode: types::Mode::Literal,
        stream: Stream::Either,
    }
}

#[test]
fn literal_transitions_are_chunk_invariant_and_streams_never_cross_match() -> TestResult {
    let specification = condition(
        "health",
        types::ConditionKind::Failure,
        "λBAD",
        Some("GOOD"),
    );
    let input = "λBAD λBAD GOOD λBAD GOOD".as_bytes();
    for chunk_size in 1..=input.len() {
        let mut engine = conditions::Engine::new(std::slice::from_ref(&specification))?;
        let mut transitions = Vec::new();
        for bytes in input.chunks(chunk_size) {
            transitions.extend(
                engine
                    .feed(Stream::Stdout, bytes, 0)?
                    .into_iter()
                    .map(|event| event.kind),
            );
        }
        assert_eq!(
            transitions,
            [
                EventKind::Failure,
                EventKind::Recovered,
                EventKind::Failure,
                EventKind::Recovered
            ],
            "chunk_size={chunk_size}"
        );
    }
    let mut engine = conditions::Engine::new(&[condition(
        "ready",
        types::ConditionKind::Ready,
        "READY",
        None,
    )])?;
    assert!(engine.feed(Stream::Stdout, b"REA", 3)?.is_empty());
    assert!(engine.feed(Stream::Stderr, b"DY", 5)?.is_empty());
    assert_eq!(engine.feed(Stream::Stdout, b"DY", 7)?.len(), 1);
    assert!(engine.feed(Stream::Stdout, b"READY READY", 18)?.is_empty());
    for pattern in ["a", "b", "aa", "ab", "ba", "bb", "aab", "baa"] {
        for reset in ["a", "b", "aa", "ab", "ba", "bb", "aab", "baa"] {
            if pattern == reset {
                continue;
            }
            for input_length in 1..=6 {
                for input_mask in 0_u32..(1 << input_length) {
                    let input: Vec<u8> = (0..input_length)
                        .map(|index| {
                            if input_mask & (1 << index) == 0 {
                                b'a'
                            } else {
                                b'b'
                            }
                        })
                        .collect();
                    let mut active = false;
                    let mut expected = Vec::new();
                    for end in 1..=input.len() {
                        let target = if active { reset } else { pattern };
                        if input[..end].ends_with(target.as_bytes()) {
                            active = !active;
                            expected.push(if active {
                                EventKind::Failure
                            } else {
                                EventKind::Recovered
                            });
                        }
                    }
                    for chunk_size in 1..=input.len() {
                        let mut engine = conditions::Engine::new(&[
                            condition(
                                "health",
                                types::ConditionKind::Failure,
                                pattern,
                                Some(reset),
                            ),
                            condition("padding", types::ConditionKind::Ready, "zzzzz", None),
                        ])?;
                        let mut actual = Vec::new();
                        for bytes in input.chunks(chunk_size) {
                            actual.extend(
                                engine
                                    .feed(Stream::Stdout, bytes, 0)?
                                    .into_iter()
                                    .map(|event| event.kind),
                            );
                        }
                        assert_eq!(
                            actual, expected,
                            "pattern={pattern}, reset={reset}, input={input:?}, chunk_size={chunk_size}"
                        );
                    }
                }
            }
        }
    }
    Ok(())
}

#[test]
fn regex_conditions_commit_lines_and_eof_and_enforce_input_bounds() -> TestResult {
    let mut specification = condition("ready", types::ConditionKind::Ready, "^READY$", None);
    specification.mode = types::Mode::Regex;
    specification.stream = Stream::Stderr;
    let mut engine = conditions::Engine::new(std::slice::from_ref(&specification))?;
    assert!(engine.feed(Stream::Stdout, b"READY\n", 6)?.is_empty());
    assert!(engine.feed(Stream::Stderr, b"READY", 11)?.is_empty());
    assert_eq!(engine.finish(Stream::Stderr, 11).len(), 1);
    let mut engine = conditions::Engine::new(std::slice::from_ref(&specification))?;
    assert_eq!(engine.feed(Stream::Stderr, b"READY\r\n", 7)?.len(), 1);
    let mut engine = conditions::Engine::new(std::slice::from_ref(&specification))?;
    assert!(
        engine
            .feed(Stream::Stderr, &vec![b'x'; 65_537], 65_537)
            .is_err()
    );
    specification.pattern = "(".into();
    assert!(conditions::Engine::new(&[specification]).is_err());
    Ok(())
}

#[test]
fn supervisors_persist_conditions_and_stop_transition_floods() -> TestResult {
    let directory = tempfile::tempdir()?;
    let mut watched = request(
        directory.path(),
        "printf READY; printf 'BAD BAD GOOD BAD GOOD' >&2",
    );
    watched.conditions = vec![
        condition("ready", types::ConditionKind::Ready, "READY", None),
        condition("health", types::ConditionKind::Failure, "BAD", Some("GOOD")),
    ];
    let completion = supervise(watched)?;
    assert!(matches!(
        completion.outcome,
        Outcome::Exited {
            exit_code: Some(0),
            ..
        }
    ));
    let journal = open_journal_settled(directory.path())?;
    assert_eq!(
        journal
            .events
            .iter()
            .filter(|event| event.kind == EventKind::Ready)
            .count(),
        1
    );
    assert_eq!(
        journal
            .events
            .iter()
            .filter(|event| event.kind == EventKind::Failure)
            .count(),
        2
    );
    assert_eq!(
        journal
            .events
            .iter()
            .filter(|event| event.kind == EventKind::Recovered)
            .count(),
        2
    );
    drop(journal);
    fs::remove_file(directory.path().join("completion.json"))?;
    let repeated = supervise(request(
        directory.path(),
        "printf should-not-run >> duplicate",
    ))?;
    assert!(matches!(
        repeated.outcome,
        Outcome::Exited {
            exit_code: Some(0),
            ..
        }
    ));
    assert!(!directory.path().join("duplicate").exists());

    let directory = tempfile::tempdir()?;
    let mut flood = request(directory.path(), "while :; do printf 'BAD GOOD '; done");
    flood.conditions = vec![condition(
        "health",
        types::ConditionKind::Failure,
        "BAD",
        Some("GOOD"),
    )];
    assert!(matches!(supervise(flood)?.outcome, Outcome::EventLimit));
    assert_eq!(open_journal_settled(directory.path())?.events.len(), 258);
    let directory = tempfile::tempdir()?;
    let mut oversized = request(directory.path(), "printf '%65537s' x");
    let mut specification = condition("ready", types::ConditionKind::Ready, "^READY$", None);
    specification.mode = types::Mode::Regex;
    oversized.conditions = vec![specification];
    assert!(matches!(
        supervise(oversized)?.outcome,
        Outcome::ConditionInputLimit
    ));
    Ok(())
}

fn open_journal_settled(path: &std::path::Path) -> io::Result<store::Journal> {
    // Parallel tests can briefly inherit CLOEXEC descriptors between fork and exec.
    for _ in 0..200 {
        match store::Journal::open(path) {
            Ok(journal) => return Ok(journal),
            Err(error)
                if matches!(
                    error
                        .get_ref()
                        .and_then(|inner| inner.downcast_ref::<std::fs::TryLockError>()),
                    Some(std::fs::TryLockError::WouldBlock)
                ) =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(error),
        }
    }
    store::Journal::open(path)
}

#[test]
fn recovery_uses_locks_and_committed_events_instead_of_signalling_saved_pids() -> TestResult {
    let directory = tempfile::tempdir()?;
    let mut journal = store::Journal::open(directory.path())?;
    journal.append(Event::lifecycle(EventKind::Started, 0))?;
    assert_eq!(store::inspect(directory.path())?["running"], true);
    OpenOptions::new()
        .append(true)
        .open(directory.path().join("events.jsonl"))?
        .write_all(b"{\"sequence\":")?;
    drop(journal);
    let inspect_recovered = |path: &std::path::Path| -> io::Result<serde_json::Value> {
        let mut value = store::inspect(path)?;
        // Parallel tests can briefly inherit CLOEXEC descriptors between fork and exec.
        for _ in 0..200 {
            if value.get("completion").is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(5));
            value = store::inspect(path)?;
        }
        Ok(value)
    };
    let recovered = inspect_recovered(directory.path())?;
    assert_eq!(recovered["completion"]["state"], "interrupted");
    fs::remove_file(directory.path().join("completion.json"))?;
    assert_eq!(
        inspect_recovered(directory.path())?["completion"]["state"],
        "interrupted"
    );
    assert_eq!(open_journal_settled(directory.path())?.events.len(), 2);
    Ok(())
}

#[test]
fn registry_retention_and_global_running_limits_are_shared_across_sessions() -> TestResult {
    let directory = tempfile::tempdir()?;
    let slots: Vec<_> = (0..8)
        .map(|i| {
            let file = store::private_file(&directory.path().join(format!("{i}.lock")))?;
            file.lock()?;
            Ok::<_, io::Error>(file)
        })
        .collect::<io::Result<_>>()?;
    let job = directory.path().join("aa/bb");
    store::directory(&job)?;
    let service = store::acquire(directory.path(), &job, true)?;
    assert!(service.is_some());
    drop(slots);
    assert!(store::acquire(directory.path(), &job, false)?.is_some());
    let root = directory.path();
    let completion_bytes = serde_json::to_vec(&Completion::failed("done".into()))?;
    // Seed 1024 retained jobs across 8 owners directly (fast without 1024 fsyncs).
    for index in 0..1024_u32 {
        let meta = reservation(root, index / 128, index).metadata;
        let p = root.join(&meta.owner).join(&meta.id);
        fs::create_dir_all(&p)?;
        fs::write(p.join("metadata.json"), serde_json::to_vec(&meta)?)?;
    }
    let mut extra = reservation(root, 8, 1024);
    let first = reservation(root, 0, 0).metadata;
    let path = root.join(&first.owner).join(&first.id);
    fs::write(path.join("completion.json"), &completion_bytes)?;
    extra.acknowledged.push(first.id.clone());
    // Unacknowledged (no delivered marker) job in another owner is NOT reclaimed.
    let blocked = store::reserve(extra)?;
    assert_eq!(blocked["error"], "monitor_limit");
    // Once delivered, it IS reclaimed even when its owner still holds owner.lock!
    std::fs::write(path.join("delivered"), b"")?;
    let lease = store::private_file(&root.join(&first.owner).join("owner.lock"))?;
    lease.lock()?;
    let resumed = store::reserve(reservation(root, 8, 1024))?;
    assert_eq!(resumed["kind"], "reserved");
    assert!(!path.exists());
    drop(lease);
    Ok(())
}

fn reservation(root: &std::path::Path, owner: u32, index: u32) -> store::Reservation {
    store::Reservation {
        root: root.into(),
        acknowledged: Vec::new(),
        metadata: types::Metadata {
            service: false,
            format_version: 1,
            id: format!("00000000-0000-0000-0000-{index:012x}"),
            owner: format!("{owner:064x}"),
            command_preview: "test".into(),
            created_ms: 1,
            conditions: Vec::new(),
        },
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum JobState {
    Running,
    Unread,
    Leased,
    Acknowledged,
}

#[hegel::test]
fn pressure_reclaims_only_the_oldest_eligible_job(tc: hegel::TestCase) {
    use JobState::*;
    use hegel::generators as gs;
    let states = tc.draw(
        gs::vecs(gs::sampled_from(&[Running, Unread, Leased, Acknowledged]))
            .min_size(127)
            .max_size(128),
    );
    check_pressure(&states).unwrap_or_else(|error| panic!("{error}"));
}

fn check_pressure(states: &[JobState]) -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let mut leases = Vec::new();
    let mut next = reservation(root, 0, 128);
    let owner = root.join(&next.metadata.owner);
    let completion = serde_json::to_vec(&Completion::failed("generated failure".into()))?;
    let mut paths = Vec::new();
    // Seed a retained registry directly. Only the new reservation should need fsync.
    for (index, state) in states.iter().enumerate() {
        let metadata = reservation(root, 0, index as u32).metadata;
        let path = owner.join(&metadata.id);
        fs::create_dir_all(&path)?;
        fs::write(path.join("metadata.json"), serde_json::to_vec(&metadata)?)?;
        if *state != JobState::Running {
            fs::write(path.join("completion.json"), &completion)?;
        }
        if *state == JobState::Leased {
            leases.push(store::Journal::open(&path)?);
        }
        if *state != JobState::Unread {
            next.acknowledged.push(metadata.id);
        }
        paths.push(path);
    }
    let full = states.len() == 128;
    let expected = states
        .iter()
        .position(|state| *state == JobState::Acknowledged)
        .filter(|_| full);
    let admitted = !full || expected.is_some();
    let new_path = owner.join(&next.metadata.id);
    let result = store::reserve(next)?;
    assert_eq!(result["kind"] == "reserved", admitted);
    assert_eq!(new_path.try_exists()?, admitted);
    for (index, path) in paths.iter().enumerate() {
        let retained = expected != Some(index);
        assert_eq!(path.try_exists()?, retained, "job {index}");
    }
    Ok(())
}
