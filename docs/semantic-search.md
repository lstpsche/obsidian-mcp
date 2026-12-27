# Semantic search

`search_semantic` finds notes by meaning. For example, “making money from software” can find notes about monetization. Unless the [tool filter](configuration.md#tool-filtering) hides it, the tool appears even when no embedding backend is available. Queries need a backend in the process that owns the semantic index.

Embedding runs in the background, so other tools never wait for semantic indexing. Notes are never rewritten.

## Where the index runs

| Owner | Selected when | Requirements | Local model setting |
|-------|---------------|--------------|---------------------|
| Shared daemon, `obsidian-semanticd` | `OBSIDIAN_SEMANTIC_MODE` is `auto` (default) or `daemon`, on a local vault | A daemon built with an embedding backend. A Cargo install with `embeddings` or `embeddings-api` installs a matching sibling; without a sibling, bootstrap downloads the release daemon | `OBSIDIAN_SEMANTIC_MODEL` |
| In-process, inside `obsidian-mcp` | `OBSIDIAN_SEMANTIC_MODE=local`, an [SFTP vault](remote-vaults.md), [authenticated clients](access-control.md), or `auto` fallback | `obsidian-mcp` built with an embedding backend, and `OBSIDIAN_EMBEDDINGS=true` | `OBSIDIAN_EMBEDDINGS_MODEL` |

Both default to `BAAI/bge-small-en-v1.5`. The provider settings below (`OBSIDIAN_EMBEDDING_PROVIDER` and `OBSIDIAN_EMBEDDING_API_*`) are read by whichever process owns the index. A daemon started by `obsidian-mcp` inherits its environment. See [Runtime modes](#runtime-modes) for how the owner is chosen.

## Choose a backend

### Local model

With the shared daemon, a build with the `embeddings` feature needs no further settings. To run the model inside the MCP server, [install with `embeddings`](installation.md#from-cratesio). Set the three variables in your client's server entry or start the server from a shell.

```sh
OBSIDIAN_SEMANTIC_MODE=local \
OBSIDIAN_EMBEDDINGS=true \
OBSIDIAN_EMBEDDING_PROVIDER=local \
obsidian-mcp /path/to/your/notes
```

Model files download on first use. For desktop clients, set the [model cache path](configuration.md#embeddings) to an absolute path to a writable folder. A client can start the server in a [working directory](https://modelcontextprotocol.io/docs/tools/debugging#working-directory) where it cannot save files. Use the same path across clients to reuse the download. Check [indexing progress](#indexing-progress) with `vault_info`.

For notes and questions in different languages, try `intfloat/multilingual-e5-small`.
Set `OBSIDIAN_SEMANTIC_MODEL` for the shared daemon or `OBSIDIAN_EMBEDDINGS_MODEL`
for in-process indexing. Restart the process that owns the index and allow time to
rebuild it. Use `search_semantic` for cross-language queries. Hybrid search first
requires a keyword match, which a translation can miss.

The local backend passes text to E5 without the `query: ` and `passage: ` prefixes
recommended in the [model guide](https://huggingface.co/intfloat/multilingual-e5-small#faq).
Check a few known results before switching models.

### API endpoint

Use an OpenAI-compatible server and set the final API base URL. The server appends `/embeddings` and sends note content and queries to that endpoint. It rejects HTTP redirects to keep this data at the configured destination. For the in-process owner, also set `OBSIDIAN_SEMANTIC_MODE=local` and `OBSIDIAN_EMBEDDINGS=true`.

Choose one set of environment variables for the process that owns the index.

```text
# OpenAI
OBSIDIAN_EMBEDDING_PROVIDER=api
OBSIDIAN_EMBEDDING_API_KEY=sk-...
OBSIDIAN_EMBEDDING_API_MODEL=text-embedding-3-small

# Ollama (local, no auth)
OBSIDIAN_EMBEDDING_PROVIDER=api
OBSIDIAN_EMBEDDING_API_BASE=http://localhost:11434/v1
OBSIDIAN_EMBEDDING_API_MODEL=nomic-embed-text
OBSIDIAN_EMBEDDING_API_KEY=unused
OBSIDIAN_EMBEDDING_API_PROFILE=/absolute/path/nomic-profile.json

# vLLM / LM Studio
OBSIDIAN_EMBEDDING_PROVIDER=api
OBSIDIAN_EMBEDDING_API_BASE=http://localhost:8000/v1
OBSIDIAN_EMBEDDING_API_MODEL=BAAI/bge-small-en-v1.5
OBSIDIAN_EMBEDDING_API_KEY=unused
OBSIDIAN_EMBEDDING_API_PROFILE=/absolute/path/bge-profile.json

# OpenRouter
OBSIDIAN_EMBEDDING_PROVIDER=api
OBSIDIAN_EMBEDDING_API_BASE=https://openrouter.ai/api/v1
OBSIDIAN_EMBEDDING_API_MODEL=openai/text-embedding-3-small
OBSIDIAN_EMBEDDING_API_KEY=sk-or-v1-...
OBSIDIAN_EMBEDDING_API_PROFILE=/absolute/path/openrouter-profile.json
```

Endpoints other than official OpenAI need an [API profile](#api-profiles). The base URL must use HTTP(S) with a host and optional path, without embedded credentials, query strings or fragments. The key comes from `OBSIDIAN_EMBEDDING_API_KEY` or `OPENAI_API_KEY`. Without `OBSIDIAN_EMBEDDING_API_MODEL` or `OPENAI_MODEL`, the owner's local model setting is sent as the API model name.

#### Slow embedding servers

For API embeddings in `auto` or `daemon` mode, give the MCP server time to wait for the full [API timeout](configuration.md#embeddings), including retries. This example lets the MCP server wait 35 seconds for a daemon with a 30-second API timeout.

```sh
export OBSIDIAN_SEMANTIC_CONNECT_TIMEOUT_MS=35000
```

The [daemon timeout](configuration.md#semantic-runtime) covers the whole call. Set the API timeout in the process that owns the index. A slow server may also need smaller document batches. In `local` mode, only the API timeout applies to provider requests.

If a search times out, provider requests and retries can continue and may incur charges. The MCP server retries the daemon connection only before sending a search. Check the timeouts before submitting the query again. To expand an existing result, [read the source at its revision](tools.md#expanding-search-results) without embedding the query again.

## API profiles

Each embedding input is counted with the model's exact tokenizer before it is sent. Only the official `https://api.openai.com/v1` endpoint with the exact model IDs `text-embedding-3-small`, `text-embedding-3-large` and `text-embedding-ada-002` resolves automatically, to `cl100k_base` and the documented limits of 8,192 tokens per input, 2,048 inputs and 300,000 aggregate tokens per request.

Every other endpoint, including OpenRouter and local servers, requires `OBSIDIAN_EMBEDDING_API_PROFILE`. Model aliases and generic tokenizer labels are not enough to infer an exact tokenizer, and word counts or vector dimensions cannot establish a token budget.

A profile is strict JSON tied to the exact endpoint and outgoing model, and contains no credentials. For example, after verifying OpenRouter's OpenAI model contract, a deliberately single-input profile:

```json
{
  "version": 1,
  "profile_revision": "openrouter-openai-text-embedding-3-small-v1",
  "api_base": "https://openrouter.ai/api/v1",
  "model": "openai/text-embedding-3-small",
  "tokenizer": { "kind": "cl100k_base" },
  "max_input_tokens": 8192,
  "max_batch_inputs": 1,
  "max_batch_tokens": 8192
}
```

For a HuggingFace tokenizer, replace `tokenizer` with:

```json
{"kind":"huggingface","path":"tokenizer.json","sha256":"<actual lowercase SHA-256>","add_special_tokens":true}
```

The file must export the fully initialized tokenizer, including normalization, added tokens and postprocessing, and its special-token behavior must match the provider. Relative paths resolve against the profile directory. Profiles are limited to 1 MiB and tokenizer files to 64 MiB. Unknown fields, a mismatched endpoint or model, invalid limits and digest mismatches are configuration errors before any inference.

`profile_revision` identifies the reviewed deployment contract. Neither it nor the endpoint/model identity can detect a provider silently replacing model weights under the same name; change the configured model identifier, or remove the derived cache, when that happens.

### Request parameters

Profiles can include a top-level `request` field for endpoints that support these parameters. Either setting can be supplied on its own. When specifying `input_types`, provide both values accepted by the provider.

```json
{
  "request": {
    "dimensions": 2048,
    "input_types": { "document": "document", "query": "query" }
  }
}
```

The API receives `dimensions` with each request, and the matching `input_type` for indexed content or search queries. A probe verifies the requested dimension when the model initializes. Leave room in `max_input_tokens` and `max_batch_tokens` for any prompts or special tokens the provider adds. Changing these parameters invalidates the embedding cache.

## Runtime modes

`OBSIDIAN_SEMANTIC_MODE` selects who owns the index, not which embedding provider is used.

| Mode | Behavior |
|------|----------|
| `auto` (default) | Uses the shared local semantic daemon, `obsidian-semanticd`. Falls back to in-process embeddings only when the daemon is genuinely unavailable and local embeddings are enabled. The local runtime stays dormant while the daemon is healthy or warming. Once selected, the fallback stays until the MCP server restarts. |
| `daemon` | Daemon only. Semantic calls fail clearly when it is unavailable, and no local runtime is activated. |
| `local` | Always uses the in-process embedding runtime. |

The daemon is started and verified automatically, and shares one model across every vault and MCP process that attaches to it. A slow daemon query or a warming index is not treated as an outage, so it never activates a competing local index. If startup times out, later semantic searches resume it without launching a second process.

The daemon uses the embedding configuration from its own launch environment. Connecting another MCP server does not change a running daemon's provider, endpoint, model, profile, batch size or timeout. Change the daemon's launcher and restart it, use a separate `OBSIDIAN_SEMANTIC_HOME` for a different backend profile, or use `local` mode for per-process configuration.

Other cases:

- In `auto` mode, `OBSIDIAN_WATCH=false` keeps semantic work local. Explicit `daemon` mode can attach a snapshot with watching disabled; the shared view is watched while any live attachment requests watching.
- [SFTP vaults](remote-vaults.md) use the in-process runtime for `auto` and `local`; explicit `daemon` mode is unsupported when embeddings are enabled.
- [Authenticated clients](access-control.md) select `local` when unspecified and reject other modes.

Daemon internals, compatibility and storage layout are described in [Semantic runtime](semantic-runtime/README.md).

## Indexing progress

Call `vault_info` to check progress without running a query. Its `embeddings` object reports:

- `source`: `local` or `daemon`
- `availability`: `available`, `disabled`, `unavailable`, `unattached` or `unsupported`
- `status` (when a snapshot is available): `phase`, `queryable`, `indexed_notes`, `total_notes`, `pending_notes` and an optional `last_error`

| Phase | Queryable | Meaning |
|-------|-----------|---------|
| `warming` | No | The model is loading or the first index is being built. Queries return a retryable not-ready error. |
| `warming` | Yes | Queries can use the current index while updates or a cache save are in progress. |
| `ready` | Yes | The index is reconciled and its checkpoint is saved, including for an empty vault. |
| `degraded` | Yes or no | Some work failed. Complete earlier note projections can keep serving queries. Transient provider and persistence failures retry; invalid source, configuration and resource failures need a corrected note or configuration. |

Check `queryable` to know when you can search. To reuse completed work after restarting, wait for `phase` to reach `ready` after the server has seen the last edit. Even with zero pending notes the checkpoint may still be saving. Closing the last client sooner can cause the next start to submit the same documents again. Older daemons can report `ready` before saving.

`available` means a status snapshot exists. Without one, `status` is omitted and an error can explain the unavailable state. Older API v2 daemons without passive status support report `unsupported`. The counts describe the current store and pending work, not a percentage or ETA. `vault_info` never attaches a daemon vault, resumes daemon startup or activates local fallback. HTTP `/health` describes only the local runtime.

While loading or reconciling, info-level logs report progress at most every 30 seconds. Debug logs include per-batch request size, duration, outcome and sanitized failures. Ready and dormant runtimes do not log idle progress.

The first index of a scope, or a rebuild after an incompatible model, profile or embedding-format change, embeds every eligible note in the affected scope. With an API backend this consumes provider quota; clients with different exclusions have separate scopes and can embed the same note separately.

## How notes are embedded

Chunking is automatic and has no settings. The server embeds the Markdown body after any leading UTF-8 byte order mark (BOM) and frontmatter, together with the filename title. A note that fits the model's input uses one embedding. A longer note is split along headings and blocks, and every piece keeps its title and parent-heading context.

If you use a separate semantic daemon, upgrade it with the server. Older indexers can send the YAML in BOM-prefixed notes as part of the body. The updated indexer recomputes affected embeddings on the next load, which can incur API usage.

The local backend uses its tokenizer's effective input capacity, normally 512 tokens. An API backend uses its profile's limits. A search query longer than the model's input is rejected with the measured and supported token counts rather than silently truncated.

If `vault_info` reports an overlong input or a split boundary probe limit, call `note_inspect` with `fields: ["headings"]` for that note. If `text_truncated` is true, check the full `heading_range`. A line of one or more hyphens or equals signs directly under a paragraph can turn the entire paragraph into a heading. For a divider, leave a blank line before `---`. For a literal example, use a fenced code block. Shorten long headings when they leave too little room for the body.

Supported resource ceilings, cache reuse and retry behavior are specified in [Semantic runtime](semantic-runtime/README.md#indexing-contract).

## Reading results

`top_k` counts distinct notes. You can also use `max_results` as in text and regex search.
Supply only one of these names.

If the semantic index is incomplete, the response includes `coverage` alongside `results`. For example, `{"results":[],"coverage":{"total_notes":12,"vector_notes":9}}` means that three of the twelve visible notes had no usable vectors. Check keywords with `search_text` if you need to search those notes. Use `vault_info` to check indexing progress and errors.

The counts come from the same search, before lexical prefetch and `top_k`. Each note counts once, even if it has many passages. A retained vector can still rank a note after an edit. Check the hit's `context_error` before using its text.

The first text block remains a JSON array of hits. An incomplete search adds a second text block with the counts. Complete searches, empty queries and a zero limit omit `coverage`. Older daemons cannot report coverage, so its absence alone does not establish that the index is complete.

The table describes the fields in each result.

| Field | Meaning |
|-------|---------|
| `score` | Cosine similarity, or the blended score for hybrid search |
| `source_revision`, `source_bytes` | Lowercase SHA-256 and byte length of the complete raw note, including frontmatter |
| `evidence.scope` | `note` for a whole-note embedding, `passage` for a matching chunk |
| `evidence.range` | Primary evidence span, as a half-open UTF-8 byte range into that revision |
| `evidence.heading_path` | Headings enclosing the evidence |
| `evidence.section_range` | Optional byte range of the enclosing section |
| `evidence.cosine_similarity` | Actual cosine, retained for hybrid results |
| `snippet`, `preview.range` | Preview of up to 300 characters and its exact source span |
| `preview.complete_evidence` | Whether the preview contains the complete primary span |

`evidence.range` is the primary source span; the title, headings and bounded same-block overlap included as embedding context do not widen it. A fitting multi-topic note has note-level evidence, because its single vector cannot identify a winning section.

A snippet includes the complete evidence span when it fits in 300 characters. For longer spans, the preview favors close groups of distinct query terms. If the lines containing the selected group fit together, the preview includes them in full. This choice affects only the snippet.

A snippet can omit rules or exceptions elsewhere in the note. To read more, pass the result's `source_revision` and `evidence.section_range` (or `evidence.range`) to `note_read`, or list headings with `note_inspect`; see [Expanding search results](tools.md#expanding-search-results). `include_content: true` returns the complete raw note instead of a snippet.

The server checks the current file against the indexed revision before returning content. If the note changed or cannot be read, the result stays in the list with `source_status: "changed"` or `"unavailable"`, a typed `context_error`, and no content. Old offsets are never applied to newer text, so last-known-good scores can remain available while their context needs a refresh. With watching disabled, external edits require an explicit refresh or a service restart; status inspection does not start one.

## Hybrid search

For a question such as “Why doesn't my cache expire?”, use the default semantic search. With `lexical_prefetch: true`, the same question passes through the [full-text query parser](tools.md#search). Punctuation such as an apostrophe can cause a syntax error. Try `{"query":"cache expire","lexical_prefetch":true}`.

`lexical_prefetch: true` selects BM25 candidates first and reranks them by their best embedding. It cannot return a note that the lexical stage did not select. `alpha` sets the blend, `alpha * BM25 + (1 - alpha) * semantic`, with its default set by [`OBSIDIAN_SEMANTIC_ALPHA`](configuration.md#semantic-runtime). Lower values favor semantic similarity.
