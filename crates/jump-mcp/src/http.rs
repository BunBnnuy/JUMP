use std::collections::HashMap;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use clap::{Args, ValueEnum};
use futures::Stream;
use rmcp::model::{ClientJsonRpcMessage, ServerJsonRpcMessage};
use rmcp::transport::streamable_http_server::session::local::{
    LocalSessionManager, LocalSessionManagerError,
};
use rmcp::transport::streamable_http_server::session::{
    ServerSseMessage, SessionId, SessionManager,
};
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use tokio::net::TcpListener;
use tokio::sync::{Mutex as AsyncMutex, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{JumpServer, MAX_IN_FLIGHT_EXECUTES, load_policy_summary};

const DEFAULT_HOST: &str = "127.0.0.1";
const DEFAULT_PORT: u16 = 8765;
const DEFAULT_PATH: &str = "/mcp";
const DEFAULT_MAX_SESSIONS: usize = 4;
const DEFAULT_SESSION_TIMEOUT_SECS: u64 = 900;

const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024;
const MAX_TOKEN_CHARS: usize = 4096;
const MAX_PATH_CHARS: usize = 256;
const MIN_HTTP_MAX_SESSIONS: usize = 1;
const MAX_HTTP_MAX_SESSIONS: usize = 64;
const MIN_HTTP_SESSION_TIMEOUT_SECS: u64 = 1;
const MAX_HTTP_SESSION_TIMEOUT_SECS: u64 = 86_400;
const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);
const SHUTDOWN_CLOSE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum TransportMode {
    Stdio,
    Http,
}

#[derive(Debug, Clone, Default, Args)]
pub(crate) struct McpArgs {
    /// MCP transport: stdio (default) or http (Streamable HTTP).
    #[arg(long, value_enum)]
    pub transport: Option<TransportMode>,
    /// Bind host for HTTP transport (env JUMP_HTTP_HOST; default 127.0.0.1).
    #[arg(long)]
    pub host: Option<String>,
    /// Bind port for HTTP transport (env JUMP_HTTP_PORT; default 8765).
    #[arg(long)]
    pub port: Option<u16>,
    /// Endpoint path for HTTP transport (env JUMP_HTTP_PATH; default /mcp).
    #[arg(long)]
    pub path: Option<String>,
    /// Maximum concurrent HTTP sessions (env JUMP_HTTP_MAX_SESSIONS; default 4).
    #[arg(long)]
    pub max_sessions: Option<usize>,
    /// Idle HTTP session timeout in seconds (env JUMP_HTTP_SESSION_TIMEOUT; default 900).
    #[arg(long)]
    pub session_timeout: Option<u64>,
}

#[derive(Clone, PartialEq, Eq)]
pub(super) struct HttpConfig {
    pub(super) host: String,
    pub(super) port: u16,
    pub(super) path: String,
    pub(super) max_sessions: usize,
    pub(super) session_timeout: Duration,
    pub(super) token: Option<String>,
}

impl fmt::Debug for HttpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("path", &self.path)
            .field("max_sessions", &self.max_sessions)
            .field("session_timeout", &self.session_timeout)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ResolvedMcp {
    Stdio,
    Http(HttpConfig),
}

pub(super) async fn run_mcp(args: McpArgs) -> anyhow::Result<()> {
    match resolve_mcp_config(args)? {
        ResolvedMcp::Stdio => super::serve_stdio_mcp().await,
        ResolvedMcp::Http(config) => serve_http(config).await,
    }
}

fn env_string(name: &str) -> Result<Option<String>, String> {
    match std::env::var(name) {
        Ok(value) => Ok(Some(value)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!(
            "{name} is not valid Unicode; refusing to guess configuration"
        )),
    }
}

fn resolve_mcp_config(args: McpArgs) -> anyhow::Result<ResolvedMcp> {
    resolve_mcp_config_with(args, &env_string)
}

fn env_nonempty<F>(get_env: &F, name: &str) -> anyhow::Result<Option<String>>
where
    F: Fn(&str) -> Result<Option<String>, String>,
{
    let raw = get_env(name).map_err(anyhow::Error::msg)?;
    Ok(raw.and_then(|value| {
        let trimmed = value.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        }
    }))
}

fn parse_transport(raw: &str) -> anyhow::Result<TransportMode> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "stdio" => Ok(TransportMode::Stdio),
        "http" => Ok(TransportMode::Http),
        _ => anyhow::bail!("invalid JUMP_TRANSPORT value: expected stdio or http"),
    }
}

fn resolve_mcp_config_with<F>(args: McpArgs, get_env: &F) -> anyhow::Result<ResolvedMcp>
where
    F: Fn(&str) -> Result<Option<String>, String>,
{
    let transport = match args.transport {
        Some(transport) => transport,
        None => match env_nonempty(get_env, "JUMP_TRANSPORT")? {
            Some(raw) => parse_transport(&raw)?,
            None => TransportMode::Stdio,
        },
    };

    if transport == TransportMode::Stdio {
        if args.host.is_some()
            || args.port.is_some()
            || args.path.is_some()
            || args.max_sessions.is_some()
            || args.session_timeout.is_some()
        {
            anyhow::bail!(
                "--host, --port, --path, --max-sessions and --session-timeout require HTTP transport (--transport http or JUMP_TRANSPORT=http)"
            );
        }
        return Ok(ResolvedMcp::Stdio);
    }

    let host_raw = match args.host {
        Some(host) => {
            if host.trim().is_empty() {
                anyhow::bail!("--host cannot be empty");
            }
            host
        }
        None => {
            env_nonempty(get_env, "JUMP_HTTP_HOST")?.unwrap_or_else(|| DEFAULT_HOST.to_string())
        }
    };
    let bind =
        parse_bind_host(&host_raw).map_err(|err| anyhow::anyhow!("invalid HTTP host: {err}"))?;

    let port = match args.port {
        Some(port) => port,
        None => match env_nonempty(get_env, "JUMP_HTTP_PORT")? {
            Some(raw) => raw.trim().parse::<u16>().map_err(|_| {
                anyhow::anyhow!("JUMP_HTTP_PORT must be an integer between 0 and 65535")
            })?,
            None => DEFAULT_PORT,
        },
    };

    let path_raw = match args.path {
        Some(path) => {
            if path.trim().is_empty() {
                anyhow::bail!("--path cannot be empty");
            }
            path
        }
        None => {
            env_nonempty(get_env, "JUMP_HTTP_PATH")?.unwrap_or_else(|| DEFAULT_PATH.to_string())
        }
    };
    let path = validate_mcp_path(&path_raw)?;

    let max_sessions = match args.max_sessions {
        Some(max_sessions) => {
            if !(MIN_HTTP_MAX_SESSIONS..=MAX_HTTP_MAX_SESSIONS).contains(&max_sessions) {
                anyhow::bail!(
                    "--max-sessions must be between {MIN_HTTP_MAX_SESSIONS} and {MAX_HTTP_MAX_SESSIONS}"
                );
            }
            max_sessions
        }
        None => match env_nonempty(get_env, "JUMP_HTTP_MAX_SESSIONS")? {
            Some(raw) => {
                let parsed = raw.trim().parse::<usize>().map_err(|_| {
                    anyhow::anyhow!(
                        "JUMP_HTTP_MAX_SESSIONS must be an integer between {MIN_HTTP_MAX_SESSIONS} and {MAX_HTTP_MAX_SESSIONS}"
                    )
                })?;
                if !(MIN_HTTP_MAX_SESSIONS..=MAX_HTTP_MAX_SESSIONS).contains(&parsed) {
                    anyhow::bail!(
                        "JUMP_HTTP_MAX_SESSIONS must be between {MIN_HTTP_MAX_SESSIONS} and {MAX_HTTP_MAX_SESSIONS}"
                    );
                }
                parsed
            }
            None => DEFAULT_MAX_SESSIONS,
        },
    };

    let session_timeout_secs = match args.session_timeout {
        Some(seconds) => {
            if !(MIN_HTTP_SESSION_TIMEOUT_SECS..=MAX_HTTP_SESSION_TIMEOUT_SECS).contains(&seconds) {
                anyhow::bail!(
                    "--session-timeout must be between {MIN_HTTP_SESSION_TIMEOUT_SECS} and {MAX_HTTP_SESSION_TIMEOUT_SECS} seconds"
                );
            }
            seconds
        }
        None => match env_nonempty(get_env, "JUMP_HTTP_SESSION_TIMEOUT")? {
            Some(raw) => {
                let parsed = raw.trim().parse::<u64>().map_err(|_| {
                    anyhow::anyhow!(
                        "JUMP_HTTP_SESSION_TIMEOUT must be an integer between {MIN_HTTP_SESSION_TIMEOUT_SECS} and {MAX_HTTP_SESSION_TIMEOUT_SECS} seconds"
                    )
                })?;
                if !(MIN_HTTP_SESSION_TIMEOUT_SECS..=MAX_HTTP_SESSION_TIMEOUT_SECS).contains(&parsed)
                {
                    anyhow::bail!(
                        "JUMP_HTTP_SESSION_TIMEOUT must be between {MIN_HTTP_SESSION_TIMEOUT_SECS} and {MAX_HTTP_SESSION_TIMEOUT_SECS} seconds"
                    );
                }
                parsed
            }
            None => DEFAULT_SESSION_TIMEOUT_SECS,
        },
    };

    let token = parse_http_token(get_env("JUMP_HTTP_TOKEN").map_err(anyhow::Error::msg)?)?;
    if !bind.is_loopback() && token.is_none() {
        anyhow::bail!(
            "JUMP_HTTP_TOKEN is required when binding outside loopback (host {})",
            bind.display_for_log()
        );
    }

    Ok(ResolvedMcp::Http(HttpConfig {
        host: bind.canonical.clone(),
        port,
        path,
        max_sessions,
        session_timeout: Duration::from_secs(session_timeout_secs),
        token,
    }))
}

fn parse_http_token(raw: Option<String>) -> anyhow::Result<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let token = raw.trim();
    if token.is_empty() {
        return Ok(None);
    }
    if token.len() > MAX_TOKEN_CHARS || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
        anyhow::bail!(
            "JUMP_HTTP_TOKEN must be visible ASCII without whitespace (maximum {MAX_TOKEN_CHARS} bytes)"
        );
    }
    Ok(Some(token.to_string()))
}

fn validate_mcp_path(raw: &str) -> anyhow::Result<String> {
    if raw.bytes().any(|byte| byte.is_ascii_control()) {
        anyhow::bail!("HTTP path must not contain ASCII control characters");
    }
    let path = raw.trim();
    if path.is_empty() || path.len() > MAX_PATH_CHARS {
        anyhow::bail!("HTTP path must be between 1 and {MAX_PATH_CHARS} bytes");
    }
    if !path.starts_with('/') {
        anyhow::bail!("HTTP path must start with '/'");
    }
    if !path.is_ascii() || !path.bytes().all(|byte| byte.is_ascii_graphic()) {
        anyhow::bail!("HTTP path must contain only visible ASCII characters");
    }
    if path.contains("//")
        || path
            .bytes()
            .any(|byte| matches!(byte, b'?' | b'#' | b'{' | b'}' | b'*' | b'\\'))
    {
        anyhow::bail!("HTTP path contains unsupported characters");
    }
    if matches!(path, "/health" | "/ready") {
        anyhow::bail!("HTTP path conflicts with the reserved /health or /ready endpoint");
    }
    Ok(path.to_string())
}

#[derive(Clone)]
struct BindHostSpec {
    canonical: String,
    kind: BindHostKind,
}

#[derive(Clone)]
enum BindHostKind {
    Localhost,
    Ip(IpAddr),
    Dns(String),
}

impl fmt::Debug for BindHostSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BindHostSpec")
            .field("canonical", &self.canonical)
            .finish_non_exhaustive()
    }
}

impl BindHostSpec {
    fn is_loopback(&self) -> bool {
        match &self.kind {
            BindHostKind::Localhost => true,
            BindHostKind::Ip(ip) => ip.is_loopback(),
            BindHostKind::Dns(_) => false,
        }
    }

    fn display_for_log(&self) -> String {
        match &self.kind {
            BindHostKind::Ip(IpAddr::V6(ip)) => format!("[{ip}]"),
            _ => self.canonical.clone(),
        }
    }

    fn allows_authority(&self, authority: &ParsedAuthority, port: u16) -> bool {
        if authority.port != port {
            return false;
        }
        match &self.kind {
            BindHostKind::Localhost => {
                authority.host == "localhost"
                    || authority.ip == Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
                    || authority.ip == Some(IpAddr::V6(Ipv6Addr::LOCALHOST))
            }
            BindHostKind::Ip(bound) if bound.is_loopback() => {
                authority.host == "localhost"
                    || authority.ip == Some(*bound)
                    || authority.ip == Some(IpAddr::V4(Ipv4Addr::LOCALHOST))
                    || authority.ip == Some(IpAddr::V6(Ipv6Addr::LOCALHOST))
            }
            BindHostKind::Ip(bound) if bound.is_unspecified() => {
                authority.host == "localhost"
                    || match (bound, authority.ip) {
                        (IpAddr::V4(_), Some(IpAddr::V4(_)))
                        | (IpAddr::V6(_), Some(IpAddr::V6(_))) => true,
                        _ => false,
                    }
            }
            BindHostKind::Ip(bound) => authority.ip == Some(*bound),
            BindHostKind::Dns(name) => authority.host == *name && authority.ip.is_none(),
        }
    }

    fn rmcp_allowed_hosts(&self, port: u16) -> Vec<String> {
        let includes_unspecified = matches!(self.kind, BindHostKind::Ip(ip) if ip.is_unspecified());
        if includes_unspecified {
            // rmcp cannot express "any IP literal on this port"; the axum guard
            // enforces that policy before requests reach rmcp.
            return Vec::new();
        }

        let mut hosts: Vec<String> = Vec::new();
        match &self.kind {
            BindHostKind::Localhost => {
                hosts.extend([
                    "localhost".to_string(),
                    "127.0.0.1".to_string(),
                    "[::1]".to_string(),
                ]);
            }
            BindHostKind::Ip(ip) if ip.is_loopback() => {
                hosts.push(ipv6_bracketed(*ip));
                hosts.extend([
                    "localhost".to_string(),
                    "127.0.0.1".to_string(),
                    "[::1]".to_string(),
                ]);
            }
            BindHostKind::Ip(ip) => hosts.push(ipv6_bracketed(*ip)),
            BindHostKind::Dns(name) => hosts.push(name.clone()),
        }
        hosts.sort();
        hosts.dedup();

        let mut allowed = Vec::with_capacity(hosts.len() * 2);
        for host in hosts {
            allowed.push(format!("{host}:{port}"));
            if port == 80 {
                // rmcp compares Host ports literally, so also admit the default-port form.
                allowed.push(host);
            }
        }
        allowed
    }

    fn rmcp_allowed_origins(&self, port: u16) -> Vec<String> {
        if matches!(self.kind, BindHostKind::Ip(ip) if ip.is_unspecified()) {
            // Origin is validated against the same authority policy in the axum guard.
            return Vec::new();
        }
        let mut origins: Vec<String> = self
            .rmcp_allowed_hosts(port)
            .into_iter()
            .filter(|entry| entry.contains(':'))
            .map(|entry| {
                if entry.ends_with(&format!(":{port}")) {
                    format!("http://{entry}")
                } else {
                    format!("http://{entry}:{port}")
                }
            })
            .collect();
        origins.sort();
        origins.dedup();
        origins
    }
}

fn ipv6_bracketed(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("[{ip}]"),
    }
}

fn normalize_dns_name(raw: &str) -> Result<String, &'static str> {
    if raw.is_empty() || raw.len() > 253 {
        return Err("invalid hostname");
    }
    for label in raw.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err("invalid hostname");
        }
        let bytes = label.as_bytes();
        if !bytes[0].is_ascii_alphanumeric() || !bytes[bytes.len() - 1].is_ascii_alphanumeric() {
            return Err("invalid hostname");
        }
        if !bytes
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || *byte == b'-')
        {
            return Err("invalid hostname");
        }
    }
    Ok(raw.to_ascii_lowercase())
}

fn parse_bind_host(raw: &str) -> Result<BindHostSpec, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("host cannot be empty".to_string());
    }
    if let Some(inner) = trimmed.strip_prefix('[') {
        let Some(inner) = inner.strip_suffix(']') else {
            return Err("invalid bracketed IPv6 address".to_string());
        };
        let ip =
            Ipv6Addr::from_str(inner).map_err(|_| "invalid bracketed IPv6 address".to_string())?;
        return Ok(BindHostSpec {
            canonical: ip.to_string(),
            kind: BindHostKind::Ip(IpAddr::V6(ip)),
        });
    }
    if trimmed.contains('[') || trimmed.contains(']') {
        return Err("invalid host".to_string());
    }
    if trimmed.contains(':') {
        let ip = Ipv6Addr::from_str(trimmed)
            .map_err(|_| "invalid IPv6 address (host must not include a port)".to_string())?;
        return Ok(BindHostSpec {
            canonical: ip.to_string(),
            kind: BindHostKind::Ip(IpAddr::V6(ip)),
        });
    }
    if let Ok(ip) = Ipv4Addr::from_str(trimmed) {
        return Ok(BindHostSpec {
            canonical: ip.to_string(),
            kind: BindHostKind::Ip(IpAddr::V4(ip)),
        });
    }
    if trimmed.eq_ignore_ascii_case("localhost") {
        return Ok(BindHostSpec {
            canonical: "localhost".to_string(),
            kind: BindHostKind::Localhost,
        });
    }
    let dns = normalize_dns_name(trimmed).map_err(|_| "invalid hostname".to_string())?;
    Ok(BindHostSpec {
        canonical: dns.clone(),
        kind: BindHostKind::Dns(dns),
    })
}

fn parse_authority_port(raw: &str) -> Result<u16, &'static str> {
    if raw.is_empty() || !raw.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err("invalid port");
    }
    let port: u16 = raw.parse().map_err(|_| "invalid port")?;
    if port == 0 {
        return Err("invalid port");
    }
    Ok(port)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedAuthority {
    host: String,
    ip: Option<IpAddr>,
    port: u16,
}

fn parse_authority(raw: &str, default_port: u16) -> Result<ParsedAuthority, &'static str> {
    if raw.is_empty() || raw.len() > 512 {
        return Err("invalid authority");
    }
    if raw
        .bytes()
        .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return Err("invalid authority");
    }
    if raw
        .bytes()
        .any(|byte| matches!(byte, b'/' | b'\\' | b'@' | b'?' | b'#' | b',' | b';'))
    {
        return Err("invalid authority");
    }

    if let Some(inner) = raw.strip_prefix('[') {
        let Some(close) = inner.find(']') else {
            return Err("invalid IPv6 authority");
        };
        let ipv6_raw = &inner[..close];
        let rest = &inner[close + 1..];
        let ip = Ipv6Addr::from_str(ipv6_raw).map_err(|_| "invalid IPv6 authority")?;
        let port = if rest.is_empty() {
            default_port
        } else if let Some(port_raw) = rest.strip_prefix(':') {
            parse_authority_port(port_raw)?
        } else {
            return Err("invalid IPv6 authority");
        };
        return Ok(ParsedAuthority {
            host: ip.to_string(),
            ip: Some(IpAddr::V6(ip)),
            port,
        });
    }

    if raw.bytes().filter(|byte| *byte == b':').count() > 1 {
        return Err("unbracketed IPv6 authority");
    }
    let (host_raw, port) = if let Some((host, port_raw)) = raw.rsplit_once(':') {
        (host, parse_authority_port(port_raw)?)
    } else {
        (raw, default_port)
    };
    if host_raw.is_empty() {
        return Err("missing host");
    }
    if let Ok(ip) = Ipv4Addr::from_str(host_raw) {
        return Ok(ParsedAuthority {
            host: ip.to_string(),
            ip: Some(IpAddr::V4(ip)),
            port,
        });
    }
    if host_raw.eq_ignore_ascii_case("localhost") {
        return Ok(ParsedAuthority {
            host: "localhost".to_string(),
            ip: None,
            port,
        });
    }
    let dns = normalize_dns_name(host_raw).map_err(|_| "invalid hostname")?;
    Ok(ParsedAuthority {
        host: dns,
        ip: None,
        port,
    })
}

fn request_authority(uri: &Uri, headers: &HeaderMap) -> Result<ParsedAuthority, &'static str> {
    let mut values = headers.get_all(header::HOST).iter();
    let first = values.next();
    let second = values.next();
    match (first, second) {
        (Some(value), None) => {
            let raw = value.to_str().map_err(|_| "invalid Host header")?;
            parse_authority(raw, 80).map_err(|_| "invalid Host header")
        }
        (Some(_), Some(_)) => Err("duplicate Host header"),
        (None, _) => {
            let authority = uri.authority().ok_or("missing Host header")?;
            parse_authority(authority.as_str(), 80).map_err(|_| "invalid Host header")
        }
    }
}

fn request_origin(headers: &HeaderMap) -> Result<Option<ParsedAuthority>, &'static str> {
    let mut values = headers.get_all(header::ORIGIN).iter();
    let Some(value) = values.next() else {
        return Ok(None);
    };
    if values.next().is_some() {
        return Err("duplicate Origin header");
    }
    let raw = value.to_str().map_err(|_| "invalid Origin header")?;
    let Some((scheme, rest)) = raw.split_once("://") else {
        return Err("invalid Origin header");
    };
    if !scheme.eq_ignore_ascii_case("http") {
        return Err("invalid Origin scheme");
    }
    if rest.contains('/') || rest.contains('?') || rest.contains('#') {
        return Err("invalid Origin header");
    }
    let authority = parse_authority(rest, 80).map_err(|_| "invalid Origin header")?;
    Ok(Some(authority))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    let len = a.len().max(b.len());
    for index in 0..len {
        let left = a.get(index).copied().unwrap_or(0);
        let right = b.get(index).copied().unwrap_or(0);
        diff |= usize::from(left ^ right);
    }
    diff == 0
}

fn bearer_is_authorized(headers: &HeaderMap, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let Some(value) = values.next() else {
        return false;
    };
    if values.next().is_some() {
        return false;
    }
    let Ok(raw) = value.to_str() else {
        return false;
    };
    let Some((scheme, credentials)) = raw.split_once(' ') else {
        return false;
    };
    if !scheme.eq_ignore_ascii_case("Bearer") {
        return false;
    }
    constant_time_eq(credentials.as_bytes(), expected.as_bytes())
}

fn content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
}

fn content_length_exceeds(headers: &HeaderMap, limit: usize) -> bool {
    content_length(headers).is_some_and(|length| length > limit as u64)
}

#[derive(Clone)]
struct HttpSecurity {
    bind: BindHostSpec,
    port: u16,
    path: String,
    token: Option<String>,
    max_body_bytes: usize,
}

impl HttpSecurity {
    fn new(config: &HttpConfig, actual_port: u16) -> anyhow::Result<Self> {
        let bind = parse_bind_host(&config.host)
            .map_err(|err| anyhow::anyhow!("invalid HTTP host: {err}"))?;
        if !bind.is_loopback() && config.token.is_none() {
            anyhow::bail!("JUMP_HTTP_TOKEN is required when binding outside loopback");
        }
        Ok(Self {
            bind,
            port: actual_port,
            path: config.path.clone(),
            token: config.token.clone(),
            max_body_bytes: MAX_HTTP_BODY_BYTES,
        })
    }

    fn rmcp_allowed_hosts(&self) -> Vec<String> {
        self.bind.rmcp_allowed_hosts(self.port)
    }

    fn rmcp_allowed_origins(&self) -> Vec<String> {
        self.bind.rmcp_allowed_origins(self.port)
    }

    fn authority_allowed(&self, authority: &ParsedAuthority) -> bool {
        self.bind.allows_authority(authority, self.port)
    }
}

struct HttpState {
    security: HttpSecurity,
    manager: Arc<BoundedSessionManager>,
    ready: Arc<AtomicBool>,
    policy_valid: bool,
}

fn json_response(status: StatusCode, body: &'static str) -> Response {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(body))
        .expect("static HTTP response is valid")
}

fn json_error(status: StatusCode, code: &str) -> Response {
    let body = serde_json::json!({ "error": code }).to_string();
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Body::from(body))
        .expect("static HTTP response is valid")
}

fn unauthorized_response() -> Response {
    let mut response = json_error(StatusCode::UNAUTHORIZED, "unauthorized");
    response
        .headers_mut()
        .insert(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"));
    response
}

async fn health() -> Response {
    json_response(StatusCode::OK, r#"{"status":"ok"}"#)
}

async fn ready(State(state): State<Arc<HttpState>>) -> Response {
    if state.ready.load(Ordering::Acquire) && state.policy_valid {
        json_response(StatusCode::OK, r#"{"status":"ready"}"#)
    } else {
        json_response(StatusCode::SERVICE_UNAVAILABLE, r#"{"status":"draining"}"#)
    }
}

fn session_limit_response() -> Response {
    let mut response = json_error(StatusCode::SERVICE_UNAVAILABLE, "session_limit_reached");
    response
        .headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
    response
}

/// rmcp 3.16 maps every `SessionManager` error to HTTP 500 with a stable body.
/// Normalize only our exact exhausted-quota error; leave every other 500 intact.
async fn normalize_session_limit_response(response: Response, max_sessions: usize) -> Response {
    if response.status() != StatusCode::INTERNAL_SERVER_ERROR {
        return response;
    }
    let (parts, body) = response.into_parts();
    let Ok(bytes) = axum::body::to_bytes(body, usize::MAX).await else {
        return json_error(StatusCode::INTERNAL_SERVER_ERROR, "internal_error");
    };
    let expected = format!(
        "Encounter an error when create session: {}",
        HttpSessionError::Limit { max: max_sessions }
    );
    if bytes.as_ref() == expected.as_bytes() {
        session_limit_response()
    } else {
        Response::from_parts(parts, Body::from(bytes))
    }
}

async fn http_guard(State(state): State<Arc<HttpState>>, request: Request, next: Next) -> Response {
    let path = request.uri().path().to_string();
    let method = request.method().clone();

    let authority = match request_authority(request.uri(), request.headers()) {
        Ok(authority) => authority,
        Err(_) => return json_error(StatusCode::BAD_REQUEST, "invalid_host"),
    };
    if !state.security.authority_allowed(&authority) {
        return json_error(StatusCode::FORBIDDEN, "forbidden_host");
    }

    match request_origin(request.headers()) {
        Ok(None) => {}
        Ok(Some(origin)) if state.security.authority_allowed(&origin) => {}
        _ => return json_error(StatusCode::FORBIDDEN, "forbidden_origin"),
    }

    if content_length_exceeds(request.headers(), state.security.max_body_bytes) {
        return json_error(StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large");
    }

    if path != "/health" {
        let authorized = match state.security.token.as_deref() {
            Some(token) => bearer_is_authorized(request.headers(), token),
            None => path != "/ready",
        };
        if !authorized {
            return unauthorized_response();
        }
        if path == state.security.path {
            if !state.ready.load(Ordering::Acquire) {
                return json_error(StatusCode::SERVICE_UNAVAILABLE, "server_draining");
            }
        }
    }

    let is_mcp_post = method == Method::POST && path == state.security.path;
    let response = next.run(request).await;
    if is_mcp_post {
        normalize_session_limit_response(response, state.manager.max_sessions).await
    } else {
        response
    }
}

fn build_router(
    state: Arc<HttpState>,
    service: StreamableHttpService<JumpServer, BoundedSessionManager>,
) -> Router {
    let mcp_path = state.security.path.clone();
    Router::new()
        .route("/health", get(health))
        .route("/ready", get(ready))
        .route_service(&mcp_path, service)
        .layer(middleware::from_fn_with_state(state.clone(), http_guard))
        .with_state(state)
}

#[derive(Debug)]
enum HttpSessionError {
    Local(LocalSessionManagerError),
    Limit { max: usize },
    NotFound,
}

impl fmt::Display for HttpSessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local(err) => write!(f, "{err}"),
            Self::Limit { max } => write!(f, "session limit reached (max {max})"),
            Self::NotFound => write!(f, "session not found or expired"),
        }
    }
}

impl std::error::Error for HttpSessionError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Local(err) => Some(err),
            Self::Limit { .. } | Self::NotFound => None,
        }
    }
}

impl From<LocalSessionManagerError> for HttpSessionError {
    fn from(error: LocalSessionManagerError) -> Self {
        Self::Local(error)
    }
}

#[derive(Debug, Clone, Copy)]
struct SessionMeta {
    last_seen: tokio::time::Instant,
}

impl SessionMeta {
    fn is_expired(self, now: tokio::time::Instant, timeout: Duration) -> bool {
        now.saturating_duration_since(self.last_seen) >= timeout
    }
}

struct BoundedSessionManager {
    inner: LocalSessionManager,
    max_sessions: usize,
    timeout: Duration,
    create_lock: AsyncMutex<()>,
    sessions: StdMutex<HashMap<SessionId, SessionMeta>>,
}

enum SessionLookup {
    Missing,
    Expired,
    Active,
}

impl BoundedSessionManager {
    fn new(max_sessions: usize, timeout: Duration) -> Self {
        assert!(max_sessions > 0, "max_sessions must be positive");
        assert!(!timeout.is_zero(), "session timeout must be positive");
        let mut inner = LocalSessionManager::default();
        inner.session_config.keep_alive = Some(timeout);
        inner.session_config.init_timeout = Some(timeout);
        inner.session_config.completed_cache_ttl = timeout.min(Duration::from_secs(60));
        Self {
            inner,
            max_sessions,
            timeout,
            create_lock: AsyncMutex::new(()),
            sessions: StdMutex::new(HashMap::new()),
        }
    }

    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, HashMap<SessionId, SessionMeta>> {
        self.sessions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn take_expired(&self, now: tokio::time::Instant) -> Vec<SessionId> {
        let mut sessions = self.lock_sessions();
        let expired: Vec<SessionId> = sessions
            .iter()
            .filter(|(_, meta)| meta.is_expired(now, self.timeout))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            sessions.remove(id);
        }
        expired
    }

    async fn purge_expired(&self) {
        let expired = self.take_expired(tokio::time::Instant::now());
        for id in expired {
            let _ = self.inner.close_session(&id).await;
        }
    }

    async fn ensure_active(&self, id: &SessionId) -> Result<(), HttpSessionError> {
        let now = tokio::time::Instant::now();
        let lookup = {
            let mut sessions = self.lock_sessions();
            match sessions.get_mut(id) {
                None => SessionLookup::Missing,
                Some(meta) if meta.is_expired(now, self.timeout) => {
                    sessions.remove(id);
                    SessionLookup::Expired
                }
                Some(meta) => {
                    meta.last_seen = now;
                    SessionLookup::Active
                }
            }
        };
        match lookup {
            SessionLookup::Active => Ok(()),
            SessionLookup::Expired => {
                let _ = self.inner.close_session(id).await;
                Err(HttpSessionError::NotFound)
            }
            SessionLookup::Missing => Err(HttpSessionError::NotFound),
        }
    }

    async fn reap_expired(&self) {
        self.purge_expired().await;
    }

    #[cfg(test)]
    async fn active_count(&self) -> usize {
        self.lock_sessions().len()
    }

    async fn close_all(&self) {
        let ids: Vec<SessionId> = {
            let mut sessions = self.lock_sessions();
            sessions.drain().map(|(id, _)| id).collect()
        };
        for id in ids {
            let _ = self.inner.close_session(&id).await;
        }
    }
}

impl SessionManager for BoundedSessionManager {
    type Error = HttpSessionError;
    type Transport = <LocalSessionManager as SessionManager>::Transport;

    async fn create_session(&self) -> Result<(SessionId, Self::Transport), Self::Error> {
        let _guard = self.create_lock.lock().await;
        self.purge_expired().await;
        if self.lock_sessions().len() >= self.max_sessions {
            return Err(HttpSessionError::Limit {
                max: self.max_sessions,
            });
        }
        let (id, transport) = self
            .inner
            .create_session()
            .await
            .map_err(HttpSessionError::Local)?;
        self.lock_sessions().insert(
            id.clone(),
            SessionMeta {
                last_seen: tokio::time::Instant::now(),
            },
        );
        Ok((id, transport))
    }

    async fn initialize_session(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<ServerJsonRpcMessage, Self::Error> {
        self.ensure_active(id).await?;
        match self.inner.initialize_session(id, message).await {
            Ok(response) => Ok(response),
            Err(error) => {
                self.lock_sessions().remove(id);
                let _ = self.inner.close_session(id).await;
                Err(HttpSessionError::Local(error))
            }
        }
    }

    async fn has_session(&self, id: &SessionId) -> Result<bool, Self::Error> {
        let now = tokio::time::Instant::now();
        let lookup = {
            let mut sessions = self.lock_sessions();
            match sessions.get_mut(id) {
                None => SessionLookup::Missing,
                Some(meta) if meta.is_expired(now, self.timeout) => {
                    sessions.remove(id);
                    SessionLookup::Expired
                }
                Some(meta) => {
                    meta.last_seen = now;
                    SessionLookup::Active
                }
            }
        };
        match lookup {
            SessionLookup::Missing => {
                // Never expose a session that is absent from our bounded tracking map.
                let exists = self
                    .inner
                    .has_session(id)
                    .await
                    .map_err(HttpSessionError::Local)?;
                if exists {
                    let _ = self.inner.close_session(id).await;
                }
                Ok(false)
            }
            SessionLookup::Expired => {
                let _ = self.inner.close_session(id).await;
                Ok(false)
            }
            SessionLookup::Active => {
                let exists = self
                    .inner
                    .has_session(id)
                    .await
                    .map_err(HttpSessionError::Local)?;
                if !exists {
                    self.lock_sessions().remove(id);
                }
                Ok(exists)
            }
        }
    }

    async fn close_session(&self, id: &SessionId) -> Result<(), Self::Error> {
        self.lock_sessions().remove(id);
        self.inner
            .close_session(id)
            .await
            .map_err(HttpSessionError::Local)
    }

    async fn create_stream(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.ensure_active(id).await?;
        self.inner
            .create_stream(id, message)
            .await
            .map_err(HttpSessionError::Local)
    }

    async fn accept_message(
        &self,
        id: &SessionId,
        message: ClientJsonRpcMessage,
    ) -> Result<(), Self::Error> {
        self.ensure_active(id).await?;
        self.inner
            .accept_message(id, message)
            .await
            .map_err(HttpSessionError::Local)
    }

    async fn create_standalone_stream(
        &self,
        id: &SessionId,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.ensure_active(id).await?;
        self.inner
            .create_standalone_stream(id)
            .await
            .map_err(HttpSessionError::Local)
    }

    async fn resume(
        &self,
        id: &SessionId,
        last_event_id: String,
    ) -> Result<impl Stream<Item = ServerSseMessage> + Send + Sync + 'static, Self::Error> {
        self.ensure_active(id).await?;
        self.inner
            .resume(id, last_event_id)
            .await
            .map_err(HttpSessionError::Local)
    }
}

fn reaper_interval(timeout: Duration) -> Duration {
    (timeout / 4).clamp(Duration::from_millis(50), Duration::from_secs(30))
}

fn spawn_session_reaper(
    manager: Arc<BoundedSessionManager>,
    cancel: CancellationToken,
) -> JoinHandle<()> {
    let period = reaper_interval(manager.timeout);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                _ = ticker.tick() => manager.reap_expired().await,
            }
        }
    })
}

async fn wait_for_shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

fn spawn_shutdown_signal(
    ready: Arc<AtomicBool>,
    rmcp_cancel: CancellationToken,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        wait_for_shutdown_signal().await;
        ready.store(false, Ordering::Release);
        rmcp_cancel.cancel();
        shutdown.cancel();
    })
}

fn flatten_server_join(
    joined: Result<Result<(), std::io::Error>, tokio::task::JoinError>,
) -> anyhow::Result<()> {
    match joined {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(anyhow::anyhow!("HTTP server error: {error}")),
        Err(error) if error.is_cancelled() => Ok(()),
        Err(error) => Err(anyhow::anyhow!("HTTP server task failed: {error}")),
    }
}

async fn serve_http(config: HttpConfig) -> anyhow::Result<()> {
    let bind_host =
        parse_bind_host(&config.host).map_err(|err| anyhow::anyhow!("invalid HTTP host: {err}"))?;
    let bind_addr = match &bind_host.kind {
        BindHostKind::Ip(IpAddr::V6(ip)) => format!("[{ip}]:{}", config.port),
        BindHostKind::Ip(IpAddr::V4(ip)) => format!("{ip}:{}", config.port),
        _ => format!("{}:{}", bind_host.canonical, config.port),
    };
    let listener = TcpListener::bind(bind_addr.as_str())
        .await
        .map_err(|error| {
            anyhow::anyhow!(
                "failed to bind HTTP listener on {}:{}: {error}",
                bind_host.display_for_log(),
                config.port
            )
        })?;
    let local_addr = listener
        .local_addr()
        .map_err(|error| anyhow::anyhow!("failed to read HTTP listener address: {error}"))?;
    let actual_port = local_addr.port();
    let security = HttpSecurity::new(&config, actual_port)?;
    let display_host = security.bind.display_for_log();
    let auth_label = if security.token.is_some() {
        "bearer"
    } else {
        "loopback-no-token"
    };
    let mcp_path = config.path.clone();
    let max_sessions = config.max_sessions;
    let timeout_secs = config.session_timeout.as_secs();

    let policy = load_policy_summary();
    let shared_executes = Arc::new(Semaphore::new(MAX_IN_FLIGHT_EXECUTES));
    let manager = Arc::new(BoundedSessionManager::new(
        config.max_sessions,
        config.session_timeout,
    ));

    let rmcp_cancel = CancellationToken::new();
    let allowed_hosts = security.rmcp_allowed_hosts();
    let allowed_origins = security.rmcp_allowed_origins();
    let mut rmcp_config = StreamableHttpServerConfig::default()
        .with_legacy_session_mode(true)
        .with_cancellation_token(rmcp_cancel.child_token())
        .with_max_request_body_bytes(MAX_HTTP_BODY_BYTES)
        .with_allowed_hosts(allowed_hosts);
    if !allowed_origins.is_empty() {
        rmcp_config = rmcp_config
            .with_allowed_origins(allowed_origins)
            .enforce_origin_validation();
    }

    let policy_valid = policy.config_error().is_none();
    let policy_for_factory = policy;
    let executes_for_factory = shared_executes;
    let service = StreamableHttpService::new(
        move || -> Result<JumpServer, std::io::Error> {
            Ok(JumpServer::from_policy(
                policy_for_factory.clone(),
                executes_for_factory.clone(),
            ))
        },
        manager.clone(),
        rmcp_config,
    );

    let ready = Arc::new(AtomicBool::new(true));
    let state = Arc::new(HttpState {
        security,
        manager: manager.clone(),
        ready: ready.clone(),
        policy_valid,
    });
    let app = build_router(state, service);
    let reaper = spawn_session_reaper(manager.clone(), rmcp_cancel.child_token());
    let shutdown = CancellationToken::new();
    let signal_task = spawn_shutdown_signal(ready.clone(), rmcp_cancel.clone(), shutdown.clone());

    let shutdown_for_server = shutdown.clone();
    let mut server_task = tokio::spawn(async move {
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown_for_server.cancelled_owned())
            .await
    });

    eprintln!(
        "[jump] MCP Streamable HTTP listening on http://{display_host}:{actual_port}{mcp_path} (sessions: max {max_sessions}, timeout {timeout_secs}s, auth: {auth_label})"
    );

    let serve_result = tokio::select! {
        joined = &mut server_task => {
            shutdown.cancel();
            flatten_server_join(joined)
        }
        _ = shutdown.cancelled() => {
            ready.store(false, Ordering::Release);
            rmcp_cancel.cancel();
            match tokio::time::timeout(SHUTDOWN_DRAIN_TIMEOUT, &mut server_task).await {
                Ok(joined) => flatten_server_join(joined),
                Err(_) => {
                    server_task.abort();
                    let _ = server_task.await;
                    Err(anyhow::anyhow!("HTTP server graceful drain timed out"))
                }
            }
        }
    };

    ready.store(false, Ordering::Release);
    rmcp_cancel.cancel();
    shutdown.cancel();
    signal_task.abort();
    let _ = signal_task.await;
    if tokio::time::timeout(SHUTDOWN_CLOSE_TIMEOUT, manager.close_all())
        .await
        .is_err()
    {
        eprintln!("[jump] HTTP session close timed out during shutdown");
    }
    reaper.abort();
    let _ = reaper.await;

    serve_result?;
    eprintln!("[jump] MCP Streamable HTTP stopped");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{JumpServer, PolicySummary};
    use axum::http::HeaderName;

    fn resolve(args: McpArgs, env: &[(&str, &str)]) -> anyhow::Result<ResolvedMcp> {
        resolve_mcp_config_with(args, &|name| {
            Ok(env
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_string()))
        })
    }

    fn http_config(args: McpArgs, env: &[(&str, &str)]) -> HttpConfig {
        match resolve(args, env).expect("valid HTTP config") {
            ResolvedMcp::Http(config) => config,
            ResolvedMcp::Stdio => panic!("expected HTTP config"),
        }
    }

    fn security(host: &str, port: u16, token: Option<&str>) -> HttpSecurity {
        let config = HttpConfig {
            host: host.to_string(),
            port,
            path: "/mcp".to_string(),
            max_sessions: 4,
            session_timeout: Duration::from_secs(900),
            token: token.map(str::to_string),
        };
        HttpSecurity::new(&config, port).expect("valid security config")
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.append(
                HeaderName::from_bytes(name.as_bytes()).expect("header name"),
                HeaderValue::from_str(value).expect("header value"),
            );
        }
        map
    }

    #[test]
    fn defaults_to_stdio_and_ignores_http_env() {
        assert_eq!(
            resolve(McpArgs::default(), &[]).unwrap(),
            ResolvedMcp::Stdio
        );
        assert_eq!(
            resolve(
                McpArgs::default(),
                &[
                    ("JUMP_TRANSPORT", " STDIO "),
                    ("JUMP_HTTP_PORT", "not-a-port")
                ]
            )
            .unwrap(),
            ResolvedMcp::Stdio
        );
        assert!(resolve(McpArgs::default(), &[("JUMP_TRANSPORT", "bogus")]).is_err());
    }

    #[test]
    fn http_env_defaults_match_contract() {
        let config = http_config(McpArgs::default(), &[("JUMP_TRANSPORT", " http ")]);
        assert_eq!(config.host, "127.0.0.1");
        assert_eq!(config.port, 8765);
        assert_eq!(config.path, "/mcp");
        assert_eq!(config.max_sessions, 4);
        assert_eq!(config.session_timeout, Duration::from_secs(900));
        assert_eq!(config.token, None);
        assert!(parse_bind_host(&config.host).unwrap().is_loopback());
    }

    #[test]
    fn http_env_values_and_cli_precedence() {
        let env_config = http_config(
            McpArgs::default(),
            &[
                ("JUMP_TRANSPORT", "http"),
                ("JUMP_HTTP_HOST", "localhost"),
                ("JUMP_HTTP_PORT", "9001"),
                ("JUMP_HTTP_PATH", "/env-mcp"),
                ("JUMP_HTTP_MAX_SESSIONS", "7"),
                ("JUMP_HTTP_SESSION_TIMEOUT", "42"),
                ("JUMP_HTTP_TOKEN", "env-token"),
            ],
        );
        assert_eq!(env_config.host, "localhost");
        assert_eq!(env_config.port, 9001);
        assert_eq!(env_config.path, "/env-mcp");
        assert_eq!(env_config.max_sessions, 7);
        assert_eq!(env_config.session_timeout, Duration::from_secs(42));
        assert_eq!(env_config.token.as_deref(), Some("env-token"));

        let args = McpArgs {
            transport: Some(TransportMode::Http),
            host: Some("127.0.0.1".to_string()),
            port: Some(9100),
            path: Some("/cli-mcp".to_string()),
            max_sessions: Some(2),
            session_timeout: Some(15),
        };
        let cli_config = http_config(
            args,
            &[
                ("JUMP_TRANSPORT", "bogus"),
                ("JUMP_HTTP_HOST", "0.0.0.0"),
                ("JUMP_HTTP_PORT", "1234"),
                ("JUMP_HTTP_PATH", "/ignored"),
                ("JUMP_HTTP_MAX_SESSIONS", "99"),
                ("JUMP_HTTP_SESSION_TIMEOUT", "99"),
                ("JUMP_HTTP_TOKEN", "cli-env-token"),
            ],
        );
        assert_eq!(cli_config.host, "127.0.0.1");
        assert_eq!(cli_config.port, 9100);
        assert_eq!(cli_config.path, "/cli-mcp");
        assert_eq!(cli_config.max_sessions, 2);
        assert_eq!(cli_config.session_timeout, Duration::from_secs(15));
        assert_eq!(cli_config.token.as_deref(), Some("cli-env-token"));
        let debug = format!("{cli_config:?}");
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("cli-env-token"));
    }

    #[test]
    fn stdio_rejects_http_only_cli_flags() {
        let args = McpArgs {
            port: Some(8765),
            ..McpArgs::default()
        };
        assert!(resolve(args, &[]).is_err());
        let args = McpArgs {
            transport: Some(TransportMode::Stdio),
            host: Some("127.0.0.1".to_string()),
            ..McpArgs::default()
        };
        assert!(resolve(args, &[]).is_err());
    }

    #[test]
    fn http_config_rejects_invalid_env_and_cli_values() {
        let http = [("JUMP_TRANSPORT", "http")];
        let cases: &[&[(&str, &str)]] = &[
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_PORT", "abc")],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_PORT", "70000")],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_MAX_SESSIONS", "0")],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_MAX_SESSIONS", "65")],
            &[
                ("JUMP_TRANSPORT", "http"),
                ("JUMP_HTTP_SESSION_TIMEOUT", "0"),
            ],
            &[
                ("JUMP_TRANSPORT", "http"),
                ("JUMP_HTTP_SESSION_TIMEOUT", "86401"),
            ],
            &[
                ("JUMP_TRANSPORT", "http"),
                ("JUMP_HTTP_HOST", "http://127.0.0.1"),
            ],
            &[
                ("JUMP_TRANSPORT", "http"),
                ("JUMP_HTTP_HOST", "127.0.0.1:8765"),
            ],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_PATH", "mcp")],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_PATH", "/ready")],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_PATH", "/{session}")],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_TOKEN", "bad token")],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_HOST", "0.0.0.0")],
            &[
                ("JUMP_TRANSPORT", "http"),
                ("JUMP_HTTP_HOST", "example.com"),
            ],
            &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_HOST", "::")],
        ];
        for env in cases {
            assert!(
                resolve(McpArgs::default(), env).is_err(),
                "config should fail: {env:?}"
            );
        }
        assert!(
            resolve(
                McpArgs {
                    transport: Some(TransportMode::Http),
                    max_sessions: Some(0),
                    ..McpArgs::default()
                },
                &http
            )
            .is_err()
        );
        assert!(
            resolve(
                McpArgs {
                    transport: Some(TransportMode::Http),
                    max_sessions: Some(65),
                    ..McpArgs::default()
                },
                &http
            )
            .is_err()
        );
        assert!(
            resolve(
                McpArgs {
                    transport: Some(TransportMode::Http),
                    session_timeout: Some(0),
                    ..McpArgs::default()
                },
                &http
            )
            .is_err()
        );
        assert!(
            resolve(
                McpArgs {
                    transport: Some(TransportMode::Http),
                    session_timeout: Some(86_401),
                    ..McpArgs::default()
                },
                &http
            )
            .is_err()
        );
        let bounds = http_config(
            McpArgs {
                transport: Some(TransportMode::Http),
                max_sessions: Some(64),
                session_timeout: Some(86_400),
                ..McpArgs::default()
            },
            &http,
        );
        assert_eq!(bounds.max_sessions, 64);
        assert_eq!(bounds.session_timeout, Duration::from_secs(86_400));
        assert!(parse_http_token(Some("   ".to_string())).unwrap().is_none());
        assert_eq!(
            parse_http_token(Some("  token-123 \n".to_string())).unwrap(),
            Some("token-123".to_string())
        );
        assert!(parse_http_token(Some("token\ninner".to_string())).is_err());
    }

    #[test]
    fn non_loopback_requires_token_and_loopback_is_explicit() {
        for host in ["localhost", "127.0.0.1", "127.2.3.4", "::1", "[::1]"] {
            let config = http_config(
                McpArgs::default(),
                &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_HOST", host)],
            );
            assert_eq!(config.token, None, "host {host}");
            assert!(parse_bind_host(&config.host).unwrap().is_loopback());
            assert!(security(&config.host, config.port, None).token.is_none());
        }
        for host in ["0.0.0.0", "::", "192.168.1.10", "example.com"] {
            assert!(
                resolve(
                    McpArgs::default(),
                    &[("JUMP_TRANSPORT", "http"), ("JUMP_HTTP_HOST", host)]
                )
                .is_err()
            );
            let config = http_config(
                McpArgs::default(),
                &[
                    ("JUMP_TRANSPORT", "http"),
                    ("JUMP_HTTP_HOST", host),
                    ("JUMP_HTTP_TOKEN", "required-token"),
                ],
            );
            assert_eq!(config.token.as_deref(), Some("required-token"));
            assert!(HttpSecurity::new(&config, config.port).is_ok());
        }
        let non_loopback = HttpConfig {
            host: "0.0.0.0".to_string(),
            port: 8765,
            path: "/mcp".to_string(),
            max_sessions: 4,
            session_timeout: Duration::from_secs(900),
            token: None,
        };
        assert!(HttpSecurity::new(&non_loopback, 8765).is_err());
    }

    #[test]
    fn path_validation_reserves_health_and_ready_and_rejects_dynamic_routes() {
        assert_eq!(validate_mcp_path("/mcp").unwrap(), "/mcp");
        assert_eq!(
            validate_mcp_path(" /custom/mcp-2 ").unwrap(),
            "/custom/mcp-2"
        );
        assert_eq!(validate_mcp_path("/").unwrap(), "/");
        for bad in [
            "",
            "mcp",
            "/mcp?x=1",
            "/mcp#frag",
            "/mcp//x",
            "/health",
            "/ready",
            "/{session}",
            "/mcp*",
            "/mcp\\x",
            "/m cp",
            "/mcp\n",
            "/mcp\r",
            "/mcp\t",
            "/mcp\0",
        ] {
            assert!(validate_mcp_path(bad).is_err(), "path should fail: {bad:?}");
        }
        assert!(validate_mcp_path("/mcp\n").is_err());
        assert!(validate_mcp_path("\t/mcp").is_err());
    }

    #[test]
    fn host_policy_accepts_only_configured_authority_aliases() {
        let sec = security("127.0.0.1", 8765, None);
        for host in ["127.0.0.1:8765", "localhost:8765", "[::1]:8765"] {
            let headers = headers(&[("host", host)]);
            let authority =
                request_authority(&Uri::from_static("/mcp"), &headers).expect("valid host header");
            assert!(sec.authority_allowed(&authority), "host {host} should pass");
        }
        for host in [
            "127.0.0.1:8766",
            "127.0.0.1",
            "evil.test:8765",
            "localhost.evil:8765",
            "[2001:db8::1]:8765",
        ] {
            let headers = headers(&[("host", host)]);
            let authority = request_authority(&Uri::from_static("/mcp"), &headers)
                .unwrap_or_else(|err| panic!("host {host} should parse: {err}"));
            assert!(
                !sec.authority_allowed(&authority),
                "host {host} should be denied"
            );
        }
        for host in [
            "[::1",
            "localhost:0",
            "localhost:abc",
            "evil@host:8765",
            "host/path",
        ] {
            let headers = headers(&[("host", host)]);
            assert!(
                request_authority(&Uri::from_static("/mcp"), &headers).is_err(),
                "host {host} should be malformed"
            );
        }
        let duplicate = headers(&[("host", "localhost:8765"), ("host", "127.0.0.1:8765")]);
        assert!(request_authority(&Uri::from_static("/mcp"), &duplicate).is_err());
        assert!(request_authority(&Uri::from_static("/mcp"), &HeaderMap::new()).is_err());
        let absolute_uri = Uri::from_static("http://localhost:8765/mcp");
        let authority = request_authority(&absolute_uri, &HeaderMap::new())
            .expect("HTTP/2-style authority fallback");
        assert!(sec.authority_allowed(&authority));

        let port80 = security("127.0.0.1", 80, None);
        let headers = headers(&[("host", "localhost")]);
        let authority = request_authority(&Uri::from_static("/mcp"), &headers).unwrap();
        assert!(port80.authority_allowed(&authority));
    }

    #[test]
    fn wildcard_and_specific_non_loopback_hosts_are_strict() {
        let wildcard_v4 = security("0.0.0.0", 8765, Some("token"));
        for host in ["192.168.1.10:8765", "127.0.0.1:8765", "localhost:8765"] {
            let authority =
                request_authority(&Uri::from_static("/mcp"), &headers(&[("host", host)])).unwrap();
            assert!(wildcard_v4.authority_allowed(&authority), "host {host}");
        }
        for host in ["[::1]:8765", "evil.test:8765", "192.168.1.10:8766"] {
            let authority =
                request_authority(&Uri::from_static("/mcp"), &headers(&[("host", host)])).unwrap();
            assert!(!wildcard_v4.authority_allowed(&authority), "host {host}");
        }
        assert!(wildcard_v4.rmcp_allowed_hosts().is_empty());
        assert!(wildcard_v4.rmcp_allowed_origins().is_empty());

        let specific = security("192.168.1.10", 8765, Some("token"));
        for host in ["192.168.1.10:8765"] {
            let authority =
                request_authority(&Uri::from_static("/mcp"), &headers(&[("host", host)])).unwrap();
            assert!(specific.authority_allowed(&authority));
        }
        for host in ["localhost:8765", "192.168.1.11:8765", "evil.test:8765"] {
            let authority =
                request_authority(&Uri::from_static("/mcp"), &headers(&[("host", host)])).unwrap();
            assert!(!specific.authority_allowed(&authority), "host {host}");
        }
    }

    #[test]
    fn origin_policy_accepts_same_origin_and_rejects_others() {
        let sec = security("127.0.0.1", 8765, None);
        assert_eq!(request_origin(&HeaderMap::new()), Ok(None));

        for origin in ["http://localhost:8765", "http://127.0.0.1:8765"] {
            let parsed = request_origin(&headers(&[("origin", origin)]))
                .expect("valid origin")
                .expect("present origin");
            assert!(sec.authority_allowed(&parsed), "origin {origin}");
        }
        let parsed = request_origin(&headers(&[("origin", "http://localhost:8766")]))
            .expect("valid origin shape")
            .unwrap();
        assert!(!sec.authority_allowed(&parsed));
        let parsed = request_origin(&headers(&[("origin", "http://evil.test:8765")]))
            .expect("valid origin shape")
            .unwrap();
        assert!(!sec.authority_allowed(&parsed));

        for bad in [
            "null",
            "https://localhost:8765",
            "http://localhost:8765/path",
            "http://user@localhost:8765",
            "http://localhost:8765?x",
            "not-an-origin",
        ] {
            assert!(
                request_origin(&headers(&[("origin", bad)])).is_err(),
                "origin should fail: {bad}"
            );
        }
        let duplicate = headers(&[
            ("origin", "http://localhost:8765"),
            ("origin", "http://localhost:8765"),
        ]);
        assert!(request_origin(&duplicate).is_err());
    }

    #[test]
    fn rmcp_allowlists_match_concrete_bind() {
        let sec = security("127.0.0.1", 8765, None);
        let hosts = sec.rmcp_allowed_hosts();
        assert!(hosts.contains(&"127.0.0.1:8765".to_string()));
        assert!(hosts.contains(&"localhost:8765".to_string()));
        assert!(hosts.contains(&"[::1]:8765".to_string()));
        let origins = sec.rmcp_allowed_origins();
        assert!(origins.contains(&"http://127.0.0.1:8765".to_string()));
        assert!(origins.contains(&"http://localhost:8765".to_string()));
        assert!(origins.contains(&"http://[::1]:8765".to_string()));
        assert!(origins.iter().all(|origin| origin.starts_with("http://")));

        let dns = security("example.com", 8765, Some("token"));
        assert_eq!(
            dns.rmcp_allowed_hosts(),
            vec!["example.com:8765".to_string()]
        );
        assert_eq!(
            dns.rmcp_allowed_origins(),
            vec!["http://example.com:8765".to_string()]
        );
    }

    #[test]
    fn bearer_auth_requires_one_exact_header() {
        let expected = "secret-token";
        assert!(bearer_is_authorized(
            &headers(&[("authorization", "Bearer secret-token")]),
            expected
        ));
        assert!(bearer_is_authorized(
            &headers(&[("authorization", "bearer secret-token")]),
            expected
        ));
        for bad in [
            "Bearer wrong-token",
            "Basic secret-token",
            "Bearer  secret-token",
            "Bearer secret-token extra",
            "secret-token",
            "",
        ] {
            assert!(
                !bearer_is_authorized(&headers(&[("authorization", bad)]), expected),
                "authorization should fail: {bad:?}"
            );
        }
        assert!(!bearer_is_authorized(&HeaderMap::new(), expected));
        let duplicate = headers(&[
            ("authorization", "Bearer secret-token"),
            ("authorization", "Bearer wrong-token"),
        ]);
        assert!(!bearer_is_authorized(&duplicate, expected));
        assert!(!bearer_is_authorized(
            &headers(&[("authorization", "Bearer ")]),
            ""
        ));
        assert!(constant_time_eq(b"same", b"same"));
        assert!(!constant_time_eq(b"same", b"sane"));
        assert!(!constant_time_eq(b"short", b"longer"));
    }

    #[test]
    fn content_length_limit_rejects_only_oversized_values() {
        let mut map = HeaderMap::new();
        map.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&MAX_HTTP_BODY_BYTES.to_string()).unwrap(),
        );
        assert!(!content_length_exceeds(&map, MAX_HTTP_BODY_BYTES));
        map.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&(MAX_HTTP_BODY_BYTES + 1).to_string()).unwrap(),
        );
        assert!(content_length_exceeds(&map, MAX_HTTP_BODY_BYTES));
        map.insert(header::CONTENT_LENGTH, HeaderValue::from_static("invalid"));
        assert!(!content_length_exceeds(&map, MAX_HTTP_BODY_BYTES));
        assert!(!content_length_exceeds(
            &HeaderMap::new(),
            MAX_HTTP_BODY_BYTES
        ));
    }

    fn test_service(
        manager: Arc<BoundedSessionManager>,
    ) -> StreamableHttpService<JumpServer, BoundedSessionManager> {
        StreamableHttpService::new(
            || -> Result<JumpServer, std::io::Error> {
                Ok(JumpServer::from_policy(
                    PolicySummary::from_parts(None, None),
                    Arc::new(Semaphore::new(1)),
                ))
            },
            manager,
            StreamableHttpServerConfig::default(),
        )
    }

    fn test_router_with_ready(host: &str, port: u16, token: Option<&str>, ready: bool) -> Router {
        test_router_with_ready_and_policy(host, port, token, ready, true)
    }

    fn test_router_with_ready_and_policy(
        host: &str,
        port: u16,
        token: Option<&str>,
        ready: bool,
        policy_valid: bool,
    ) -> Router {
        let security = security(host, port, token);
        let manager = Arc::new(BoundedSessionManager::new(4, Duration::from_secs(900)));
        let state = Arc::new(HttpState {
            security,
            manager: manager.clone(),
            ready: Arc::new(AtomicBool::new(ready)),
            policy_valid,
        });
        build_router(state, test_service(manager))
    }

    fn test_router_with_manager(
        manager: Arc<BoundedSessionManager>,
        policy_valid: bool,
    ) -> Router {
        let state = Arc::new(HttpState {
            security: security("127.0.0.1", 8765, Some("secret")),
            manager: manager.clone(),
            ready: Arc::new(AtomicBool::new(true)),
            policy_valid,
        });
        build_router(state, test_service(manager))
    }

    fn test_router(host: &str, port: u16, token: Option<&str>) -> Router {
        test_router_with_ready(host, port, token, true)
    }

    fn test_request(method: Method, path: &str, headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            builder = builder.header(*name, *value);
        }
        builder.body(Body::empty()).expect("test request")
    }

    #[test]
    fn http_session_servers_share_the_global_execute_semaphore() {
        let shared = Arc::new(Semaphore::new(MAX_IN_FLIGHT_EXECUTES));
        let first = JumpServer::from_policy(PolicySummary::from_parts(None, None), shared.clone());
        let second = JumpServer::from_policy(PolicySummary::from_parts(None, None), shared.clone());
        assert!(Arc::ptr_eq(&first.executes, &second.executes));
        let permits: Vec<_> = (0..MAX_IN_FLIGHT_EXECUTES)
            .map(|_| first.executes.clone().try_acquire_owned().expect("permit"))
            .collect();
        assert!(second.executes.clone().try_acquire_owned().is_err());
        drop(permits);
        assert!(second.executes.clone().try_acquire_owned().is_ok());
    }

    #[test]
    fn reaper_interval_is_bounded() {
        assert_eq!(
            reaper_interval(Duration::from_secs(900)),
            Duration::from_secs(30)
        );
        assert_eq!(
            reaper_interval(Duration::from_secs(4)),
            Duration::from_secs(1)
        );
        assert_eq!(
            reaper_interval(Duration::from_millis(100)),
            Duration::from_millis(50)
        );
    }

    #[tokio::test]
    async fn health_and_ready_auth_and_guard_contract() {
        use tower::ServiceExt;

        let app = test_router("127.0.0.1", 8765, Some("secret"));
        let host = ("host", "127.0.0.1:8765");

        let response = app
            .clone()
            .oneshot(test_request(Method::GET, "/health", &[host]))
            .await
            .expect("health response");
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(test_request(Method::GET, "/ready", &[host]))
            .await
            .expect("ready response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .clone()
            .oneshot(test_request(
                Method::GET,
                "/ready",
                &[host, ("authorization", "Bearer secret")],
            ))
            .await
            .expect("authenticated ready response");
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(test_request(
                Method::GET,
                "/ready",
                &[host, ("authorization", "Bearer wrong")],
            ))
            .await
            .expect("rejected ready response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .clone()
            .oneshot(test_request(Method::POST, "/mcp", &[host]))
            .await
            .expect("unauthenticated MCP response");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .clone()
            .oneshot(test_request(
                Method::GET,
                "/health",
                &[("host", "evil.test:8765")],
            ))
            .await
            .expect("bad host response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let response = app
            .clone()
            .oneshot(test_request(
                Method::GET,
                "/health",
                &[host, ("origin", "http://evil.test:8765")],
            ))
            .await
            .expect("bad origin response");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        let too_large = (MAX_HTTP_BODY_BYTES + 1).to_string();
        let response = app
            .clone()
            .oneshot(test_request(
                Method::POST,
                "/mcp",
                &[
                    host,
                    ("authorization", "Bearer secret"),
                    ("content-length", too_large.as_str()),
                ],
            ))
            .await
            .expect("oversized response");
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

        let loopback_no_token = test_router("127.0.0.1", 8765, None);
        let response = loopback_no_token
            .clone()
            .oneshot(test_request(Method::GET, "/health", &[host]))
            .await
            .expect("health without token");
        assert_eq!(response.status(), StatusCode::OK);
        let response = loopback_no_token
            .clone()
            .oneshot(test_request(Method::GET, "/ready", &[host]))
            .await
            .expect("ready without token");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = loopback_no_token
            .clone()
            .oneshot(test_request(Method::POST, "/mcp", &[host]))
            .await
            .expect("loopback MCP response");
        assert_ne!(response.status(), StatusCode::UNAUTHORIZED);
        assert_ne!(response.status(), StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn draining_rejects_new_work_while_health_stays_live() {
        use tower::ServiceExt;

        let app = test_router_with_ready("127.0.0.1", 8765, Some("secret"), false);
        let host = ("host", "127.0.0.1:8765");

        let response = app
            .clone()
            .oneshot(test_request(Method::GET, "/health", &[host]))
            .await
            .expect("health during drain");
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .clone()
            .oneshot(test_request(Method::GET, "/ready", &[host]))
            .await
            .expect("unauthenticated ready during drain");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .clone()
            .oneshot(test_request(
                Method::GET,
                "/ready",
                &[host, ("authorization", "Bearer secret")],
            ))
            .await
            .expect("authenticated ready during drain");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        let response = app
            .clone()
            .oneshot(test_request(
                Method::POST,
                "/mcp",
                &[host, ("authorization", "Bearer secret")],
            ))
            .await
            .expect("MCP request during drain");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn bounded_session_manager_enforces_max_sessions_and_close() {
        let manager = Arc::new(BoundedSessionManager::new(1, Duration::from_secs(60)));
        let (first_id, _first_transport) = manager.create_session().await.expect("first session");
        assert!(matches!(
            manager.create_session().await,
            Err(HttpSessionError::Limit { max: 1 })
        ));
        assert!(manager.has_session(&first_id).await.unwrap());
        assert_eq!(manager.active_count().await, 1);
        manager.close_session(&first_id).await.unwrap();
        assert!(!manager.has_session(&first_id).await.unwrap());
        assert_eq!(manager.active_count().await, 0);
        let (second_id, _second_transport) =
            manager.create_session().await.expect("second session");
        manager.close_session(&second_id).await.unwrap();
    }

    #[tokio::test]
    async fn bounded_session_manager_expires_idle_sessions_and_frees_capacity() {
        let manager = BoundedSessionManager::new(1, Duration::from_millis(40));
        let (first_id, _first_transport) = manager.create_session().await.expect("first session");
        assert_eq!(manager.active_count().await, 1);
        tokio::time::sleep(Duration::from_millis(90)).await;
        assert!(!manager.has_session(&first_id).await.unwrap());
        assert_eq!(manager.active_count().await, 0);

        let (second_id, _second_transport) =
            manager.create_session().await.expect("second session");
        assert!(manager.has_session(&second_id).await.unwrap());
        tokio::time::sleep(Duration::from_millis(90)).await;
        let (third_id, _third_transport) = manager
            .create_session()
            .await
            .expect("session after lazy expiry purge");
        manager.close_session(&third_id).await.unwrap();
        manager.close_all().await;
    }

    #[tokio::test]
    async fn ready_is_503_for_invalid_policy_without_exposing_details() {
        use tower::ServiceExt;

        let app = test_router_with_ready_and_policy(
            "127.0.0.1",
            8765,
            Some("secret"),
            true,
            false,
        );
        let response = app
            .oneshot(test_request(
                Method::GET,
                "/ready",
                &[
                    ("host", "127.0.0.1:8765"),
                    ("authorization", "Bearer secret"),
                ],
            ))
            .await
            .expect("ready response");
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        let body = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("ready body");
        assert_eq!(body.as_ref(), br#"{"status":"draining"}"#);
    }

    async fn initialize_response(app: &Router, id: u64) -> Response {
        use tower::ServiceExt;

        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": format!("race-{id}"), "version": "1" }
            }
        })
        .to_string();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header("host", "127.0.0.1:8765")
            .header("authorization", "Bearer secret")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(payload))
            .expect("initialize request");
        app.clone().oneshot(request).await.expect("initialize response")
    }

    #[tokio::test]
    async fn initialize_race_for_last_session_slot_returns_503_with_retry_after() {
        let manager = Arc::new(BoundedSessionManager::new(1, Duration::from_secs(60)));
        let app = test_router_with_manager(manager.clone(), true);

        let responses = futures::future::join_all((0..6).map(|id| initialize_response(&app, id)))
            .await;
        let mut ok = 0;
        let mut limited = 0;
        for response in responses {
            match response.status() {
                StatusCode::OK => ok += 1,
                StatusCode::SERVICE_UNAVAILABLE => {
                    limited += 1;
                    assert_eq!(
                        response
                            .headers()
                            .get(header::RETRY_AFTER)
                            .and_then(|value| value.to_str().ok()),
                        Some("1")
                    );
                    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
                        .await
                        .expect("limit body");
                    assert_eq!(body.as_ref(), br#"{"error":"session_limit_reached"}"#);
                }
                status => panic!("unexpected initialize status: {status}"),
            }
        }
        assert_eq!(ok, 1);
        assert_eq!(limited, 5);
        assert_eq!(manager.active_count().await, 1);
    }

    #[tokio::test]
    async fn stateless_request_succeeds_while_session_quota_is_full() {
        use tower::ServiceExt;

        let manager = Arc::new(BoundedSessionManager::new(1, Duration::from_secs(60)));
        let (existing_id, _transport) = manager.create_session().await.expect("existing session");
        assert_eq!(manager.active_count().await, 1);
        let app = test_router_with_manager(manager.clone(), true);

        let payload = serde_json::json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/list",
            "params": {
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {}
                }
            }
        })
        .to_string();
        let request = Request::builder()
            .method(Method::POST)
            .uri("/mcp")
            .header("host", "127.0.0.1:8765")
            .header("authorization", "Bearer secret")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/list")
            .body(Body::from(payload))
            .expect("stateless request");
        let response = app.oneshot(request).await.expect("stateless response");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(!response.headers().contains_key("mcp-session-id"));
        assert_eq!(manager.active_count().await, 1);
        manager.close_session(&existing_id).await.unwrap();
    }

    #[tokio::test]
    async fn session_limit_normalization_only_touches_exact_quota_error() {
        let limit_body = format!(
            "Encounter an error when create session: {}",
            HttpSessionError::Limit { max: 4 }
        );
        let known = Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .body(Body::from(limit_body))
            .unwrap();
        let mapped = normalize_session_limit_response(known, 4).await;
        assert_eq!(mapped.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            mapped
                .headers()
                .get(header::RETRY_AFTER)
                .and_then(|value| value.to_str().ok()),
            Some("1")
        );
        let mapped_body = axum::body::to_bytes(mapped.into_body(), usize::MAX)
            .await
            .unwrap();
        assert_eq!(mapped_body.as_ref(), br#"{"error":"session_limit_reached"}"#);

        for body in [
            "Encounter an error when create session: local failure",
            "Encounter an error when create stream: session limit reached (max 4)",
            "Encounter an error when check session: session limit reached (max 4)",
        ] {
            let other = Response::builder()
                .status(StatusCode::INTERNAL_SERVER_ERROR)
                .header("x-preserved", "yes")
                .body(Body::from(body))
                .unwrap();
            let kept = normalize_session_limit_response(other, 4).await;
            assert_eq!(kept.status(), StatusCode::INTERNAL_SERVER_ERROR);
            assert_eq!(kept.headers().get("x-preserved").unwrap(), "yes");
            let kept_body = axum::body::to_bytes(kept.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(kept_body.as_ref(), body.as_bytes());
        }
    }
}
