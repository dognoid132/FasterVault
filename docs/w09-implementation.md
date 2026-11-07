# W09 implementation and validation

Base: `0408624` (`fix consistency issues with indexing between three databases`).
The W08 workspace regression passed before W09 changes. Existing source notes and
old indexes/collections were preserved. This record covers implementation and AI
verification, not completion of the user's study hours, algorithm exercise or
manual evidence review.

## Implemented behavior

- `markdown.rs`: reusable, checksum-pinned E5 tokenizer; root H1–H6 ancestry;
  bounded, contiguous source slices with exact UTF-8 byte/line references.
- `storage.rs`: SQLite schema 3 and index profile; heading paths participate in
  stable identity. Position-only changes retain IDs; parent-heading changes do not.
  Pending format 2 includes the profile and retains W08 manual replay behavior.
- `qdrant.rs`: one point per SQLite chunk, named `title`/`body` vectors, 384-dimensional
  Cosine; only file path and embedding-input hash in payload. Verify both vector
  shapes, IDs, paths and hashes. The service passes SQLite's expected profile to
  the adapter; mismatched constructor settings fail before network work. Old
  formats fail without deletion/migration.
- `search.rs`: filename/ancestor title context and title boost in plain/native
  queries; reusable validated query session, natural-language OR candidates.
- `retrieval.rs`: typed channels, explicit query settings and pure weighted RRF.
  Optional candidate-count experiments do not change index compatibility.
- `service.rs`: concurrent channels under one W08 read guard/snapshot, validate
  candidate IDs/scopes, hydrate final results once; no silent channel fallback.
- Shared `hybrid` mode and CLI timeout support; keyword remains the default.
- Developer examples initialize assets and run private, controlled experiments.
  No chunker trait, plugin system, vector subchunks, Context or LLM was added.

Production defaults remain the approved initial profile: target/max/overlap/title
budgets `256/384/32/96`, hard model input 512; title/body/keyword weights `2/1/1`,
RRF constant 60 and keyword title boost 2. Human gold review is pending, so the
experimental overlap-0 result has not silently changed production defaults.

## Regression evidence

`cargo test --workspace --all-targets --locked --offline`: **175 passed, 0 failed,
1 existing W05 timing test ignored**. This includes evidence-scoring tests in the
evaluation example. Strict Clippy, full target compilation, formatting and diff
checks pass. The tokenizer initializer downloaded, checked and cached the pinned
asset; tests also pass without a temporary tokenizer environment variable.

Tests cover bounded Chinese/English text, long code/list/line inputs, CRLF, UTF-8,
source coverage/positions, ancestry, title trimming, stable IDs, configuration
mismatch, named vectors, boosts, RRF, de-duplication, pre-Top-K filtering, channel
failure, oversized queries, HTTP/CLI and all existing W08 recovery boundaries.
A separate live check exercised real CLI → HTTP → SQLite/Tantivy/Qdrant for all
three modes, returning valid source ranges. Routine tests use vector substitutes;
live checks use dedicated Cloud collections and do not assert real power-loss or
hardware-corruption recovery.

A final concurrency regression exposed an existing admission race: `updating()`
used `Mutex::try_lock`, so state observation could transiently reject the only
real index caller. A focused four-observer/one-index test failed twice with
`Err(Busy)`. A one-permit semaphore now keeps admission owned by actual index work;
state observation reads `available_permits()` without acquiring anything. The
focused repro, the original cancellation/reader coordination test and full suite
pass after the fix. No extra status boolean or background retry was introduced.

## Private evaluation scope and method

Only the authorized 9-note fixed copy was indexed, using dedicated collections.
Original notes were not modified. Corpus SHA256:
`620ac818a117f92f16ea6d175711821c9aa93c3396db291254b1ecbd3fa1cae1`.
Default index-profile SHA256:
`75066a701ef9601624c280104bb3eeca8b0cd165e8d90cf878f905f442345a0c`.
Model: `intfloat/multilingual-e5-small`; tokenizer revision/checksum are pinned in
`markdown.rs`. Cloud model weights are provider-managed, not locally pinned.

There are 24 AI-drafted questions: dev 16 (14 answerable), holdout 8 (6 answerable).
Evidence remains **unreviewed**. Exact-term queries were corrected from long
questions to plain terms before this comparison; the initial draft runs are kept
separately. Recall@5 averages each answerable question's unique-evidence coverage;
Top-5 original byte-range unions receive credit. MRR uses the single-evidence
questions (11 dev, 5 holdout). No-answer questions are excluded from Recall.

The holdout was run after parameter comparisons, with no subsequent tuning. It is
not a blind independent final test: questions and baseline results were visible to
development tools. It does not replace the planned 50–100-note/60-question study.

## Dev comparisons

| Experiment | Chunks | Recall@5 | Single-evidence MRR |
| --- | ---: | ---: | ---: |
| Old keyword | 338 | 14.3% | 0.0485 |
| Old body-only semantic | 338 | 35.7% | 0.1091 |
| Bounded body, max 384 / overlap 32 | 411 | 25.0% | 0.0758 |
| Bounded body, max 256 / overlap 32 | 531 | 21.4% | 0.0636 |
| Max 384 / overlap 0, body only | 405 | 25.0% | 0.0758 |
| Same split, title weight 1 | 405 | 46.4% | 0.1955 |
| Same split, title weight 2 | 405 | 50.0% | 0.1955 |
| Same split, add keyword hybrid | 405 | 46.4% | 0.2197 |
| Approved defaults, keyword | 411 | 21.4% | 0.0909 |
| Approved defaults, semantic | 411 | 50.0% | 0.2000 |
| Approved defaults, hybrid | 411 | 46.4% | 0.2197 |

The finite sequence selected 384 over 256, then overlap 0 on the body-only tie
because it used fewer chunks, then title weight 2. That is an **experimental
candidate**, not an approved replacement default. Adding keyword candidates did
not improve dev evidence Recall over dual-vector semantic search.

The old chunks reached 2,109 tokens and 17 exceeded 512. All 411 default chunks
fit the configured limit (observed maximum 382 including prefix/special tokens).
Bounded splitting addresses actual overlong input; it alone did not improve
this draft's retrieval score.

## Holdout diagnostic; quality gate is open

| Mode | Old Recall@5 | New Recall@5 | New MRR |
| --- | ---: | ---: | ---: |
| Keyword | 33.3% | 33.3% | 0.40 |
| Semantic | 75.0% | 41.7% | 0.40 |
| Hybrid | unavailable | 58.3% | 0.45 |

This is a material small-sample regression, not a quality acceptance. Neither
new mode reaches the 80% goal. Do not use these holdout failures to keep tuning.
Review the questions/evidence first, then decide the next retrieval task before
claiming readiness to move on to Context/Ask.

Observed dev failures include `paraphrase-01` (all Top-5 candidates came from an
unrelated source), `cross-03` (related material but not the annotated evidence),
and `multi-03` (hybrid displaced one necessary evidence interval that semantic
had retrieved). Exact-term annotations may also be overly specific when several
other passages would be useful; human review must decide that, not score chasing.
No-answer vector/hybrid queries returned five candidates each; keyword returned
none. Retrieval candidates are not LLM answers and do not demonstrate refusal.

## Performance

| Mode | P50 ms | P95 ms | Runs | Failures / rate limits |
| --- | ---: | ---: | ---: | --- |
| keyword | 24.05 | 24.73 | 200 | 0 / 0 |
| semantic | 258.03 | 1223.75 | 200 | 0 / 0 |
| hybrid | 920.19 | 2217.61 | 200 | 0 / 0 |

These are single-client, concurrency-1 service calls, Top-5, fixed query `Rust`,
one warmup then 200 repetitions per mode, same local Darwin/arm64 machine and
corpus, Rust `1.98.0`. The final measurement runs after other evaluation/test jobs
finish. Cloud figures include network/inference and are separated from keyword
search. Failure/status/rate-limit records are retained; this small corpus is not
a large-vault or concurrent-load performance certification.

## Artifacts and remaining review

Public source, README and this sanitized record can be versioned. Private note
copies, local paths, credentials, queries and raw hit reports are not committed.
The planning workspace keeps an ignored question-review file and private raw
reports. The four dedicated evaluation collections and temporary local snapshots
are retained for review, never confused with or substituted for old user indexes.

Implementation acceptance: complete. Retrieval-quality acceptance and final
parameter approval: pending human evidence review and an explicit follow-up
choice. Personal learning/algorithm/review tasks are not marked complete by AI.

## Cleanup verification — 2026-10-29

Compared with the saved, uncommitted W09 workspace before cleanup, runtime Rust
code decreased by 18 lines; regression tests increased by 54 lines. This is not
the diff against the W08 commit.

- Candidate validation and result hydration share one resolver. It searches the
  existing chunk-ID-sorted SQLite snapshot instead of rebuilding ID maps.
  The requested file scope is resolved once per query. Each retrieval channel
  remains validated before fusion and Top-K truncation.
- Qdrant prepares the bounded title once for upload and hashing. A regression
  assertion confirms the embedding fingerprint is identical to the old result.
- Query-length checks remain at their existing entry points; removing them would
  require an extra query type and interface changes that outweigh the saving.

Offline workspace tests: 176 passed, 1 ignored. The fingerprint unit test also
passed after the final edits. Workspace check, Clippy with warnings denied,
formatting and diff checks passed. No live Cloud calls were made for this cleanup;
retrieval defaults, ranking and index formats are unchanged. The retrieval-quality
acceptance described above remains pending.

## Daemon configuration extension — 2026-10-29

The normal daemon now reads optional `chunking` and `ranking` tables using the
existing configuration types, plus a collection name defaulting to
`fastervault_v3`. Individual missing fields retain defaults; unknown fields or
invalid settings fail startup. Endpoint/API key stay in their separate file.

`ranking.default_limit` is 5 unless configured otherwise. CLI/HTTP explicit limits
override it; omitted limits reach the daemon as `None`. Numeric JSON requests
remain compatible; Rust callers use `Option<usize>`. Candidate-count overrides
keep their existing 1–200 bounds and are raised to at least the final limit.
Settings are read at startup. Ranking changes reuse indexes; chunking changes
still require a new data directory and empty dedicated collection, then `index`.

Relative to the saved workspace immediately before this extension, runtime Rust
code grew by 24 lines and tests by 196 lines. No new module, dependency or index
format was introduced. Four new tests cover partial/invalid configuration,
production startup propagation, and all three HTTP modes with configured versus
explicit limits, candidate counts, restart reuse and incompatible chunking.
Existing CLI tests cover omitted and explicit limits.

Validation: `cargo test --workspace --all-targets --locked --offline` passed
180 tests with 0 failures and 1 existing timing test ignored. Workspace binary/
example build, strict all-target Clippy, formatting and diff checks passed.
Cloud was replaced in retrieval tests; startup connection-failure tests used
only loopback and dummy credentials. Existing data, embedding fingerprints,
default retrieval behavior and the pending quality-acceptance decision remain
unchanged.

## Query-only tuning — 2026-10-29

The example daemon config now explicitly uses `candidate_count = 40` and
`keyword_weight = 2.0`. These are provisional overrides, not replacements for
the built-in defaults. Other settings, Top-5, chunking, model, corpus and evidence
annotations stay fixed. Restart with these query settings; no reindex is needed.

The feedback loop reproduced the recorded dev baseline, then cached live
title/body Top-200 candidates for the 16 original development queries. A temporary
read-only adapter exercised the actual VaultService/Tantivy/RRF with those cached
vectors. Only development questions were used to select parameters; no holdout
queries, new note uploads or collection writes were performed. The snapshot had
411 points and zero indexed HNSW vectors; HNSW tuning was not pursued.

| Comparison | Semantic Recall@5 | Hybrid Recall@5 | Verification |
| --- | ---: | ---: | --- |
| Original settings | 50.0% | 46.4% | Live and replay |
| Only candidate count 20 → 40 | 57.1% | 53.6% | Cached-vector replay |
| Then keyword weight 1 → 2 | 57.1% | 60.7% | Live and replay |
| Rejected: RRF 2, title weight 0.5, candidates 40 | 25.0% | 60.7% | Cached-vector replay |

Reducing RRF or title weight alone did not improve semantic retrieval. The
hybrid-specific alternative above damaged semantic retrieval, so it was rejected.
The selected two-setting change improved both modes: semantic MRR 0.2000 →
0.2182; hybrid MRR 0.2197 → 0.2803. No development question lost previously found
annotated evidence. `cross-03` improved in both modes, and `paraphrase-01` also
improved in hybrid. No evidence labels or expected line ranges were edited.

Final verification used live Qdrant queries through the actual search flow,
with the diagnostic adapter preventing index writes. Each profile ran all 16
original queries once per mode, concurrency 1. These are service-call timings,
including Cloud latency, not CLI/HTTP or large-vault load benchmarks:

| Mode | Original P50 / P95 ms | Tuned P50 / P95 ms |
| --- | ---: | ---: |
| Semantic | 306.48 / 901.40 | 303.36 / 912.33 |
| Hybrid | 304.47 / 884.04 | 301.85 / 733.10 |

Medians were similar; each P95 is dominated by the first call in a small
single-pass sample. This does not establish a latency improvement. The normal
query still makes two vector requests, while the candidate payload is larger.

No application Rust code, dependency, format, model or indexed source changed.
Seven configuration tests and two ranking tests passed; formatting and diff
checks passed. The private `tuning-20261029/verify.py` reproduces the comparison
offline, asserts gains/no evidence-recall regressions, and checks that the shipped
example matches the measured profile and the corpus/index profile are unchanged.
Raw reports and diagnostic code remain ignored in the planning workspace.

The 14 answerable questions are still unreviewed. Recall remains below the 80%
goal, several failures remain, and no-answer vector queries still return
candidates. This is a measured development-set improvement, not retrieval-quality
acceptance or proof of generalization. Review gold evidence and use a broader
independent question set before promoting these overrides to built-in defaults.

## 2026-11-07 review fixes

Keyword Top-K now compares `(score, reverse chunk_id)` during collection, before truncation. Incremental segment layout therefore cannot discard a smaller stable ID at a score tie. Existing stored IDs are used without changing schema/profile or requiring fresh storage; this reads a stored ID for every matching keyword document, so large-query performance remains to be measured. Failed ID reads or invalid scores fail the request rather than returning partial results. Regression covers incremental ties, limits, scope and full rebuild, plus an invalid stored ID.

First-import detection now queries metadata.imported instead of loading and hashing a complete snapshot. Independent imports check pending once before preparation and still recheck within the write transaction. A private forwarding function was removed; CLI Context/Ask share request-field conversion. Token-budget checks at independently callable entry points and all-channel validation before RRF truncation remain intentionally protected.

Validation: 222 passed, 0 failed, 1 existing timing test ignored across workspace/all targets; strict Clippy, formatting and diff whitespace checks pass. No real provider requests were made. Production Rust increased by 20 lines for the correctness fix and explicit failure handling; regression tests added 56 lines.
