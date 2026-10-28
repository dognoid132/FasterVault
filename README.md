# FasterVault

A Rust CLI and local daemon for searching an Obsidian Vault. SQLite keeps source
snapshots, Tantivy handles keyword search, and Qdrant Cloud Inference handles
embedding and semantic search. V1 targets a single Vault and manual indexing;
hybrid ranking, context, ask, and MCP are later work. No Python service is required.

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
Watchers remain future work; current search and embedding support is described below. SQLite snapshots are available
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
or unsupported-version databases fail explicitly. The schema version is 2;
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
revision. Changed content keeps file ID and increments revision. Since W07,
chunks with identical title/body keep their IDs and receive updated positions;
new or changed chunks receive new IDs. Retired IDs stop resolving and committed
IDs are never reused for other content. Rebuilding after a future parser change is a
separate operation: content hashes alone do not version the parsing rules.

Import emits JSON counts for `added`, `updated`, `unchanged`, `deleted`, and
`total_chunks` after commit. `total_chunks` counts the whole database. List sorts
by relative file path and chunk ordinal. Get returns `chunk_id`, `file_id`,
`revision`, and the original `NoteChunk`, including unchanged byte/line ranges.
Nonpositive or missing IDs fail. Errors go to stderr with a nonzero exit status;
no successful JSON is printed on import failure.

SQLite is bundled through `rusqlite`; no database service is needed. This first
implementation prepares a batch in memory and uses one synchronous connection.
Connection pooling, streaming/pagination, and automatic watching are deferred. `.fastervault-dev/` is ignored by Git.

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
A rebuild lock rejects competing rebuilds; searches hold shared READERS.lock
while using the current generation. Publication waits for those readers, switches
CURRENT, then deletes only the generation CURRENT selected before this rebuild.
The index root is program-owned: do not put user files inside or manually replace
internal directories. No historical registry or directory scan is maintained. W08 reserves one exact
build path for the saved pending update; only that path can be reclaimed during
retry. Unrelated crash leftovers need manual inspection.

The root must be outside the Vault, including through symlinks. Without CURRENT,
only a new/empty root or one containing coordination files is accepted. Other
nonempty directories need manual cleanup. Current-directory, Manifest version,
analyzer, schema and document-count checks are shared by query and delta loading;
queries compare the current SQLite fingerprint, while updates compare delta.before.
Directory entries are synced before the replaced index is deleted. If deletion
fails after publication, the new index stays available and a warning asks for
manual cleanup; later rebuilds do not retry removing that historical leftover.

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
cp config/qdrant.example.toml config/qdrant.local.toml
# Fill in the local file with your Cloud gRPC endpoint and API key first.
cargo run -p vaultd -- --config config/example.toml --qdrant-config config/qdrant.local.toml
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
A scoped index imports only selected files and preserves unselected records.
W07 applies the resulting chunk operations to both Tantivy and Qdrant. Search accepts `--limit 1..50`
(default 5); `--json` returns the existing SearchHit array, including original
text, relative path, title, byte/line positions, revision and score. Text output
shows sources and text; no-match JSON is `[]`. Unsupported `index --rebuild`
and `search --tag` are explicitly rejected rather than ignored.

The HTTP contract is:

| Endpoint | Request | Response |
| --- | --- | --- |
| GET /health | none | `{ "status": "ok" }` |
| GET /v1/status | none | ServiceStatus with index_ready and index_state |
| POST /v1/index | vault_path, optional files | `{ "import": ImportSummary, "chunks": ChunkChangeSummary, "rebuild": RebuildSummary }` |
| POST /v1/search | vault_path, query, optional mode/files/limit | SearchHit array |

POST bodies use a canonical absolute `vault_path` identifying the configured
Vault and Vault-relative `files` (default `[]`); search limit defaults to 5.
For example, get the canonical path from status and send:

```json
{"vault_path":"/absolute/path/to/vault","query":"CancellationToken","files":["week03/sections.md"],"limit":5}
```

Errors are JSON `{ "code": "...", "message": "..." }`: invalid inputs are 400,
Vault mismatch, missing/stale index, or pending repair is 409, index busy is 503, internal failures
are 500. Codes are `invalid_request`, `vault_mismatch`, `index_missing`,
`index_stale`, `index_repair_required`, `index_busy`, and `internal`. Clients preserve server failure
messages and phases; errors produce stderr/nonzero exit without success JSON.

Within one daemon, an update holds admission through writable open, import and
rebuild. Another index or a new search during the update immediately reports
busy; health and status remain available, with index_ready false. An admitted update waits for existing searches to finish. Each search holds
shared service access across the Cloud request and SQLite source lookup; the
update then owns exclusive access for its full pipeline. Search/status readiness
checks the actual current index against SQLite instead of caching a permanent
true value. A disk edit alone does not change the saved snapshot.

Index waits up to 300 seconds; keyword search/status wait 2 seconds; semantic search waits 35 seconds (the Cloud request has a 30-second timeout). Connection timeout
is 2 seconds for all operations. An index request timeout or disconnect does not
cancel already-running blocking work: the daemon keeps admission until that work
ends. The CLI reports that indexing may still be running and does not retry
implicitly. Ctrl-C gracefully drains requests and the runtime waits for active
blocking tasks; no cancellation/recovery queue is introduced.

## W07: semantic search and chunk-level updates

The Cloud configuration is separate from `config/example.toml`. It contains only
`endpoint` (HTTPS gRPC URL, normally port 6334) and `api_key`. The real
`config/qdrant.local.toml` is ignored by Git. The daemon requires
`--qdrant-config`; missing/invalid configuration, connection errors, and incompatible
collections fail before HTTP starts when no pending update exists. Pending
startup validates local data only and leaves network work to the next index. Diagnostics do not print keys or raw SDK errors.

Enable [Cloud Inference](https://qdrant.tech/documentation/embeddings/qdrant-cloud-inference/)
on your cluster. The fixed collection is `fastervault`, with one unnamed
384-dimensional Cosine vector and model `intfloat/multilingual-e5-small`.
The daemon creates the collection and a keyword payload index for `file_path`.
Collection metadata binds it to this Vault and model; an existing unlabelled or
incompatible collection is rejected. Use a dedicated collection/cluster rather
than sharing the numeric SQLite chunk IDs with another data set.

Cloud receives chunk body text and query text through Rust `Document` requests.
A Qdrant point ID is the SQLite chunk ID; the only point payload is `file_path`,
needed for filtering. Source text, title and byte/line references always come
from the pinned SQLite snapshot, never from a Cloud payload.

```bash
cargo run -p vault-cli -- search "如何终止正在运行的任务" --mode semantic --vault fixtures/vault --json
# Without --mode, search remains keyword search.
```

HTTP uses the existing `/v1/search` with `"mode":"semantic"`; its default is
`"keyword"`. Both return the existing SearchHit array and support the same exact
saved-file scopes. Multiple files mean OR, with filtering applied before Top-K.
Unknown paths fail; deleted originals can still be searched until a full index
removes them from the saved snapshot.

`SqliteStore::import_delta` matches exact `(title, body)` pairs within each file.
Repeated identical chunks match in occurrence order. Unchanged chunks retain IDs
even after movement or line shifts; only SQLite positions/revision change. A body
or title change retires the old ID and allocates a new one. A file rename is still
delete plus insert. The `chunks` response counts added/updated/deleted/unchanged
chunks for the selected scope (including missing-file deletions on a full import).
For statistics, unmatched old/new chunks under the same title pair as `updated`;
a changed title counts as deletion plus addition. The actual index operations
are always explicit new IDs and retired IDs. `import.total_chunks` remains the
whole database count. Text output adds `chunks_added`, `chunks_updated`,
`chunks_unchanged`, and `chunks_deleted` alongside existing file counts.

An index request runs SQLite commit → Qdrant delete/upsert → Tantivy publication.
Qdrant batches at most 64 points per request, waits for completed updates, and
only embeds newly allocated IDs. Start with fresh local storage and an empty
Cloud collection. Existing SQLite chunks cannot be automatically uploaded into
a new or empty collection: startup or index rejects this state before importing
new file content and asks for a fresh initialization. An empty local snapshot
and empty collection remain valid. A no-change import sends no embedding/upsert
request.
Tantivy copies the current generation using independent files, deletes retired
IDs and adds new IDs. The copy is validated, `CURRENT` is replaced atomically,
and only the replaced generation is deleted under the existing reader lock.
No changes means no new generation. Retained documents use their stable IDs;
a file-wide revision change no longer invalidates an unchanged document.

The current Tantivy format is **version 3**: indexed chunk IDs support deletion,
and stored content hashes let validation check each document against SQLite.
SQLite schema is **version 2**, including the single pending update. Old formats
are rejected without migration or data deletion. Start development with a new
data directory and an empty dedicated Cloud collection. Independent examples
remain available for development databases; service-managed databases reject
example imports and full rebuilds, including while the daemon is offline.

W07 originally had no recovery after a partial cross-store update. W08 now
persists and replays unfinished work as described below. There is still no
cross-store rollback or guarantee that the old snapshot stays searchable.
Readiness is not a continuous Cloud health probe or a retrieval-quality score.
Do not reset SQLite alone while reusing a populated Cloud collection.

Validation:

```bash
cargo build --workspace --locked
cargo test --workspace --locked -- --test-threads=1
cargo check --workspace --all-targets --locked
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
git diff --check
```

CI uses the replaceable `VectorStore` interface. The real CLI is tested over HTTP
against the production router/service with a fake Cloud adapter. Production-binary
tests cover missing configuration, redacted diagnostics and unreachable Cloud;
Cloud model quality and real account connectivity require separate live validation.
No real credentials are loaded by tests. Local HTTP tests require loopback sockets.

Live Cloud validation (2026-10-26) also passed 13 functional checks using four
temporary chunks: real embedding, Chinese/English search, scopes, incremental
updates/deletes, and restart. One Chinese-to-English query ranked the expected
note third; this is a retrieval-quality gap, not a passing Top-1 example. The
owned test collection was removed after validation; no real notes were used.


## W08: retry unfinished updates with the same index command

SQLite saves the new snapshot and one pending record in the same transaction.
The record contains the Vault, format, original file scope and statistics,
before/after fingerprints, exact upload text/IDs, and deleted IDs. A later disk
edit cannot change this saved work. No network request holds a SQLite write
transaction open.

`vault index` admits one updater, waits for existing searches, and owns exclusive
access through these steps:

1. Replay any saved update first, verify it, and clear its pending record.
2. Read the current request's files and commit their snapshot plus pending work.
3. Replay fixed-ID Qdrant deletes/upserts; require Completed for every batch.
4. Retrieve expected point IDs/file_path payloads and confirm deleted IDs are absent.
5. Apply the same delta to Tantivy, or validate that CURRENT already matches after.
6. Verify the target documents, then clear pending in a short SQLite transaction.

An unchanged request validates the existing state without saving an empty task,
embedding unchanged chunks, or creating another generation. Changes to positions,
file metadata or empty notes still update the fingerprint. Qdrant verification
reads IDs and payloads for all expected chunks; it does not re-embed them. Retry
can repeat Inference for an already uploaded batch and may incur extra usage.

`vault status` preserves index_ready and adds index_state:

| index_state | Meaning | New search |
| --- | --- | --- |
| unindexed | No usable local index yet | Explicit missing/stale error |
| updating | An index request is admitted, including while waiting for readers | Busy (503) |
| needs_repair | SQLite contains an unfinished update | index_repair_required (409) |
| ready | No pending work and the local target validates | Allowed |

A pending daemon restart does not contact Cloud or resume work automatically.
Health/status remain available; run `vault index` to repair. Invalid credentials
configuration, a foreign Vault, corrupt records or incompatible local formats
still fail explicitly. A second daemon for the same data_dir is rejected by a
process-held DAEMON.lock; the file is never removed to release ownership.

If A changes to B, indexing fails, and the note then changes to C, the next index
first uploads the saved B, then processes C if the current file scope includes it.
A different --files scope never replaces the earlier pending scope. Recovery is
logged separately on the server; IndexResponse remains unchanged and reports only
the current request's statistics. If current-file validation fails after recovery,
the request fails even though the earlier update may now be complete.

This covers ordinary update errors and process interruption, not external database
or collection deletion, arbitrary data corruption, or power-loss durability.
Missing existing collections and missing retained points fail instead of silently
backfilling the entire Vault. Do not delete local or Cloud data to retry an update.
Old W07 failures with a lost delta cannot be reconstructed. Use fresh storage for
those cases; the daemon never clears data for you. A failure removing the previous
Tantivy directory after successful publication logs a warning and leaves the valid
new index available. Unknown leftover directories are not scanned or deleted.

Tests use replaceable or disk-backed vector stores, including six subprocess
interruption boundaries and real CLI/HTTP recovery. No test loads local Cloud
credentials. The W07 live Cloud record above is historical; W08 recovery has not
been revalidated against a real Cloud account in this change.
