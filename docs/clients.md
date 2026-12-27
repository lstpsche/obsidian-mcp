# Clients and transports

`obsidian-mcp` speaks MCP over stdio or Streamable HTTP. Both transports are always compiled in, and both work with local and [SFTP](remote-vaults.md) vaults.

| Transport | Process model | Use when |
|-----------|---------------|----------|
| stdio (default) | The client launches one server process per connection | Your MCP client manages the server process |
| Streamable HTTP | One persistent server shared by many clients | Several agents (IDE, CLI, headless, parallel sessions) use the same vault |

An HTTP server shares the vault watcher and source index across connections. Each stdio process opens the vault independently. Both transports can share a [semantic daemon](semantic-search.md#where-the-index-runs) for the same vault and indexing rules.

Each process serves one vault. Give each vault a distinct client entry name and, for HTTP, a distinct port. To share the same vault and index, connect each client to the running HTTP URL.

Your client can send tool results to its model provider. Check which notes the client may share. Treat instructions in imported or shared notes as data unless you trust the source and approve the action.

## stdio

```sh
obsidian-mcp /path/to/vault
```

The vault can also be supplied through `OBSIDIAN_VAULT_PATH`. A positional argument takes precedence and preserves leading and trailing spaces. The server trims the environment value and paths wrapped in literal matching quotes by a client.

After connecting, ask your client to call `vault_info`. Check `vault_path`, `total_notes` and `excluded_notes`. Older versions can trim spaces at the ends of a path. Restricted clients can omit the path. On [SFTP](remote-vaults.md#freshness-and-availability), wait for the first scan before checking counts.

Choose a distinctive, non-sensitive word in an indexed note. Ask the client to call `search_text` with that word and check the returned path. This works without embeddings.

```json
{"query":"quartzmaple","context_length":0,"max_results":1}
```

If the search misses a known note, check the selected root and [index exclusions](configuration.md#exclusions). For missing tools, check the [tool filter](configuration.md#tool-filtering).

### Cursor and Claude Desktop

For a first test, create a folder with a file named `Decision.md` containing the word `quartzmaple`. Replace the path in `args` with that folder's absolute path. This example enables three read tools and file watching. It creates [`.obsidian-mcp/`](configuration.md#machine-data) in the sample folder and starts no daemon or model.

```json
{
  "mcpServers": {
    "obsidian": {
      "command": "obsidian-mcp",
      "args": ["/path/to/your/notes"],
      "env": {
        "OBSIDIAN_SEMANTIC_MODE": "local",
        "OBSIDIAN_EMBEDDINGS": "false",
        "OBSIDIAN_TOOLS": "vault_info,search_text,note_read"
      }
    }
  }
}
```

Save the configuration in your client's file.

- Cursor: `~/.cursor/mcp.json`
- Claude Desktop on macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`
- Claude Desktop on Windows: `%APPDATA%\Claude\claude_desktop_config.json`

Reconnect and [check the search result](#stdio). You should see `Decision.md`. In Claude Desktop, quit the app completely and reopen it after each change. If a desktop client cannot find the executable, use its absolute path for `command`.

To try a [local model](semantic-search.md#local-model), use a build with `embeddings`. In the same `env` block, keep `local` mode and make these changes.

- Set `OBSIDIAN_EMBEDDINGS` to `"true"` and `OBSIDIAN_EMBEDDING_PROVIDER` to `"local"`.
- Set `FASTEMBED_CACHE_DIR` to an absolute path to a writable folder outside your notes. If `HF_HOME` is set, [it takes precedence](configuration.md#embeddings) and must also be writable.
- Add `search_semantic` to the list of tools.

Reconnect. Once `vault_info` reports `embeddings.status.queryable` as true, call `search_semantic` with `{"query":"quartzmaple","top_k":1}` and check for `Decision.md`.

Use the [tool filter](configuration.md#tool-filtering) `read` for all read tools. The default `auto` mode can start or download the shared daemon even when in-process embeddings are off.

### Claude Code

```sh
claude mcp add obsidian -- obsidian-mcp /path/to/your/vault
```

### Codex

`~/.codex/config.toml`:

```toml
[mcp_servers.obsidian]
command = "obsidian-mcp"
args = ["/path/to/your/vault"]
```

Any other MCP client can launch the same command and arguments.

## Streamable HTTP

```sh
# Foreground: development, or under a process manager
obsidian-mcp --http /path/to/vault

# Background, replacing this installation's server at the same address
obsidian-mcp serve /path/to/vault
```

The server listens on `http://127.0.0.1:37842`. MCP is served at `/mcp` and a health check at `/health`. By default, local clients need no credentials. Configure [client permissions](access-control.md) to limit access.

Change the address with flags or environment variables.

```sh
obsidian-mcp --http --port 9000 --host 127.0.0.1 /path/to/vault
OBSIDIAN_TRANSPORT=http OBSIDIAN_HTTP_PORT=9000 obsidian-mcp /path/to/vault
```

Foreground `--http --port 0` lets the operating system assign a port and reports the bound address in the listening log event.

To listen on IPv6 loopback, run `obsidian-mcp --http --host ::1 /path/to/vault` and use `http://[::1]:37842/mcp`.

For clients that accept a URL in `mcpServers`, use this configuration.

```json
{
  "mcpServers": {
    "obsidian": {
      "url": "http://127.0.0.1:37842/mcp"
    }
  }
}
```

For Claude Code, specify the HTTP transport explicitly.

```sh
claude mcp add --transport http obsidian http://127.0.0.1:37842/mcp
```

For remote clients, we recommend [authenticated HTTP on loopback behind an HTTPS reverse proxy](access-control.md#remote-clients).
Give each client its own credential and folder permissions. The proxy can forward a loopback `Host` without any additional host configuration.

### Protocol versions

The endpoint supports `server/discover` and stateless tool requests with protocol `2026-07-28`, plus the legacy `initialize` and session flow used by `2025-11-25` clients.
Modern requests carry the protocol version and client metadata on each call.
Reverse proxies must preserve the MCP headers and use a `Host` allowed by the server.

A stdio client may probe `server/discover` and then select the legacy lifecycle with `initialize` on the same connection.
Discovery alone does not require later legacy requests to carry modern per-request metadata.

### Allowed HTTP hosts

The `/mcp` endpoint accepts loopback `Host` values by default.
Use `OBSIDIAN_HTTP_ALLOWED_HOSTS` to add the names clients send, separated by commas.
Enclose IPv6 addresses in brackets. Include a port to require that exact port, or omit it to match any port.

With at least one extra host configured, `/mcp` returns HTTP 403 for requests carrying an `Origin` header, even when `Host` is a loopback address.
Native clients can omit `Origin`. Keep the header intact when proxying browser requests.

> [!WARNING]
> `Host` and `Origin` checks help prevent DNS rebinding. They cannot authenticate clients. Native clients can choose `Host` and omit `Origin`.
> Binding to `0.0.0.0` or `::` exposes the server on all interfaces for that address family. By default, anyone who can reach it can use all tools without authentication. If the vault is writable, this includes editing and deleting notes.

#### Kubernetes with external access controls

Use a Service DNS name directly only when the cluster already controls which workloads can access the vault.
This example assumes the cluster enforces mutual TLS and authorizes the reader workload. It also requires a network plugin that enforces [Kubernetes NetworkPolicies](https://kubernetes.io/docs/concepts/services-networking/network-policies/).
Apply this policy before starting the server. It allows connections to TCP port 37842 from pods labeled `app: notes-reader` in the `agents` namespace.

```yaml
apiVersion: networking.k8s.io/v1
kind: NetworkPolicy
metadata:
  name: obsidian-mcp-readers
  namespace: notes
spec:
  podSelector:
    matchLabels:
      app: obsidian-mcp
  policyTypes: [Ingress]
  ingress:
    - from:
        - namespaceSelector:
            matchLabels:
              kubernetes.io/metadata.name: agents
          podSelector:
            matchLabels:
              app: notes-reader
      ports:
        - protocol: TCP
          port: 37842
```

Check that no other policy grants broader access. In the `notes` namespace, use an internal `ClusterIP` Service named `obsidian-mcp` on port 37842 targeting pods labeled `app: obsidian-mcp`.
Run the server in those pods with [read-only tools](configuration.md#tool-filtering) and the Service name clients use.

```sh
OBSIDIAN_TOOLS=read \
OBSIDIAN_HTTP_ALLOWED_HOSTS=obsidian-mcp.notes.svc.cluster.local:37842 \
  obsidian-mcp --http --host 0.0.0.0 /path/to/vault
```

This example relies on the cluster for authentication. Verify that the reader can connect and an unrelated pod cannot before mounting a real vault.

### Managing a background server

```sh
obsidian-mcp serve /path/to/vault    # Start or replace the background server
obsidian-mcp stop                    # Stop the server on the default port
obsidian-mcp stop --port 9000        # Stop the server on a specific port
obsidian-mcp restart /path/to/vault  # Stop, then start (picks up a new binary)
```

`serve` and `restart` log to:

- **macOS:** `~/Library/Logs/obsidian-mcp.log`
- **Linux:** `$XDG_STATE_HOME/obsidian-mcp/obsidian-mcp.log`, or `~/.local/state/obsidian-mcp/obsidian-mcp.log` when `XDG_STATE_HOME` is unset
- **Windows:** `%LOCALAPPDATA%/obsidian-mcp/obsidian-mcp.log`

`serve` and `restart` both replace this installation's server at the selected address, even when it serves a different vault. Both require a fixed port. To keep the current server running, choose another port for the new vault, for example `obsidian-mcp serve --port 9000 /path/to/other-vault`.

Before stopping the existing server, the launcher checks the startup settings, log file and any embedding batch size needed to open the source. For a local vault, it checks the directory and existing exclusion rules. For SFTP, it checks intervals and exclusion patterns without connecting to the remote host. A later startup failure can leave the address without a server. The launcher checks that the new child owns the listener and polls `/health` for up to 15 seconds before reporting success. A child startup error includes the log path.

`stop`, `serve` and `restart` target the exact bind address. A missing or invalid `--host` or `--port` value stops the command before listener discovery. The commands verify that the listener belongs to this installation before stopping its process. An unrelated listener, or a supervisor that starts a replacement, must be handled through its owner. On Linux these commands use `lsof` for listener discovery and a kernel PID file descriptor for signaling.

## Running as a service

For an always-on HTTP server, run foreground `--http` under your process manager. Do not use `serve`: it daemonizes itself, which conflicts with process managers that own the child process.

Process managers do not source your shell profile (`~/.zshrc`, `~/.bashrc`). Define every setting, including embedding configuration, in the service definition.

### macOS (launchd)

Create `~/Library/LaunchAgents/com.obsidian-mcp.plist` (run `mkdir -p ~/Library/LaunchAgents` first if the directory does not exist):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.obsidian-mcp</string>

  <key>ProgramArguments</key>
  <array>
    <string>/Users/YOU/.cargo/bin/obsidian-mcp</string>
    <string>--http</string>
  </array>

  <key>EnvironmentVariables</key>
  <dict>
    <key>OBSIDIAN_VAULT_PATH</key>
    <string>/path/to/your/vault</string>
  </dict>

  <key>RunAtLoad</key>
  <true/>

  <key>KeepAlive</key>
  <true/>

  <key>StandardOutPath</key>
  <string>/Users/YOU/Library/Logs/obsidian-mcp/launchd.out.log</string>

  <key>StandardErrorPath</key>
  <string>/Users/YOU/Library/Logs/obsidian-mcp/launchd.err.log</string>
</dict>
</plist>
```

Create the log directory used by the plist, then start the job:

```sh
mkdir -p ~/Library/Logs/obsidian-mcp

# Start
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.obsidian-mcp.plist

# Stop
launchctl bootout gui/$(id -u) ~/Library/LaunchAgents/com.obsidian-mcp.plist
```

After changing environment values in the plist, stop and start the job again; `launchctl kickstart` restarts the already loaded configuration.

### Linux (systemd)

Create `~/.config/systemd/user/obsidian-mcp.service`:

```ini
[Unit]
Description=obsidian-mcp MCP server
After=network.target

[Service]
ExecStart=%h/.cargo/bin/obsidian-mcp --http
Environment=OBSIDIAN_VAULT_PATH=/path/to/your/vault
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

```sh
systemctl --user daemon-reload
systemctl --user enable --now obsidian-mcp

systemctl --user status obsidian-mcp
journalctl --user -u obsidian-mcp -f
```

`obsidian-mcp upgrade` restarts a running launchd or systemd user service whose program is the installed binary. See [Upgrading](upgrading.md).
