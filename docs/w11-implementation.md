# W11 implementation — 2026-11-01–02

Baseline: `1950715`, clean source workspace. The pre-change full regression passed
195 tests, with one existing W05 performance test ignored.

## Delivered

- A single `LanguageModel::generate(system, user)` interface, a DeepSeek adapter
  and a test-only fake. No provider registry or new indexing abstractions.
- Optional `[llm]` config with `provider`, `base_url`, `model`, `api_key`,
  `timeout_secs`, `max_output_tokens`. Per user confirmation, the key is read
  directly from local TOML, not an environment variable. A mode-0600 local
  template at `config/vaultd.local.toml` has an empty key; `config/*.local.toml`
  is ignored. The tracked example contains only commented, keyless settings.
- Startup rejects explicit invalid LLM config. With no LLM section, search and
  Context work as before; Ask reports `llm_not_configured`.
- One Context preparation and at most one generation per Ask. Owned source text
  and source labels survive an index update during generation, without keeping
  the index read lock throughout the model request.
- Source labels are produced alongside the final merged pieces. The public
  Context response stays unchanged. Ask checks numeric citations and appends
  only referenced real sources, in original source-number order.
- Empty Context returns `当前可用笔记证据不足，无法回答。` without generation. The
  model can return the exact same refusal after reading nonempty evidence.
  Missing/unknown citations, empty answers and provider errors are failures.
- `POST /v1/ask` and the real `vault ask` command, including mode, files, limit,
  max-chars, server and JSON output. The request reuses Context's fields; the
  response is only `{"answer":"..."}`.
- Per user confirmation, CLI total timeout is fixed at 105 seconds, with no new
  timeout flag. Raising the configured model timeout can outlast CLI waiting.
- Explicit reqwest TLS support, HTTPS-only production requests, no redirects,
  no application retries, disabled thinking, nonstreaming content-only output.
  HTTP/protocol errors use fixed messages, never raw provider bodies or keys.

## Limits and errors

Query: 1–2000 characters, excluding all-whitespace input. Complete system+user
text: at most 12000 characters. Context defaults to 8000 characters and K remains
1–50. These limits do not replace E5's 512-token semantic query validation or
claim exact LLM token counting. Default model timeout/output limit in the example
are 60 seconds / 1024 tokens. Valid configuration ranges are 1–86400 seconds and
1–393216 output tokens for the current provider protocol.

LLM errors have distinct shared codes. Unconfigured/unavailable: HTTP 503;
rate limiting: 429; model timeout: 504; authentication, balance, rejected input,
invalid response, truncated output and invalid answer: 502. Existing retrieval
and scope errors retain their categories. CLI failures use stderr and nonzero
exit status without successful answer JSON. Timeouts do not guarantee remote
cancellation or prevent billing.

All `[ASCII digits]` markers in an answer are reserved for citations, including
inside code. The prompt asks the model to avoid that notation for subscripts or
list numbering. Numeric citation validation proves a source exists; it does
not prove that the text supports each claim or prevent every prompt injection.

## Verification performed

- `cargo test --workspace --all-targets --locked --offline`: **215 passed,
  0 failed, 1 existing performance test ignored**, 20 new tests over baseline.
- Full workspace binary/example build, all-target check, strict Clippy, formatting
  and diff checks passed; reconfirmed on 2026-11-02.
- Adapter HTTP mocks cover exact URL/headers/messages/options, status errors,
  malformed/empty/nonfinal/truncated output, timeout, disconnect, redirects and
  no retry; no provider error body reaches error text.
- Real CLI → production HTTP/router/service → SQLite/Tantivy → injected model
  tests cover all retrieval modes, snapshot file scope after deletion, defaults,
  overrides, text/JSON parity, invalid parameters, pending updates and failures.
- Service tests cover one retrieval pair/one generation, zero generation on
  empty/invalid/failed input, exact Unicode prompt boundaries, citation order,
  and concurrent health/status/index while a model call is paused.
- Malformed TOML and debug output redact keys, including startup subprocess logs.
  Existing chunking, ranking, storage and indexing source files are unchanged.

Rust line changes include comments and blank lines, exclude docs/config/lockfile,
and separate inline `#[cfg(test)]` modules from runtime code:

| Category | Added | Removed | Net |
| --- | ---: | ---: | ---: |
| Runtime Rust | 496 | 27 | 469 |
| Test Rust | 971 | 5 | 966 |

The sole new runtime module `llm.rs` contains 259 lines before its test module.

## Explicitly pending

No real DeepSeek request, API-key/account check, production TLS connection or
answer-quality evaluation was performed. The user chose development first.
`fixtures/ask/` contains two synthetic notes and four questions for later live
single-source/multiple-source/empty/insufficient-evidence checks; these fixtures
have not been uploaded or indexed by this change. No private questions or notes
were sent to DeepSeek, and no real Cloud collection was modified.

W09/W10 human evidence review, independent quality acceptance and the 200-run
Context performance baseline remain pending. No Gate C/D or V1 acceptance claim.

Protocol/model facts were rechecked on 2026-11-01 against the official
[Chat Completions API](https://api-docs.deepseek.com/api/create-chat-completion/),
[model details](https://api-docs.deepseek.com/quick_start/pricing/),
[thinking switch](https://api-docs.deepseek.com/guides/thinking_mode/) and
[error codes](https://api-docs.deepseek.com/quick_start/error_codes/).
