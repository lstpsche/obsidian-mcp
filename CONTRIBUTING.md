# Contributing

## Development

```sh
cargo build                              # default build
cargo build --features embeddings        # with local semantic search (fastembed)
cargo build --features embeddings-api    # with API semantic search (OpenAI-compatible)

OBSIDIAN_VAULT_PATH=~/vault cargo run --bin obsidian-mcp            # stdio
OBSIDIAN_VAULT_PATH=~/vault cargo run --bin obsidian-mcp -- --http  # Streamable HTTP

npx @modelcontextprotocol/inspector cargo run --bin obsidian-mcp  # interactive testing (stdio)
```

Before submitting a change, these must pass:

```sh
cargo fmt --check
cargo clippy -- -D warnings
cargo test
```

The real OpenSSH integration test is opt-in; see [Remote vaults](docs/remote-vaults.md#native-ssh-integration-checks).

## Architecture

```
AI client(s)
 │  stdio (one process per client) or Streamable HTTP /mcp (shared)
 ▼
obsidian-mcp
 ├─ tools/         MCP handlers: translate protocol into vault operations
 ├─ vault/
 │  ├─ storage/    Local filesystem or SFTP source
 │  ├─ index       In-memory metadata (tags, links, headings)
 │  ├─ tantivy     BM25 full-text search
 │  ├─ embeddings  Model, chunking and cache contracts (optional)
 │  └─ watcher     Filesystem events → index sync
 ├─ client/        Semantic daemon client
 ├─ daemon/        Shared semantic daemon (server, protocol, bootstrap)
 ├─ access/        Optional authenticated clients
 ├─ models.rs      Shared types
 └─ error.rs       VaultError → MCP ErrorData
 │
 ▼
Vault (.md files + .obsidian/)          obsidian-semanticd (shared embeddings)
```

The vault layer knows nothing about MCP; the tools layer is a thin adapter over it. This keeps vault code independently testable and reusable.

In HTTP mode, each legacy session or modern stateless request gets its own handler, and all handlers share a single `Vault`. One watcher, one BM25 index and one embedding coordinator serve every connected client.

The semantic daemon's protocol, manifest and storage contracts are in [docs/semantic-runtime](docs/semantic-runtime/README.md).
