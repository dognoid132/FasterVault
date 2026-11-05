# W12 MCP implementation — 2026-11-05

Baseline: clean commit `675c4f5`. Per the user's confirmation, this delivery
implements MCP and local validation; real Qdrant/DeepSeek acceptance is left to
the user. No live Vault credentials or private notes were read for this work.

## Implementation

`vault-mcp` is a separate workspace crate with `main.rs` and `server.rs`. The
official `rmcp` SDK is pinned to **3.8.0**, with only server/macros/stdio features
in production. Client/child-process features, Axum and vaultd are test dependencies.
MCP does not depend on the CLI or access databases, notes, vector services or model
credentials. Only the fixed Vault root is canonicalized at startup.

| Tool | Daemon request | Result text |
| --- | --- | --- |
| vault_status | GET /v1/status | Existing status JSON, after Vault identity check |
| vault_search | POST /v1/search | Existing SearchHit array JSON |
| vault_context | POST /v1/context | Existing context string |
| vault_ask | POST /v1/ask | Existing answer string, including citations |

Start with `--vault ABSOLUTE_DIRECTORY --server LOOPBACK_IP:PORT`. Vault and server
cannot be changed by tool arguments. Missing/offline daemon does not prevent
handshake or discovery. Query/file/mode/limit/max_chars defaults and optional
limits follow the daemon; unknown fields are rejected by serde-generated schemas.
Local scalar validation precedes HTTP, while file scope checks stay in vaultd.

Read-only annotations describe behavior; descriptions explicitly distinguish
Context from Ask's extra model request and possible charges. No index/write tools,
resources, prompts, daemon management, caches or retries were added. Existing
core/CLI/daemon source files are byte-identical to baseline.

The HTTP client ignores proxies, rejects redirects and uses total waits of 2s for
status/keyword, 35s for semantic/hybrid retrieval, 105s for Ask. Network/decode/HTTP
and typed daemon errors become `isError=true`; empty Context remains successful.
SDK handles protocol errors. Logging is stderr-only; EOF is a normal exit both
before and after handshake. Cancelling a request does not promise cancellation
of remote work or charges.

## Verification

- Full workspace/all-target regression: **220 passed, 0 failed, 1 existing W05
  timing test ignored**; five new tests above the 215-test baseline.
- All binaries/examples built; full-workspace strict Clippy, format and diff checks
  passed. Dependencies are captured in Cargo.lock.
- SDK client starts the actual binary, negotiates, discovers exactly four tools,
  calls each route, and checks defaults/overrides, schema/argument rejection,
  Vault mismatch, provider/pending errors, malformed responses and offline daemon.
- Private timeout injection verifies all tools time out without 105-second sleeps
  and Ask is not retried. Process tests verify invalid startup and EOF behavior.
- **Real Codex CLI 0.148.0 called all four tools once successfully**, using public
  `fixtures/ask/vault`, production HTTP/service/SQLite/Tantivy, fake vectors and a
  deterministic `LOCAL TEST MODEL`. Ask returned `cancellation.md:3-6`. This is
  real Codex/MCP integration, not real DeepSeek or retrieval-quality validation.

## Local Codex registration detail

An independent Git test project was created at
`.fastervault-dev/w12-codex`, with a project `.codex/config.toml` binding the public
fixture daemon on 127.0.0.1:7882 and tool timeout 120s. No global settings changed.

On this installed CLI, the project server was absent from `codex mcp list` and the
first test session had no FasterVault tools. The cause of automatic config loading
was not established. The successful test used equivalent **per-invocation `-c`
settings**, preserving scope and global settings. `launch-codex.sh` in that local
test project supplies the same overrides for manual use. The generic tracked
`config/codex-mcp.example.toml` is a reviewed template, not a claim that every
installed client will automatically load it.

Evidence retained locally in the ignored test project:
`events.jsonl` (initial unavailable tools), `events-overrides.jsonl` (successful
calls), `verified-tool-results.json` (four results), and separate stderr logs.
Full regression output: `/private/tmp/fastervault-w12-tests.log`.

## Reproduce local-only integration

From the repository root, build `cargo build --workspace --bins --examples --locked`.
In one terminal run `./target/debug/examples/fixture_daemon`; it always reads the
two public fixture notes, stores local test data under `.fastervault-dev`, and
uses no real Cloud service. Keep it running. In another run
`./.fastervault-dev/w12-codex/launch-codex.sh`, then explicitly request the four tools.
Its Ask output is visibly labelled `LOCAL TEST MODEL`.

For actual use, start your configured vaultd separately and replace both the
adapter's Vault path and server address with that daemon's values. `vault_context`
returns evidence to Codex; `vault_ask` additionally calls the daemon's configured
DeepSeek model. Do not use the fixture launcher as a private-Vault configuration.

## Pending

Real Qdrant/DeepSeek HTTPS, account acceptance, single/multiple/no/insufficient
evidence answer checks, and human support-quality evaluation are user-run tasks.
No real provider requests or collection writes occurred. W09/W10 quality and
200-run Context timing remain pending. HTTP-versus-MCP latency was not separately
benchmarked; local test timings are functional checks, not a performance baseline.
Project-config automatic loading on this CLI remains unverified. No V1/Gate claim.

Primary references checked for implementation:
[Rust SDK](https://github.com/modelcontextprotocol/rust-sdk),
[stdio](https://modelcontextprotocol.io/specification/2025-11-25/basic/transports),
[tools/errors](https://modelcontextprotocol.io/specification/2025-11-25/server/tools),
[Codex MCP configuration](https://learn.chatgpt.com/docs/extend/mcp?surface=cli).
