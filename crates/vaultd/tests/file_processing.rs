use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use vaultd::{files::VaultFiles, inspect_vault};

static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        let root = std::env::temp_dir().join(format!(
            "fastervault-w03-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&root).unwrap();
        Self(root)
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    fn chunks(&self, text: &str) -> Vec<vault_core::NoteChunk> {
        self.write("note.md", text);
        inspect_vault(&self.0, &[PathBuf::from("note.md")]).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_source_positions(text: &str, chunks: &[vault_core::NoteChunk]) {
    let line_at = |offset: usize| {
        let bytes = text.as_bytes();
        1 + bytes[..offset]
            .iter()
            .enumerate()
            .filter(|(i, b)| **b == b'\n' || (**b == b'\r' && bytes.get(i + 1) != Some(&b'\n')))
            .count()
    };
    for chunk in chunks {
        assert_eq!(chunk.text, text[chunk.start_byte..chunk.end_byte]);
        assert_eq!(chunk.start_line, line_at(chunk.start_byte));
        assert_eq!(chunk.end_line, line_at(chunk.end_byte - 1));
    }
}

#[test]
fn scanning_is_sorted_and_skips_reserved_directories_and_non_markdown() {
    let fixture = Fixture::new();
    for name in [
        "z.md",
        "notes/a.MD",
        ".obsidian/ignored.md",
        ".git/ignored.md",
    ] {
        fixture.write(name, "text");
    }
    fixture.write("photo.png", "image");
    fixture.write(".hidden.md", "a normal hidden note");
    let vault = VaultFiles::new(&fixture.0).unwrap();
    assert_eq!(
        vault.scan().unwrap(),
        vec![
            PathBuf::from(".hidden.md"),
            PathBuf::from("notes/a.MD"),
            PathBuf::from("z.md")
        ]
    );
}

#[test]
fn invalid_vault_roots_fail() {
    let fixture = Fixture::new();
    let file = fixture.write("file.md", "text");
    assert!(VaultFiles::new(&fixture.0.join("missing")).is_err());
    assert!(VaultFiles::new(&file).is_err());
}

#[test]
fn selection_is_deduplicated_and_reading_preserves_source() {
    let fixture = Fixture::new();
    let path = fixture.write("notes/a.md", "# 中文\r\n正文\r\n");
    fixture.write("other.md", "not selected");
    let vault = VaultFiles::new(&fixture.0).unwrap();
    let selected = vault
        .select(&[PathBuf::from("notes/a.md"), path.clone()])
        .unwrap();
    assert_eq!(selected, vec![PathBuf::from("notes/a.md")]);
    let document = vault.read(&selected[0]).unwrap();
    assert_eq!(document.file_path, Path::new("notes/a.md"));
    assert_eq!(document.text, "# 中文\r\n正文\r\n");
}

#[test]
fn invalid_selections_fail_without_falling_back_to_whole_vault() {
    let fixture = Fixture::new();
    fixture.write("good.md", "good");
    fixture.write("image.png", "image");
    fixture.write(".git/hidden.md", "hidden");
    fixture.write(".obsidian/hidden.md", "hidden");
    fs::create_dir(fixture.0.join("directory.md")).unwrap();
    for path in [
        "missing.md",
        "image.png",
        "directory.md",
        ".git/hidden.md",
        ".obsidian/hidden.md",
    ] {
        assert!(
            inspect_vault(&fixture.0, &[PathBuf::from("good.md"), PathBuf::from(path)]).is_err(),
            "{path}"
        );
    }
}

#[test]
fn absolute_and_parent_paths_outside_vault_fail() {
    let fixture = Fixture::new();
    let outside = Fixture::new();
    let path = outside.write("outside.md", "outside");
    let vault = VaultFiles::new(&fixture.0).unwrap();
    assert!(
        vault
            .select(std::slice::from_ref(&path))
            .unwrap_err()
            .to_string()
            .contains("outside")
    );
    let relative = PathBuf::from("..")
        .join(outside.0.file_name().unwrap())
        .join("outside.md");
    assert!(
        vault
            .select(&[relative])
            .unwrap_err()
            .to_string()
            .contains("outside")
    );
}

#[test]
fn malformed_utf8_content_fails() {
    let fixture = Fixture::new();
    fs::write(fixture.0.join("invalid.md"), [0xff, 0xfe]).unwrap();
    assert!(inspect_vault(&fixture.0, &[]).is_err());
}

#[test]
fn empty_and_whitespace_only_notes_produce_no_chunks() {
    let fixture = Fixture::new();
    for text in ["", "\n \t\n", "# Empty\n\n## Also empty\n"] {
        assert!(fixture.chunks(text).is_empty(), "{text:?}");
    }
}

#[test]
fn headingless_note_keeps_paragraphs_together() {
    let fixture = Fixture::new();
    let text = "\n第一段。\n\n第二段。\n\n";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].title, None);
    assert_eq!(chunks[0].text, "第一段。\n\n第二段。\n");
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (2, 4));
    assert_source_positions(text, &chunks);
}

#[test]
fn headings_split_sections_and_preserve_unicode_offsets() {
    let fixture = Fixture::new();
    let text = "序言。\n\n# Rust **异步**\n\n正文。\n\n## 使用 `timeout`\n第二节。\n";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks.len(), 3);
    assert_eq!(chunks[0].title, None);
    assert_eq!(chunks[1].title.as_deref(), Some("Rust 异步"));
    assert_eq!(chunks[2].title.as_deref(), Some("使用 timeout"));
    assert_eq!(chunks[1].text, "正文。\n");
    assert_eq!((chunks[1].start_line, chunks[1].end_line), (5, 5));
    assert_eq!((chunks[2].start_line, chunks[2].end_line), (8, 8));
    assert_source_positions(text, &chunks);
}

#[test]
fn yaml_frontmatter_is_excluded_without_shifting_source_lines() {
    let fixture = Fixture::new();
    let text = "---\ntags: [rust]\n---\n\n# Title\n\n正文。\n";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].text, "正文。\n");
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (7, 7));
    assert_source_positions(text, &chunks);
}

#[test]
fn metadata_only_notes_produce_no_chunks() {
    let fixture = Fixture::new();
    assert!(fixture.chunks("---\ntags: [rust]\n---\n").is_empty());
}

#[test]
fn fenced_code_is_not_split_by_hash_lines() {
    let fixture = Fixture::new();
    let text = "# Code\n\n```rust\n# not_a_heading\nprintln!(\"中文\");\n```\n\n## Next\ntext\n";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks.len(), 2);
    assert_eq!(
        chunks[0].text,
        "```rust\n# not_a_heading\nprintln!(\"中文\");\n```\n"
    );
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (3, 6));
    assert_eq!(chunks[1].title.as_deref(), Some("Next"));
    assert_source_positions(text, &chunks);
}

#[test]
fn indented_code_keeps_indentation() {
    let fixture = Fixture::new();
    let text = "    # not_a_heading\n    println!(\"code\");\n";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].title, None);
    assert_eq!(chunks[0].text, text);
    assert_source_positions(text, &chunks);
}

#[test]
fn nested_headings_do_not_split_a_quote_or_list() {
    let fixture = Fixture::new();
    let text = "# Outer\n\n> ## Quoted\n> text\n\n- item\n\n  ## Nested\n\n  list body\n";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].title.as_deref(), Some("Outer"));
    assert!(chunks[0].text.contains("> ## Quoted"));
    assert!(chunks[0].text.contains("  ## Nested"));
    assert_source_positions(text, &chunks);
}

#[test]
fn setext_heading_is_recognized() {
    let fixture = Fixture::new();
    let text = "标题\n====\n\n正文\n";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].title.as_deref(), Some("标题"));
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (4, 4));
    assert_source_positions(text, &chunks);
}

#[test]
fn carriage_return_lines_preserve_source_and_correct_positions() {
    let fixture = Fixture::new();
    let source = "# Heading\r\rbody one\rbody two\r";
    let chunks = fixture.chunks(source);
    assert_eq!(chunks.len(), 1);
    assert_eq!(chunks[0].text, "body one\rbody two\r");
    assert_eq!((chunks[0].start_byte, chunks[0].end_byte), (11, 29));
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (3, 4));
}

#[test]
fn crlf_and_missing_final_newline_have_correct_lines() {
    let fixture = Fixture::new();
    let text = "# 标题\r\n\r\n第一行\r\n第二行";
    let chunks = fixture.chunks(text);
    assert_eq!(chunks[0].text, "第一行\r\n第二行");
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (3, 4));
    assert_source_positions(text, &chunks);
}

#[test]
fn repeated_pipeline_runs_and_json_roundtrip_are_deterministic() {
    let fixture = Fixture::new();
    fixture.write("b.md", "# B\nbody b");
    fixture.write("a.md", "body a");
    let first = inspect_vault(&fixture.0, &[]).unwrap();
    assert_eq!(first, inspect_vault(&fixture.0, &[]).unwrap());
    assert_eq!(first[0].file_path, Path::new("a.md"));
    let json = serde_json::to_string(&first).unwrap();
    let decoded: Vec<vault_core::NoteChunk> = serde_json::from_str(&json).unwrap();
    assert_eq!(first, decoded);
}

#[cfg(unix)]
#[test]
fn scanning_skips_symlinks_and_explicit_inside_alias_is_deduplicated() {
    use std::os::unix::fs::symlink;
    let fixture = Fixture::new();
    let note = fixture.write("note.md", "text");
    let outside = Fixture::new();
    let external_note = outside.write("secret.md", "secret");
    symlink(&note, fixture.0.join("alias.md")).unwrap();
    symlink(&external_note, fixture.0.join("external.md")).unwrap();
    symlink(&outside.0, fixture.0.join("external-directory")).unwrap();
    let vault = VaultFiles::new(&fixture.0).unwrap();
    assert_eq!(vault.scan().unwrap(), vec![PathBuf::from("note.md")]);
    assert_eq!(
        vault
            .select(&[PathBuf::from("alias.md"), PathBuf::from("note.md")])
            .unwrap(),
        vec![PathBuf::from("note.md")]
    );
    assert!(vault.read(Path::new("external.md")).is_err());
}

#[cfg(unix)]
#[test]
fn prefix_similar_sibling_directory_is_not_inside_the_vault() {
    let parent = Fixture::new();
    let root = parent.0.join("vault");
    let sibling = parent.0.join("vault-copy");
    fs::create_dir(&root).unwrap();
    fs::create_dir(&sibling).unwrap();
    fs::write(sibling.join("note.md"), "text").unwrap();
    let vault = VaultFiles::new(&root).unwrap();
    assert!(vault.read(&sibling.join("note.md")).is_err());
}

#[cfg(target_os = "linux")]
#[test]
fn non_utf8_relative_filename_is_rejected() {
    use std::{ffi::OsString, os::unix::ffi::OsStringExt};
    let fixture = Fixture::new();
    let name = OsString::from_vec(vec![0xff, b'.', b'm', b'd']);
    fs::write(fixture.0.join(name), "text").unwrap();
    assert!(VaultFiles::new(&fixture.0).unwrap().scan().is_err());
}

#[test]
fn mixed_endings_frontmatter_unicode_and_code_keep_exact_source_positions() {
    let text = "---\r\ntags: [rust]\n---\r\n# 中文\n\r正文\r\n\r```rust\rlet x = 1;\n```\r\n\r\n# Next\r\r尾段";
    let chunks = Fixture::new().chunks(text);
    assert_eq!(chunks.len(), 2, "{chunks:?}");
    assert_eq!(chunks[0].text, "正文\r\n\r```rust\rlet x = 1;\n```\r\n");
    assert_eq!((chunks[0].start_line, chunks[0].end_line), (6, 10));
    assert_eq!(chunks[1].text, "尾段");
    assert_eq!((chunks[1].start_line, chunks[1].end_line), (14, 14));
    assert_source_positions(text, &chunks);
}
