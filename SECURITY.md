# Security & Permissions

Portal runs on **your** computer. You control what any connecting being can do.

## Principle

Town-Client defaults to supervised access. Standalone Portal defaults to full access. Check the effective mode before connecting a Being.

## Three Layers of Control

### 1. Token Auth — Who can connect

```toml
# portal.toml
token = "your-secret-token"
```

Or via environment variable:
```bash
export PORTAL_TOKEN="your-secret-token"
```

- No token = open access (only use on trusted networks)
- Token is checked on every new TCP connection during `initialize`
- One token per Portal instance — one Portal per being is the expected pattern

### 2. Tool Switches — What classes of actions are allowed

```toml
[tools]
exec = true          # Shell command execution
file = true          # File read/write/list
web_fetch = true     # HTTP requests from your machine
```

Set any to `false` to completely disable that tool category. A being cannot call a disabled tool — the request is rejected before execution.

### 3. Sandboxing — How deep each action can reach

#### Filesystem Sandbox

```toml
# Default directory for relative paths
workspace = "/home/me/workspace"

# Or in the [security] section:
[security]
workspace_root = "/home/me/workspace"
max_file_size = 10485760  # 10MB (default)
```

- **Supervised** allows ordinary workspace reads. Outside reads, directory listings and searches require per-call consent, as do sensitive reads and all file mutations. Missing approval fails closed. Paths are resolved again after consent. Recursive searches skip nested links and protected files.
- **Read-only** rejects outside access and mutations. **Full access** permits host access subject to OS permissions.
- Desktop reserves its legacy Town pairing files in the active profile. File tools cannot change them, including with full access. On macOS, foreground and background shell commands and their descendants also run with a Seatbelt rule protecting those files. This restriction does not cover independent processes outside Portal.
- For Desktop tools, approval covers only this invocation. A listed tool or a provided scene ID cannot grant more access.

#### Exec Sandbox

```toml
[security]
exec_allowlist = ["ls", "cat", "grep", "python3", "node"]
```

- When set, only listed commands can be executed
- When not set, any command is allowed (still runs as your user, not root)
- All commands run in the workspace directory by default

#### Max File Size

Prevents a being from writing unreasonably large files:
```toml
[security]
max_file_size = 5242880  # 5MB
```

## What Portal Cannot Do

- **Cannot reuse a supervised file grant** for another request or another canonical target
- **Cannot escalate privileges** — runs as your user, never as root
- **Configuration changes** can take effect on restart. Protect the configuration and local Desktop credentials.
- **Cannot bypass tool switches** — disabled tools don't exist in the tool list
- **Cannot see other computers** — Portal only exposes the machine it runs on

## Recommended Setup

### For a trusted being (e.g., your own)

```toml
name = "my-portal"
bind = "0.0.0.0:9100"
workspace = "/home/me/projects"
token = "a-strong-random-token"

[tools]
exec = true
file = true
web_fetch = true
```

### For a visiting being (someone else's)

```toml
name = "guest-portal"
bind = "0.0.0.0:9200"
workspace = "/home/me/guest-workspace"
token = "one-time-guest-token"

[tools]
exec = false          # No shell access
file = true           # Ordinary workspace reads only in read-only mode
web_fetch = false     # No network access from your machine

[security]
permission_mode = "read-only"
max_file_size = 1048576  # 1MB
```

### For maximum restriction

```toml
[tools]
exec = false
file = true
web_fetch = false

[security]
permission_mode = "read-only"
workspace_root = "/tmp/portal-sandbox"
max_file_size = 102400  # 100KB
```

## Future Directions

- **Per-being permissions**: Different tokens → different permission sets
- **Audit logging**: Persistent record of every tool call
- **Exec allowlist patterns**: Glob/regex matching, not just exact command names
- **Rate limiting**: Cap tool calls per minute

## Reporting Issues

If you find a security vulnerability, please report it to: security@d5render.com
