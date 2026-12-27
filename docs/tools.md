# Tool reference

Local vaults expose 19 tools. [SFTP vaults](remote-vaults.md) expose the same set except `open_in_obsidian`. [Tool filtering](configuration.md#tool-filtering) can narrow the set.

All paths are relative to the vault root and use `/` separators.

Before relying on an optional argument, check that the connected server's
`tools/list` response includes it in that tool's `inputSchema`. Older versions
can ignore an unsupported option and still perform an edit or search the whole
vault. Tools that can change files reject unknown top-level arguments, including
on the read actions of `frontmatter` and `periodic`. Custom keys inside
frontmatter are allowed.

## Navigation

| Tool | Parameters | Description |
|------|-----------|-------------|
| `vault_list` | `path?`, `recursive?`, `glob?`, `format?`, `max_depth?`, `include_metadata?` | List files (`format: "list"`) or a tree view (`format: "tree"`) |
| `vault_info` | — | Vault statistics and passive [semantic indexing status](semantic-search.md#indexing-progress) |

Use `{"path":"Projects/Atlas","recursive":true}` to list a folder and its descendants. `vault_list` also accepts `dir` as an alias for `path` and rejects calls that supply both. Prefer `path` across versions. Older servers can ignore `dir` and list the vault root.

Globs match the full vault-relative path, even when you select a folder. To find `Plan.md` at any depth, use `"recursive":true` with `"glob":"**/Plan.md"`. A single `*` can match folder separators too.

`vault_list` returns a JSON string array by default. With `include_metadata: true` in list mode, each indexed Markdown note instead includes `path`, filename-stem `title`, `tags`, `size` and available filesystem timestamps from the index, without loading note bodies. Directories, non-Markdown files and unindexed or excluded notes remain path-only objects. Metadata is not supported in tree mode.

## Notes

| Tool | Parameters | Description |
|------|-----------|-------------|
| `note_read` | `path`, `expected_revision?`, `range?`, `max_bytes?` | Read a full note, or a revision-checked page of it |
| `note_read_many` | exactly one of `paths` or `dir`; `recursive?`, `glob?`, `max_files?`, `max_bytes?` | Read a bounded batch with per-path skip reasons |
| `note_create` | `path`, `content?`, `frontmatter?` | Create a new note |
| `note_write` | `path`, `content` | Replace the entire note or create it if missing |
| `note_insert` | `path`, `content`, `position?` | Append (`"end"`, default) or insert after frontmatter (`"beginning"`). Only appending can create a missing note |
| `note_patch` | `path`, `operation`, `target_type`, `target`, `content` | Patch a heading section, block reference or frontmatter field |
| `note_delete` | `path`, `confirm` | Permanently delete a file, symlink or empty folder (requires `confirm: true`) |
| `note_move` | `from`, `to` | Move or rename a note |

`note_read_many` preserves explicit path order, or uses sorted directory order. Directory reads are non-recursive by default. It inspects 20 files and returns up to 65,536 content bytes by default, with hard caps of 100 files and 262,144 content bytes. `max_bytes` counts only the UTF-8 bytes of returned note content. The response includes `notes`, bounded `skipped` details (at most 100), the total `skipped_count`, and `content_bytes`. Oversized notes are skipped, even when first, and can be read individually with `note_read`. The typed result is emitted as both `structuredContent` and compatibility JSON text.

For `note_insert`, include any line breaks you want to add. If a note ends at the closing frontmatter `---` without a final newline, start the inserted text with a line break so the delimiter stays on its own line.

For `note_patch`, use heading text such as `"Log"` or a heading from `note_inspect` such as `"## Log"`. To distinguish repeated headings, use a path such as `"February::Log"`. Each name must be unique within its parent section. A name must identify the same section whether the leading `#` marks are part of the name or heading syntax. If `"## Log"` is ambiguous between `# ## Log` and `## Log`, use `"# ## Log"` for the first section or `"Log"` for the second. A literal heading such as `"job::enqueue"` works if the same target does not also identify a nested section. Block edits use the first matching block ID outside code and frontmatter. Give each block a unique ID.

Inspection includes headings inside lists, block quotes and callouts. Patching one of those headings, or appending to or replacing a section that ends inside one of those blocks, also returns an error.

## Search

| Tool | Parameters | Description |
|------|-----------|-------------|
| `search_text` | `query`, `fuzzy?`, `fields?`, `context_length?`, `max_results?`, `max_matches_per_file?`, `group_matches?` | BM25 full-text search with stemming |
| `search_semantic` | `query`, `top_k?`, `include_content?`, `lexical_prefetch?`, `alpha?` | Search by meaning. Check [coverage](semantic-search.md#reading-results) for notes missing from the semantic index. |
| `search_regex` | `pattern`, `context_length?`, `max_results?`, `max_matches_per_file?`, `group_matches?` | Regex pattern search |
| `search_metadata` | `type`, `tag?`, `include_nested?`, `field?`, `value?`, `operator?` | Find by tag (`type: "tag"`) or frontmatter (`type: "frontmatter"`) |

For a question such as “Why doesn't my cache expire?”, try `{"query":"cache expire","context_length":0,"max_results":5}` and read the best matches. Indexed search interprets punctuation such as apostrophes, parentheses and colons as part of the query syntax. For an exact string, escape regex characters and use `search_regex`.

`search_text` uses an in-memory [Tantivy](https://github.com/quickwit-oss/tantivy) index, built at startup and kept current as files change.
Tantivy 0.27 changes how English words are stemmed. For example, a search for `organizational` can now also find `organization` and `organize`.

- **Stemming:** "deploy" matches "deployment", "deployed" and "deploying".
- **Field boosts:** title 5x, tags 4x, headings 3x, frontmatter 2x, body 1x.
- `fuzzy: true` allows one edit in indexed text terms. Stemming can turn a single typo into a larger difference.
- `fields: ["title"]` searches titles for plain terms. An explicit qualifier such as `body:handover` still searches the body.
- Results include scores, snippets and character offsets for literal matches in the raw note. Stemming or fuzzy matching can return a score without a snippet.

With the [full-text index](configuration.md#environment-variables) disabled, `search_text` looks for the literal query in raw note content, ignoring case. It ignores `fields` and `fuzzy`.

In text fields, ranked snippets highlight positive terms case-insensitively. For example, `red AND blue` highlights `red` and `blue`. Operators and excluded terms produce no matches of their own. A quoted phrase such as `"red, blue"` must occur with the same punctuation and spacing to produce a snippet.

Scores and ordering can change when the index is rebuilt. For exclusions, prefer `apple NOT orange` over `apple AND (* NOT orange)`. A proximity query such as `"red blue green"~1` can also match different notes after a rebuild. Use `"red blue green"` for adjacent terms or `search_regex` for literal source text.

With `tags` in `fields`, the tag search treats each word as an alternative tag, including `AND` or `NOT`. For example, `red AND blue` can also find `#and`. For an exact tag, call `search_metadata` with `{"type":"tag","tag":"red","include_nested":false}`.

`search_text` and `search_regex` return up to `max_results` files (default 20, maximum 200). Set `max_matches_per_file` to a positive integer to select the first N matches in source order in each file. For example, `{"query":"deploy","max_matches_per_file":2}` keeps the first two literal matches per file without changing the ranking.

`context_length` adds characters on each side of the match (default 100, maximum 2,000). At zero, ranked text search returns scores with empty `matches` arrays. Regex and unranked text searches retain the matched text.

Set `group_matches: true` to share context when consecutive snippets overlap or touch in the source. The first match keeps its usual fields. Each later match appears in `also`, in source order. Each `line` is zero-based in the original note. Both `match_start` and `match_end` count Unicode scalar values from the start of the shared context, with the end excluded. Single matches omit `also`. Grouping is off by default and has no effect at zero context. When at least one context is shared, the text response uses compact JSON. Other responses keep their usual indentation.

For example, `{"pattern":"red","group_matches":true}` on a note containing `red and red` returns one entry in `matches`.

```json
{"line":0,"context":"red and red","match_start":0,"match_end":3,"also":[{"line":0,"match_start":8,"match_end":11}]}
```

In local vaults without reader restrictions, regex and unranked text searches skip notes deleted after indexing. Ranked search can still return their scores without snippets. If a required read encounters a permission error or invalid UTF-8, the call fails with `error.data.code` set to `storage_error` and the vault-relative path in `error.data.path`.

Both tools apply `max_matches_per_file` and the response limits before grouping. A call can return up to 16,384 matches and 4 MiB of UTF-8 context across all selected files. Each snippet counts its full text, including the match and any overlap with other snippets. Exceeding either limit fails the whole call with `INVALID_PARAMS` and `error.data.code` set to `search_result_limit`. Narrow the query or reduce the number or size of snippets.

| Need | Tool |
|------|------|
| Known keyword or phrase | `search_text` |
| Keyword with a possible typo | `search_text` with `fuzzy: true` |
| Notes about a concept | `search_semantic` |
| Lexical candidates reranked by meaning | `search_semantic` with `lexical_prefetch: true` |
| Structural pattern (URLs, IDs) | `search_regex` |
| Tag or frontmatter value | `search_metadata` |

Indexed search uses words and omits tokens of 40 UTF-8 bytes or more. For text inside a longer word, a long identifier or punctuation such as `C++`, use `search_regex`. Supply a Rust regex without surrounding slashes and escape any special characters. These examples limit each note to one match.

```json
{"pattern":"資料室","max_results":3,"max_matches_per_file":1}
```

```json
{"pattern":"(?i:C\\+\\+)","max_results":3,"max_matches_per_file":1}
```

Regex search scans note content and can require remote reads on SFTP. Accents and different Unicode spellings can affect both searches.

## Inspection and frontmatter

| Tool | Parameters | Description |
|------|-----------|-------------|
| `note_inspect` | `path`, `view?`, `fields?`, `expected_revision?`, `heading_offset?`, `max_headings?`, `max_bytes?` | Metadata, candidate patch targets, or a bounded revision-checked heading list |
| `frontmatter` | `action`, `path`, `key?`, `value?` | Get (`"get"`), set (`"set"`) or remove (`"remove"`) frontmatter fields |

Frontmatter uses a pair of unindented `---` lines at the start of a note, optionally after a UTF-8 byte order mark (BOM). An indented `---` inside a multiline value belongs to that value. Field edits serialize the YAML again, which can change formatting and remove comments. Removing the last field keeps empty delimiters when the body could be mistaken for frontmatter or its first character could become a leading BOM.

Raw reads, revisions and byte offsets include the three bytes of a leading BOM. Field edits, inserts and patches preserve it. A full `note_write` replaces all bytes, so include the BOM in the new content to keep it.

Property names are strings, including names such as `2026`. The `targets` view of `note_inspect` lists them in source order. If the mapping is invalid or property names repeat, inspection still lists headings and block IDs but leaves the property list empty.

In nested mappings, quote keys that YAML would treat as numbers, Booleans or null. Edits reject duplicate names and nested non-string keys before writing. JSON reads show nonfinite YAML numbers such as `.inf` as `null`. Editing a different field preserves those numbers in the file.

## Graph and periodic notes

| Tool | Parameters | Description |
|------|-----------|-------------|
| `wikilinks` | `query`, `path?` | Backlinks, outgoing, broken or orphans (`query: "backlinks"/"outgoing"/"broken"/"orphans"`) |
| `periodic` | `action`, `period`, `date?`, `content?`, `limit?` | Get, create or list daily, weekly, monthly, quarterly or yearly notes (`action: "get"/"create"/"list"`) |

`wikilinks` resolves targets against the indexed Markdown notes visible to the caller. A `broken` result means the target did not resolve to one such note. An ambiguous name, a skipped note or an existing attachment can all appear here. For example, check `![[Diagram.canvas]]` with `vault_list` and `{"glob":"*.canvas","recursive":true}` before suggesting a repair. A resolved note can still lack the linked heading or block.

`periodic` reads Obsidian's daily-notes and Periodic Notes plugin configuration, including date formats, folders and templates. Pass `date` as `YYYY-MM-DD`, for example `2026-04-03`.

Use `YYYY/[Q]Q/YYYY-MM-DD` to group daily notes by year and quarter. With the folder `Journal`, `2026-04-03` goes to `Journal/2026/Q2/2026-04-03.md`. The list uses the dates in the configured paths and returns the newest first.

Keep the month in calendar dates. With `YYYY-[Q]Q-DD`, April 4 and May 4 share a filename and May 31 can be missing from the list.

Templates can use `{{title}}`, `{{date}}`, `{{date:YYYY-MM-DD}}`, `{{time}}` and `{{time:HH:mm:ss}}`. Date variables use the requested day, which defaults to the server's local day. Time variables use the server's current local clock, including when you create a note for another day. Supply `content` to skip the template.

The server supports a subset of Moment.js formats. Use `GGGG-[W]WW` for ISO week numbers across year boundaries. For a week without a weekday, the list sorts by Monday or the first day that matches the calendar folders in the path. The default `gggg-[W]ww` also follows ISO weeks here, which can differ from Obsidian's locale settings. Check existing filenames if you use short tokens. The server writes four digits for `GG` and `gg`, and two for `W` and `w`.

## Utility

| Tool | Parameters | Description |
|------|-----------|-------------|
| `open_in_obsidian` | `path`, `new_leaf?` | Open a note in Obsidian through an `obsidian://` URI |

`open_in_obsidian` starts the system handler for an [Obsidian URI](https://obsidian.md/help/uri) on the server's desktop. The reply confirms that the launcher started. Obsidian must recognize the local vault name. Set `new_leaf: true` to request a split tab group. SFTP sources and authenticated clients cannot launch the app.

## Expanding search results

Semantic results identify their evidence by byte range within an exact note revision. To read more context:

1. Call `note_read` with `expected_revision` set to the hit's `source_revision` and `range` set to its `evidence.section_range` (or `evidence.range`). A range is `{ "start_byte": 100, "end_byte": 500 }` and requires the expected revision.
2. The result contains `content`, `source_revision`, `source_bytes`, `requested_range`, `returned_range` and, if unfinished, `next_range`. Continue with the same revision and `next_range`.
3. For other sections, call `note_inspect` with `fields: ["headings"]` and the revision. It returns heading and parent ordinals, display text, raw heading and section ranges, the revision, and `next_heading_offset`.

A revision mismatch is an explicit source-changed error, never an offset adjustment. Whole-section or full-note reading is still needed when an answer depends on surrounding rules or distant exceptions.

Ranged reads return 65,536 content bytes by default and at most 262,144. `max_bytes` alone starts a bounded full-note read and establishes its revision; `expected_revision` alone performs a complete checked read. Revision-checked reads support raw notes up to 16 MiB. A plain `{path}` read returns the complete raw Markdown.

Heading lists return 100 headings and 65,536 serialized bytes by default, capped at 1,000 headings and 262,144 bytes. The first page can establish the revision; later offsets require it. A very long heading has a truncated display preview but complete source locators.

Budgets count content bytes, not the total MCP response size.

## Output format

Check for both a JSON-RPC `error` and a tool result with `isError: true` before reading `structuredContent`. An empty `results` array signals a successful search with no hits.

Every tool advertises an object-shaped `outputSchema`. Successful calls return matching `structuredContent` alongside the text output. Full note reads return Markdown, searches and listings return JSON arrays, and writes return confirmation messages. Revision and range reads also emit their typed page as JSON text, so text-only clients see revision and continuation metadata.

Structured results use `content` for text, `results` for collections and `message` for confirmations. `vault_info`, `note_inspect` and `note_read_many` keep their domain-specific fields; `periodic` includes an `action` discriminator.

`frontmatter` returns `{ "action": "get", "frontmatter": ... }`, with `null` when frontmatter is absent, or `{ "action": "set" | "remove", "message": ... }`. Clients that consumed the earlier bare structured frontmatter object must read `structuredContent.frontmatter`; the JSON text response is unchanged.

Tools advertise read-only, destructive, idempotent and open-world annotations. Mixed-action tools use conservative annotations covering every action: `frontmatter` is destructive and `periodic` can create notes. `search_semantic` is open-world because it may call an external embedding API. Annotations describe behavior; tool filtering and path validation enforce access. After upgrading, refresh the connected app in ChatGPT to reload tool schemas and annotations.

## Behavior details

- File and scan timestamps use RFC 3339 in UTC. Fractional seconds can omit trailing zeros. Compare the parsed instants if the representation matters.
- After a system time zone change, the server can use the previous zone for up to five minutes. Restart the server to use the new zone immediately.
- Periodic listings skip paths that do not match the calendar format. Use four digits for `YYYY`. Signed or expanded years such as `+002026` and out-of-range Unix timestamps can appear differently in lists after upgrading. You can still read these files by path.
- Cooperating servers use native writer locks for existing local notes. On Unix, updating these notes requires a filesystem that supports advisory locks. A busy file returns `storage_error` with `kind: "conflict"` and `outcome: "not_dispatched"`. A note that changed during an edit can return `source_changed`. Read it again before editing. Concurrent creation, moves, deletion, external editors and sync tools can still interfere. A later `note_write` can replace the whole note.
- Local edits write to the opened file in place. Unix file size limits are checked before creation or truncation. Other I/O failures can leave a partial note. When `error.data.outcome` is `unknown`, inspect the destination before retrying. When it is `committed`, the change reached the filesystem but the index update failed. Do not repeat the edit.
- Listings and indexes expose paths that MCP clients can address. On Unix, discovery skips a filename containing a literal backslash and logs its path. A real note at the corresponding directory path keeps its own identity.
- `note_move` checks that the source is a regular file before creating destination directories, and refuses to overwrite an existing destination. On macOS and Linux the check and the atomic rename are separate kernel operations: if an external editor replaces the file with a directory in between, the move can rename that directory within the vault.
- Moving a note symlink moves the link itself. A relative link can be renamed within its directory; moving it to another directory would change where its target resolves, so that returns an error. Absolute links to notes inside the vault can move across directories.
- `note_delete` removes the entry directly. It does not use Obsidian's trash settings. To keep a note for review, move it with `note_move` and record its original path. A move can break links or change which note they resolve to.
- Deleting a note symlink removes the link, even when its target is missing. Links to existing targets outside the vault return a path error.
