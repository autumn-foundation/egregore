//! `eg serve`: the Egregore MCP tools over streamable HTTP (ADR 0008).
//!
//! `eg mcp` speaks MCP over stdio to one local agent. A fleet of agents on
//! other machines needs a network surface, and the daemon binds loopback
//! only on purpose (ADR 0003). `eg serve` is that surface:
//!
//! - It serves rmcp's streamable HTTP transport at `/mcp`, in stateless
//!   mode with JSON responses, so a call needs no session.
//! - Every request needs `Authorization: Bearer <serve token>`. The token
//!   comes from `EGREGORE_SERVE_TOKEN` only. A missing or wrong token
//!   answers 401 before any tool runs.
//! - The store and the working tree are pinned. A caller cannot pick a
//!   path on the index host through `data_dir` or `repo_path`.
//! - A write needs the `Egregore-Author` header, which zerg sets from the
//!   calling agent's own token. The header is trusted only because the
//!   caller holds the serve token.
//! - `/health` answers `{"ok":true}` with no token, for a readiness probe.
//!   It reads nothing from the store.
//!
//! `eg serve` is a client of the local daemon, as `eg mcp` is.

use std::{
    convert::Infallible,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Context as _;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Full, combinators::BoxBody};
use hyper::body::{Bytes, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};

use crate::mcp::{EgregoreMcpServer, ServedPins};

/// The environment variable that holds the serve token.
pub const SERVE_TOKEN_ENV: &str = "EGREGORE_SERVE_TOKEN";

/// The shortest serve token `eg serve` accepts.
///
/// A short token is a guessable token on a network surface.
pub const SERVE_TOKEN_MIN_CHARS: usize = 32;

/// The path that serves MCP.
pub const MCP_PATH: &str = "/mcp";

/// The path that answers a readiness probe.
pub const HEALTH_PATH: &str = "/health";

/// Settings for one `eg serve` process.
#[derive(Clone, Debug)]
pub struct ServeConfig {
    /// The store every call reads and writes.
    pub data_dir: PathBuf,
    /// The working tree freshness verdicts read.
    pub repo_path: PathBuf,
    /// The address to listen on.
    pub listen: SocketAddr,
    /// Extra `Host` values to accept, beyond loopback. A Sprite URL goes
    /// here.
    pub allowed_hosts: Vec<String>,
}

/// Why a serve token is refused at start.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ServeTokenError {
    /// The variable is not set or is empty.
    #[error("{SERVE_TOKEN_ENV} is not set; eg serve never serves without a token")]
    Missing,
    /// The token is shorter than [`SERVE_TOKEN_MIN_CHARS`].
    #[error("{SERVE_TOKEN_ENV} must be at least {SERVE_TOKEN_MIN_CHARS} characters")]
    TooShort,
}

/// Checks a serve token read from the environment.
///
/// # Errors
///
/// Returns [`ServeTokenError`] when the token is missing or too short.
pub fn validate_serve_token(token: Option<&str>) -> Result<String, ServeTokenError> {
    let token = token.map(str::trim).unwrap_or_default();
    if token.is_empty() {
        return Err(ServeTokenError::Missing);
    }
    if token.chars().count() < SERVE_TOKEN_MIN_CHARS {
        return Err(ServeTokenError::TooShort);
    }
    Ok(token.to_owned())
}

/// The answer of the gate in front of the MCP service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// `/health`: answer without a token.
    Health,
    /// `/mcp` with the right bearer token: hand to the MCP service.
    Mcp,
    /// `/mcp` with no token or a wrong one.
    Unauthorized,
    /// Any other path.
    NotFound,
}

/// Decides what to do with a request, before any tool runs.
///
/// The token comparison hashes both sides first, so it takes the same time
/// whatever the presented length is.
#[must_use]
pub fn gate(path: &str, authorization: Option<&[u8]>, token: &str) -> Gate {
    if path == HEALTH_PATH {
        return Gate::Health;
    }
    if path != MCP_PATH {
        return Gate::NotFound;
    }
    let presented = authorization.and_then(|value| value.strip_prefix(b"Bearer "));
    let Some(presented) = presented else {
        return Gate::Unauthorized;
    };
    let presented = blake3::hash(presented);
    let expected = blake3::hash(token.as_bytes());
    if crate::daemon::constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
        Gate::Mcp
    } else {
        Gate::Unauthorized
    }
}

type ServeBody = BoxBody<Bytes, Infallible>;

fn json_response(status: StatusCode, body: &serde_json::Value) -> Response<ServeBody> {
    let mut response = Response::new(Full::new(Bytes::from(body.to_string())).boxed());
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("application/json"),
    );
    response
}

fn error_response(status: StatusCode, code: &str) -> Response<ServeBody> {
    let mut response = json_response(
        status,
        &serde_json::json!({ "ok": false, "error": { "code": code } }),
    );
    if status == StatusCode::UNAUTHORIZED {
        response.headers_mut().insert(
            header::WWW_AUTHENTICATE,
            header::HeaderValue::from_static("Bearer"),
        );
    }
    response
}

/// The loopback hosts rmcp accepts by default, plus the configured ones.
fn allowed_hosts(extra: &[String]) -> Vec<String> {
    let mut hosts: Vec<String> = ["localhost", "127.0.0.1", "::1"]
        .iter()
        .map(|h| (*h).to_owned())
        .collect();
    hosts.extend(extra.iter().cloned());
    hosts
}

/// Builds the rmcp service for one config.
fn mcp_service(
    config: &ServeConfig,
) -> StreamableHttpService<EgregoreMcpServer, NeverSessionManager> {
    let server = EgregoreMcpServer::served(
        config.data_dir.clone(),
        ServedPins {
            repo_path: config.repo_path.clone(),
        },
    );
    let rmcp_config = StreamableHttpServerConfig::default()
        .with_stateful_mode(false)
        .with_json_response(true)
        .with_allowed_hosts(allowed_hosts(&config.allowed_hosts));
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        rmcp_config,
    )
}

async fn route(
    request: Request<Incoming>,
    token: Arc<str>,
    mcp: StreamableHttpService<EgregoreMcpServer, NeverSessionManager>,
) -> Result<Response<ServeBody>, Infallible> {
    let authorization = request
        .headers()
        .get(header::AUTHORIZATION)
        .map(header::HeaderValue::as_bytes);
    match gate(request.uri().path(), authorization, &token) {
        Gate::Health => Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": true }),
        )),
        Gate::NotFound => Ok(error_response(StatusCode::NOT_FOUND, "not_found")),
        Gate::Unauthorized => Ok(error_response(StatusCode::UNAUTHORIZED, "unauthorized")),
        Gate::Mcp => Ok(mcp.handle(request).await),
    }
}

/// Runs `eg serve` until the process is stopped.
///
/// Prints one JSON line `{"listening":"<addr>"}` to stdout once the
/// listener is bound, so a caller that asked for port 0 learns the port.
///
/// # Errors
///
/// Returns an error when the token is missing or short, the runtime cannot
/// start, or the address cannot be bound.
pub fn run_serve(config: &ServeConfig) -> anyhow::Result<()> {
    let token = validate_serve_token(std::env::var(SERVE_TOKEN_ENV).ok().as_deref())?;
    let runtime = tokio::runtime::Runtime::new().context("failed to create tokio runtime")?;
    runtime.block_on(serve(config, token))
}

async fn serve(config: &ServeConfig, token: String) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("failed to bind {}", config.listen))?;
    let bound = listener
        .local_addr()
        .context("failed to read the bound address")?;
    println!("{}", serde_json::json!({ "listening": bound.to_string() }));
    let token: Arc<str> = Arc::from(token);
    let mcp = mcp_service(config);
    loop {
        let (stream, _peer) = match listener.accept().await {
            Ok(pair) => pair,
            Err(error) => {
                eprintln!("eg serve: accept failed: {error}");
                continue;
            }
        };
        let token = Arc::clone(&token);
        let mcp = mcp.clone();
        tokio::spawn(async move {
            let service = hyper::service::service_fn(move |request| {
                route(request, Arc::clone(&token), mcp.clone())
            });
            let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            if let Err(error) = builder
                .serve_connection(TokioIo::new(stream), service)
                .await
            {
                eprintln!("eg serve: connection error: {error}");
            }
        });
    }
}

/// The repo path `eg serve` pins when the operator names none: the
/// process's working directory, as `eg mcp` defaults to.
#[must_use]
pub fn default_repo_path() -> PathBuf {
    std::env::current_dir().unwrap_or_else(|_| Path::new(".").to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn health_needs_no_token() {
        assert_eq!(gate("/health", None, TOKEN), Gate::Health);
    }

    #[test]
    fn mcp_needs_the_bearer_token() {
        assert_eq!(gate("/mcp", None, TOKEN), Gate::Unauthorized);
        assert_eq!(
            gate("/mcp", Some(b"Bearer nope"), TOKEN),
            Gate::Unauthorized
        );
        assert_eq!(
            gate("/mcp", Some(TOKEN.as_bytes()), TOKEN),
            Gate::Unauthorized
        );
        let good = format!("Bearer {TOKEN}");
        assert_eq!(gate("/mcp", Some(good.as_bytes()), TOKEN), Gate::Mcp);
    }

    #[test]
    fn other_paths_are_not_found_even_with_a_token() {
        let good = format!("Bearer {TOKEN}");
        assert_eq!(gate("/", Some(good.as_bytes()), TOKEN), Gate::NotFound);
        assert_eq!(gate("/mcp/x", Some(good.as_bytes()), TOKEN), Gate::NotFound);
    }

    #[test]
    fn token_must_be_present_and_long() {
        assert_eq!(validate_serve_token(None), Err(ServeTokenError::Missing));
        assert_eq!(
            validate_serve_token(Some("  ")),
            Err(ServeTokenError::Missing)
        );
        assert_eq!(
            validate_serve_token(Some("short")),
            Err(ServeTokenError::TooShort)
        );
        assert_eq!(validate_serve_token(Some(TOKEN)).as_deref(), Ok(TOKEN));
    }

    #[test]
    fn loopback_hosts_stay_allowed() {
        let hosts = allowed_hosts(&["eg-mark.sprites.app".to_owned()]);
        assert!(hosts.contains(&"127.0.0.1".to_owned()));
        assert!(hosts.contains(&"eg-mark.sprites.app".to_owned()));
    }
}
