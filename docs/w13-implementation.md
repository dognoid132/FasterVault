# W13 Plan-Execute implementation — 2026-11-08

> Historical implementation record. Local regression coverage was added on
> 2026-11-22; see the follow-up below. Real-provider and quality evaluation remain pending.

Status: **implemented and compiled; behavior unverified**. Baseline was clean
commit `414e492`. The user explicitly deferred tests, live calls, evaluation and
performance work. No tests were added or run, no daemon or model was invoked,
and no real credentials or private notes were read for this implementation.

## Entry points

Ask now has an independent request and `AskStrategy`: `direct` (default) or
`plan_execute`. CLI uses `--strategy plan-execute`; HTTP and MCP use the snake-case
value. Context/search requests still reject strategy, and the four MCP tool names
are unchanged. The public response stays `{"answer":"..."}`.

`From<ContextRequest>` constructs a direct Ask; `From<AskRequest>` extracts the
Context inputs. Direct strategy is omitted during serialization to preserve the
old wire shape. This is a Rust type change: callers formerly passing ContextRequest
to ask must convert it. HTTP callers omitting strategy keep the direct default.

Example CLI command, not executed in this delivery:

```bash
./target/debug/vault --vault /ABS/PATH/TO/VAULT ask \
  "比较 CancellationToken 与 abort 的取消行为及限制" \
  --strategy plan-execute --mode hybrid --limit 5 --max-chars 8000 --json
```

HTTP `/v1/ask` accepts the same original fields plus `"strategy":"plan_execute"`.
MCP `vault_ask` gets a separate AskParams schema; no strategy field leaks into
search/context. No new dependencies, index formats or runtime configuration.

## Runtime

The sole new production module is `vaultd/src/plan_execute.rs`. One request-local
Run owns the question/scope, steps, retrieved batches, gaps, fingerprint, counters,
deadline and state. Steps reference batch indexes, so duplicate initial queries
reuse one owned result rather than duplicate whole source caches.

1. Validate user query, syntactic Vault/file scope, K and max_chars before planning.
2. Generate one strict JSON plan: 1–3 steps, consecutive IDs starting at 1,
   nonempty goal/query, limits of 300/500 characters after trimming. Reject
   unknown fields, Markdown wrappers and malformed responses without retry.
3. Execute initial queries sequentially with the original mode/files/Vault and
   per-query `M=min(50,max(20,4*K))`. Identical trimmed queries reuse their batch.
4. Interleave step candidate pools by rank; deduplicate chunk IDs, without adding
   scores across queries. Reuse Context assembly with one global K/character
   budget and final source numbering.
5. Empty Context returns the existing insufficient-evidence statement. Otherwise
   check only the selected Context against the question and original goals.
6. If needed, execute one supplemental round with at most two new queries, each
   assigned to an existing step. Put its batch before that step's previous
   candidates. Skip already executed queries; reassemble and check once more.
7. If evidence is still insufficient, or no new gap can be executed, return the
   fixed refusal. If sufficient, reuse the existing final answer prompt and
   citation validation. A final model refusal also marks Run insufficient.

Planner JSON: `{"steps":[{"id":1,"goal":"...","query":"..."}]}`.
Check JSON: `{"sufficient":false,"gaps":[{"step_id":1,"query":"..."}]}`.
Both reject unknown fields. A sufficient check must have no gaps; gap IDs must
refer to existing steps and queries must be nonempty and at most 500 characters.
Each real subquery retains the existing query syntax/E5 token validation.

## Snapshot and cancellation

Public search delegates to a shared internal `search_with_snapshot`, discarding
its fingerprint. The internal path compares the expected fingerprint **inside
the existing protected query_session**, before executing channels or hydrating
source. ValidatedIndex exposes its existing fingerprint through a read-only getter.
No extra pre-query snapshot lookup or new version system was added.

Subsequent searches reject changed fingerprints with `index_changed`; existing
busy/pending/index errors also stop the Run. As confirmed by the user, once no
further retrieval occurs, checking/generation may use the owned old snapshot even
if indexing proceeds. Model stages hold no long index read lock.

One 90-second deadline covers the entire Run, including each await. Limits are
central constants: 3 initial steps, 5 retrieval attempts, 2 gap entries per check,
2 checks and 4 LanguageModel attempts. Model attempts increment before awaiting,
including failures. All prompts use the shared 12000-character full input check;
final Context retains the existing K/max_chars limits. The four model calls do
not include the vector channels' existing embedding requests. CLI/adapter waits
remain 105 seconds, Codex configuration remains 120.

Timeout stops the runtime from issuing further calls. An already-running
spawn_blocking retrieval may outlive the waiter and retains its existing read
protection. Remote model work/billing is not guaranteed to stop. There is no
automatic retry, direct fallback, persistence or background task recovery.

## Errors and logs

New public codes: `plan_invalid` / `evidence_check_invalid` (HTTP 502),
`run_budget_exceeded` (500), `run_timeout` (504), `index_changed` (409, retry the
question). Existing storage/vector/model/citation errors retain their categories.
Errors do not become successful refusals. Invalid generated JSON is reported with
fixed messages rather than raw model text or serde excerpts.

Internal states distinguish planned/retrieving/checking/answering/completed/
insufficient/failed. Logs include terminal state, counts and safe error category;
they exclude goals, queries, original text, credentials and reasoning traces.

## Compilation only

Completed `cargo check --workspace --all-targets --locked --offline` and
`cargo build --workspace --bins --examples --locked --offline`. Formatting was
applied during implementation. The only old-test changes are the direct-strategy
field and required type conversions/parameter construction; assertions were not
changed. No new tests, test execution, Clippy, live services, MCP invocations,
benchmarks or evaluation were performed.

Runtime Rust line delta: +627/-26 (net +601), including comments/blank lines and
excluding docs/config. The new module is 417 lines. Test-only mechanical type
adaptation is +7/-2; it is not added test coverage.

Plan/check parsing, limits, timeout/cancellation, supplemental ordering,
multi-query snapshot behavior, citations, endpoint/CLI/MCP behavior and direct
regression all remain unverified. Historical test counts are not current W13
verification. The deterministic W12 fixture model returns answer text rather
than plan/check JSON, so it is not a Plan-Execute demonstration model. Quality,
real provider checks and any benefit over direct RAG remain deferred.


## 2026-11-22 follow-up

The user authorized completing the logic, restoring local automated tests and
pushing after successful checks. This supersedes the original test deferral for
this follow-up only; it does not authorize sending private notes to providers.

Before the first planner call, the Run now checks local query readiness using the
existing protected query session: missing indexes, pending updates, active updates
and files absent from the indexed snapshot fail without invoking the model. The
preflight is inside the same 90-second deadline and releases its read protection
before planning. It neither pins the first retrieval to an earlier preflight
fingerprint nor replaces per-retrieval snapshot checks. An index update during
planning is allowed; after the first actual retrieval, later retrievals must still
match its fingerprint. Final generation continues using owned evidence without
holding an index read lock.

A shared private read-admission helper keeps search and preflight behavior aligned.
The candidate deduplication loop also uses a combined condition to satisfy strict
Clippy. No query format, index format, public response or runtime budget changed.
Tokio's test-util feature is enabled only as a dev-dependency, allowing deterministic
90-second deadline tests without waiting 90 real seconds.

New tests in `crates/vaultd/tests/plan_execute.rs` exercise the public service and
production HTTP router, using scripted model replies and fake vector stores:

- Preflight failures make zero model calls, and status remains responsive.
- Scoped retrieval uses saved source text even after the note is deleted.
- Duplicate initial and supplemental queries avoid repeated retrieval.
- A supplemental round reaches five retrievals and four model calls, while
  one global Context limit and source numbering remain in effect.
- Invalid plans/checks, channel failures, provider errors and bad citations
  fail without hidden retry or a direct fallback.
- Pending updates or snapshot changes between retrievals stop the Run.
- Planning and generation release read protection; generation may finish from
  owned old evidence after an update.
- One total deadline spans model stages. A timed-out blocking retrieval retains
  read protection until its underlying work finishes.

Existing CLI subprocess and MCP subprocess tests additionally verify strategy
serialization, preserved request scope and propagation of Plan-Execute errors.
These forwarding tests use local HTTP substitutes; they are separate from the
runtime tests and do not establish live-provider behavior.

Validation on 2026-11-22:

- `cargo test --locked --offline -p vaultd --test plan_execute`: 15 passed.
- `cargo test --workspace --all-targets --locked --offline`: 237 passed,
  0 failed, 1 pre-existing W05 performance test ignored. This was rerun after
  the Clippy correction.
- `cargo clippy --workspace --all-targets --locked --offline -- -D warnings`:
  passed after correcting the nested condition.
- `cargo fmt --all --check` and `git diff --check`: passed.

Real DeepSeek/Qdrant behavior, retrieval/answer quality, performance and setup
installation remain outside this follow-up. Direct remains the default strategy.
