# FasterVault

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
editing is provided. Plan-Execute is experimental: it compiles, but its behavior
and benefit over direct RAG have not been verified. This is not a quality-certified
release. Keyword search uses local data; indexing and vector retrieval send text
to Qdrant Cloud, and Ask sends the question and selected evidence to DeepSeek.
Using MCP Context also exposes the selected evidence to the calling client.

## Build and install

Initial scope: native macOS, with Rust/Cargo, Xcode Command Line Tools, Bash,
`curl` and `shasum` (or `sha256sum`). Other platforms are not verified.
No prebuilt downloads are published.

```bash
git clone https://github.com/dognoid132/FasterVault.git
cd FasterVault
git switch dev
bash scripts/build-local.sh
bash scripts/install-local.sh --from dist/fastervault-local
export PATH="$HOME/.local/bin:$PATH"
```

The build creates a local package containing `vault`, `vaultd`, `vault-mcp`, setup
scripts and public templates. It does not include credentials, notes or indexes.
Choose a different output with `--output /path/to/new-package`; an existing output
is never deleted automatically. Installation defaults to `~/.local`; use
`--prefix /your/prefix` to change it. To update existing binaries, explicitly add
`--replace`. Private configuration and index data are never overwritten.

GitHub Actions runs the same native build script. It does not run tests, contact
model services, publish releases or upload binary artifacts.

## Initialize and configure

After installing:

```bash
bash "$HOME/.local/share/fastervault/scripts/init.sh" \
  --config-dir "$HOME/.config/fastervault"
```

Alternatively run `bash scripts/init.sh` from the source checkout. Initialization
downloads the pinned E5 tokenizer and creates missing configuration templates;
it does not start services, index notes or invoke a model. Existing configuration
files are kept. Downloads require network access and are checked against SHA-256.
The cache follows `FASTERVAULT_TOKENIZER`, then `XDG_CACHE_HOME`, then
`~/.cache/fastervault/<revision>/tokenizer.json`.

Edit these local files:

- `vaultd.local.toml`: set absolute `vault_path` and `data_dir`, loopback
  `listen_addr`, and a dedicated Qdrant `collection`. Optional `[llm]` settings
  enable DeepSeek; keep the API key in this private file.
- `qdrant.local.toml`: fill in the Qdrant Cloud gRPC HTTPS endpoint and API key.
- `codex-mcp.example.toml`: optional MCP template; replace its executable and
  vault paths before adding it to your client's configuration.

`data_dir` must be outside the vault. Absolute paths avoid depending on the launch
working directory; relative paths still resolve from that directory. Restrict
private configuration permissions to your user. Qdrant is required to start the
daemon; omitting `[llm]` leaves search/Context available but disables Ask.

## Start and use

Start the daemon in one terminal:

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
