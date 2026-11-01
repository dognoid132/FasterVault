use vault_core::{NoteChunk, SearchHit, StoredChunk};
use vaultd::context::assemble;

fn hit(id: i64, path: &str, source: &str, start: usize, end: usize) -> SearchHit {
    let line_at = |offset| {
        let bytes = source.as_bytes();
        1 + (0..offset)
            .filter(|&i| {
                bytes[i] == b'\n' || (bytes[i] == b'\r' && bytes.get(i + 1) != Some(&b'\n'))
            })
            .count()
    };
    SearchHit {
        score: 0.9,
        stored: StoredChunk {
            chunk_id: id,
            file_id: path.bytes().map(i64::from).sum(),
            revision: 1,
            chunk: NoteChunk {
                file_path: path.into(),
                title: None,
                heading_path: vec![],
                text: source[start..end].into(),
                start_byte: start,
                end_byte: end,
                start_line: line_at(start),
                end_line: line_at(end - 1),
            },
        },
    }
}

#[test]
fn overlapping_utf8_crlf_and_contained_or_duplicate_chunks_keep_exact_source() {
    let source = "甲乙\r\n丙丁\r\n戊己\r\n末";
    let a = hit(1, "中文.md", source, 0, source.find('戊').unwrap());
    let b = hit(
        2,
        "中文.md",
        source,
        source.find('丙').unwrap(),
        source.len(),
    );
    let contained = hit(
        3,
        "中文.md",
        source,
        source.find('丁').unwrap(),
        source.find('戊').unwrap(),
    );
    for pair in [[a.clone(), b.clone()], [b.clone(), a.clone()]] {
        let hits = vec![
            pair[0].clone(),
            pair[1].clone(),
            contained.clone(),
            a.clone(),
        ];
        assert_eq!(
            assemble(&hits, 5, 8_000).unwrap(),
            format!("[1] 中文.md:1-4\n\n{source}")
        );
    }
}

#[test]
fn adjacent_intervals_gaps_and_identical_text_in_other_files_stay_separate() {
    let source = "abcdefghijkl";
    let hits = vec![
        hit(1, "a.md", source, 0, 3),
        hit(2, "a.md", source, 3, 6),
        hit(3, "a.md", source, 8, 12),
        hit(4, "b.md", source, 0, 3),
    ];
    assert_eq!(
        assemble(&hits, 5, 8_000).unwrap(),
        "[1] a.md:1-1\n\nabc\n\n[2] a.md:1-1\n\ndef\n\n[3] a.md:1-1\n\nijkl\n\n[4] b.md:1-1\n\nabc"
    );
}

#[test]
fn bridging_candidate_merges_multiple_pieces_at_the_earliest_rank() {
    let source = "abcdefghijkl";
    let hits = vec![
        hit(1, "a.md", source, 0, 4),
        hit(2, "other.md", "ZZ", 0, 2),
        hit(3, "a.md", source, 8, 12),
        hit(4, "a.md", source, 3, 9),
    ];
    assert_eq!(
        assemble(&hits, 5, 8_000).unwrap(),
        "[1] a.md:1-1\n\nabcdefghijkl\n\n[2] other.md:1-1\n\nZZ"
    );
}

#[test]
fn rejected_merge_keeps_all_accepted_pieces_and_continues_with_later_candidates() {
    let source = "a".repeat(200);
    let hits = vec![
        hit(1, "a.md", &source, 0, 4),
        hit(2, "a.md", &source, 196, 200),
        hit(3, "a.md", &source, 3, 197),
        hit(4, "b.md", "ok", 0, 2),
    ];
    let output = assemble(&hits, 5, 90).unwrap();
    assert_eq!(
        output,
        "[1] a.md:1-1\n\naaaa\n\n[2] a.md:1-1\n\naaaa\n\n[3] b.md:1-1\n\nok"
    );
    assert!(output.chars().count() <= 90);
}

#[test]
fn character_budget_includes_labels_and_separators_without_truncating_code() {
    let source = "```rust\r\n中文 🦀\r\n```";
    let hits = vec![hit(1, "中文.md", source, 0, source.len())];
    let complete = assemble(&hits, 5, 8_000).unwrap();
    let count = complete.chars().count();
    assert!(complete.len() > count);
    assert_eq!(assemble(&hits, 5, count).unwrap(), complete);
    assert_eq!(assemble(&hits, 5, count - 1).unwrap(), "");
    assert_eq!(assemble(&hits, 5, 1).unwrap(), "");
    assert_eq!(assemble(&[], 5, 1).unwrap(), "");
}

#[test]
fn later_candidates_fill_the_pool_after_oversized_or_duplicate_first_five() {
    let source = "大".repeat(100);
    let mut hits: Vec<_> = (1..=5)
        .map(|id| hit(id, &format!("long{id}.md"), &source, 0, source.len()))
        .collect();
    hits.extend([hit(6, "a.md", "短", 0, 3), hit(7, "b.md", "ok", 0, 2)]);
    assert_eq!(
        assemble(&hits, 2, 60).unwrap(),
        "[1] a.md:1-1\n\n短\n\n[2] b.md:1-1\n\nok"
    );
    let mut hits = vec![hit(1, "a.md", "alpha", 0, 5); 5];
    hits.extend((2..=5).map(|id| hit(id, &format!("{id}.md"), "beta", 0, 4)));
    assert_eq!(
        assemble(&hits, 5, 8_000).unwrap().matches(".md:").count(),
        5
    );
}

#[test]
fn source_conflicts_are_errors_instead_of_silent_deduplication() {
    let first = hit(1, "a.md", "abcdef", 0, 4);
    let wrong_text = hit(2, "a.md", "abXYef", 2, 6);
    assert!(assemble(&[first.clone(), wrong_text], 5, 8_000).is_err());
    let mut version = hit(2, "a.md", "abcdef", 4, 6);
    version.stored.revision = 2;
    assert!(assemble(&[first.clone(), version], 5, 8_000).is_err());
    let mut duplicate = first.clone();
    duplicate.stored.chunk.text = "abcd!".into();
    duplicate.stored.chunk.end_byte = 5;
    assert!(assemble(&[first, duplicate], 5, 8_000).is_err());
}

#[test]
fn limit_stops_selection_before_later_candidates_expand_accepted_evidence() {
    let hits = [
        hit(1, "a.md", "abcdef", 0, 4),
        hit(2, "a.md", "abcdef", 3, 6),
    ];
    assert_eq!(assemble(&hits, 1, 8_000).unwrap(), "[1] a.md:1-1\n\nabcd");
}

#[test]
fn invalid_limits_and_malformed_source_positions_are_rejected() {
    for (limit, chars) in [(0, 8_000), (51, 8_000), (5, 0)] {
        assert!(assemble(&[], limit, chars).is_err());
    }
    let mut malformed = hit(1, "a.md", "hello", 0, 5);
    malformed.stored.chunk.end_byte = 8;
    assert!(assemble(&[malformed], 5, 8_000).is_err());
}

#[test]
fn all_budgets_remain_bounded_after_merges_renumber_two_digit_labels() {
    let source = "abcdefghijkl";
    let mut hits: Vec<_> = (1..=10)
        .map(|id| {
            if id == 10 {
                hit(id, "1.md", source, 8, 12)
            } else {
                hit(id, &format!("{id}.md"), source, 0, 4)
            }
        })
        .collect();
    hits.push(hit(11, "1.md", source, 3, 9));
    hits.push(hit(12, "tail.md", "尾", 0, 3));
    let full = assemble(&hits, 50, 8_000).unwrap();
    assert!(full.contains("[10] tail.md"));
    for budget in 1..=full.chars().count() {
        assert!(assemble(&hits, 50, budget).unwrap().chars().count() <= budget);
    }
}
