# Semantic Runtime

This directory defines the shared local semantic-search runtime contract used by:

- `obsidian-mcp` (Rust MCP server)
- `obsidian-semanticd` (Rust daemon)
- Obsidian semantic-search plugin client(s)

The daemon shares its model across live attachments and isolates index state by vault and effective exclusion policy.

The daemon shares one embedding provider/model across its vault contexts. Its
launch environment controls the API endpoint, credentials, model, request timeout
and reconciliation batch size (see [Configuration](../configuration.md#embeddings)).
Later clients reuse that configuration; their environment does not reconfigure a
running daemon.
Restart the daemon after changing its launcher settings. Separate semantic homes
provide separate daemon/backend profiles.

Automatic chunking has no mode or user-selected size; see [Indexing Contract](#indexing-contract). Distinct-note search results identify their scored source revision and note/passage scope, with revision-checked context expansion available through MCP.

Set `OBSIDIAN_EMBEDDING_API_PROFILE` in the daemon's launch environment for custom API endpoints/models. Its strict JSON binds the exact endpoint and outgoing model to a tokenizer and input/request limits. The only automatic API profiles are exact official OpenAI embedding IDs at `https://api.openai.com/v1`; a proxy or alias requires its own reviewed profile. A profile may select ordinary `cl100k_base` or a digest-pinned, fully initialized HuggingFace tokenizer export with explicit special-token behavior. Profiles contain no credentials. Read the [API profile guide](../semantic-search.md#api-profiles) before changing a deployment. Client attachments cannot replace the running daemon's profile, and passive status cannot load it.

MCP `auto` and `daemon` modes keep local inference dormant while using the daemon.
In `auto`, genuine daemon unavailability may activate a configured local backend;
that fallback stays selected until MCP restarts. Each in-flight request keeps
its own daemon result, even if another request selects the local backend.
Warming and query timeouts do not activate local inference. `local` mode starts
the in-process backend directly.
The existing daemon-call timeout is separate from the provider's API timeout and
must accommodate slow query embedding when using a self-hosted endpoint.

Bootstrap timeouts retain a continuation for later semantic searches. Existing
manifest resolution repeats its ownership/version checks; a newly started daemon
resumes health verification and manifest publication for that exact process
without spawning again. A cold vault scan can also exceed a caller’s deadline. Later searches share the same pending attachment until it completes or the last MCP runtime exits. Handler clones share the resolved client. Passive status
only observes resolved clients and never resumes bootstrap or attaches a vault.

## Runtime Topology

```text
Obsidian plugin client(s)  ----\
                                \ local JSON-RPC over IPC
obsidian-mcp client -----------> obsidian-semanticd
                                 - model lifecycle (fastembed)
                                 - per-vault, per-policy indexing state
                                 - semantic/hybrid query API
                                 - watcher ownership by live attachments
```

## Shared Home Layout

Default semantic home resolution:

- `OBSIDIAN_SEMANTIC_HOME` when set
- otherwise:
  - macOS: `~/Library/Application Support/obsidian-semantic/`
  - Linux: `${XDG_DATA_HOME:-~/.local/share}/obsidian-semantic/`
  - Windows: `%APPDATA%/obsidian-semantic/`

Layout:

```text
<semantic-home>/
  manifest.json
  lock/
    install.lock
  logs/
    obsidian-semanticd.stderr.log
  bin/
    obsidian-semanticd[.exe]
  model/
    fastembed-cache/
  ipc/
    socket / named-pipe metadata
  vaults/
    <vault_id>/
      scopes/
        <scope_id>/
          embeddings.bin
```

A custom Unix socket must have a parent protected against other writers. This includes write or delete access granted through macOS ACLs. Keep the adjacent `<socket>.lock` in place across restarts. Windows uses an exclusive first named-pipe instance.

## Vault Namespace Rule

`vault_id` is:

1. Canonical absolute vault root path
2. Lowercased on Windows only
3. SHA-256 hex digest of the resulting string

The public `vault_id` supports existing IPC and manifest consumers. The registry and scope fingerprint also use the canonical native vault path without lossy string conversion. The scope fingerprint includes normalized exclusion rules. Each scope loads only its own checkpoint after an explicit attachment. The portable ignore and any separately configured daemon restrictions apply to every scope for that vault.

## Versioning And Compatibility

- Protocol/API contract version: `2`
- Manifest schema version: `1`
- Daemon must expose `daemon_api_version` in `health`.
- Clients must send accepted API range in `health` handshake:
  - `min_api_version`
  - `max_api_version`

Compatibility policy:

- Same major API version is required.
- If daemon API is outside client-supported range, daemon returns a version mismatch error.
- Clients must not proceed with `ensure_vault` or search calls after mismatch.
- New semantic clients also require both health capabilities `semantic_source_evidence_v1` and `scoped_indexing_v1`. Validate both against the final daemon after ownership-aware reconciliation. Older API2 activation clients remain compatible with the version handshake.
- An owned equal-version daemon missing that capability can be replaced only after the installed sibling advertises support in its additive `--__build-info` capabilities. An old sibling without support is not restarted repeatedly; newer running versions and external owners remain preserved.
- A missing capability on an external/override daemon is an unsupported semantic contract, not evidence of an outage and not permission to start competing local inference.

| Component | Compatibility contract | Enforcement |
|----------|-------------------------|-------------|
| `obsidian-mcp` | IPC v2 and both semantic capabilities | The client validates health before submitting scope or search data and holds the attachment connection open. |
| `obsidian-semantic-search-plugin` | A release pinned to IPC v1 requires a v1 daemon. | A plugin build connecting to this daemon must negotiate scoped IPC v2, retain its attachment connection and send the issued handle with content requests. |

Older v2 clients can still perform their existing health/activation handshake. New clients report an unsupported contract when an external daemon lacks either capability; restart or upgrade that daemon through its owner. If versions are skewed, startup and handshake fail with explicit API incompatibility errors rather than silent fallback. Use `obsidian-mcp upgrade` for Cargo-installed binaries and Obsidian's plugin manager for the plugin.

Release asset expectations:

- Daemon auto-install clients expect release assets named `obsidian-semanticd-<version>-<target>.{tar.gz|zip}` plus `checksums.sha256`.
- Plugin releases publish `main.js`, `manifest.json`, and optional `styles.css` as GitHub release assets.

### Scoped attachments

Daemon API v2 associates document indexing with a live, scoped attachment. Clients with the same effective exclusions on the same daemon share their index and watcher. Different policies have separate caches, counters and search results. The running provider and model remain shared. A document visible to two different scopes can be embedded twice. Each request can narrow eligible paths further using `allowed_paths` before ranking.

Use `.obsidian-mcp/ignore` for restrictions that every client of a vault must honor. The MCP instance's machine ignore and `OBSIDIAN_EXCLUDE_PATHS` can narrow its own scope. A separately launched daemon may impose additional operator exclusions. Withdrawing the final attachment stops new document submissions from that scope after the daemon observes the disconnect. An already dispatched request can finish. Restart the owners after changing ignore files. A new attachment that observes a changed portable policy invalidates the older views.

During an upgrade, retire the old daemon before relying on scoped exclusions. Older IPC v2 tools can still probe health for activation. Clients performing semantic operations need both capabilities and must attach explicitly. Before downgrading to an unscoped daemon, stop the scoped MCP instances and daemon. Keep embeddings disabled for vaults that depend on these exclusions until a compatible owner is running again.

The coordinator's owned-allocation bound and every other supported ceiling are listed under [Supported resource ceilings](#semantic-limits). Unsupported resources fail visibly without silently cutting source or marking a partial note complete.

Search evidence references the indexed revision. The renderer reads live source once, validates that buffer's revision, and returns a preview/full note only when it matches. A changed/unreadable source retains its ranked hit with explicit `source_status` and `context_error`, omitting mismatched context. This allows the established last-known-good score contract while distinguishing it from current content. With watching disabled, external changes require explicit refresh/restart; inspecting status does not reconcile them.

## Indexing Contract

### Preparation

The server prepares the complete Markdown body after YAML frontmatter, together with its filename title, and counts the final input using the backend's exact tokenizer. A fitting note uses one embedding. An overflowing note is partitioned along Markdown headings and blocks, with further UTF-8-safe splitting where required. Every piece includes its title and ancestor-heading context.

Every passage contains non-whitespace source text. Whitespace padding omitted from an embedding to respect the token limit remains part of an adjacent source range. An empty or whitespace-only body uses a single title embedding with whole-note evidence.

The local backend uses its loaded tokenizer's effective input capacity, normally 512 tokens. That configured boundary is distinct from a model's theoretical maximum. API budgets come from a verified endpoint/model profile.

### Requests and retries

The MCP server can retry the connection and the health probe before submitting a daemon search. Once a semantic or hybrid search starts writing to the connection, a timeout or transport failure ends that call. The daemon might already have submitted the query to the provider. An explicit unattached-vault reply still permits one reattachment and a fresh search on the replacement holder.

Request item, token and serialized-byte limits apply independently. Local inference accepts at most 32 prepared inputs per request, with an aggregate token ceiling of 32 times the loaded per-input capacity. Reconciliation batch size counts notes. A long note can span several requests.

Local indexing groups consecutive inputs to limit padding. It targets at most 2,048 token positions per request, counted as the longest input length times the number of inputs. A longer valid input runs alone. Dynamically quantized models keep their existing grouping because their values depend on the other inputs in the batch. API requests follow their provider limits. API-only builds include tokenizer support and use the external model without bundling ONNX or downloading model weights.

API dimension probes and search queries retry transient transport failures, HTTP 429 and server errors for at most four attempts within one `OBSIDIAN_EMBEDDING_API_TIMEOUT_SECS` budget, including queueing, waits and requests. Numeric `Retry-After` delays are honored only when another attempt fits that budget; otherwise the request fails with its cause. Permanent HTTP errors and complete invalid responses are not retried; an incomplete response body remains a transport failure. Document requests make one attempt per dispatch; the indexing coordinator owns their backoff and retained progress, waiting at least as long as any numeric provider retry delay. Transient source-read and validated local-inference failures also use managed backoff. Invalid source, configuration and resource failures remain explicit until the source or owner configuration changes. Provider query failures do not select a competing local owner.

Repeated note changes are coalesced by path, and the newest write or removal wins over in-flight inference.

### Cache reuse

Embedding cache schema 2 records complete per-note collections, exact source revisions, prepared-input hashes, tokenizer fingerprints and effective capacity/preparation/partition identity. The new cache replaces its predecessor atomically after a durable checkpoint. A scoped view begins cold if only unscoped checkpoints exist; existing cache files remain available for operator recovery. Cache rebuilding never rewrites vault files, provider settings, models or launcher definitions.

A cached note is reused only with a matching backend, canonical model, vector dimension, tokenizer fingerprint, effective input capacity, preparation/partition policy, request parameters and, for API backends, the endpoint fingerprint. Schema-1 prefix embeddings are rebuilt automatically from notes rather than relabeled as complete coverage. The first rebuild embeds more text and may increase API requests, token use and cache size. A partition policy update triggers re-embedding of each affected scope, including notes with unchanged source.

The local checkpoint is `{mcp_data}/embeddings/scopes/<scope_id>/embeddings.bin`. The daemon checkpoint is `<semantic-home>/vaults/<vault_id>/scopes/<scope_id>/embeddings.bin`. Scoped indexes rebuild from permitted notes on first use and leave unscoped files intact. Checkpoints contain complete note collections, including while the whole vault is still reconciling.

A store change and its pending checkpoint become visible together. The phase stays `warming` while publication is pending, or `degraded` on error. Search can use a queryable snapshot throughout. Only the coordinator writes the store and clears the pending checkpoint after successful publication. Retirement can cancel unfinished work. A `ready` observation covers the reconciled store at that instant, excluding later changes and independent writers.

Compatible cached notes whose complete raw source revision is unchanged skip preparation, tokenization and inference. Changed notes reuse exact unchanged chunk inputs while refreshing source revisions and ranges. A later request failure preserves the previous complete note collection. Supported resource limits produce explicit failures and preserve the prior complete note collection; they never turn oversized input into a partially complete success.

### Reconciliation

Reconciliation publishes one complete note revision at a time, and note-level status counters keep their original units. Inactive retry drafts are bounded so failed notes cannot prevent healthy notes and removals from progressing. Permanent profile, source and resource failures are visible and do not trigger an endless submission loop.

<a id="semantic-limits"></a>

### Supported resource ceilings

| Resource | Supported ceiling |
|----------|-------------------|
| Raw source for semantic preparation or revision-bound reads | 16 MiB, enforced during reading; deliberate legacy `note_read({path})` remains unbounded |
| Structure collected for a note that requires partitioning | 4,096 headings and 65,536 parsed Markdown blocks |
| Chunks per note | 4,096 |
| Prepared title/heading context prefix per chunk | 16 KiB; mandatory context that leaves no model capacity is an error |
| Advancing-boundary search when an initial split cannot fit | 4,096 candidate probes; failure is explicit rather than dropping source |
| Serialized embedding request | 16 MiB, in addition to the backend's input/item/aggregate-token limits |
| Successful embedding API response | 128 KiB plus 256 bytes per input and 32 bytes per expected vector component. Metadata and whitespace count toward the limit. The decoder requires one vector per input and checks each vector's dimension as it reads. The first probe allows up to 65,536 components. |
| Coordinator-owned unpublished preparation and staging | 64 MiB per runtime for owned source/prepared/staged/output buffers, vectors and parser-output collections, including preparation/publication reservations; paused drafts may be evicted and rebuilt to admit other work |
| Serialized embedding cache | 1 GiB; at most 1,000,000 notes and 1,000,000 total chunks; loading also limits notes to the current visible count plus 1,024 reconciliation entries |
| Cached note path, note metadata and vectors | 16 KiB path; 64 KiB title/tag UTF-8 text and 4,096 tags per note; vector dimension at most 65,536 |
| Bounded source page | 64 KiB returned content by default, at most 256 KiB |
| Heading projection | 100 headings/64 KiB serialized projection by default; at most 1,000 headings/256 KiB per page; heading display previews at most 256 characters |

The API response limit applies to a single request and uses the number of inputs actually sent. A declared or streamed body over the limit fails without a retry. An interrupted read below the limit remains a transient failure. The API response buffer is separate from the coordinator's staging budget.

Source/page budgets count UTF-8 bytes, not tokens. Projection byte budgets count the compact projection object. Neither is a total MCP wire-size guarantee because text and structured output can duplicate and escape content. The staging bound covers application-owned coordinator allocations. Private pulldown-cmark, YAML and tokenizer temporary arenas receive bounded inputs/structure, but their APIs do not expose an allocator budget; those internals and ONNX workspaces are outside this cap. It is not a total process-RSS limit. API-profile files are separately capped at 1 MiB and tokenizer exports at 64 MiB. These fixed resource ceilings do not select a chunking mode or override the selected model's exact token capacity.

## Bootstrap State Machine

Bootstrap is idempotent and shared by all clients.

1. Resolve semantic home
2. Acquire install lock (`lock/install.lock`)
3. Read manifest
4. Probe manifest endpoint via `health`
5. If healthy:
   - reuse external/override runtimes when the API is compatible
   - for locally owned runtimes, compare the running version with the installed sibling
   - activate a newer sibling after an interrupted package upgrade, or a same-version sibling that advertises a capability missing from the owned running daemon
   - never replace a newer running daemon with an older sibling
6. If unhealthy, missing, or locally owned and older:
   - ensure daemon binary exists
   - prefer `obsidian-semanticd` beside the running `obsidian-mcp`
   - install/download if missing
   - start daemon
   - perform `health` handshake
   - write manifest atomically

Rules:

- Never spawn duplicate daemon when a healthy daemon already exists.
- Exact package versions are required when activating a locally owned sibling; API compatibility remains sufficient for external runtimes.
- Manifest is the authority for endpoint/binary metadata after successful handshake.
- Model download remains daemon-owned and lazy at runtime; bootstrap only ensures daemon availability.
- With watching disabled, `auto` uses local processing. Explicit `daemon` mode supports snapshot attachments. Index and watcher lifetime follow the active attachments, including a lost connection.

## Contract Documents

- Protocol: `docs/semantic-runtime/protocol-v2.md`
- Manifest: `docs/semantic-runtime/manifest-v1.md`
