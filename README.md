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
synchronous library is used by the W06 daemon integration below. The examples
remain available for independent storage inspection.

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
paths, revisions, and byte/line positions. W06 connects these capabilities to
the daemon, HTTP and formal CLI; see the next section. Tags remain future work.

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
A rebuild lock rejects competing rebuilds; searches hold shared `READERS.lock`
while using the current generation. Publication takes the exclusive reader lock,
waits for those searches, switches CURRENT and cleans up registered old generations.
The working tree's existing registration/receipt cleanup protocol is retained:
INDEX_STATE.json records managed generations, and recursive cleanup verifies the
directory's matching receipt. Unknown directories are left untouched. Missing or
corrupt cleanup bookkeeping does not prevent searching a valid CURRENT index,
but can prevent rebuild; readiness therefore does not depend on that bookkeeping.

The index root must be outside the Vault, including through symlinks. New roots
must be empty; unknown nonempty roots are rejected. Search only reads existing
CURRENT, Manifest and reader coordination files; it never initializes or repairs
them. Version, Vault, fingerprint, schema, document count and hit revision checks
remain in place. Directory entries are synced before obsolete data is removed.
If post-publication cleanup fails, the command reports that the new index was
published and cleanup needs a retry; it never deletes the new CURRENT target.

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


## W06: daemon-backed index and Fast Search

The formal CLI now calls the configured single-Vault daemon over local HTTP.
`service.rs` owns the configured paths and coordinates index/search/status;
HTTP handlers translate requests, while blocking tasks open their own SQLite
connections and reuse the existing storage/search implementations.

From the repository root, start the daemon in one terminal:

```bash
cargo run -p vaultd -- --config config/example.toml
```

The example configuration uses `vault_path = "./fixtures/vault"`,
`data_dir = "./.fastervault"`, and `listen_addr = "127.0.0.1:7878"`.
`data_dir` defaults to `.fastervault` when omitted. Relative paths are based on
the daemon startup directory, not the TOML location. The SQLite file is
`data_dir/metadata.sqlite`; the index root is `data_dir/tantivy/`. All actual
paths, including symlink targets, must stay outside the Vault. Persistent data
is ignored by Git. SQLite or published-index corruption/incompatibility prevents
startup before listening. Missing or stale indexes allow startup with readiness
false; an expired fingerprint does not hide a physically corrupt index.

In another terminal:

```bash
cargo run -p vault-cli -- index --vault fixtures/vault --json
cargo run -p vault-cli -- search "CancellationToken" --vault fixtures/vault --json
cargo run -p vault-cli -- search "任务取消" --vault fixtures/vault --files week03/sections.md
cargo run -p vault-cli -- status --json
```

Use `--server 127.0.0.1:PORT` on index/search/status for another loopback port.
Index/search default their Vault to the CLI working directory; an explicit
`--vault` must match the daemon's canonical Vault, and never changes its config.
Status without `--vault` keeps its existing behavior: query the connected daemon.
Relative `--files` are rooted at the selected Vault; absolute paths inside that
Vault are accepted and converted to snapshot-relative paths. Index validates
current disk files. Search selects exact saved paths without requiring the note
or its parent directory to still exist; current symlink changes do not redirect
saved relative paths. An unknown saved path fails, without falling back to a
whole-Vault query. Repeat `--files` for multiple notes; duplicates are removed.

Index imports the full Vault when files are omitted, including deletion sync.
A scoped index imports only selected files, preserves unselected records, then
rebuilds the complete Tantivy index from SQLite. Search accepts `--limit 1..50`
(default 5); `--json` returns the existing SearchHit array, including original
text, relative path, title, byte/line positions, revision and score. Text output
shows sources and text; no-match JSON is `[]`. Unsupported `index --rebuild`
and `search --tag` are explicitly rejected rather than ignored.

The HTTP contract is:

| Endpoint | Request | Response |
| --- | --- | --- |
| GET /health | none | `{ "status": "ok" }` |
| GET /v1/status | none | existing ServiceStatus fields with dynamic index_ready |
| POST /v1/index | vault_path, optional files | `{ "import": ImportSummary, "rebuild": RebuildSummary }` |
| POST /v1/search | vault_path, query, optional files/limit | SearchHit array |

POST bodies use a canonical absolute `vault_path` identifying the configured
Vault and Vault-relative `files` (default `[]`); search limit defaults to 5.
For example, get the canonical path from status and send:

```json
{"vault_path":"/absolute/path/to/vault","query":"CancellationToken","files":["week03/sections.md"],"limit":5}
```

Errors are JSON `{ "code": "...", "message": "..." }`: invalid inputs are 400,
Vault mismatch or missing/stale index is 409, index busy is 503, internal failures
are 500. Codes are `invalid_request`, `vault_mismatch`, `index_missing`,
`index_stale`, `index_busy`, and `internal`. Clients preserve server failure
messages and phases; errors produce stderr/nonzero exit without success JSON.

Within one daemon, an update holds admission through writable open, import and
rebuild. Another index or a new search during the update immediately reports
busy; health and status remain available, with index_ready false. Already-started
readers retain the library's snapshot/reader protections. Search/status readiness
checks the actual current index against SQLite instead of caching a permanent
true value. A disk edit alone does not change the saved snapshot.

Index waits up to 300 seconds; search/status wait 2 seconds. Connection timeout
is 2 seconds for all operations. An index request timeout or disconnect does not
cancel already-running blocking work: the daemon keeps admission until that work
ends. The CLI reports that indexing may still be running and does not retry
implicitly. Ctrl-C gracefully drains requests and the runtime waits for active
blocking tasks; no cancellation/recovery queue is introduced.

This remains W06 integration, not final V1 incremental publication. SQLite import
commits before full Tantivy rebuild. If rebuild fails, the error says import was
already committed; an old index may be stale and unavailable until a successful
retry. There is no cross-SQLite/Tantivy/Qdrant transaction, chunk incrementality,
embedding, watcher, context/ask implementation or LLM call.

Validation uses `cargo test --workspace --locked -- --test-threads=1` plus the
existing check/fmt/diff commands. The real CLI/daemon integration tests need both
workspace binaries; for a single-package run, build `cargo build --workspace --locked` first. The test suite covers restart, scoped updates, deletion/rename,
errors, typed HTTP results, timeouts and canceled-waiter admission ownership.
