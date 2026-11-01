# W10 Context implementation — 2026-10-30

Base: `5ffa283` (`change the chunking logic and vector search logic`). The initial
worktree was clean; a local baseline snapshot was saved before edits.

## Confirmed scope

The user chose to implement Context assembly, HTTP, CLI and functional tests now.
Manual gold-evidence review, retrieval tuning and quality acceptance remain
pending. W10 is not marked complete as a personal study week, and Gate C is not
declared passed. No new live Cloud performance measurements were taken.

Source consistency is guaranteed by the existing search data flow: exactly one
search returns fully owned text/metadata from one validated SQLite snapshot under
the existing read guard. Assembly then uses only that immutable data. It does
not reread notes, open another snapshot, or require a new version/cache manager.

## Implementation

- `vault-core`: ContextRequest and ContextResponse; JSON has only `context` text.
  Context defaults to hybrid; search defaults remain unchanged. Omitted limit
  uses daemon ranking.default_limit; omitted max_chars uses 8000.
- `context.rs`: one pure assembler for ranked SearchHit values. Select up to K
  pieces, deduplicate chunk IDs, merge consistent overlapping intervals from the
  same file/revision, and enforce the full formatted string's character cap.
- `service.context`: validate limits, call existing search once with
  M=min(50,max(20,4×K)), and assemble its owned hits. M is distinct from each
  retrieval channel's candidate count. Existing retrieval/errors are reused.
- `http.rs`: POST /v1/context, reusing typed JSON errors and the business method.
- CLI: context mode/server/limit/max-chars/json, async handler and client. Saved
  file paths use search's existing resolution even after the note is deleted.
  Keyword timeout is 2 seconds; vector modes use the existing 35-second policy.

Assembly stops when K pieces have been accepted. Within that scan, a later
candidate can bridge multiple accepted intervals. It keeps the first member's
priority, and its start/end lines come from the actual left/right source members.
Rejected merges do not modify accepted content. Adjacent intervals are not
merged; no missing bytes are fabricated across gaps. Source positions and
overlap bytes are checked locally before a merge; source conflicts fail closed.

Formatting is `[n] file_path:start_line-end_line\n\noriginal text`, separated by
two newlines. Labels, all original newlines and separators count toward the
positive max_chars bound. Append candidates update the running count; merges
recount their proposed output because labels can be removed or renumbered.
The bound is Unicode chars(), not bytes or a model-specific token guarantee.
No whole chunk is shortened to fit. Empty successful output is an empty string.

No dependency, index format, vector model, chunking rule or retrieval default was
changed. Only one production module was added: context.rs. There are no new
sources arrays, score/statistics responses, strategy traits, LLM calls or caches.

## Verification

- `cargo test --workspace --all-targets --locked --offline`: **195 passed,
  0 failed, 1 existing W05 timing test ignored**. W09 baseline was 180 passed.
- Workspace binaries/examples build, all-target check, strict Clippy, formatting
  and diff checks passed.
- Ten pure assembly tests also passed with FASTERVAULT_TOKENIZER pointing to a
  missing file, confirming assembly itself has no tokenizer dependency.
- Pure cases cover UTF-8, CRLF, exact budgets, complete code text, duplicates,
  containment, bridging, source conflicts, gaps, cross-file identical text,
  rollback of over-budget merges, label renumbering and later-candidate selection.
- Real router/service tests verify configured K, default hybrid, M/candidate-count
  separation, one retrieval's two vector calls, scope, disk edits/deletion, empty
  output and invalid requests. Pending, busy, missing/stale indexes and required
  channel failures remain errors rather than empty successful Context.
- Real CLI → HTTP → SQLite/Tantivy tests verify all three modes, deleted note and
  parent directory, text/JSON parity, bounds, unavailable daemon and pending
  recovery behavior. Client tests verify request defaults/overrides and timeouts.

These tests use fake vectors or loopback-only dummy endpoints; no Cloud credentials
were read and no private questions were sent for this implementation. They do not
claim a new live Cloud benchmark or independent retrieval-quality acceptance.

## Remaining work

Human evidence review, independent evaluation, recall/Context evidence-coverage
comparisons, and 200-run live Context timing per mode remain unperformed. They
were separated from this functional delivery at the user's direction. An actual
LLM integration still needs its own complete prompt/model token budget.
