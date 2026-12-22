# Configuration

Settings come from environment variables. The vault, transport and access settings also have CLI flags; run `obsidian-mcp --help` for the list. For the vault path and transport settings, a flag takes precedence over its environment variable. `--access-file` and `--access-token-file` must match their environment variables when both are set.

## Environment variables

### Vault and transport

| Variable | Default | Description |
|----------|---------|-------------|
| `OBSIDIAN_VAULT_PATH` | — | Local vault path or `sftp://[user@]host[:port]/absolute/remote/root`. Required unless given as the first CLI argument |
| `OBSIDIAN_TRANSPORT` | `stdio` | `stdio` or `http` |
| `OBSIDIAN_HTTP_PORT` | `37842` | HTTP listen port |
| `OBSIDIAN_HTTP_HOST` | `127.0.0.1` | HTTP bind address |
| `OBSIDIAN_HTTP_ALLOWED_HOSTS` | Unset | Comma-separated [additional HTTP hosts](clients.md#allowed-http-hosts) for `/mcp`. Use a hostname or IP address, optionally with a port. A nonempty list rejects requests with an `Origin` header. |
| `OBSIDIAN_WATCH` | `true` | Native filesystem watching, or SFTP polling, for external index updates |
| `OBSIDIAN_LOG_LEVEL` | `info` | `trace`, `debug`, `info`, `warn` or `error` |
| `OBSIDIAN_TANTIVY` | `true` | BM25 full-text index |
| `OBSIDIAN_TOOLS` | `full` | [Tool filter](#tool-filtering): profile name, comma-separated allow-list, or `!`-prefixed deny-list |
| `OBSIDIAN_EXCLUDE_PATHS` | *(empty)* | Comma-separated glob patterns, see [Exclusions](#exclusions) |
| `OBSIDIAN_MCP_DATA` | Source-dependent | Local machine-data root, see [Machine data](#machine-data) |

### Authenticated clients

| Variable | Default | Description |
|----------|---------|-------------|
| `OBSIDIAN_ACCESS_FILE` | Unset | Enables [authenticated clients](access-control.md) with a protected external policy. Equivalent to `--access-file PATH`; when unset, ordinary access is preserved |
| `OBSIDIAN_ACCESS_TOKEN_FILE` | Unset | Protected client credential for restricted stdio, equivalent to `--access-token-file PATH`. Requires an access profile; invalid for HTTP servers |

### Private audience readers

| Variable | Default | Description |
|----------|---------|-------------|
| `OBSIDIAN_MEMORY_AUTHORIZER_URL` | Unset | Loopback authorizer for [private audience readers](private-readers.md); set together with the key file |
| `OBSIDIAN_MEMORY_KEY_FILE` | Unset | Absolute key file sent to that authorizer; readable only by its owner and optionally its group |

### SFTP

| Variable | Default | Description |
|----------|---------|-------------|
| `OBSIDIAN_SFTP_TIMEOUT_SECS` | `30` | Source-operation deadline, including queueing and eligible recovery; 1–86400 |
| `OBSIDIAN_SFTP_POLL_INTERVAL_SECS` | `300` | Metadata/tree polling interval while watching is enabled; 1–86400 |
| `OBSIDIAN_SFTP_VERIFY_INTERVAL_SECS` | `3600` | Full content verification interval; 1–86400 and at least the polling interval |

See [Remote vaults](remote-vaults.md).

### Embeddings

These require a build with the `embeddings` or `embeddings-api` feature. Provider settings apply to whichever process owns the semantic index; see [Where the index runs](semantic-search.md#where-the-index-runs).

| Variable | Default | Description |
|----------|---------|-------------|
| `OBSIDIAN_EMBEDDINGS` | `false` | Enable the in-process embedding runtime, used in `local` mode and for `auto` fallback |
| `OBSIDIAN_EMBEDDING_PROVIDER` | *(inferred from features)* | `local` (fastembed) or `api` (OpenAI-compatible) |
| `OBSIDIAN_EMBEDDINGS_MODEL` | `BAAI/bge-small-en-v1.5` | HuggingFace model for the in-process local backend |
| `OBSIDIAN_EMBEDDING_API_KEY` | — | API key; required for `api`. Falls back to `OPENAI_API_KEY` |
| `OBSIDIAN_EMBEDDING_API_BASE` | `https://api.openai.com/v1` | API base URL (fallback: `OPENAI_BASE_URL`) |
| `OBSIDIAN_EMBEDDING_API_MODEL` | — | API model name. Falls back to `OPENAI_MODEL`, then to the owner's local model setting |
| `OBSIDIAN_EMBEDDING_API_PROFILE` | — | Strict JSON [tokenizer/capacity profile](semantic-search.md#api-profiles) for the exact endpoint and model. Required except for official OpenAI models |
| `OBSIDIAN_EMBEDDING_DIM` | *(probed)* | Expected API embedding dimension. Skips the probe unless the profile requests `dimensions`, in which case the values must agree |
| `OBSIDIAN_EMBEDDING_API_TIMEOUT_SECS` | `30` | API request timeout in seconds; 1–86400 |
| `OBSIDIAN_EMBEDDING_BATCH_SIZE` | `32` | Maximum notes per background reconciliation batch, for either backend; positive integer |
| `OBSIDIAN_EMBEDDING_CA_CERT` | — | PEM CA certificate for API TLS |
| `OBSIDIAN_EMBEDDING_TLS_VERIFY` | `true` | Set to `false` to skip TLS verification |

### Semantic runtime

| Variable | Default | Description |
|----------|---------|-------------|
| `OBSIDIAN_SEMANTIC_MODE` | `auto` | `auto`, `daemon` or `local`; see [Runtime modes](semantic-search.md#runtime-modes). Selects index ownership, not the embedding provider |
| `OBSIDIAN_SEMANTIC_HOME` | OS data directory | Shared daemon home for binaries, models and caches |
| `OBSIDIAN_SEMANTIC_DAEMON_PATH` | Unset | Daemon binary used by bootstrap |
| `OBSIDIAN_SEMANTIC_DAEMON_DOWNLOAD_URL` | `https://github.com/lstpsche/obsidian-mcp/releases/download/v<version>/obsidian-semanticd-<version>-<target>.<ext>` | Daemon download URL when the binary is missing |
| `OBSIDIAN_SEMANTIC_MODEL` | `BAAI/bge-small-en-v1.5` | Model for the shared daemon |
| `OBSIDIAN_SEMANTIC_ENDPOINT` | `<semantic-home>/ipc/...` | Daemon endpoint override (internal/runtime use) |
| `OBSIDIAN_SEMANTIC_CONNECT_TIMEOUT_MS` | `2000` | Whole daemon-call timeout, including query embedding; clamped to 100–86400000. Separate from the API timeout |
| `OBSIDIAN_SEMANTIC_CONNECT_RETRIES` | `2` | Daemon retry attempts after the first failed call |
| `OBSIDIAN_SEMANTIC_RETRY_BACKOFF_MS` | `250` | Base retry backoff |
| `OBSIDIAN_SEMANTIC_PREFETCH` | `50` | Default lexical candidate count for hybrid daemon queries |
| `OBSIDIAN_SEMANTIC_ALPHA` | `0.25` | Default hybrid blend, `alpha * BM25 + (1 - alpha) * semantic`. `OBSIDIAN_HYBRID_ALPHA` is a backward-compatible alias |
| `FASTEMBED_CACHE_DIR` | `<semantic-home>/model/fastembed-cache` | Daemon-internal shared fastembed cache |

Invalid explicit `OBSIDIAN_EMBEDDING_API_TIMEOUT_SECS` or `OBSIDIAN_EMBEDDING_BATCH_SIZE` values are configuration errors. `OBSIDIAN_SEMANTIC_CONNECT_TIMEOUT_MS` is clamped to its range instead. Both binaries read their own process environment; a running shared daemon keeps its launch settings until it restarts.

## Tool filtering

`OBSIDIAN_TOOLS` sets the server-wide tool set. An HTTP client can narrow it further with the `X-Obsidian-Tools` header. Disabled tools are hidden from listings and cannot be called.

| Value | Effect |
|-------|--------|
| `full` (or unset) | All supported tools: 19 for local vaults; `open_in_obsidian` is unavailable for SFTP |
| `core` | 15 tools: drops `search_semantic`, `wikilinks`, `periodic`, `open_in_obsidian` |
| `read` | 10 read-only tools, excluding every mutation tool including `frontmatter` |
| `minimal` | 6 tools: `vault_list`, `vault_info`, `note_read`, `note_create`, `note_write`, `search_text` |
| `tool1,tool2,...` | Allow-list: only the named tools |
| `!tool1,!tool2,...` | Deny-list: all tools except the named ones |

The `read` profile still exposes frontmatter as part of the raw Markdown returned by `note_read`. For structured frontmatter actions, use `full`, `core`, or an allow-list containing `frontmatter` (for example `OBSIDIAN_TOOLS=note_read,frontmatter`). Allowing `frontmatter` enables all three of its actions.

For legacy HTTP sessions, send the header with `initialize`; the filter lasts for the session. With protocol `2026-07-28`, send it on every request that needs the restriction, because stateless requests do not retain an earlier filter. A missing header uses the server-wide set. Invalid profile names or header encoding return HTTP 400.

Tool filtering is separate from [authenticated client permissions](access-control.md). A client role cannot restore a globally disabled tool, and tool visibility cannot grant access to a denied path or write action.

## Exclusions

Excluded paths are left out of indexing, search, graph and stats. Rules come from two sources, which are merged:

- `.obsidian-mcp/ignore` in the vault, one glob per line; blank lines and `#` comments are ignored. Use it for restrictions every client of the vault must honor.
- `OBSIDIAN_EXCLUDE_PATHS`, comma-separated globs for this server only.

Restart after changing an ignore file. Unreadable or invalid exclusions produce an error before indexing. Explicitly addressed note operations keep their ordinary access rules.

## Machine data

Indexes and embedding caches are derived data and stay on the machine running the server:

- Local vaults default to `{vault}/.obsidian-mcp`.
- With `OBSIDIAN_MCP_DATA` set, local-vault data goes to `{value}/vaults-v2/<vault_key>/`, merged with the vault-local configuration.
- SFTP vaults use a separate `sources-v1/<source-id>/` namespace and never write caches into the remote folder. See [Remote vaults](remote-vaults.md#search-and-local-data).

`OBSIDIAN_MCP_DATA` relocates derived data only, not the vault itself.

### Migrating a legacy data directory

The machine-data key hashes the canonical native vault path. On upgrade, a legacy directory containing operator configuration can require a decision, because different vaults could have shared its old name. Startup reports the old directory and the new vault-specific destination before indexing.

Create the destination and copy the intended `ignore` into it. If this vault should have no machine exclusions, create an empty `ignore` there explicitly. Repeat for each affected vault. Legacy directories containing only disposable caches or a comment-only ignore rebuild automatically.
