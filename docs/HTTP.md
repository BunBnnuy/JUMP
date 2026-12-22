# JUMP MCP over HTTP on Windows (PowerShell launcher)

The opt-in Windows PowerShell 5.1 scripts in [`scripts/http/`](../scripts/http/) install, start,
stop, and uninstall a per-user JUMP HTTP server. They run the server at logon in the **current
user's interactive desktop session**, supervise it through Task Scheduler with restart-on-failure,
and keep the Bearer token and configuration private to that Windows user.

> **Transport prerequisite:** HTTP transport is a `jump.exe` feature. These scripts configure and
> launch the contract below; they do not add HTTP flags to a binary that lacks them and do not
> modify Rust source. Use a `jump.exe` build that implements the contract. Otherwise keep using
> the default stdio transport (`jump.exe mcp`).

JUMP controls a real desktop. A trusted client with HTTP access can execute CodeMode actions in the logged-in user's session according to `JUMP_PROFILE` (default and recommended starting point: `observe`). Use a standard user account and review [Security and trust](GUIDE.md#security-and-trust).

## Quick start (interactive Windows)

Run from the repository root in the target user's **interactive Windows PowerShell 5.1 desktop
session** (not a service/session 0 or a non-interactive task):

```powershell
# Install for the current user (no administrator rights), start now and at logon,
# and verify the server answers GET /health. Defaults: 127.0.0.1:8765/mcp, observe.
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\install.ps1 `
  -Executable .\target\release\jump.exe -Profile observe

# Read the token locally without echoing or logging it, then probe readiness.
$token = (Get-Content -Raw "$env:LOCALAPPDATA\JUMP\http\secrets\http-token").Trim()
Invoke-RestMethod 'http://127.0.0.1:8765/health'
Invoke-RestMethod 'http://127.0.0.1:8765/ready' -Headers @{ Authorization = "Bearer $token" }
```

`/health` is the unauthenticated static liveness probe (`200 {"status":"ok"}`). `/ready` requires
the single Bearer header and returns `200 {"status":"ready"}` only while the listener is accepting
requests with valid policy configuration; it returns `401` without valid auth and
`503 {"status":"draining"}` while draining or when policy configuration is invalid. Neither probe
checks the desktop or proves that screen capture/input is available. `help` in `observe` reports
Effective `JUMP_PROFILE`: `observe` and `Configuration: valid`; an invalid profile or allowlist makes
`/ready` return `503` and makes `execute` fail closed while `/health` stays `200`. Stop with
`scripts\http\stop.ps1` and remove the task/files with `scripts\http\uninstall.ps1`.

## Files and installed layout

Source scripts:

- [`scripts/http/install.ps1`](../scripts/http/install.ps1) - per-user install and initial start.
- [`scripts/http/start.ps1`](../scripts/http/start.ps1) - enable/start the Scheduled Task (and the
  hidden `-TaskMode` launcher invoked by Task Scheduler).
- [`scripts/http/stop.ps1`](../scripts/http/stop.ps1) - stop the server and disable the task.
- [`scripts/http/uninstall.ps1`](../scripts/http/uninstall.ps1) - remove the task and owned files.

Installed per-user layout:

```text
%LOCALAPPDATA%\JUMP\http\
  jump.exe                 copied Windows x64 binary (hash recorded)
  start.ps1                launcher / supervisor
  stop.ps1
  uninstall.ps1
  config.json              non-secret HTTP settings and binary SHA-256
  install-manifest.json    owned file paths and SHA-256 values
  secrets\
    http-token             random token, ACL-restricted, never printed
  logs\
    launcher.log           launcher lifecycle messages (no token)
    server.stdout.log
    server.stderr.log
  run\
    server.pid
    launcher.pid
```

The install root (`http\`) and its config, token, logs, PID files, and installed files have a
protected ACL with **only the current Windows user**. The shared `%LOCALAPPDATA%\JUMP` folder,
other JUMP versions, `apps-cache.json`, and saved flows are not modified.

## HTTP CLI and environment contract

The launcher runs this exact argument shape (with values from `config.json`; defaults shown):

```text
jump.exe mcp --transport http --host 127.0.0.1 --port 8765 --path /mcp --max-sessions 4 --session-timeout 900
```

It also injects these variables into the **launcher process environment only**, immediately before
starting `jump.exe`. The child inherits them; nothing is written to the persistent user/machine
environment and the launcher never reads `.env` or assumes automatic dotenv loading.

| Variable | Default / source | Purpose |
|---|---|---|
| `JUMP_TRANSPORT` | `http` | Select HTTP transport. |
| `JUMP_HTTP_HOST` | `127.0.0.1` | Bind IP literal. Wildcard addresses are refused by the scripts. |
| `JUMP_HTTP_PORT` | `8765` | TCP port (1024-65535). |
| `JUMP_HTTP_PATH` | `/mcp` | MCP endpoint path. |
| `JUMP_HTTP_MAX_SESSIONS` | `4` | Maximum concurrent HTTP MCP sessions. |
| `JUMP_HTTP_SESSION_TIMEOUT` | `900` | HTTP session timeout in seconds (contract value). |
| `JUMP_HTTP_TOKEN` | random secret from `secrets\http-token` | Bearer token required for remote requests; never printed, logged, or passed as an argument. |
| `JUMP_PROFILE` | `observe` | Trusted-launcher permission profile (`observe`, `supervised`, or `autonomous`). |
| `JUMP_ALLOWED_OPS` | unset unless configured | Optional exact operation allowlist/grant list in the launcher environment. |

The process environment is restored by the launcher on exit. Configure policy only through the
installer (`-Profile`, `-AllowedOps`) or the trusted launcher environment; do not put tokens or
HTTP settings in `.env`.

### Endpoints and authentication

- `http://127.0.0.1:8765/mcp` - Streamable HTTP MCP endpoint. The launcher always
  configures a token, so requests require a single `Authorization: Bearer <token>` header.
  Missing, wrong, duplicate, or non-Bearer credentials receive `401` with
  `WWW-Authenticate: Bearer`. Newer stateless MCP requests (protocol `2026-07-28` with
  per-request metadata and no `Mcp-Session-Id`) are supported without issuing a session;
  they are not subject to session quota/expiry, but remain subject to auth, Host/Origin,
  the 1 MiB body limit, and the shared `execute` semaphore. `starting`/`done` lifecycle holds are
  scoped to the sessionful server instance and released on session close/expiry/shutdown; stateless
  HTTP requests share one process-wide hold released by `done`, emergency stop, or process exit.
- `http://127.0.0.1:8765/health` - unauthenticated static liveness probe:
  `200 {"status":"ok"}` with `Cache-Control: no-store` and
  `X-Content-Type-Options: nosniff`. It does not initialize or inspect the desktop, policy,
  or session capacity.
- `http://127.0.0.1:8765/ready` - readiness probe requiring Bearer auth (`401` with
  `WWW-Authenticate: Bearer` otherwise). It returns `200 {"status":"ready"}` only while the
  listener is accepting requests and policy configuration is valid. It returns
  `503 {"status":"draining"}` while HTTP draining or when `JUMP_PROFILE` or
  `JUMP_ALLOWED_OPS` is invalid (the server still starts and fails closed). It is
  listener/policy readiness only, **not** desktop readiness: it never checks for an
  interactive unlocked desktop, overlay/controller availability, or UAC/secure desktop.

Non-loopback/remote use requires Bearer authentication. The installer always generates a token and
the launcher always sets `JUMP_HTTP_TOKEN`; the server requires a single header of this form for
`/mcp` and `/ready` (requests without it receive `401` and `WWW-Authenticate: Bearer`):

```http
Authorization: Bearer <token>
```

Use the token only in the header. Do not place it in URLs/query strings, command-line arguments,
client-visible logs, crash reports, or checked-in configuration files. The scripts never print it.

Direct CLI exception: `jump mcp --transport http` bound explicitly to loopback **without**
`JUMP_HTTP_TOKEN` accepts `/mcp` unauthenticated for local clients, while `/ready` still returns
`401`; `/health` is always unauthenticated. The Windows launcher always sets a token, so installed
deployments require the Bearer header for both `/mcp` and `/ready`.

### Host, Origin, loopback, and proxies

`Host` is mandatory, unique, and must match the configured authority and exact port. Loopback
aliases (`127.0.0.1`, `localhost`, `[::1]`) are accepted according to the bind policy; a specific
bind requires its exact IP literal, and a wildcard bind accepts same-family IP literals and
`localhost`, not arbitrary hostnames. `Origin` may be absent; if present it must be `http://`
same-origin against the allowed authority. Foreign hosts/origins, wrong ports, `https://`, `null`,
paths, and duplicate `Host`/`Origin` headers that reach JUMP are rejected (`400`/`403`).

A proxy or local HTTP intermediary must preserve the exact `Host` and `Origin` and must not
rewrite, reconstruct, or silently collapse duplicate headers. If a layer removes a duplicate
`Host` before JUMP sees it, JUMP validates the single `Host` it receives and final authority
depends on that layer; such a chain is not a supported substitute for direct loopback or a
trusted tunnel. TLS-terminating proxies that change `Host`/`Origin` are incompatible without
extending the contract.

## Install, start, stop, and uninstall

Build or obtain a Windows x64 `jump.exe` implementing the contract above. Run these commands from
the repository root in Windows PowerShell 5.1; no administrator rights are required.

### Install

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\install.ps1 `
  -Executable .\target\release\jump.exe
```

Defaults: `127.0.0.1:8765/mcp`, max sessions `4`, session timeout `900`, profile `observe`, no
allowlist. Optional parameters:

| Parameter | Meaning |
|---|---|
| `-Executable <path>` | Source `jump.exe` to copy (default `target\release\jump.exe`). |
| `-BindAddress <ip>` | IP literal; default `127.0.0.1`. Non-loopback requires `-AllowNonLoopback`. |
| `-AllowNonLoopback` | Explicit opt-in for a specific non-loopback IP literal (the scripts do not verify it is private/VPN); wildcard bind is always rejected. |
| `-Port <1024-65535>` | Listening port, default `8765`. |
| `-Path <path>` | MCP path, default `/mcp`. |
| `-MaxSessions <1-64>` | Maximum sessions, default `4`. |
| `-SessionTimeoutSeconds <1-86400>` | Session timeout, default `900`. |
| `-Profile <observe\|supervised\|autonomous>` | Launcher permission profile, default `observe`. |
| `-AllowedOps "<ops>"` | Optional comma/space-separated exact operation list. |

The installer refuses to overwrite an existing install folder or Scheduled Task. It creates the
random token without printing it, records the binary hash, registers the task, starts it, verifies
the server process stays running, and performs a bounded real `GET /health` probe expecting
`200 {"status":"ok"}` (proxy bypassed, short per-attempt and overall timeouts). On failure it rolls
back the task, files, and processes it created, then verifies that the task is absent, the install
root is gone, and no owned processes remain. If any rollback postcondition cannot be verified it
reports rollback as incomplete instead of claiming success. No existing installation is
overwritten. If the binary does not implement the HTTP CLI contract or never answers `/health`,
startup fails and the install is rolled back.

### Start after a stop

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\start.ps1
```

`stop.ps1` disables the Scheduled Task so it cannot restart or auto-start. `start.ps1` re-enables
the task, triggers it, and waits for the verified server process. The installed copy also exists at
`%LOCALAPPDATA%\JUMP\http\start.ps1`.

### Stop

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\stop.ps1
```

`stop.ps1` disables the Scheduled Task first, stops the task, terminates only server processes
verified by both executable path inside this install and a CIM command line matching
`mcp --transport http ...`, and removes stale PID files. If CIM cannot verify a candidate
`jump.exe` from the install path, it refuses to terminate that process and exits nonzero rather
than acting on an unverified identity. It keeps the token, config, logs, and installed files.
Use `start.ps1` to resume.

### Uninstall

```powershell
powershell.exe -NoLogo -NoProfile -ExecutionPolicy Bypass -File .\scripts\http\uninstall.ps1
```

The uninstaller disables/stops the task and verified processes (with the same fail-safe CIM
command-line check), unregisters `JUMP-HTTP`, verifies the install manifest and hashes, then
removes the installer-owned executable/scripts, config, token file, PID files, and known
launcher/server logs (including `.1`/`.2` rotations). Use `-KeepLogs` to preserve log files. That
option intentionally leaves the `logs` folder and removes the manifest; because a reinstall
refuses an existing `%LOCALAPPDATA%\JUMP\http`, copy or move the preserved logs out and remove
that leftover folder before installing again. Modified manifest-owned files and unknown files are
preserved and reported; the manifest is kept if modified owned files remain. It never recursively
deletes the folder, never removes shared `%LOCALAPPDATA%\JUMP` data or other versions, and does not
change firewall rules. Removing the token file revokes future client access; it is not a
secure-erase guarantee for storage remnants.

## Scheduled Task and session limitations

The installer registers the root-level Scheduled Task **`JUMP-HTTP`**:

- Trigger: `AtLogOn` for the current user.
- Principal: current user, **Interactive** logon type, **Limited** run level (no stored password,
  no elevation).
- Action: system `powershell.exe` (Windows PowerShell 5.1), hidden window, `-NoProfile`, running
  the installed `start.ps1 -TaskMode`.
- Restart on failure: every 1 minute, up to 999 attempts. The task has no execution time limit.
- Multiple instances: `IgnoreNew`; the launcher also holds a named mutex as a second guard.

Session limits to keep in mind:

- The server runs only while the current user has an interactive Windows desktop session, starting
  at that user's logon. It is **not** a Windows service, does not run in session 0 or at boot, and
  cannot automate a desktop without an interactive logon. `/health` and `/ready` never check the
  desktop or initialize controls; a `200` from either does not mean screen capture/input is
  available on a locked, secure, or non-interactive desktop.
- `/ready` returns `503` while draining or when policy configuration is invalid (for example an
  invalid `JUMP_PROFILE` or `JUMP_ALLOWED_OPS`). With invalid policy the server still listens,
  `/health` stays `200`, `help` reports `Configuration: INVALID`, and `execute` fails closed.
- Logoff ends the task/process; lock screen, UAC/secure desktop, and elevated windows cannot be
  automated from a standard-integrity process. Run one HTTP server per user/install; separate
  Windows sessions have separate desktops and the same port cannot be shared. The Scheduled Task
  is unique per user with `IgnoreNew`, and the launcher mutex is `Local\` (per Windows logon
  session), so a second simultaneous console/RDP session for the same user may not get its own
  server and is not protected by a cross-session mutex.
- Sessionful HTTP sessions are bounded by `-MaxSessions` (default 4) and
  `-SessionTimeoutSeconds` (default 900). The timeout is sliding inactivity measured from the last
  HTTP request; an open SSE stream alone does not renew it. Expired or unknown session IDs return
  `404`, and deleting/expiring a session releases its slot.
- When all session slots are in use, a session-creating `initialize` is rejected with
  `503 {"error":"session_limit_reached"}` and `Retry-After: 1`. Enforcement is atomic at the
  session manager and concurrent `initialize` races return `503` (not `500`/`200` overflow) for
  the losing requests. This is a JUMP contract choice layered over rmcp's error mapping, not an
  MCP protocol requirement.
- Stateless MCP requests (protocol `2026-07-28`, per-request metadata, no `Mcp-Session-Id`) do
  not create a session and are **not subject to the session quota or session expiry**, including
  when all session slots are full. They remain subject to Bearer auth (when configured),
  Host/Origin, the 1 MiB body limit, and the global `execute` semaphore described below.
- Each sessionful session has an isolated rmcp worker/transport keyed by UUID, with no shared
  event store or shared tool state. All sessions still act on the same interactive desktop for
  that Windows user, and the desktop control queue remains local to each session.
- All HTTP sessions and stateless requests share one global semaphore of **8 in-flight
  `execute` calls** per server process. Excess `execute` calls are rejected immediately with a
  tool error (`server busy`, `isError: true`), not queued. A running `execute` is not cancelled
  mid-flight; it can delay shutdown until its timeout. CodeMode limits (64 KiB scripts,
  100-600000 ms script timeouts, 8 attached images, and policy profiles) still apply.
- A crash or nonzero server exit is restarted by Task Scheduler after about one minute. `stop.ps1`
  disables the task first so an intentional stop does not respawn. Restarts stop at logoff.
- The task/launcher runs code copied at install time; rerun uninstall/install after changing
  `jump.exe` or scripts. Reinstalling generates a new random token.

## Trust model, HTTP limits, and network boundaries

- **Trust boundary is the Windows user account.** The ACLs protect the token, config, logs, PID
  files, and installed scripts from other standard users, but not from processes running as the
  same user or from administrators (who can read files, inspect process memory/environment, or
  take ownership). The token is static until uninstall/reinstall: there is no hot rotation or
  per-client identity, and one token grants access to the server, all of its sessions, and the
  configured profile. It lives in process memory/environment and is not zeroized. Use a standard
  account, a dedicated VM/test session if needed, and `observe` unless a trusted client needs more.
  Logs can contain sensitive operational/desktop data; review and protect them.
- **HTTP limits:** maximum request body is 1 MiB (declared `Content-Length` and streamed bodies).
  There is no TLS or HTTP/2, no built-in rate limiting, per-client/IP allowlist, or configurable
  Host/Origin/CORS allowlist, and no custom slow-header or slow-body timeout beyond the HTTP
  library defaults. Body, header, and connection limits are not a substitute for network
  isolation; do not expose the listener publicly.
- **Loopback and network:** the launcher defaults to `127.0.0.1` and rejects wildcard binds.
  Non-loopback requires `-AllowNonLoopback` and a token; the scripts accept any specific IP literal
  with that opt-in and do **not** verify that it is private/VPN, nor do they create, modify, or
  remove firewall rules. Prefer loopback plus a VPN or authenticated tunnel. For a specific VPN
  interface, configure a restricted inbound firewall rule manually (local VPN address, trusted
  remote address/subnet, TCP port, Private profile) and remove it yourself on decommissioning.
  Direct CLI binds to wildcard addresses are possible with a token but are not recommended.
- **Proxies:** plain HTTP sends the Bearer token in clear on the wire; use loopback, a VPN/tunnel,
  or a trusted TLS-terminating proxy. Any proxy must preserve the exact `Host` and `Origin` and
  must not reconstruct `Host`, coalesce duplicate headers, or drop them silently. TLS proxies that
  rewrite `Host`/`Origin` to another authority or scheme are rejected or change the authority
  boundary and are unsupported without changing the server contract.

## Client configuration

Retrieve the token locally only when configuring a trusted client. Do not echo it or paste it into
shell history, chat, issue reports, or repository files:

```powershell
$token = (Get-Content -Raw "$env:LOCALAPPDATA\JUMP\http\secrets\http-token").Trim()
$headers = @{ Authorization = "Bearer $token" }

# Probe the contract endpoints without printing the token.
# /health is unauthenticated liveness; /ready and /mcp require Bearer when a token is set.
Invoke-RestMethod -Uri 'http://127.0.0.1:8765/health'
Invoke-RestMethod -Uri 'http://127.0.0.1:8765/ready' -Headers $headers
```

Configure a Streamable HTTP MCP client with the URL and an `Authorization: Bearer <token>` header.
Client JSON schemas differ; this illustrative shape shows the required fields - inject the token
from the client's secret store or an environment variable, never commit it:

```json
{
  "mcpServers": {
    "jump": {
      "type": "http",
      "url": "http://127.0.0.1:8765/mcp",
      "headers": {
        "Authorization": "Bearer ${JUMP_HTTP_TOKEN}"
      }
    }
  }
}
```

The SSE/Streamable HTTP details and header syntax depend on the client. Keep the server on
loopback and access it through a tunnel from the client machine when the client only supports
local URLs.

### CodeMode capture example (observe)

The same `execute` CodeMode tool works over stdio and Streamable HTTP. This example only takes a
capture in the default `observe` profile; `screenshot()` attaches the JPEG to the tool result in
memory and JUMP does not write captured images to disk:

```json
{
  "name": "execute",
  "arguments": {
    "code": "const shot = await jump.screenshot({ monitor: \"all\", maxWidth: 0 }); return { width: shot.width, height: shot.height, mime: shot.mime, jpegBytes: shot.jpegBytes, backend: shot.backend };"
  }
}
```

In the remote validation below, this MCP `tools/call` (sent after `initialize` and
`notifications/initialized`) succeeded over the tunneled HTTP endpoint in `observe` and returned
one attached JPEG at **1920x1200** (407,124 bytes). The image was checked in memory
and discarded; it was not saved, displayed, or published. The returned metadata and attached image
come back to the calling MCP client/provider, so capture only what you need and review where the
client stores tool results.

### stdio remains available

`jump.exe mcp` over **stdio** is still the default and recommended local transport for MCP clients
that launch the server themselves. It needs no port, token, Scheduled Task, or `.env`:

```json
{
  "mcpServers": {
    "jump": {
      "command": "C:\\path\\to\\jump.exe",
      "args": ["mcp"],
      "env": {
        "JUMP_PROFILE": "observe"
      }
    }
  }
}
```

HTTP and stdio both act on the same interactive desktop and share JUMP policy/control safeguards
(including the session-local desktop control queue), but they are still separate processes with the
same user's access. Do not expose stdio; use HTTP only when a remote or long-lived server is needed.
`.env` is not loaded by `jump mcp` or by these launchers; it is only for the optional provider
commands (`jump agent`, `jump models`, `jump doctor`).

## VPN, tunnel, and restricted firewall guidance

The default listener is loopback-only (`127.0.0.1`). The scripts **never create, modify, or remove
Windows Firewall rules**, and they refuse wildcard binds (`0.0.0.0`/`::`).

### SSH tunnel reconnection and limits

**Preferred: loopback + encrypted SSH tunnel/VPN.** Keep `127.0.0.1:8765` on the Windows host and
reach it through an authenticated SSH local forward from the client machine. Enable keepalives
and fail on forward bind errors:

```text
ssh -N -T -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -o ExitOnForwardFailure=yes -o TCPKeepAlive=yes -L 127.0.0.1:8765:127.0.0.1:8765 user@windows-host
```

Then point the MCP client at `http://127.0.0.1:8765/mcp` on the client machine and send the Bearer
header. If the Windows host cannot be reached directly from the client, the Windows host can open
a reverse tunnel to a reachable SSH relay instead:
`ssh -N -T -o ServerAliveInterval=30 -o ServerAliveCountMax=3 -o ExitOnForwardFailure=yes -R 127.0.0.1:8765:127.0.0.1:8765 user@relay-host`.
Keep the relay's `GatewayPorts` disabled (the default) or otherwise restricted so the forwarded
port stays loopback-only; never use a public unauthenticated tunnel or proxy. Protect and restrict
the SSH/VPN account, keys, host-key verification, and relay itself.

**Reconnection:** OpenSSH exits when the connection drops or the forward fails; it does not
auto-reconnect or register itself as a persistent service. A simple PowerShell restart loop for
key-based, unattended use is illustrative only:

```powershell
while ($true) {
  ssh -N -T -o BatchMode=yes -o ConnectTimeout=10 `
      -o ServerAliveInterval=30 -o ServerAliveCountMax=3 `
      -o ExitOnForwardFailure=yes -o TCPKeepAlive=yes `
      -L 127.0.0.1:8765:127.0.0.1:8765 user@windows-host
  Write-Warning 'SSH tunnel exited; reconnecting in 5 seconds'
  Start-Sleep -Seconds 5
}
```

Tunnel limits to keep in mind:

- **Not persistent by itself.** The loop or an external service manager must be kept running;
  the SSH tunnel does not auto-start at logon/reboot. The JUMP Scheduled Task starts the HTTP
  server independently at logon, so after a reboot or logoff you must restore the tunnel. Do not
  disable host-key checking; use key/agent authentication (`BatchMode=yes` requires non-interactive
  auth). Omit `BatchMode=yes` if a passphrase prompt is desired.
- **Same port end-to-end.** The HTTP `Host` header must match JUMP's configured host and port.
  Use the same port on the local forward, remote server, and client URL (for example 8765). If the
  local port is already in use, choose another unused port and configure the remote server/URL to
  use that same port; changing only the local side changes `Host` and is rejected.
- **Reconnect is transport-only.** A dropped tunnel closes forwarded connections but does not
  replay an in-flight `execute`, recover lost SSE events (there is no event store), or preserve
  MCP session state across a server restart/expiry. After a server restart or `404` for an
  unknown/expired session, initialize a new session. Do not blindly retry side-effecting scripts
  after a disconnect; the previous call may have run or may still be finishing server-side. The
  session inactivity timeout continues while the tunnel is down.
- **Keep both ends loopback.** Bind the local forward explicitly to `127.0.0.1` (never a LAN or
  wildcard address), keep the JUMP server on loopback, and do not expose SSH or HTTP publicly.
  `ExitOnForwardFailure=yes` prevents a silent start when the local port cannot be bound; it does
  not provide reconnection. Firewall and VPN configuration remain manual.

### Direct VPN address (more exposed)

If the client must connect directly over a private VPN, bind a specific VPN interface address and
opt in explicitly:

```powershell
.\scripts\http\install.ps1 -Executable .\target\release\jump.exe `
  -BindAddress 10.20.0.5 -AllowNonLoopback
```

Then configure a **restricted** inbound firewall rule manually (administrator PowerShell), scoped
to the VPN local address, the trusted client VPN address/subnet, TCP port 8765, and the Private
profile. Example only - adapt addresses and verify your VPN/firewall design:

```powershell
New-NetFirewallRule -DisplayName "JUMP HTTP (VPN only)" -Direction Inbound -Action Allow `
  -Protocol TCP -LocalAddress 10.20.0.5 -LocalPort 8765 -RemoteAddress 10.20.0.9 -Profile Private
```

Remove that rule manually during decommissioning; the uninstaller does not touch firewall
configuration. Never allow `Any` remote addresses, Public profile, UPnP, or router port
forwarding. Bearer tokens over plain HTTP can be intercepted if the network path is not
encrypted, so use the VPN/tunnel for confidentiality as well as access control.

## Validation and known limits

### Anonymized validation results (2026-12-22)

- **Automated checks:** `cargo check --workspace --locked` and `cargo test --workspace --no-fail-fast`
  pass with **117 tests** (24 jump-codemode, 62 jump-core, 31 jump-mcp, 0 jump-agent, 0 failures).
  Stdio MCP smoke checks pass **19/19** on debug and release builds. Loopback HTTP E2E passes
  **39 active checks + 1 explicit skip** on debug and release; the skipped case is duplicate
  `Host` header delivery because the local HTTP stack normalizes/removes the second header before
  it reaches the server, while unit tests cover duplicate-header rejection directly. Simulated
  installer/lifecycle checks pass **15/15** on debug and release using mock Scheduled Tasks and a
  temporary fake `%LOCALAPPDATA%`; these cover ACLs, random token handling, invalid-bind rejection,
  `/health` timeout rollback, start/stop/uninstall, `-KeepLogs`, and preservation of a non-HTTP
  decoy process. They do not install a real task or modify firewall rules.
- **Remote VM validation (anonymized):** on a separate Windows 11 test VM with a standard,
  non-administrator user in an interactive console session, the repository scripts installed
  under `%LOCALAPPDATA%\JUMP\http` with profile `observe`, loopback `127.0.0.1:8765`, and task
  `JUMP-HTTP` in `Running` state. The listener was loopback-only; the token file ACL allowed only
  the current user; and the token was absent from config, manifest, logs, task arguments, process
  command line, and persistent environment. No firewall rules were created or changed. The VM
  was reached only through an encrypted SSH tunnel from another machine.
- **Remote end-to-end result:** **14/14** checks passed: `/health` 200; `/ready` 401 without or
  with wrong Bearer and 200 with Bearer; `/mcp` 401 without or with wrong Bearer; `initialize`,
  `notifications/initialized`, `tools/list`, `help` reporting `observe` and valid configuration;
  harmless pure-JS `execute`; read-only state/UIA inspection; in-memory JPEG capture validation;
  SSE stream disconnect/reconnect with `Last-Event-ID` followed by a successful `execute` on the
  same session; and `DELETE` returning 202 followed by `404` on the deleted session.
- **Real capture example:** through the remote HTTP endpoint in `observe`, the `execute` call in
  [CodeMode capture example](#codemode-capture-example-observe) returned one attached JPEG at
  1920x1200, 407,124 bytes, validated in memory and discarded without saving or publishing the
  image. The local stdio-to-Streamable-HTTP adapter used for that end-to-end client test is an
  external test harness, **not part of this repository or distributed with JUMP**; it kept the
  token out of command lines/logs and attached it only as a Bearer header to loopback. Configure
  your own MCP client with the Bearer header as shown above. Raw validation logs and screenshot
  metadata remain local (git-ignored) and are not distributed.
- **Not covered or remaining limits:** real Task Scheduler logoff/reboot/crash-restart behavior,
  RDP/multi-session desktops, lock screen/UAC/secure desktop/elevated windows, direct non-loopback
  VPN binding plus manual firewall rules, public-network/TLS deployment, rate limiting or custom
  slow-header/body timeouts, SSE event replay after loss, token hot rotation (reinstall rotates),
  same-user process/admin protection, and comprehensive interactive desktop/overlay/UI coverage.
  The validation runs above predate the optional `starting`/`done` MCP lifecycle tools; current
  `tools/list` exposes `execute`, `help`, `starting`, and `done` (the latter two only hold/release
  the on-screen indicator and do not use the `execute` semaphore or require policy grants).
  The SSH tunnel is runtime-only and not auto-started; see
  [SSH tunnel reconnection and limits](#ssh-tunnel-reconnection-and-limits). Capture results are
  returned to the MCP client/provider and may be retained there.

## Logs and troubleshooting

Logs are under `%LOCALAPPDATA%\JUMP\http\logs\` and are ACL-restricted to the current user.
Rotations keep `.1` and `.2` copies, overwritten on later starts. `launcher.log` records lifecycle
events (endpoint, PID, exit code) and startup failures, never the token or full environment.
`server.stdout.log` and `server.stderr.log` capture the server's own output and may contain
sensitive operational data; review locally and do not post them publicly.

- **Start fails after install:** confirm the selected `jump.exe` implements `mcp --transport http
  ...` and answers `GET /health` with `200 {"status":"ok"}`. The installer performs a bounded
  `/health` probe after verifying the PID and rolls back task/files/processes; if it reports
  rollback incomplete, inspect the task and `%LOCALAPPDATA%\JUMP\http` before retrying.
- **Stop says task disabled:** run `start.ps1` to re-enable it; at next logon a disabled task will
  not start. If `stop.ps1` reports that a candidate process could not be verified via CIM, it left
  that process running by design; inspect the process command line before acting manually.
- **Token rejected:** configure the exact contents of `secrets\http-token` as the Bearer token and
  do not add quotes/extra whitespace. To rotate, uninstall and reinstall (this creates a new token).
- **Remote connection refused:** keep loopback and use a tunnel, or bind the VPN address with
  `-AllowNonLoopback` and add the manual restricted firewall rule. Scripts do not open ports.
