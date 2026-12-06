# Clients and transports

`obsidian-mcp` speaks MCP over stdio or Streamable HTTP. Both transports are always compiled in, and both work with local and [SFTP](remote-vaults.md) vaults.

| Transport | Process model | Use when |
|-----------|---------------|----------|
| stdio (default) | The client launches one server process per connection | Your MCP client manages the server process |
| Streamable HTTP | One persistent server shared by many clients | Several agents (IDE, CLI, headless, parallel sessions) use the same vault |

An HTTP server shares one filesystem watcher, one BM25 index and one embedding coordinator across all connected clients. Separate stdio processes each build their own.

Each process serves one vault. To expose several vaults, run one server entry per vault, with distinct ports for HTTP.

## stdio

```sh
obsidian-mcp /path/to/vault
```

The vault can also be supplied through `OBSIDIAN_VAULT_PATH`. A positional argument takes precedence.

### Cursor and Claude Desktop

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

Config file locations:

- Cursor: `~/.cursor/mcp.json`
- Claude Desktop on macOS: `~/Library/Application Support/Claude/claude_desktop_config.json`
- Claude Desktop on Windows: `%APPDATA%\Claude\claude_desktop_config.json`

Add environment settings under an `env` object. See [Configuration](configuration.md).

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

# Background: daemonizes, then the parent exits
obsidian-mcp serve /path/to/vault
```

The server listens on `http://127.0.0.1:37842`. MCP is served at `/mcp` and a health check at `/health`. Change the address with flags or environment variables:

```sh
obsidian-mcp --http --port 9000 --host 0.0.0.0 /path/to/vault
OBSIDIAN_TRANSPORT=http OBSIDIAN_HTTP_PORT=9000 obsidian-mcp /path/to/vault
```

Foreground `--http --port 0` lets the operating system assign a port and reports the bound address in the listening log event.

Point clients at the endpoint:

```json
{
  "mcpServers": {
    "obsidian": {
      "url": "http://127.0.0.1:37842/mcp"
    }
  }
}
```

```sh
claude mcp add --transport http obsidian http://127.0.0.1:37842/mcp
```

To give each client its own credential and folder permissions, see [Authenticated clients](access-control.md).

### Protocol versions

The endpoint supports `server/discover` and stateless tool requests with protocol `2026-07-28`, plus the legacy `initialize` and session flow used by `2025-11-25` clients.
Modern requests carry the protocol version and client metadata on each call.
Reverse proxies must preserve the MCP headers and use a `Host` allowed by the server.

A stdio client may probe `server/discover` and then select the legacy lifecycle with `initialize` on the same connection.
Discovery alone does not require later legacy requests to carry modern per-request metadata.

### Allowed HTTP hosts

The MCP endpoint accepts loopback hosts by default.
To connect by a DNS name, set `OBSIDIAN_HTTP_ALLOWED_HOSTS` on the server with the names clients actually send.
For example, a containerized instance listening on all IPv6 interfaces can accept its Kubernetes Service hostname:

```sh
OBSIDIAN_HTTP_ALLOWED_HOSTS=obsidian-mcp.notes.svc.cluster.local:37842 \
  obsidian-mcp --http --host :: /path/to/vault
```

List multiple hosts separated by commas.
Enclose IPv6 addresses in brackets.
**Include the port to restrict the match to that port.**

The setting adds hosts to the loopback defaults and leaves Origin validation unchanged.

### Managing a background server

```sh
obsidian-mcp serve /path/to/vault    # Start in the background
obsidian-mcp stop                    # Stop the server on the default port
obsidian-mcp stop --port 9000        # Stop the server on a specific port
obsidian-mcp restart /path/to/vault  # Stop, then start (picks up a new binary)
```

`serve` and `restart` log to:

- **macOS:** `~/Library/Logs/obsidian-mcp.log`
- **Linux:** `$XDG_STATE_HOME/obsidian-mcp/obsidian-mcp.log`, or `~/.local/state/obsidian-mcp/obsidian-mcp.log` when `XDG_STATE_HOME` is unset
- **Windows:** `%LOCALAPPDATA%/obsidian-mcp/obsidian-mcp.log`

`serve` and `restart` require a fixed port. They verify that the new child owns a healthy listener, polling `/health` for up to 15 seconds, before reporting success. Startup errors include the log path.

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
