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
LF, CRLF, and bare CR each count as one line ending for trimming and positions.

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
Vault binding unset. A stable database-side `.import.lock` is acquired before
reading files and held through commit. Another FasterVault import immediately
returns `ImportBusy`; it does not queue or wait. Opening a connection does not
acquire or create that lock; writable initialization is serialized by a SQLite
transaction. Read-only open/list/get do not acquire or create the import lock.
Relative paths and symlinks resolve to the same lock; writable database hard links are rejected on Unix.
SQLite retains its two-second timeout for unrelated external SQL writers. Files are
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


## W05: bilingual keyword search

The search library and `search_vault` example build a persistent Tantivy index
from the existing SQLite snapshot. SQLite remains the source of original text,
paths, revisions, and byte/line positions. Formal CLI and HTTP integration is
scheduled for W06; `vault index/search` remain placeholders and daemon
`index_ready` remains `false`. Tags are planned but not implemented in W05.

Run from the repository root:

```bash
cargo run -p vaultd --example store_vault -- --db .fastervault-dev/metadata.sqlite import --vault fixtures/vault
cargo run -p vaultd --example search_vault -- --db .fastervault-dev/metadata.sqlite --index .fastervault-dev/tantivy rebuild
cargo run -p vaultd --example search_vault -- --db .fastervault-dev/metadata.sqlite --index .fastervault-dev/tantivy search "CancellationToken" --limit 5
cargo run -p vaultd --example search_vault -- --db .fastervault-dev/metadata.sqlite --index .fastervault-dev/tantivy search "任务取消" --limit 5
```

One mixed chunk can be found with English, Chinese, or mixed keywords.
Jieba search-mode tokenization, Unicode word filtering, and lowercase processing
are registered both when building and opening an index. English matching ignores
case; Chinese matching uses the same segmentation as the stored text. It does
not translate terms or infer synonyms.

Plain query tokens use AND by default and may match across title and text.
Native grammar is parsed by Tantivy; OR, AND, grouping, negative terms, boosts,
field selectors, and quoted phrases retain their grammar. Quoted text uses
native positional phrase matching. Empty or termless queries, malformed syntax,
unknown fields, and exclusively negative queries fail rather than returning a
successful empty array.

Limit is 1 through 50, default 5. Scores are BM25 relevance values, not confidence
percentages. Results have the form `{"score": ..., "stored": StoredChunk}`.
Tantivy document addresses are never exposed as persistent chunk IDs.
Valid queries without matches return `[]`.

To restrict search, append `--files week03/sections.md`; repeat the flag for
multiple files. Paths must be exact SQLite snapshot paths relative to the Vault.
Absolute paths and parent traversal are rejected. A known empty note is a valid
scope with no results; an unknown path is an error. Scope filtering happens
before Top-K selection without changing relevance scores, and source files
need not still exist on disk.

SQLite import and Tantivy rebuild are separate steps. After a successful import
changes the snapshot, search refuses the old index and asks for rebuild. The
fingerprint covers the Vault binding, SQLite schema version, sorted file
identity/hash/revision metadata (including empty notes), and stored chunks.
Queries hold one SQLite read transaction through validation and source lookup.
The first implementation reads and fingerprints the full snapshot for each
query; its cost is included in the baseline rather than hidden.

Rebuild creates an independent `generation-*` directory, commits and validates
it, checks the SQLite snapshot again, then atomically replaces `CURRENT`.
A rebuild lock rejects competing rebuilds. Searches hold a shared `READERS.lock`
from before reading `CURRENT` until their readers have closed. Publication takes
the exclusive lock, waits for those searches, then switches `CURRENT` and deletes
only the directory that CURRENT previously selected. Building the new index does
not block searches; publication and old-directory removal briefly do. Lock files
are permanent coordination files and must not be removed while processes run.
On Unix, directory entries are synced before the old index is removed.

The index root is program-owned: do not put user files inside it or manually
replace internal directories. There is no generation registry or ownership receipt.
Normal failures before publication clean up the unpublished build and preserve
CURRENT. Process crashes can leave directories that require manual cleanup.
If old-directory removal fails after publication, the command reports that the
new index was published and old data must be removed manually. The new index
remains searchable. Later rebuilds do not retry removing that leftover, scan
historical generations, or recover abandoned builds.

The root must be outside the Vault, including through symlinks. An existing CURRENT
must select a regular generation directory whose snapshot metadata binds it to the
same Vault. With no CURRENT, only a new/empty root or one containing coordination
files is accepted; other nonempty directories need manual cleanup or a fresh path.
Existing CURRENT-based indexes remain usable; legacy INDEX_STATE.json and receipt
files are ignored, and unselected directories are not collected. Search reads
CURRENT, the current generation metadata, and the existing reader lock. Version,
Vault, snapshot, document count, and hit revision checks remain in place; search
never initializes or repairs the index.

For development databases that contain positions from before the CR fix,
import into a fresh database and rebuild the index. Same-hash imports skip
existing records; Tantivy rebuild does not reparse Markdown. Bare-CR YAML
frontmatter is still not recognized correctly by the current Markdown parser;
the source-position fix does not change its frontmatter recognition.

Successful JSON is written only after validation or publication. Failures go to
stderr and return a nonzero exit status. Existing notes and SQLite import
behavior are unchanged by rebuild/search.

Validation and the reproducible small baseline:

```bash
cargo test --workspace --locked
cargo check --workspace --all-targets --locked
cargo fmt --all -- --check
git diff --check
cargo test -p vaultd --test search --locked search_baseline -- --ignored --nocapture
```

The cross-process tests use Cargo-built example binaries; run the full workspace
suite or build `cargo build -p vaultd --examples` before selecting a single
integration test with `--test`. Baseline details are in `docs/search-baseline.md`.
AI-generated tests and measurements do not count toward the weekly 25 hours.
