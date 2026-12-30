use super::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};

type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

fn search_request(root: &Path, query: &str) -> SearchRequest {
    SearchRequest {
        scope: Scope {
            root: root.to_owned(),
            ..Scope::default()
        },
        query: query.to_owned(),
        mode: SearchMode::Literal,
        case_sensitive: true,
        context: 0,
        limit: 20,
        cursor: None,
    }
}

fn find_request(root: &Path, query: &str) -> FindRequest {
    FindRequest {
        scope: Scope {
            root: root.to_owned(),
            ..Scope::default()
        },
        query: query.to_owned(),
        mode: FindMode::Fuzzy,
        limit: 20,
        cursor: None,
    }
}

#[test]
fn discovery_honors_scope_ignores_unicode_and_exact_ranking() -> TestResult {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    fs::create_dir(root.join("src"))?;
    fs::create_dir(root.join("ignored"))?;
    fs::create_dir(root.join(".git"))?;
    for name in [
        "main.rs",
        "src/main.rs",
        "src/my_awesome_integration.rs",
        "λ.rs",
        ".hidden.rs",
        "ignored/no.rs",
        ".git/no.rs",
    ] {
        fs::write(root.join(name), "text\n")?;
    }
    fs::write(root.join(".gitignore"), "ignored/\n")?;
    let outside = tempfile::NamedTempFile::new()?;
    symlink(outside.path(), root.join("outside.rs"))?;
    let mut request = find_request(root, "main.rs");
    request.limit = 1;
    let page = find(request)?;
    assert_eq!(page.matches[0].path, root.join("main.rs"));
    assert_eq!(page.matches[0].match_kind, PathMatchKind::ExactPath);
    assert!(!page.complete);
    let mut request = find_request(root, "main.rs");
    request.cursor = page.next_cursor;
    let page = find(request)?;
    assert!(
        page.matches
            .iter()
            .any(|found| found.path == root.join("src/main.rs"))
    );
    assert!(page.complete);
    let page = find(find_request(root, "λ.rs"))?;
    assert_eq!(page.matches[0].path, root.join("λ.rs"));
    let mut request = find_request(root, "*.rs");
    request.mode = FindMode::Glob;
    request.scope.exclude.push("src/**".into());
    let page = find(request)?;
    assert_eq!(page.matches.len(), 2);
    assert!(
        page.matches
            .iter()
            .all(|found| found.match_kind == PathMatchKind::Glob)
    );
    let mut request = find_request(root, "*.rs");
    request.mode = FindMode::Glob;
    request.scope.hidden = true;
    let page = find(request)?;
    assert!(
        page.matches
            .iter()
            .any(|found| found.path == root.join(".hidden.rs"))
    );
    assert!(
        !page
            .matches
            .iter()
            .any(|found| found.path.starts_with(root.join(".git")))
    );
    Ok(())
}

#[test]
fn filename_pages_respect_byte_budget_without_skipping_paths() -> TestResult {
    let directory = tempfile::tempdir()?;
    let nested = directory.path().join("d".repeat(200));
    fs::create_dir(&nested)?;
    let mut expected = Vec::new();
    for index in 0..200 {
        let path = nested.join(format!("{}-{index:03}.rs", "x".repeat(60)));
        fs::write(&path, "")?;
        expected.push(path);
    }
    let mut cursor = None;
    let mut actual = Vec::new();
    for _ in 0..5 {
        let mut request = find_request(directory.path(), "*.rs");
        request.mode = FindMode::Glob;
        request.limit = 100;
        request.cursor = cursor;
        let page = find(request)?;
        assert!(page.matches.len() < 100);
        actual.extend(page.matches.iter().map(|found| found.path.clone()));
        cursor = page.next_cursor.clone();
        assert!(serde_json::to_vec(&crate::Response::Found(page))?.len() <= OUTPUT_BYTES_MAX);
        if cursor.is_none() {
            break;
        }
    }
    assert!(cursor.is_none());
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn content_search_is_literal_first_and_preserves_context_bytes() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("-input.txt");
    fs::write(&path, "before\r\n#Thing: {\r\n--- FAIL: λ\r\nafter")?;
    let mut request = search_request(directory.path(), "#Thing: {");
    request.context = 1;
    let page = search(request)?;
    assert!(page.complete);
    assert_eq!(page.matches.len(), 1);
    let found = &page.matches[0];
    assert_eq!((found.line, found.start_line, found.end_line), (2, 1, 3));
    assert_eq!(found.content, "before\r\n#Thing: {\r\n--- FAIL: λ\r\n");
    assert_eq!(found.revision, crate::snapshot(&path)?.revision);
    assert_eq!(
        search(search_request(directory.path(), "--- FAIL:"))?
            .matches
            .len(),
        1
    );
    assert!(
        search(search_request(directory.path(), "missing"))?
            .matches
            .is_empty()
    );
    let mut request = search_request(directory.path(), "^--- fail: λ$");
    request.mode = SearchMode::Regex;
    request.case_sensitive = false;
    assert_eq!(search(request)?.matches.len(), 1);
    let mut request = search_request(directory.path(), "{");
    request.mode = SearchMode::Regex;
    assert_eq!(
        search(request).err().ok_or("Expected invalid regex")?.error,
        "invalid_regex"
    );
    Ok(())
}

#[test]
fn paginated_search_agrees_with_unpaged_and_rejects_stale_cursors() -> TestResult {
    let directory = tempfile::tempdir()?;
    for name in ["a.txt", "b.txt"] {
        fs::write(directory.path().join(name), "hit\nother\nhit\nhit\n")?;
    }
    let expected = search(search_request(directory.path(), "hit"))?;
    let mut cursor = None;
    let mut actual = Vec::new();
    for _ in 0..10 {
        let mut request = search_request(directory.path(), "hit");
        request.limit = 2;
        request.cursor = cursor;
        let page = search(request)?;
        actual.extend(
            page.matches
                .into_iter()
                .map(|found| (found.path, found.line, found.content)),
        );
        cursor = page.next_cursor;
        if cursor.is_none() {
            assert!(page.complete);
            break;
        }
    }
    assert!(cursor.is_none());
    let expected: Vec<_> = expected
        .matches
        .into_iter()
        .map(|found| (found.path, found.line, found.content))
        .collect();
    assert_eq!(actual, expected);
    let mut request = search_request(directory.path(), "hit");
    request.limit = 1;
    let first = search(request)?;
    let mut different = search_request(directory.path(), "other");
    different.cursor = first.next_cursor.clone();
    assert_eq!(
        search(different)
            .err()
            .ok_or("Expected query-bound cursor")?
            .error,
        "stale_cursor"
    );
    let found = &first.matches[0];
    crate::edit_file(
        &found.path,
        &found.revision,
        &[crate::Change::Replace {
            start_line: found.line,
            end_line: found.line,
            content: "edited\n".into(),
        }],
    )?;
    let mut stale = search_request(directory.path(), "hit");
    stale.cursor = first.next_cursor;
    assert_eq!(
        search(stale).err().ok_or("Expected stale inventory")?.error,
        "stale_cursor"
    );
    Ok(())
}

#[test]
fn search_bounds_are_explicit_and_pagination_does_not_lose_matches() -> TestResult {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("binary"), [0, 255])?;
    fs::write(directory.path().join("encoding"), [255, 254])?;
    let page = search(search_request(directory.path(), "none"))?;
    assert_eq!(page.skipped.binary, 2);
    assert_eq!(page.skipped.oversized, 0);
    assert!(page.complete);
    assert!(page.next_cursor.is_none());
    let lines = format!("hit {}\n", "x".repeat(600)).repeat(100);
    fs::write(directory.path().join("matches"), lines)?;
    let mut cursor = None;
    let mut count = 0;
    for _ in 0..10 {
        let mut request = search_request(directory.path(), "hit");
        request.limit = 100;
        request.cursor = cursor;
        let page = search(request)?;
        count += page.matches.len();
        cursor = page.next_cursor.clone();
        let complete = page.complete;
        assert!(serde_json::to_vec(&crate::Response::Searched(page))?.len() <= OUTPUT_BYTES_MAX);
        if cursor.is_none() {
            assert!(complete);
            break;
        }
    }
    assert!(cursor.is_none());
    assert_eq!(count, 100);
    for content in [
        format!("{}hit{}", "x".repeat(OUTPUT_BYTES_MAX), "y".repeat(4096)),
        format!("hit{}", "\t".repeat(OUTPUT_BYTES_MAX / 2)),
    ] {
        fs::write(directory.path().join("too-long"), content)?;
        let mut request = search_request(directory.path(), "hit");
        request.scope.include.push("too-long".into());
        let page = search(request)?;
        assert_eq!(page.matches.len(), 1);
        assert!(page.matches[0].content.contains("hit"));
        assert!(page.matches[0].content.contains('…'));
        assert!(serde_json::to_vec(&crate::Response::Searched(page))?.len() <= OUTPUT_BYTES_MAX);
    }
    Ok(())
}

#[test]
fn filesystem_failures_are_not_reported_as_empty_results() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("unreadable");
    fs::write(&path, "hit\n")?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000))?;
    let result = search(search_request(directory.path(), "hit"));
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let failure = result.err().ok_or("Expected permission error")?;
    assert_eq!(failure.error, "permission_denied");
    assert!(failure.message.contains("unreadable"));
    assert_eq!(
        find(find_request(&path, "hit"))
            .err()
            .ok_or("Expected directory error")?
            .error,
        "invalid_root"
    );
    assert_eq!(
        search(search_request(&directory.path().join("missing"), "hit"))
            .err()
            .ok_or("Expected missing root")?
            .error,
        "file_missing"
    );
    fs::write(directory.path().join(".gitignore"), "[z-a]\n")?;
    assert_eq!(
        find(find_request(directory.path(), "unreadable"))
            .err()
            .ok_or("Expected ignore parse failure")?
            .error,
        "discovery_failed"
    );
    Ok(())
}

#[test]
fn search_accepts_single_file_root_and_prunes_unrelated_directories() -> TestResult {
    let directory = tempfile::tempdir()?;
    let target = directory.path().join("appmanifest_2444750.acf");
    fs::write(&target, "first\nShape of Dreams\nthird\nShape of Dreams\n")?;
    let unrelated = directory.path().join("common");
    fs::create_dir(&unrelated)?;
    fs::write(unrelated.join("ignored.txt"), "Shape of Dreams\n")?;
    fs::write(unrelated.join(".gitignore"), "[z-a]\n")?;

    let mut single = search_request(&target, "Shape of Dreams");
    single.limit = 1;
    single.context = 1;
    let first = search(single)?;
    assert_eq!(first.matches.len(), 1);
    assert_eq!(first.matches[0].path, target);
    assert_eq!(first.matches[0].line, 2);
    assert_eq!(first.matches[0].content, "first\nShape of Dreams\nthird\n");
    assert!(!first.complete);

    let mut second_request = search_request(&target, "Shape of Dreams");
    second_request.limit = 1;
    second_request.context = 1;
    second_request.cursor = first.next_cursor;
    let second = search(second_request)?;
    assert_eq!(second.matches.len(), 1);
    assert_eq!(second.matches[0].line, 4);
    assert!(second.complete);

    // Non-wildcard include prunes unrelated subdirectories (so common/.gitignore is never visited).
    let mut pruned = search_request(directory.path(), "Shape of Dreams");
    pruned.scope.include.push("appmanifest*".into());
    let page = search(pruned)?;
    assert!(page.complete);
    assert_eq!(page.matches.len(), 2);
    assert!(page.matches.iter().all(|found| found.path == target));
    Ok(())
}

#[hegel::test]
fn streaming_search_matches_in_memory_search(tc: hegel::TestCase) {
    use hegel::generators as gs;

    let separator = tc.draw(gs::sampled_from(&["\n", "\r\n"]));
    let vocabulary = &["alpha", "beta", "λ-hit", "HIT", "other line"];
    let line_count = tc.draw(gs::integers::<usize>().min_value(0).max_value(24));
    let mut lines = Vec::with_capacity(line_count);
    for _ in 0..line_count {
        lines.push(tc.draw(gs::sampled_from(vocabulary)));
    }
    let mut source = lines.join(separator);
    if !source.is_empty() && tc.draw(gs::booleans()) {
        source.push_str(separator);
    }
    let query = tc.draw(gs::sampled_from(&["hit", "λ-hit", "alpha|beta", "^HIT$"]));
    let regex_mode = tc.draw(gs::booleans());
    let case_sensitive = tc.draw(gs::booleans());
    let context = tc.draw(gs::integers::<u32>().min_value(0).max_value(5));
    let start_line = tc.draw(
        gs::integers::<u64>()
            .min_value(0)
            .max_value(line_count as u64),
    );
    let max_matches = tc.draw(gs::integers::<usize>().min_value(1).max_value(8));

    let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    let path = directory.path().join("sample.txt");
    fs::write(&path, &source).unwrap_or_else(|error| panic!("{error}"));
    let canonical = fs::canonicalize(&path).unwrap_or_else(|error| panic!("{error}"));
    let metadata = fs::metadata(&canonical).unwrap_or_else(|error| panic!("{error}"));

    let matcher = if regex_mode {
        ByteMatcher::Regex(
            BytesRegexBuilder::new(query)
                .case_insensitive(!case_sensitive)
                .multi_line(true)
                .crlf(true)
                .build()
                .unwrap_or_else(|error| panic!("{error}")),
        )
    } else if case_sensitive {
        ByteMatcher::LiteralCs(Box::new(Finder::new(query.as_bytes())))
    } else {
        ByteMatcher::LiteralCi(
            AhoCorasickBuilder::new()
                .ascii_case_insensitive(true)
                .build([query])
                .unwrap_or_else(|error| panic!("{error}")),
        )
    };

    let outcome = parallel_io::search_file_parallel(
        &canonical,
        &metadata,
        start_line,
        &matcher,
        query.len(),
        context as usize,
        max_matches,
    )
    .unwrap_or_else(|error| panic!("{error}"));

    let all_ranges = crate::line_ranges(&source);
    let expected_matches: Vec<(u64, u64, u64, String)> = (start_line as usize..all_ranges.len())
        .filter(|&idx| matcher.is_match(source[all_ranges[idx].clone()].as_bytes()))
        .take(max_matches)
        .map(|idx| {
            let first = idx.saturating_sub(context as usize);
            let end = (idx + context as usize + 1).min(all_ranges.len());
            (
                idx as u64,
                first as u64,
                (end - 1) as u64,
                source[all_ranges[first].start..all_ranges[end - 1].end].to_owned(),
            )
        })
        .collect();

    match outcome {
        ParallelFileOutcome::NoMatch => assert!(expected_matches.is_empty()),
        ParallelFileOutcome::Matched(matched) => {
            assert_eq!(matched.total_lines, all_ranges.len() as u64);
            assert_eq!(matched.revision, crate::revision(&canonical, &source));
            let actual: Vec<(u64, u64, u64, String)> = matched
                .matches
                .into_iter()
                .map(|item| {
                    let ParallelMatchContent::Text(text) = item.content else {
                        panic!("Unexpected TooLarge for small property sample");
                    };
                    (
                        item.line_index,
                        item.start_line_index,
                        item.end_line_index,
                        text,
                    )
                })
                .collect();
            assert_eq!(actual, expected_matches);
        }
        ParallelFileOutcome::Binary => panic!("Unexpected Binary outcome for valid UTF-8 sample"),
    }
}

#[test]
fn search_streams_multi_slab_files_with_pagination() -> TestResult {
    use std::io::Write;

    let directory = tempfile::tempdir()?;
    let path = directory.path().join("dump.il");
    let filler = format!("{}\n", "x".repeat(1023));
    let first_hit_line = (SLAB_BYTES / filler.len()) + 2;
    let second_hit_line = (SLAB_BYTES * 2 / filler.len()) + 4;
    let total_lines = second_hit_line + 10;
    {
        let mut file = File::create(&path)?;
        for index in 1..=total_lines {
            if index == first_hit_line || index == second_hit_line {
                writeln!(file, "method HarmonyPatch_Target_{index}()")?;
            } else {
                file.write_all(filler.as_bytes())?;
            }
        }
    }
    assert!(fs::metadata(&path)?.len() > (SLAB_BYTES * 2) as u64);

    let mut request = search_request(&path, "HarmonyPatch_Target_");
    request.context = 2;
    request.limit = 1;
    let page1 = search(request)?;
    assert!(!page1.complete);
    assert_eq!(page1.skipped.oversized, 0);
    assert_eq!(page1.matches.len(), 1);
    assert_eq!(page1.matches[0].line, first_hit_line as u64);
    assert_eq!(page1.matches[0].start_line, first_hit_line as u64 - 2);
    assert_eq!(page1.matches[0].end_line, first_hit_line as u64 + 2);
    assert!(page1.matches[0].revision.starts_with("sha256:"));

    let mut request2 = search_request(&path, "HarmonyPatch_Target_");
    request2.context = 2;
    request2.limit = 1;
    request2.cursor = page1.next_cursor;
    let page2 = search(request2)?;
    assert_eq!(page2.matches.len(), 1);
    assert_eq!(page2.matches[0].line, second_hit_line as u64);
    assert_eq!(page2.matches[0].revision, page1.matches[0].revision);
    assert!(page2.next_cursor.is_some());

    let mut request3 = search_request(&path, "HarmonyPatch_Target_");
    request3.context = 2;
    request3.limit = 1;
    request3.cursor = page2.next_cursor;
    let page3 = search(request3)?;
    assert!(page3.matches.is_empty());
    assert!(page3.complete);
    assert!(page3.next_cursor.is_none());
    Ok(())
}

#[test]
fn empty_or_whitespace_cursor_starts_at_first_page() -> TestResult {
    let directory = tempfile::tempdir()?;
    let path = directory.path().join("hyprland.lua");
    fs::write(&path, "monitor = 1\nhdr = true\n")?;

    for blank in ["", "   "] {
        let mut find_req = find_request(directory.path(), "hypr");
        find_req.cursor = Some(blank.to_owned());
        let found = find(find_req)?;
        assert_eq!(found.matches.len(), 1);
        assert!(found.complete);

        let mut search_req = search_request(&path, "hdr");
        search_req.cursor = Some(blank.to_owned());
        let searched = search(search_req)?;
        assert_eq!(searched.matches.len(), 1);
        assert_eq!(searched.matches[0].line, 2);
        assert!(searched.complete);
    }
    Ok(())
}

#[hegel::test]
fn pruned_include_matches_unpruned_inventory(tc: hegel::TestCase) {
    use hegel::generators as gs;

    let paths = &[
        "appmanifest_1.acf",
        "appmanifest_dir/sub.acf",
        "common/appmanifest_2.acf",
        "src/main.rs",
        "src/nested/lib.rs",
        "src_other/file.rs",
        "target/debug/out.rs",
    ];
    let patterns = &[
        "appmanifest*",
        "src/*.rs",
        "src/nested/*",
        "src/main.rs",
        "*.rs",
        "target/**",
    ];
    let selected_paths = tc.draw(gs::vecs(gs::sampled_from(paths)).min_size(1).max_size(7));
    let selected_patterns: Vec<String> = tc
        .draw(gs::vecs(gs::sampled_from(patterns)).min_size(1).max_size(3))
        .into_iter()
        .map(str::to_owned)
        .collect();

    let directory = tempfile::tempdir().unwrap_or_else(|error| panic!("{error}"));
    for rel in selected_paths {
        let full = directory.path().join(rel);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).unwrap_or_else(|error| panic!("{error}"));
        }
        fs::write(&full, "body\n").unwrap_or_else(|error| panic!("{error}"));
    }

    let pruned_scope = Scope {
        root: directory.path().to_owned(),
        include: selected_patterns.clone(),
        ..Scope::default()
    };
    let pruned = inventory(&pruned_scope, b"prop", RootKind::DirectoryOnly)
        .unwrap_or_else(|error| panic!("{error}"));

    let full_scope = Scope {
        root: directory.path().to_owned(),
        ..Scope::default()
    };
    let full = inventory(&full_scope, b"prop", RootKind::DirectoryOnly)
        .unwrap_or_else(|error| panic!("{error}"));
    let matcher = globs(&selected_patterns).unwrap_or_else(|error| panic!("{error}"));
    let expected: Vec<String> = full
        .relatives
        .into_iter()
        .filter(|rel| matcher.is_match(rel))
        .collect();
    assert_eq!(pruned.relatives, expected);
}
