use crate::files::SourceDocument;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    io,
    ops::Range,
    path::PathBuf,
    sync::{Arc, OnceLock},
};
use tokenizers::Tokenizer;
use vault_core::NoteChunk;

pub const TOKENIZER_REVISION: &str = include_str!("../../../assets/tokenizer-revision.txt");
pub const TOKENIZER_SHA256: &str = include_str!("../../../assets/tokenizer-sha256.txt");
static TOKENIZER: OnceLock<Result<Arc<Tokenizer>, String>> = OnceLock::new();

/// Index-time settings. Changing these requires fresh storage, never a silent reimport.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ChunkingConfig {
    pub target_tokens: usize,
    pub max_tokens: usize,
    pub overlap_tokens: usize,
    pub title_tokens: usize,
}
impl Default for ChunkingConfig {
    fn default() -> Self {
        Self {
            target_tokens: 256,
            max_tokens: 384,
            overlap_tokens: 32,
            title_tokens: 96,
        }
    }
}
impl ChunkingConfig {
    pub fn validate(&self) -> io::Result<()> {
        if self.target_tokens < 16
            || self.target_tokens > self.max_tokens
            || self.max_tokens > 480
            || self.overlap_tokens >= self.target_tokens
            || !(8..=128).contains(&self.title_tokens)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "invalid chunking token budgets",
            ));
        }
        Ok(())
    }
    pub fn fingerprint(&self) -> String {
        let bytes = serde_json::to_vec(&(
            "bounded-title-body-v1",
            TOKENIZER_REVISION,
            TOKENIZER_SHA256,
            self,
        ))
        .expect("serializable settings");
        format!("{:x}", Sha256::digest(bytes))
    }
}

pub fn tokenizer_path() -> PathBuf {
    if let Some(path) = std::env::var_os("FASTERVAULT_TOKENIZER") {
        return path.into();
    }
    let cache = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cache")))
        .unwrap_or_else(|| PathBuf::from(".fastervault-dev/cache"));
    cache
        .join("fastervault")
        .join(TOKENIZER_REVISION)
        .join("tokenizer.json")
}

pub(crate) fn tokenizer() -> io::Result<Arc<Tokenizer>> {
    TOKENIZER
        .get_or_init(|| {
            let bytes = std::fs::read(tokenizer_path()).map_err(|_| {
                "missing E5 tokenizer; run scripts/init.sh (or the installed setup script); developers can also use cargo run -p vaultd --example prepare_tokenizer"
                    .to_owned()
            })?;
            if format!("{:x}", Sha256::digest(&bytes)) != TOKENIZER_SHA256 {
                return Err(
                    "E5 tokenizer checksum mismatch; initialize the pinned asset again".into(),
                );
            }
            let mut tokenizer = Tokenizer::from_bytes(bytes).map_err(|e| e.to_string())?;
            tokenizer.with_truncation(None).map_err(|e| e.to_string())?;
            tokenizer.with_padding(None);
            Ok(Arc::new(tokenizer))
        })
        .clone()
        .map_err(io::Error::other)
}

pub(crate) fn token_count(text: &str, query: bool) -> io::Result<usize> {
    let prefix = if query { "query: " } else { "passage: " };
    // Mirror Cloud inference, which does not duplicate an already-correct prefix.
    let input = if text.starts_with(prefix) {
        text.to_owned()
    } else {
        format!("{prefix}{text}")
    };
    Ok(tokenizer()?
        .encode(input, true)
        .map_err(|e| io::Error::other(e.to_string()))?
        .len())
}

pub(crate) fn title_text(chunk: &NoteChunk, config: &ChunkingConfig) -> io::Result<String> {
    let filename = chunk
        .file_path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    let mut headings = chunk.heading_path.clone();
    let mut title = std::iter::once(filename.as_ref())
        .chain(headings.iter().map(String::as_str))
        .collect::<Vec<_>>()
        .join(" / ");
    while token_count(&title, false)? > config.title_tokens && headings.len() > 1 {
        headings.remove(0);
        title = std::iter::once(filename.as_ref())
            .chain(headings.iter().map(String::as_str))
            .collect::<Vec<_>>()
            .join(" / ");
    }
    if token_count(&title, false)? > config.title_tokens {
        // Keep the leaf heading first when even the filename plus leaf is oversized.
        title = headings.last().map_or_else(
            || filename.to_string(),
            |leaf| format!("{leaf} / {filename}"),
        );
        title.truncate(fitting_end(&title, config.title_tokens)?);
    }
    Ok(title)
}

#[derive(Debug)]
struct Heading {
    title: String,
    level: u8,
    range: Range<usize>,
}
struct MarkdownStructure {
    headings: Vec<Heading>,
    block_ends: Vec<usize>,
    body_start: usize,
}

fn parse_structure(text: &str) -> MarkdownStructure {
    let mut headings = Vec::new();
    let mut block_ends = Vec::new();
    let mut current: Option<Heading> = None;
    let mut depth = 0;
    let mut body_start = 0;
    for (event, range) in
        Parser::new_ext(text, Options::ENABLE_YAML_STYLE_METADATA_BLOCKS).into_offset_iter()
    {
        match event {
            Event::Start(tag) => {
                if depth == 0
                    && let Tag::Heading { level, .. } = tag
                {
                    current = Some(Heading {
                        title: String::new(),
                        level: level as u8,
                        range,
                    });
                }
                depth += 1;
            }
            Event::End(tag) => {
                depth -= 1;
                if depth == 0 {
                    block_ends.push(range.end);
                    match tag {
                        TagEnd::Heading(_) => {
                            if let Some(mut heading) = current.take() {
                                heading.range.end = range.end;
                                heading.title = heading.title.trim().to_owned();
                                headings.push(heading);
                            }
                        }
                        TagEnd::MetadataBlock(_) => body_start = range.end,
                        _ => {}
                    }
                }
            }
            Event::Text(text) | Event::Code(text) => {
                if let Some(h) = &mut current {
                    h.title.push_str(&text);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some(h) = &mut current {
                    h.title.push(' ');
                }
            }
            _ => {}
        }
    }
    MarkdownStructure {
        headings,
        block_ends,
        body_start,
    }
}

pub(crate) fn chunk_document(
    document: &SourceDocument,
    config: &ChunkingConfig,
) -> io::Result<Vec<NoteChunk>> {
    config.validate()?;
    let structure = parse_structure(&document.text);
    let lines = LineOffsets::new(&document.text);
    let mut chunks = Vec::new();
    let mut start = structure.body_start;
    let mut path: Vec<(u8, String)> = Vec::new();
    for heading in &structure.headings {
        append_section(
            document,
            start..heading.range.start,
            &path,
            &structure.block_ends,
            config,
            &lines,
            &mut chunks,
        )?;
        while path
            .last()
            .is_some_and(|(level, _)| *level >= heading.level)
        {
            path.pop();
        }
        path.push((heading.level, heading.title.clone()));
        start = heading.range.end;
    }
    append_section(
        document,
        start..document.text.len(),
        &path,
        &structure.block_ends,
        config,
        &lines,
        &mut chunks,
    )?;
    Ok(chunks)
}

fn fitting_end(text: &str, maximum: usize) -> io::Result<usize> {
    let mut boundaries: Vec<_> = text.char_indices().map(|(i, _)| i).collect();
    boundaries.push(text.len());
    let mut low = 0;
    let mut high = boundaries.len();
    while low + 1 < high {
        let mid = (low + high) / 2;
        if token_count(&text[..boundaries[mid]], false)? <= maximum {
            low = mid;
        } else {
            high = mid;
        }
    }
    Ok(boundaries[low])
}

fn append_section(
    document: &SourceDocument,
    range: Range<usize>,
    path: &[(u8, String)],
    block_ends: &[usize],
    config: &ChunkingConfig,
    lines: &LineOffsets,
    chunks: &mut Vec<NoteChunk>,
) -> io::Result<()> {
    let mut start = range.start + leading_blank_bytes(&document.text[range.clone()]);
    let end = start + without_trailing_blank_lines(&document.text[start..range.end]).len();
    while start < end {
        let remaining = &document.text[start..end];
        let overflow = token_count(remaining, false)? > config.max_tokens;
        let cut = if !overflow {
            end
        } else {
            let hard = start + fitting_end(remaining, config.max_tokens)?;
            let structural: Vec<_> = block_ends
                .iter()
                .copied()
                .filter(|b| *b > start && *b <= hard)
                .collect();
            let mut preferred = None;
            for boundary in &structural {
                if token_count(&document.text[start..*boundary], false)? >= config.target_tokens {
                    preferred = Some(*boundary);
                    break;
                }
            }
            preferred
                .or_else(|| structural.last().copied())
                .unwrap_or_else(|| {
                    let line = source_lines(&document.text[start..hard])
                        .scan(start, |at, line| {
                            *at += line.len();
                            Some((*at, line.ends_with(['\r', '\n'])))
                        })
                        .filter_map(|(end, complete)| complete.then_some(end))
                        .last();
                    line.unwrap_or(hard)
                })
        };
        if cut <= start {
            return Err(io::Error::other(
                "token budget cannot accommodate a source character",
            ));
        }
        let text = &document.text[start..cut];
        let trimmed_end = start + without_trailing_blank_lines(text).len();
        if trimmed_end > start {
            chunks.push(NoteChunk {
                file_path: document.file_path.clone(),
                title: path.last().map(|(_, t)| t.clone()),
                heading_path: path.iter().map(|(_, t)| t.clone()).collect(),
                text: document.text[start..trimmed_end].to_owned(),
                start_byte: start,
                end_byte: trimmed_end,
                start_line: lines.line_at(start),
                end_line: lines.line_at(trimmed_end - 1),
            });
        }
        if cut == end {
            break;
        }
        let overlap = if config.overlap_tokens == 0 {
            cut
        } else {
            let encoded = tokenizer()?
                .encode(text, false)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let offsets = encoded.get_offsets();
            let index = offsets.len().saturating_sub(config.overlap_tokens);
            let mut offset = offsets.get(index).map_or(text.len(), |(offset, _)| *offset);
            // Retokenizing a suffix may introduce one extra boundary token.
            while offset < text.len()
                && (!text.is_char_boundary(offset)
                    || tokenizer()?
                        .encode(&text[offset..], false)
                        .map_err(|e| io::Error::other(e.to_string()))?
                        .len()
                        > config.overlap_tokens)
            {
                offset += 1;
            }
            start + offset
        };
        let next = if overlap > start && document.text.is_char_boundary(overlap) {
            overlap
        } else {
            cut
        };
        start = next + leading_blank_bytes(&document.text[next..end]);
    }
    Ok(())
}

fn leading_blank_bytes(text: &str) -> usize {
    source_lines(text)
        .take_while(|line| line.trim().is_empty())
        .map(str::len)
        .sum()
}

fn without_trailing_blank_lines(text: &str) -> &str {
    let mut end = 0;
    let mut offset = 0;
    for line in source_lines(text) {
        offset += line.len();
        if !line.trim().is_empty() {
            end = offset;
        }
    }
    &text[..end]
}

// Keep the original bytes: CRLF is one ending, and a bare CR or LF is also an ending.
fn source_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut remaining = text;
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let bytes = remaining.as_bytes();
        let end = bytes
            .iter()
            .position(|b| matches!(b, b'\r' | b'\n'))
            .map_or(bytes.len(), |i| {
                i + if bytes[i] == b'\r' && bytes.get(i + 1) == Some(&b'\n') {
                    2
                } else {
                    1
                }
            });
        let (line, rest) = remaining.split_at(end);
        remaining = rest;
        Some(line)
    })
}

/// Maps source byte offsets to one-based lines without recounting every prefix.
struct LineOffsets {
    starts: Vec<usize>,
}

impl LineOffsets {
    fn new(text: &str) -> Self {
        let mut starts = vec![0];
        let mut offset = 0;
        for line in source_lines(text) {
            offset += line.len();
            if line.ends_with(['\r', '\n']) {
                starts.push(offset);
            }
        }
        Self { starts }
    }

    fn line_at(&self, byte_offset: usize) -> usize {
        self.starts.partition_point(|start| *start <= byte_offset)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn parse(text: &str, config: &ChunkingConfig) -> Vec<NoteChunk> {
        chunk_document(
            &SourceDocument {
                file_path: "note.md".into(),
                text: text.into(),
            },
            config,
        )
        .unwrap()
    }
    #[test]
    fn root_headings_preserve_ancestry_without_nested_boundaries() {
        let source = "# Root\nintro\n### Leaf\nbody\n> # Quote\n> nested\n\n- item\n  # List heading\n\n## Sibling\nlast\n";
        let chunks = parse(source, &ChunkingConfig::default());
        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].heading_path, ["Root"]);
        assert_eq!(chunks[1].heading_path, ["Root", "Leaf"]);
        assert!(chunks[1].text.contains("# Quote"));
        assert!(chunks[1].text.contains("# List heading"));
        assert_eq!(chunks[2].heading_path, ["Root", "Sibling"]);
    }
    #[test]
    fn bounded_chunks_cover_all_source_content_and_keep_exact_utf8_crlf_positions() {
        let config = ChunkingConfig {
            target_tokens: 32,
            max_tokens: 48,
            overlap_tokens: 8,
            ..Default::default()
        };
        for body in [
            "并发编程 🦀 锁会自动释放。".repeat(90),
            (0..100)
                .map(|n| format!("Paragraph {n}: cancellation tasks and ownership.\r\n\r\n"))
                .collect(),
            format!(
                "```rust\r\n{}\r\n```\r\n",
                "let token = CancellationToken::new();\r\n".repeat(100)
            ),
            "- item with Rust 中文 keywords\r\n".repeat(100),
            "x".repeat(6000),
        ] {
            let source = format!("# Root\r\n{body}");
            let chunks = parse(&source, &config);
            assert!(chunks.len() > 1);
            let mut covered = vec![false; source.len()];
            let lines = LineOffsets::new(&source);
            for chunk in &chunks {
                assert_eq!(chunk.text, source[chunk.start_byte..chunk.end_byte]);
                assert!(token_count(&chunk.text, false).unwrap() <= config.max_tokens);
                assert_eq!(chunk.start_line, lines.line_at(chunk.start_byte));
                assert_eq!(chunk.end_line, lines.line_at(chunk.end_byte - 1));
                covered[chunk.start_byte..chunk.end_byte].fill(true);
            }
            for (offset, character) in source
                .char_indices()
                .filter(|(i, c)| *i >= 8 && !c.is_whitespace())
            {
                assert!(
                    covered[offset],
                    "lost source character {character} at {offset}"
                );
            }
            for pair in chunks.windows(2) {
                assert!(pair[1].start_byte > pair[0].start_byte);
                if pair[1].start_byte < pair[0].end_byte {
                    let overlap = &source[pair[1].start_byte..pair[0].end_byte];
                    let count = tokenizer().unwrap().encode(overlap, false).unwrap().len();
                    assert!(
                        count <= config.overlap_tokens,
                        "overlap {count} exceeds budget"
                    );
                }
            }
        }
    }
    #[test]
    fn title_budget_keeps_nearby_context_and_full_stored_path() {
        let config = ChunkingConfig {
            title_tokens: 16,
            ..Default::default()
        };
        let source = format!("# {}\n## Leaf\nbody\n", "distant ancestor ".repeat(100));
        let chunks = parse(&source, &config);
        let title = title_text(&chunks[0], &config).unwrap();
        assert_eq!(title, "note / Leaf");
        assert_eq!(chunks[0].heading_path.len(), 2);
        assert!(chunks[0].heading_path[0].len() > 100);
        assert!(token_count(&title, false).unwrap() <= 16);
        let plain = parse("body", &config);
        assert_eq!(title_text(&plain[0], &config).unwrap(), "note");
    }
    #[test]
    fn no_overlap_crosses_section_and_invalid_profiles_fail() {
        let config = ChunkingConfig {
            target_tokens: 32,
            max_tokens: 48,
            overlap_tokens: 8,
            ..Default::default()
        };
        let chunks = parse(
            &format!(
                "# First\n{}\n# Second\n{}",
                "alpha ".repeat(100),
                "beta ".repeat(100)
            ),
            &config,
        );
        for chunk in chunks {
            assert!(!(chunk.text.contains("alpha") && chunk.text.contains("beta")));
        }
        assert!(
            ChunkingConfig {
                overlap_tokens: 256,
                ..Default::default()
            }
            .validate()
            .is_err()
        );
        assert_ne!(
            config.fingerprint(),
            ChunkingConfig::default().fingerprint()
        );
    }
}
