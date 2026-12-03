# FasterVault

**English** · [简体中文](README.zh-CN.md)

A Rust CLI and local daemon for searching and asking questions about an Obsidian
vault. SQLite stores indexed source snapshots; Tantivy provides keyword search and Qdrant
Cloud provides embeddings and vector search. DeepSeek is optional for answers.

## Features

- Markdown chunks with original file paths and line references.
- Manual incremental indexing, with explicit recovery after interrupted updates.
- Chinese/English keyword search, semantic search and hybrid retrieval.
- Source Context with deduplication and a character limit.
- Answers with citations, using direct RAG or an opt-in bounded Plan-Execute flow.
- Four local MCP tools: status, search, context and ask.

One daemon serves one vault. Index updates are manual; no file watcher or note
editing is provided. Plan-Execute is experimental: its orchestration has local
regression coverage, but real-provider behavior and benefit over direct RAG remain
unverified. This is not a quality-certified release. Keyword search uses local
data; indexing and vector retrieval send text to Qdrant Cloud, and Ask sends the
question and selected evidence to DeepSeek.
Using MCP Context also exposes the selected evidence to the calling client.

## Setup (macOS)

Install [Rust/Cargo](https://rustup.rs) and Xcode Command Line Tools first
(`xcode-select --install`). Setup also needs Bash, curl and shasum/sha256sum.
macOS ARM64 builds are covered by CI; other systems are not supported by setup.
No prebuilt downloads are published.

```bash
git clone --branch dev https://github.com/dognoid132/FasterVault.git
cd FasterVault
./setup.sh
export PATH="$HOME/.local/bin:$PATH"
```

One command builds and installs `vault`, `vaultd` and `vault-mcp`, downloads the
checksum-pinned tokenizer, and creates missing local configuration templates.
It prints the configuration directory and exact daemon command. It does not
install system dependencies, modify your shell, start services, index notes or
call a model. Add the PATH line to your shell configuration if needed.

Installation defaults to `~/.local`; configuration defaults to
`${XDG_CONFIG_HOME:-$HOME/.config}/fastervault`. Override either if needed:

```bash
./setup.sh --prefix /your/prefix --config-dir /your/config-directory
```

For updates, pull the latest code and run `./setup.sh --replace`. Existing
configuration, notes and indexes are kept; only the binaries and installed READMEs
are replaced. Without `--replace`, existing binaries cause an explicit error.
The source checkout can be removed after setup, but keep it if you want to update
by rebuilding later.

## Configure manually

Before starting, edit the generated files (normally `~/.config/fastervault`):

- `vaultd.local.toml`: replace the absolute `vault_path` and `data_dir` placeholders,
  and choose a dedicated Qdrant `collection`. The default listen address is
  `127.0.0.1:7878`.
- `qdrant.local.toml`: enter your Qdrant Cloud gRPC HTTPS endpoint and API key.
- Optional Ask: uncomment `[llm]` in `vaultd.local.toml` and fill the DeepSeek
  model/API key. Without this section, search/Context work but Ask is disabled.
- Optional MCP: edit `codex-mcp.example.toml` with the installed binary's absolute
  path and the same vault path; register it with your client as described below.

Private templates are created with mode 0600 and never overwritten by setup.
Qdrant is required for daemon startup. Keep `data_dir` outside the vault and use
absolute paths to avoid depending on the launch directory. Relative paths still
resolve from that directory; setup never migrates existing data.

The tokenizer cache follows `FASTERVAULT_TOKENIZER`, then `XDG_CACHE_HOME`, then
`~/.cache/fastervault/<revision>/tokenizer.json`. Leave it in place after setup;
the daemon loads it locally and never downloads it on request.

For build-only use (also used by GitHub Actions):

```bash
./setup.sh --build-only
```

This compiles the three native release binaries without installing, downloading
tokenizers or creating configuration. CI does not run tests, contact model
services, publish releases or upload binary artifacts.

## Start and use

Use the configuration directory printed by setup; the examples below assume
`~/.config/fastervault`. Start the daemon in one terminal:

```bash
vaultd --config "$HOME/.config/fastervault/vaultd.local.toml" \
  --qdrant-config "$HOME/.config/fastervault/qdrant.local.toml"
```

In another terminal, use the same vault path configured in the daemon:

```bash
vault status
vault --vault /ABS/PATH/TO/VAULT index
vault --vault /ABS/PATH/TO/VAULT search "CancellationToken" --mode keyword
vault --vault /ABS/PATH/TO/VAULT search "how to stop a task" --mode hybrid
vault --vault /ABS/PATH/TO/VAULT context "how to stop a task" --limit 5 --max-chars 8000
vault --vault /ABS/PATH/TO/VAULT ask "how to stop a task"
vault --vault /ABS/PATH/TO/VAULT ask "compare two cancellation approaches" --strategy plan-execute
```

Repeat `--files relative/note.md` to restrict a request. Add `--json` to query
commands for machine-readable output; see each command's `--help`. `--server`
selects a loopback daemon address when the command supports it (default
`127.0.0.1:7878`). Search defaults to keyword; Context and Ask default to hybrid.

Re-run `index` after changing notes. Until then, results refer to the last indexed
snapshot, even if files were edited or deleted. An interrupted update blocks
queries until another explicit `index` repairs it. Index formats are not migrated
automatically; changing chunking requires a fresh data directory and collection.

## MCP

Start `vaultd` yourself, then configure your MCP client with the installed
`vault-mcp` absolute path:

```toml
[mcp_servers.fastervault]
command = "/ABS/PATH/TO/PREFIX/bin/vault-mcp"
args = ["--server", "127.0.0.1:7878", "--vault", "/ABS/PATH/TO/VAULT"]
tool_timeout_sec = 120
```

The adapter uses stdio and only forwards HTTP to the daemon. `vault_context`
returns evidence for the client to use; `vault_ask` additionally invokes the
daemon's configured DeepSeek model. `vault_ask` accepts `strategy: "plan_execute"`;
its default is `direct`. No indexing or write tools are exposed.

Codex project-config auto-loading is not verified on every client version; see
[the official configuration instructions](https://developers.openai.com/codex/mcp)
if the server is not discovered. Ask waits at most 105 seconds in the CLI/adapter;
Plan-Execute has a 90-second total budget. Raising only the daemon model timeout
does not extend client waiting. Cancelling a call may not cancel provider billing.
