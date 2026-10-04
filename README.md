# FasterVault
This project enables faster search and querying of your Obsidian knowledge vault for both users and agents. It is primarily written in Rust and Python.

###
The project composes of two parts of work:

First, a Rust-based CLI and local vault service that provides direct access to the Obsidian vault. It is responsible for reading and parsing Markdown files, watching file changes, managing metadata, performing incremental indexing, and providing fast lexical search. It also exposes local APIs for the Python middleware and MCP interface.

Second, a Python-based middleware responsible for generating embeddings, performing vector and hybrid retrieval, orchestrating RAG workflows with LangChain and LangGraph, constructing prompt context, interacting with LLMs, and managing agent workflows. Also we should provide a MCP interface acts as a thin adapter that exposes these capabilities to AI agents.


## W03: inspect Markdown source chunks

The W03 file-processing pipeline discovers Markdown, validates a selected file
scope, reads UTF-8 source, and splits it at top-level Markdown headings. This
development example runs the same library logic that later storage will use.
It does not start the HTTP daemon or create an index.

Run from the repository root:

```bash
cargo run -p vaultd --example inspect_vault -- --vault fixtures/vault
cargo run -p vaultd --example inspect_vault -- --vault fixtures/vault --files week03/sections.md
```

Repeat `--files` to select several notes. File paths are relative to the selected
Vault; absolute paths are accepted only when their real target is inside it.
Repeated paths and aliases to the same real note are deduplicated and sorted.
An invalid selection fails instead of falling back to the entire Vault.

Default scanning skips `.obsidian`, `.git`, non-Markdown files, and child symbolic
links. Both `.md` and `.MD` are accepted; other hidden notes are not excluded.
An explicitly selected symlink is accepted only when its real Markdown target
is inside the Vault. Invalid roots, unreadable files, invalid UTF-8 content,
and files outside the Vault cause errors.

Output is a JSON array. Each chunk contains `file_path`, `title`, `text`,
`start_byte`, `end_byte`, `start_line`, and `end_line`. Paths are canonical
Vault-relative paths. Byte ranges are zero-based, with an exclusive end; line
numbers are one-based and inclusive. `text` is the exact original source slice
for that byte range, preserving indentation, internal blank lines, and line endings.

Chunks contain the body between consecutive top-level headings. Heading markers,
recognized opening YAML frontmatter, and blank boundary lines are omitted.
A preamble or headingless note uses `title: null`; empty sections produce no
chunks. Headings in code, quotes, or lists do not split those blocks.
Long sections are not size-limited yet; heading hierarchy, tags, links, SQLite,
Tantivy, watchers, and embeddings are future work.

Success JSON goes to stdout. Errors go to stderr with exit code 1, with no
partial success JSON. Existing `vault status` behavior is unchanged.

AI-maintained tests do not count toward the weekly 25-hour development budget:

```bash
cargo test --workspace
cargo check --workspace --all-targets
cargo fmt --all -- --check
```
