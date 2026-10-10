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
Long sections are not size-limited yet; heading hierarchy, tags, links,
Tantivy, watchers, and embeddings are future work. SQLite snapshots are available
through the W04 example below.

Success JSON goes to stdout. Errors go to stderr with exit code 1, with no
partial success JSON. Existing `vault status` behavior is unchanged.

AI-maintained tests do not count toward the weekly 25-hour development budget:

```bash
cargo test --workspace
cargo check --workspace --all-targets
cargo fmt --all -- --check
```


## W04: persist source snapshots in SQLite

`SqliteStore` saves complete UTF-8 file snapshots, content hashes, revisions,
and W03 source chunks. A database belongs to one canonical Vault root. The
synchronous library is reusable by later indexing code and is not wired into
HTTP handlers or the formal `vault` CLI. `index_ready` remains `false`.

Run from the repository root, keeping the database outside the Vault:

```bash
cargo run -p vaultd --example store_vault -- --db .fastervault-dev/metadata.sqlite import --vault fixtures/vault --files week03/sections.md
cargo run -p vaultd --example store_vault -- --db .fastervault-dev/metadata.sqlite list
cargo run -p vaultd --example store_vault -- --db .fastervault-dev/metadata.sqlite get --chunk-id 123
```

Replace `123` with an actual `chunk_id` returned by `list`. Database and Vault
paths are relative to the working directory; `--files` paths are relative to
the Vault. Import creates missing database parent directories. List/get open
an existing database read-only and never rescan notes or create an empty database.
An initialized database without imports lists `[]`; missing, damaged, foreign,
or unsupported-version databases fail explicitly. The schema version is 1;
there is no automatic migration or repair.

Repeat `--files` to import several selected notes; duplicate paths are deduplicated.
This mode never deletes unselected records. Omit `--files` for full Vault
synchronization: after successful scanning and preparation, missing paths are
deleted along with their chunks. An empty Vault clears previously imported files.
Renaming is deletion plus insertion; the new path begins at revision 1.

All selected files are read, parsed, and hashed before starting one write
transaction. Invalid selections, failed reads, or failed SQL operations leave
previously committed snapshots unchanged. A failed first import also leaves
Vault binding unset. Competing writers time out after two seconds. Files are
stored even when they contain no chunks. Notes themselves are never modified.

New files start at revision 1. Unchanged content keeps file ID, chunk IDs, and
revision. Changed content keeps file ID, increments revision, replaces its chunks,
and allocates new chunk IDs. Old chunk IDs stop resolving and committed IDs are
never reused for other content. Rebuilding after a future parser change is a
separate operation: content hashes alone do not version the parsing rules.

Import emits JSON counts for `added`, `updated`, `unchanged`, `deleted`, and
`total_chunks` after commit. `total_chunks` counts the whole database. List sorts
by relative file path and chunk ordinal. Get returns `chunk_id`, `file_id`,
`revision`, and the original `NoteChunk`, including unchanged byte/line ranges.
Nonpositive or missing IDs fail. Errors go to stderr with a nonzero exit status;
no successful JSON is printed on import failure.

SQLite is bundled through `rusqlite`; no database service is needed. This first
implementation prepares a batch in memory and uses one synchronous connection.
Connection pooling, streaming/pagination, search, embeddings, and automatic
watching are deferred. `.fastervault-dev/` is ignored by Git.

Validation:

```bash
cargo test --workspace --locked
cargo check --workspace --all-targets --locked
cargo fmt --all -- --check
git diff --check
```
