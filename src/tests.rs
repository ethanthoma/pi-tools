use super::*;
use std::os::unix::fs::{PermissionsExt, symlink};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

#[test]
fn line_edits_agree_with_slice_reference() -> TestResult {
    for source in ["", "one", "one\n", "a\r\nb\r\n", "α\nβ\nγ", "\n\n\n"] {
        let lines: Vec<&str> = source.split_inclusive('\n').collect();
        for start in 0..=lines.len() {
            for replacement in ["", "new\n", "λ\r\n"] {
                if !replacement.is_empty() {
                    let changes = [Change::InsertBefore {
                        line: start as u32 + 1,
                        content: replacement.to_owned(),
                    }];
                    let expected = format!(
                        "{}{}{}",
                        lines[..start].concat(),
                        replacement,
                        lines[start..].concat()
                    );
                    assert_eq!(apply_changes(source, &changes)?, expected);
                }
                for end in start + 1..=lines.len() {
                    let changes = [Change::Replace {
                        start_line: start as u32 + 1,
                        end_line: end as u32,
                        content: replacement.to_owned(),
                    }];
                    let expected = format!(
                        "{}{}{}",
                        lines[..start].concat(),
                        replacement,
                        lines[end..].concat()
                    );
                    assert_eq!(apply_changes(source, &changes)?, expected);
                }
            }
        }
    }
    Ok(())
}

#[hegel::test]
fn reads_preserve_whole_lines_and_exact_byte_budgets(tc: hegel::TestCase) {
    use hegel::generators as gs;

    let separator = tc.draw(gs::sampled_from(&["\n", "\r\n"]));
    let mut source = tc
        .draw(gs::vecs(gs::text().min_codepoint(1).max_size(32)).max_size(16))
        .join(separator);
    if tc.draw(gs::booleans()) {
        let size = tc.draw(
            gs::integers::<usize>()
                .min_value(OUTPUT_BYTES_MAX - 1)
                .max_value(OUTPUT_BYTES_MAX + 1),
        );
        source.push_str(&"x".repeat(size));
    }
    let limit = tc.draw(gs::integers::<u32>().min_value(1).max_value(16));
    let budget = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(source.len().clamp(1, OUTPUT_BYTES_MAX)),
    );
    check_read_contract(&source, limit, budget).unwrap_or_else(|error| panic!("{error}"));
}

fn check_read_contract(source: &str, limit: u32, budget: usize) -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("data");
    fs::write(&path, source)?;
    let lines: Vec<_> = source.split_inclusive('\n').collect();
    let mut offset = 1;
    let mut assembled = String::new();
    loop {
        let start = (offset - 1) as usize;
        let first_line_bytes = lines.get(start).map_or(0, |line| line.len());
        let page_budget = budget.max(first_line_bytes).min(OUTPUT_BYTES_MAX);
        let page = read_file(&path, ReadMode::Window, offset, limit, page_budget);
        if first_line_bytes > OUTPUT_BYTES_MAX {
            let refusal = page.err().ok_or("Split an oversized line")?;
            assert_eq!(refusal.error, "line_too_large");
            assert!(!refusal.message.contains("Retry"));
            break;
        }
        let Response::Read {
            content,
            next_line,
            complete,
            ..
        } = page?
        else {
            return Err("Expected window".into());
        };
        let mut expected = String::new();
        for line in lines[start..].iter().take(limit as usize) {
            if expected.len() + line.len() > page_budget {
                break;
            }
            expected.push_str(line);
        }
        assert_eq!(content, expected);
        assert_eq!(complete, offset == 1 && content == source);
        assembled.push_str(&content);
        let Some(next) = next_line else {
            assert_eq!(assembled, source);
            break;
        };
        assert!(next > offset && next as usize <= lines.len());
        offset = next;
    }
    for max_bytes in [budget, source.len().clamp(1, OUTPUT_BYTES_MAX)] {
        match read_file(&path, ReadMode::Complete, 1, limit, max_bytes) {
            Ok(Response::Read {
                content,
                complete: true,
                next_line: None,
                ..
            }) if source.len() <= max_bytes => assert_eq!(content, source),
            Err(error) if source.len() > max_bytes => {
                assert_eq!(error.error, "read_too_large");
                assert!(error.message.contains(&format!("{} bytes", source.len())));
                assert!(error.message.contains(&format!("max_bytes={max_bytes}")));
                assert_eq!(
                    error
                        .message
                        .contains(&format!("Retry with max_bytes={}", source.len())),
                    source.len() <= OUTPUT_BYTES_MAX
                );
            }
            other => panic!("Complete read violated the byte budget: {other:?}"),
        }
    }
    Ok(())
}

#[test]
fn invalid_batches_and_stale_revisions_never_publish() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source");
    fs::write(&path, "same\nsame\nlast")?;
    let original = snapshot(&path)?;
    let changes = [
        Change::Replace {
            start_line: 2,
            end_line: 2,
            content: "chosen\n".into(),
        },
        Change::Replace {
            start_line: 99,
            end_line: 99,
            content: "bad\n".into(),
        },
    ];
    assert_eq!(
        edit_file(&path, &original.revision, &changes)
            .err()
            .ok_or("Expected invalid range")?
            .error,
        "invalid_range"
    );
    assert_eq!(fs::read_to_string(&path)?, original.content);
    let overlapping = [
        Change::Replace {
            start_line: 1,
            end_line: 2,
            content: "x\n".into(),
        },
        Change::Replace {
            start_line: 2,
            end_line: 3,
            content: "y\n".into(),
        },
    ];
    assert_eq!(
        edit_file(&path, &original.revision, &overlapping)
            .err()
            .ok_or("Expected overlap")?
            .error,
        "overlapping_changes"
    );
    assert_eq!(fs::read_to_string(&path)?, original.content);
    fs::write(&path, "external\nexternal\nlast")?;
    assert_eq!(
        edit_file(&path, &original.revision, &changes[..1])
            .err()
            .ok_or("Expected stale revision")?
            .error,
        "stale_revision"
    );
    assert_eq!(fs::read_to_string(&path)?, "external\nexternal\nlast");
    assert_eq!(fs::read_dir(directory.path())?.count(), 1);
    Ok(())
}

#[test]
fn edits_select_duplicate_lines_preserve_modes_and_follow_symlinks() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source");
    let alias = directory.path().join("alias");
    fs::write(&path, "same\r\nsame\r\nlast")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o750))?;
    let attributes_supported = match xattr::set(&path, "user.pi-files-test", b"retained") {
        Ok(()) => true,
        Err(error) if error.kind() == io::ErrorKind::Unsupported => false,
        Err(error) => return Err(error.into()),
    };
    let metadata = fs::metadata(&path)?;
    symlink(&path, &alias)?;
    let original = snapshot(&alias)?;
    let changes = [Change::Replace {
        start_line: 2,
        end_line: 2,
        content: "chosen\r\n".into(),
    }];
    let Response::Edited {
        diff,
        revision,
        diff_complete,
        ..
    } = edit_file(&alias, &original.revision, &changes)?
    else {
        return Err("Expected edit".into());
    };
    assert_eq!(fs::read(&path)?, b"same\r\nchosen\r\nlast");
    assert!(fs::symlink_metadata(&alias)?.is_symlink());
    assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o750);
    if attributes_supported {
        assert_eq!(
            xattr::get(&path, "user.pi-files-test")?,
            Some(b"retained".to_vec())
        );
    }
    assert_eq!(fs::metadata(&path)?.uid(), metadata.uid());
    assert_eq!(fs::metadata(&path)?.gid(), metadata.gid());
    assert_eq!(revision, snapshot(&path)?.revision);
    assert!(diff.contains("+chosen"));
    assert!(diff_complete);
    Ok(())
}

#[test]
fn create_never_clobbers_and_hardlinks_and_locks_are_respected() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source");
    create_file(&path, "original\n")?;
    assert_eq!(
        create_file(&path, "overwrite")
            .err()
            .ok_or("Expected conflict")?
            .error,
        "file_exists"
    );
    let original = snapshot(&path)?;
    let changes = [Change::Replace {
        start_line: 1,
        end_line: 1,
        content: "replacement\n".into(),
    }];
    original.file.lock()?;
    assert_eq!(
        edit_file(&path, &original.revision, &changes)
            .err()
            .ok_or("Expected lock conflict")?
            .error,
        "file_locked"
    );
    original.file.unlock()?;
    fs::hard_link(&path, directory.path().join("hardlink"))?;
    assert_eq!(
        edit_file(&path, &original.revision, &changes)
            .err()
            .ok_or("Expected hardlink refusal")?
            .error,
        "hardlinked_file"
    );
    assert_eq!(fs::read_to_string(&path)?, "original\n");
    assert_eq!(fs::read_dir(directory.path())?.count(), 2);
    Ok(())
}

#[test]
fn independent_changes_use_original_coordinates() -> TestResult {
    let changes = [
        Change::Replace {
            start_line: 3,
            end_line: 3,
            content: "last\n".into(),
        },
        Change::Replace {
            start_line: 1,
            end_line: 1,
            content: "first\nextra\n".into(),
        },
    ];
    assert_eq!(
        apply_changes("a\nb\nc\n", &changes)?,
        "first\nextra\nb\nlast\n"
    );
    Ok(())
}

#[test]
fn operational_failure_leaves_original_and_no_temporary_files() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("source");
    fs::write(&path, "original\n")?;
    let original = snapshot(&path)?;
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o500))?;
    let result = edit_file(
        &path,
        &original.revision,
        &[Change::Replace {
            start_line: 1,
            end_line: 1,
            content: "new\n".into(),
        }],
    );
    fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700))?;
    assert_eq!(
        result.err().ok_or("Expected I/O failure")?.error,
        "permission_denied"
    );
    assert_eq!(fs::read_to_string(&path)?, "original\n");
    assert_eq!(fs::read_dir(directory.path())?.count(), 1);
    Ok(())
}

#[hegel::test]
fn streaming_read_matches_snapshot_read(tc: hegel::TestCase) {
    use hegel::generators as gs;

    let separator = tc.draw(gs::sampled_from(&["\n", "\r\n"]));
    let mut source = tc
        .draw(gs::vecs(gs::text().min_codepoint(1).max_size(40)).max_size(24))
        .join(separator);
    if tc.draw(gs::booleans()) {
        source.push_str(separator);
    }
    let lines = line_ranges(&source);
    let offset = tc.draw(
        gs::integers::<u32>()
            .min_value(1)
            .max_value((lines.len() as u32) + 2),
    );
    let limit = tc.draw(gs::integers::<u32>().min_value(1).max_value(16));
    let max_bytes = tc.draw(
        gs::integers::<usize>()
            .min_value(1)
            .max_value(source.len().clamp(1, OUTPUT_BYTES_MAX)),
    );
    let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let path = directory.path().join("sample.txt");
    fs::write(&path, &source).unwrap_or_else(|error| panic!("{error}"));

    let expected = read_file(&path, ReadMode::Window, offset, limit, max_bytes);
    let (canonical, file, metadata) =
        open_regular_file(&path).unwrap_or_else(|error| panic!("{error}"));
    let actual = read_window_streaming(canonical, file, metadata, offset, limit, max_bytes);

    match (expected, actual) {
        (Ok(expected), Ok(actual)) => {
            let expected_json =
                serde_json::to_value(&expected).unwrap_or_else(|error| panic!("{error}"));
            let actual_json =
                serde_json::to_value(&actual).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(actual_json, expected_json);
        }
        (Err(expected), Err(actual)) => {
            assert_eq!(actual.error, expected.error);
            assert_eq!(actual.message, expected.message);
        }
        (expected, actual) => panic!("streaming diverged: expected={expected:?} actual={actual:?}"),
    }
}

#[test]
fn streaming_read_handles_files_above_snapshot_limit() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("huge.il");
    let line = format!("{}λ\n", "a".repeat(62));
    let repeat_count = (FILE_BYTES_MAX as usize / line.len()) + 16;
    {
        let mut file = File::create(&path)?;
        for _ in 0..repeat_count {
            file.write_all(line.as_bytes())?;
        }
    }
    assert!(fs::metadata(&path)?.len() > FILE_BYTES_MAX);
    let target_offset = (repeat_count - 2) as u32;
    let Response::Read {
        content,
        revision,
        start_line,
        end_line,
        total_lines,
        next_line,
        complete,
        ..
    } = read_file(&path, ReadMode::Window, target_offset, 2, OUTPUT_BYTES_MAX)?
    else {
        return Err("Expected streaming read".into());
    };
    assert_eq!(start_line, target_offset);
    assert_eq!(end_line, Some(target_offset + 1));
    assert_eq!(total_lines, repeat_count as u32);
    assert_eq!(next_line, Some(repeat_count as u32));
    assert!(!complete);
    assert_eq!(content, format!("{line}{line}"));
    assert!(revision.starts_with("sha256:"));
    assert_eq!(
        read_file(&path, ReadMode::Complete, 1, 1, OUTPUT_BYTES_MAX)
            .err()
            .ok_or("Expected read_too_large")?
            .error,
        "read_too_large"
    );
    Ok(())
}
