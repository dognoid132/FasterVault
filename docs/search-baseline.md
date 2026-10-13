# W05 search baseline

Date: 2026-10-12. Platform: macOS arm64, Apple M5. Rust: 1.98.0.

Measured in the isolated implementation workspace using the unoptimized test
profile. This is a small development baseline, not the final retrieval evaluation.

- Dataset: 50 generated mixed Chinese/English notes with one chunk each, plus
  one empty note. Templates and checks are in `tests/search.rs::search_baseline`.
- Queries: English, Chinese, mixed terms, a uniquely identifiable note, and a
  legitimate no-match query. Top-K is 5.
- Warmup: 20 queries; measured: 200 queries; failures: 0.
- P50: 1.424 ms; P95: 1.539 ms; maximum: 1.828 ms.
- Timed work includes SQLite snapshot reading/fingerprinting, index opening,
  query parsing, BM25 collection, and source lookup. Process startup, import,
  rebuild, and HTTP are excluded.

All seeded positive queries returned matches, the unique17 query returned
note-17.md, and the no-match query returned an empty array. This does not establish
Recall@5 on the final 60-question dataset or predict performance on a real Vault.

Reproduce from the repository root:

```bash
cargo test -p vaultd --test search --locked search_baseline -- --ignored --nocapture
```

The test creates and removes its own temporary Vault, SQLite database, and index.
It is ignored in the ordinary suite so a normal test run is not a benchmark run.
