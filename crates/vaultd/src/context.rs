//! Pure assembly of owned search evidence; no storage, network, or token counting.
use std::{collections::BTreeMap, error::Error, fmt};
use vault_core::{NoteChunk, SearchHit, StoredChunk};

#[derive(Debug)]
pub struct ContextError(&'static str);

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl Error for ContextError {}

pub(crate) fn validate_limits(limit: usize, max_chars: usize) -> Result<(), ContextError> {
    if !(1..=50).contains(&limit) || max_chars == 0 {
        return Err(ContextError(
            "context limit must be 1–50 and max_chars must be positive",
        ));
    }
    Ok(())
}

struct Piece {
    file_id: i64,
    revision: i64,
    chunk: NoteChunk,
}

/// Consume ranked evidence up to K accepted intervals, without truncating source.
pub fn assemble(
    hits: &[SearchHit],
    limit: usize,
    max_chars: usize,
) -> Result<String, ContextError> {
    Ok(assemble_with_sources(hits, limit, max_chars)?.text)
}

/// Request-local source labels, produced from the final pieces, never parsed from text.
pub(crate) struct PreparedContext {
    pub text: String,
    pub sources: Vec<String>,
}

pub(crate) fn assemble_with_sources(
    hits: &[SearchHit],
    limit: usize,
    max_chars: usize,
) -> Result<PreparedContext, ContextError> {
    validate_limits(limit, max_chars)?;
    let mut seen = BTreeMap::<i64, &StoredChunk>::new();
    let mut selected = Vec::<Piece>::new();
    let mut used = 0;
    for hit in hits {
        if selected.len() == limit {
            break;
        }
        let stored = &hit.stored;
        let chunk = &stored.chunk;
        if chunk.text.is_empty()
            || chunk.end_byte.checked_sub(chunk.start_byte) != Some(chunk.text.len())
            || chunk.start_line == 0
            || chunk.end_line < chunk.start_line
        {
            return Err(ContextError("context source positions are inconsistent"));
        }
        if let Some(previous) = seen.insert(stored.chunk_id, stored) {
            if previous != stored {
                return Err(ContextError(
                    "context contains conflicting copies of a chunk",
                ));
            }
            continue;
        }

        let mut combined = chunk.clone();
        let mut overlaps = Vec::new();
        for (i, piece) in selected.iter().enumerate() {
            if piece.chunk.file_path != chunk.file_path {
                continue;
            }
            if piece.file_id != stored.file_id || piece.revision != stored.revision {
                return Err(ContextError(
                    "context contains inconsistent source versions",
                ));
            }
            if chunk.start_byte < piece.chunk.end_byte && piece.chunk.start_byte < chunk.end_byte {
                combined = merge(&combined, &piece.chunk)?;
                overlaps.push(i);
            }
        }
        let first = overlaps.first().copied().unwrap_or(selected.len());
        let next_used = if overlaps.is_empty() {
            used + format_piece(&combined, first + 1).chars().count()
                + if selected.is_empty() { 0 } else { 2 }
        } else {
            // Merging can remove labels and renumber later pieces; count the proposed output.
            let mut trial: Vec<_> = selected.iter().map(|p| &p.chunk).collect();
            for &i in overlaps.iter().rev() {
                trial.remove(i);
            }
            trial.insert(first, &combined);
            trial
                .iter()
                .enumerate()
                .map(|(i, chunk)| format_piece(chunk, i + 1).chars().count())
                .sum::<usize>()
                + 2 * trial.len().saturating_sub(1)
        };
        if next_used > max_chars {
            continue;
        }
        for &i in overlaps.iter().rev() {
            selected.remove(i);
        }
        selected.insert(
            first,
            Piece {
                file_id: stored.file_id,
                revision: stored.revision,
                chunk: combined,
            },
        );
        used = next_used;
    }
    let text = selected
        .iter()
        .enumerate()
        .map(|(i, piece)| format_piece(&piece.chunk, i + 1))
        .collect::<Vec<_>>()
        .join("\n\n");
    let sources = selected.iter().map(|p| source_label(&p.chunk)).collect();
    Ok(PreparedContext { text, sources })
}

fn source_label(chunk: &NoteChunk) -> String {
    format!(
        "{}:{}-{}",
        chunk.file_path.display(),
        chunk.start_line,
        chunk.end_line
    )
}

fn format_piece(chunk: &NoteChunk, number: usize) -> String {
    format!("[{number}] {}\n\n{}", source_label(chunk), chunk.text)
}

fn merge(a: &NoteChunk, b: &NoteChunk) -> Result<NoteChunk, ContextError> {
    let start = a.start_byte.max(b.start_byte);
    let end = a.end_byte.min(b.end_byte);
    let conflict = || ContextError("context overlapping source text is inconsistent");
    let left = a
        .text
        .get(start - a.start_byte..end - a.start_byte)
        .ok_or_else(conflict)?;
    let right = b
        .text
        .get(start - b.start_byte..end - b.start_byte)
        .ok_or_else(conflict)?;
    if left != right {
        return Err(conflict());
    }
    let (left, right) = if a.start_byte <= b.start_byte {
        (a, b)
    } else {
        (b, a)
    };
    let mut result = left.clone();
    if right.end_byte > left.end_byte {
        result.text.push_str(
            right
                .text
                .get(left.end_byte - right.start_byte..)
                .ok_or_else(conflict)?,
        );
        result.end_byte = right.end_byte;
        result.end_line = right.end_line;
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_table_tracks_final_merges_numbering_and_budget_selection() {
        let source = "abc\ndef\nghij";
        let hit = |id, path: &str, start, end| SearchHit {
            score: 1.0,
            stored: StoredChunk {
                chunk_id: id,
                file_id: if path == "a.md" { 1 } else { 2 },
                revision: 1,
                chunk: NoteChunk {
                    file_path: path.into(),
                    title: None,
                    heading_path: vec![],
                    text: source[start..end].into(),
                    start_byte: start,
                    end_byte: end,
                    start_line: 1 + source[..start].bytes().filter(|&b| b == b'\n').count(),
                    end_line: 1 + source[..end - 1].bytes().filter(|&b| b == b'\n').count(),
                },
            },
        };
        let hits = [
            hit(1, "a.md", 0, 4),
            hit(2, "b.md", 0, 2),
            hit(3, "a.md", 8, 12),
            hit(4, "a.md", 3, 9),
        ];
        let prepared = assemble_with_sources(&hits, 5, 8000).unwrap();
        assert_eq!(prepared.sources, ["a.md:1-3", "b.md:1-1"]);
        assert_eq!(
            prepared.text,
            "[1] a.md:1-3\n\nabc\ndef\nghij\n\n[2] b.md:1-1\n\nab"
        );
        let empty = assemble_with_sources(&hits, 5, 1).unwrap();
        assert!(empty.text.is_empty());
        assert!(empty.sources.is_empty());
    }
}
