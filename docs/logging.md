# Runtime logging

Portal defaults to `info`. Set `RUST_LOG=heart_portal=debug` temporarily for
troubleshooting; protocol bodies are not needed for normal diagnostics. ANSI
colors are disabled for redirected output, or when `NO_COLOR` is present.

Relay connection logs include engine version and PID at startup, an attempt
number on each session, completed TCP/WebSocket stages, failed-session elapsed
time, and the actual retry delay including jitter. A rejected application
handshake records only `code`, `message`, or `error` text (including an error
object's `code`/`message`), redacted before truncation to 512 characters. The
current credential, credential assignments and URLs are removed; raw handshake
and response objects are never logged. Missing reasons appear as
`reason_not_provided` and require relay-side logs to explain the rejection.

## Relay disconnects

After the WebSocket upgrade, look for `relay disconnected` under the session
PID and attempt number. For a local disconnect, `reason` matches the Close
frame text. Portal sends only fixed labels, with diagnostic details kept local.

| Reason | Meaning |
| --- | --- |
| `shutdown` | Graceful stop or controlled restart (1000). |
| `heartbeat_timeout` | No incoming frame for more than 90 seconds, checked every 15 seconds. |
| `recv_bridge_closed` | Portal could no longer write incoming messages to MCP. |
| `send_bridge_closed` | The outgoing MCP stream or handler ended. |
| `error:handshake_send_timeout` | Sending the initial JSON took over 10 seconds. |
| `error:handshake_response_timeout` | No response arrived within 10 seconds after sending the JSON. |
| `error:handshake_rejected` | The relay explicitly rejected the handshake. |
| Other `error:<type>` | The named operation failed, for example `error:ws_receive` or `error:heartbeat_write_timeout`. |
| `peer_close` | The relay initiated closure. Portal flushes the protocol reply and logs only the peer code. This label is local. |

Portal uses private code 4000 for local failures. The close attempt has a
one-second limit. `close_status=flushed` indicates a local flush, without
confirmation of receipt. A broken transport may yield `failed` or `timeout`.
An aborted process or a failed WebSocket upgrade cannot send a Close frame.

## Log volume and rotation

Kit scans still run every five seconds. Unchanged validation/conflict warnings
are suppressed across successful scans. A changed or recurring problem is
reported again, and resolved problems generate an INFO event. Repeated failures
of the background scan itself are also suppressed until the error changes or the
scan recovers. State resets when Portal restarts.

On macOS, stdout redirected to a regular file (including legacy launchd logs)
is automatically managed by the runtime logger. The macOS launch scripts also
set `HEART_PORTAL_LOG_FILE` explicitly. This variable can select a log file on
other platforms; the parent directory must already exist. Terminal output and
supervisor pipes retain their streaming behavior when the variable is unset.

Managed tracing logs rotate during execution at 10 MiB, retaining the active
file and one `.previous` generation. A single oversized write is capped at
10 MiB. The existing log exporter includes both files. On the first rotation,
a pre-existing oversized log is preserved as `.previous`; it is replaced on
the next rotation. Historical logs are not proactively deleted.

This limit applies to Portal tracing output. Raw child-process output, stderr,
and separate supervisor logs do not pass through this writer. Existing installed
launchers and binaries must be upgraded for the new behavior to take effect.
