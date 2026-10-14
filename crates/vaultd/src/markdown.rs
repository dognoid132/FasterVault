use crate::files::SourceDocument;
use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use std::ops::Range;
use vault_core::NoteChunk;

#[derive(Debug)]
struct Heading {
    title: String,
    range: Range<usize>,
}

struct MarkdownStructure {
    headings: Vec<Heading>,
    body_start: usize,
}

/// Reads structure while leaving the original Markdown untouched.
fn parse_structure(text: &str) -> MarkdownStructure {
    let options = Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut headings = Vec::new();
    let mut current: Option<Heading> = None;
    let mut depth = 0;
    let mut body_start = 0;

    for (event, range) in Parser::new_ext(text, options).into_offset_iter() {
        match event {
            Event::Start(tag) => {
                // Nested headings stay inside their quote or list, not chunk boundaries.
                if depth == 0 && matches!(tag, Tag::Heading { .. }) {
                    current = Some(Heading {
                        title: String::new(),
                        range,
                    });
                }
                depth += 1;
            }
            Event::End(tag) => {
                depth -= 1;
                if depth == 0 {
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
            Event::Text(value) | Event::Code(value) => {
                if let Some(heading) = &mut current {
                    heading.title.push_str(&value);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some(heading) = &mut current {
                    heading.title.push(' ');
                }
            }
            _ => {}
        }
    }
    MarkdownStructure {
        headings,
        body_start,
    }
}

/// Splits at top-level headings; heading markers and YAML metadata are excluded.
pub(crate) fn chunk_document(document: &SourceDocument) -> Vec<NoteChunk> {
    let structure = parse_structure(&document.text);
    let lines = LineOffsets::new(&document.text);
    let mut chunks = Vec::new();
    let mut start = structure.body_start;
    let mut title: Option<&str> = None;

    for heading in &structure.headings {
        append_chunk(
            document,
            start..heading.range.start,
            title,
            &lines,
            &mut chunks,
        );
        start = heading.range.end;
        title = Some(&heading.title);
    }
    append_chunk(
        document,
        start..document.text.len(),
        title,
        &lines,
        &mut chunks,
    );
    chunks
}

fn append_chunk(
    document: &SourceDocument,
    range: Range<usize>,
    title: Option<&str>,
    lines: &LineOffsets,
    chunks: &mut Vec<NoteChunk>,
) {
    let raw = &document.text[range.clone()];
    // Remove only complete blank boundary lines, preserving meaningful indentation.
    let start = range.start + leading_blank_bytes(raw);
    let end = start + without_trailing_blank_lines(&document.text[start..range.end]).len();
    if start == end {
        return;
    }
    chunks.push(NoteChunk {
        file_path: document.file_path.clone(),
        title: title.map(str::to_owned),
        text: document.text[start..end].to_owned(),
        start_byte: start,
        end_byte: end,
        start_line: lines.line_at(start),
        end_line: lines.line_at(end - 1),
    });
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
