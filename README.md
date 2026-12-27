# obsidian-mcp

[![CI](https://github.com/lstpsche/obsidian-mcp/actions/workflows/ci.yml/badge.svg)](https://github.com/lstpsche/obsidian-mcp/actions/workflows/ci.yml)
[![Crates.io](https://img.shields.io/crates/v/obsidian-mcp.svg)](https://crates.io/crates/obsidian-mcp)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

An [MCP](https://modelcontextprotocol.io) server that gives AI agents full read/write access to [Obsidian](https://obsidian.md) vaults. Written in Rust, shipped as a single binary.

**No Obsidian plugins. No REST API. No Obsidian running. Use a local folder or an SFTP vault.**

## Why

Other ways of connecting AI to Obsidian need the Obsidian app running with a community plugin ([obsidian-local-rest-api](https://github.com/coddingtonbear/obsidian-local-rest-api)) and an MCP wrapper ([mcp-obsidian](https://github.com/MarkusPfundstein/mcp-obsidian)) on top. That's fragile, slow, and limited to what the REST API exposes.

obsidian-mcp reads and writes vault files directly and understands the Obsidian format natively: wikilinks, frontmatter, tags, block references, periodic notes and the link graph. Search indexes and embedding caches stay on the machine running the server.

## Quick start

1. Install:

   ```sh
   cargo install obsidian-mcp
   ```

   Pre-built binaries are on [GitHub Releases](https://github.com/lstpsche/obsidian-mcp/releases/latest). For semantic search, see [Installation](docs/installation.md).

2. Add it to your MCP client. For example, in Cursor's `~/.cursor/mcp.json` or Claude Desktop's `claude_desktop_config.json`:

   ```json
   {
     "mcpServers": {
       "obsidian": {
         "command": "obsidian-mcp",
         "args": ["/path/to/your/vault"]
       }
     }
   }
   ```

   Or with Claude Code:

   ```sh
   claude mcp add obsidian -- obsidian-mcp /path/to/your/vault
   ```

3. Reconnect the client and [verify the vault and a keyword search](docs/clients.md#stdio).

## What it can do

| Area | Capabilities | Tools |
|------|--------------|-------|
| Navigate | List files, tree view, vault stats | `vault_list`, `vault_info` |
| Read and write | Create, read, overwrite, append, prepend, move and delete notes; bounded batch reads | `note_read`, `note_read_many`, `note_create`, `note_write`, `note_insert`, `note_move`, `note_delete` |
| Patch | Edit a heading section, block reference or frontmatter field without touching the rest of the note | `note_patch`, `note_inspect`, `frontmatter` |
| Search | BM25 full-text with stemming and fuzzy matching, semantic search with local or API embeddings, regex, tags and frontmatter | `search_text`, `search_semantic`, `search_regex`, `search_metadata` |
| Graph | Backlinks, outgoing links, broken links, orphans | `wikilinks` |
| Periodic notes | Daily, weekly, monthly, quarterly and yearly notes with Obsidian-compatible formats and templates | `periodic` |
| Obsidian | Open a note in the app | `open_in_obsidian` |

Indexes update as files change. See the [tool reference](docs/tools.md) for parameters and output formats.

## Common setups

- **Share one server across agents.** Run `obsidian-mcp --http /path/to/vault` once and point clients at `http://127.0.0.1:37842/mcp`. See [Clients and transports](docs/clients.md).
- **Search by meaning.** Install with an embedding feature and use a local model or any OpenAI-compatible endpoint. See [Semantic search](docs/semantic-search.md).
- **Use a vault on another machine.** Run `obsidian-mcp sftp://vault-server/home/alice/notes` with your existing OpenSSH setup. See [Remote vaults](docs/remote-vaults.md).
- **Give assistants different permissions.** Run `obsidian-mcp access setup /path/to/vault`. See [Authenticated clients](docs/access-control.md).
- **Run as a service.** See [launchd and systemd](docs/clients.md#running-as-a-service).
- **Upgrade.** Run `obsidian-mcp upgrade`. See [Upgrading](docs/upgrading.md).

## Documentation

- [Installation](docs/installation.md): Cargo features, release binaries, platform notes
- [Clients and transports](docs/clients.md): client configuration, stdio and HTTP, background server, services
- [Tool reference](docs/tools.md): every tool, its parameters and output
- [Configuration](docs/configuration.md): environment variables, tool filtering, exclusions, data locations
- [Semantic search](docs/semantic-search.md): backends, API profiles, runtime modes, indexing progress
- [Remote vaults](docs/remote-vaults.md): SFTP setup and behavior
- [Authenticated clients](docs/access-control.md): per-client credentials and permissions
- [Private audience readers](docs/private-readers.md): scoped read mode for managed memory deployments
- [Upgrading](docs/upgrading.md): the `upgrade` command and recovery
- [Semantic runtime](docs/semantic-runtime/README.md): daemon contracts, compatibility and resource limits
- [Contributing](CONTRIBUTING.md): development and architecture

## License

[MIT](LICENSE). For suspected vulnerabilities, follow the [security reporting policy](SECURITY.md).
