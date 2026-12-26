# Private audience readers

Private audience isolation is an optional, disabled-by-default read mode for a managed memory deployment. It is separate from, and cannot be combined with, [authenticated clients](access-control.md).

## Requirements

Enable it by setting both `OBSIDIAN_MEMORY_AUTHORIZER_URL` and `OBSIDIAN_MEMORY_KEY_FILE` (see [Configuration](configuration.md#private-audience-readers)), with `OBSIDIAN_SEMANTIC_MODE=local`.

- The reader must use a local vault and HTTP bound to loopback.
- The authorizer must be `http://127.0.0.1:<port>/vault/memory/authorize` (or IPv6 loopback).
- The key must be an absolute regular file, readable only by its owner and optionally its group.

This mode always restricts MCP to read tools. Private readers reject `auto` and `daemon` semantic ownership at startup, so an unscoped pre-existing daemon cannot ingest their source. Ordinary unscoped clients keep all supported ownership modes. Combining SFTP with private-memory authorization is rejected before the source is opened.

## Authorization

Send exactly one `Authorization: Bearer <opaque-grant>` header with every MCP request, including legacy session requests. Send at most one `Mcp-Session-Id` header. The reader rejects repeated or comma-separated values before it contacts the authorizer.

The reader checks the grant on every request with the local authorizer using `X-Vault-Key` and JSON `{"version":1,"token":"<opaque-grant>"}`. Requests fail if the authorizer is unavailable.

The authorizer must return version 1 with `tenant_id`, `star_label`, `workspace_id`, `audience_kind` (`channel` or `dm`), `audience_id`, `purpose` (`conversation`, `reflection` or `operator`), a path-safe `scope_id`, `allowed_prefixes`, and numeric Unix-seconds `expires_at`.

If the grant expires before the response starts, the reader returns HTTP 401. If it expires during a stream, the reader blocks further frames and interrupts the stream. Discard incomplete responses and reconnect with a valid grant.

The reader admits up to 1,024 legacy sessions. At capacity, new legacy handshakes return HTTP 503. Existing sessions and stateless calls continue. Close unused sessions with an authenticated `DELETE /mcp` and the session ID.

## Visible notes

Allowed paths are relative CODE directories ending in `/`, or exact `.md` files, and must contain the scope ID as a path component. Conversation grants cannot include Capture. Notes must carry matching tenant, bot, workspace and audience frontmatter; unclassified notes are inaccessible.

Listings show only indexed notes and their parent directories. Use the exact spelling returned by the parent listing, including case and Unicode normalization. A directory without a visible note returns the same error as a missing directory. Links in a visible note retain their original text. Resolution, backlinks, orphan detection and vault statistics use the visible notes. `vault_info` omits host paths, exclusion patterns and source-wide indexing progress. Periodic listings are unavailable to private readers, including Rust callers.

Text and hybrid searches build a temporary lexical index from the audience’s current notes. This adds work per query and keeps other audiences out of BM25 scores. Scoped semantic results require a matching current source revision.

Direct reads check the requested path, the native entry, the resolved target and the origin of the returned bytes. Files with multiple hard links are ineligible. A bounded read that cannot verify the origin returns the same error as a missing note. Batch reads check up to 16 MiB per note to establish origin before reporting a content budget limit. Replacing an indexed note with a link does not add the target to the index.

## Semantic indexing

Private indexing admits only schema `slack-code/1` notes marked `sensitivity: normal`, with valid origin metadata and their matching audience directory under active Organize sections, Express Skills, or exact Distill brief/index files. Raw Capture, review material, inferred bullets and unclassified notes never reach the embedding provider.

Direct scoped reads also require this schema and normal sensitivity. A selected reflection grant can read its own raw Capture without adding it to the provider corpus.

## Health

The local `/health` endpoint remains available to operators. It reports `memory_scope_v1` and `memory_authorization_required`, along with source-wide indexing readiness; it is not an audience-scoped MCP endpoint.
