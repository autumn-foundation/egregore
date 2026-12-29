//! `eg serve`: the Egregore MCP tools over streamable HTTP (ADR 0008).
//!
//! `eg mcp` speaks MCP over stdio to one local agent. A fleet of agents on
//! other machines needs a network surface, and the daemon binds loopback
//! only on purpose (ADR 0003). `eg serve` is that surface:
//!
//! - It serves rmcp's streamable HTTP transport at `/mcp`, in stateless
//!   mode with JSON responses, so a call needs no session.
//! - Every request needs the serve token, as `Authorization: Bearer
//!   <token>` or as `Egregore-Token: <token>`. The second form is for a
//!   host whose proxy takes `Authorization` itself, as a Sprite URL does.
//!   The token comes from `EGREGORE_SERVE_TOKEN` only. A missing or wrong
//!   token answers 401 before any tool runs.
//! - The store and the working tree are pinned. A caller cannot pick a
//!   path on the index host through `data_dir` or `repo_path`.
//! - A write needs the `Egregore-Author` header, which zerg sets from the
//!   calling agent's own token. The header is trusted only because the
//!   caller holds the serve token.
//! - `/health` answers `{"ok":true}` with no token, for a readiness probe.
//!   It reads nothing from the store.
//!
//! `eg serve` is a client of the local daemon, as `eg mcp` is. With `--engine`
//! it opens the store itself ([`crate::engine::service`]), in the new layout,
//! and no daemon runs (ADR `the-database-is-the-engine`).

use std::{
    convert::Infallible,
    net::SocketAddr,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use anyhow::Context as _;
use http::{Request, Response, StatusCode, header};
use http_body_util::{BodyExt as _, Full, combinators::BoxBody};
use hyper::body::{Bytes, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};

use crate::engine::service::Engine;
#[cfg(feature = "embeddings")]
use crate::engine::service::Loader;
use crate::mcp::{EgregoreMcpServer, ServedPins};
use crate::own_binary::own_binary;
use crate::records_cache::RecordsCache;
use crate::run_log::{RunRecord, SERVE_RUN_FILE, StopReason, StopSignals, exit_now};
use crate::serve_data::{DataError, DataFeed, DataFeeds};
use crate::serve_feed::{
    CodeFeedRequest, FeedConfig, FeedLimits, Feeds, GithubFeedRequest, Started,
};
use crate::sprite_task;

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

/// Which process has the store of `eg serve` open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreOwner {
    /// The local daemon, which `eg serve` calls.
    Daemon,
    /// `eg serve` itself, in the new layout (`--engine`).
    Engine,
    /// `eg serve` itself, with vectors of the code for `search_code`
    /// (`--engine --embed`).
    #[cfg(feature = "embeddings")]
    EngineWithVectors,
}

/// Settings for one `eg serve` process.
#[derive(Clone, Debug)]
pub struct ServeConfig {
    /// Who has the store open.
    pub owner: StoreOwner,
    /// An old store whose reports come along. For the engine only.
    pub copy_from: Option<PathBuf>,
    /// The store every call reads and writes.
    pub data_dir: PathBuf,
    /// The working tree freshness verdicts read.
    pub repo_path: PathBuf,
    /// The address to listen on.
    pub listen: SocketAddr,
    /// Extra `Host` values to accept, beyond loopback.
    pub allowed_hosts: Vec<String>,
    /// Accept any `Host`. The serve token still gates every route but
    /// `/health`, so a rebound name reaches nothing without it.
    pub any_host: bool,
    /// Where feed clones and replay outputs live, outside the store.
    pub feeds_dir: PathBuf,
    /// Allow `file://` feed remotes. For tests only.
    pub allow_local_remotes: bool,
    /// What one feed run may spend (issue #533).
    pub feed_limits: FeedLimits,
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
    /// `/feed/code`, `/feed/github` or `/feed/status` with the right
    /// token. Agents never reach these: zerg forwards only MCP calls to an
    /// index.
    Feed,
    /// A data feed with the right token: `/feed/runs`, `/feed/board`,
    /// `/feed/project`, `/feed/logs` or `/feed/spans`.
    Data(DataFeed),
}

/// The header that carries the serve token when `Authorization` belongs
/// to a proxy in front of `eg serve`.
pub const TOKEN_HEADER: &str = "egregore-token";

/// The serve token that a request presents: the `Egregore-Token` header
/// when it is there, else the bearer token of `Authorization`.
#[must_use]
pub fn presented_token(headers: &http::HeaderMap) -> Option<&[u8]> {
    if let Some(value) = headers.get(TOKEN_HEADER) {
        return Some(value.as_bytes());
    }
    headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.as_bytes().strip_prefix(b"Bearer "))
}

/// Decides what to do with a request, before any tool runs. `presented` is
/// the token that the request carries ([`presented_token`]).
///
/// The token comparison hashes both sides first, so it takes the same time
/// whatever the presented length is.
#[must_use]
pub fn gate(path: &str, presented: Option<&[u8]>, token: &str) -> Gate {
    if path == HEALTH_PATH {
        return Gate::Health;
    }
    let feed = path == crate::serve_feed::FEED_CODE_PATH
        || path == crate::serve_feed::FEED_GITHUB_PATH
        || path == crate::serve_feed::FEED_STATUS_PATH;
    let data = DataFeed::from_path(path);
    if path != MCP_PATH && !feed && data.is_none() {
        return Gate::NotFound;
    }
    let Some(presented) = presented else {
        return Gate::Unauthorized;
    };
    let presented = blake3::hash(presented);
    let expected = blake3::hash(token.as_bytes());
    if !crate::daemon::constant_time_eq(presented.as_bytes(), expected.as_bytes()) {
        Gate::Unauthorized
    } else if feed {
        Gate::Feed
    } else if let Some(data) = data {
        Gate::Data(data)
    } else {
        Gate::Mcp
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
    records: Arc<RecordsCache>,
    engine: Option<Arc<Engine>>,
) -> StreamableHttpService<EgregoreMcpServer, NeverSessionManager> {
    let server = EgregoreMcpServer::served(
        config.data_dir.clone(),
        ServedPins {
            repo_path: config.repo_path.clone(),
        },
    )
    .with_records_cache(records)
    .release_records_when_idle()
    .with_engine(engine);
    let rmcp_config = StreamableHttpServerConfig::default()
        .with_stateful_mode(false)
        .with_json_response(true);
    let rmcp_config = if config.any_host {
        rmcp_config.disable_allowed_hosts()
    } else {
        rmcp_config.with_allowed_hosts(allowed_hosts(&config.allowed_hosts))
    };
    StreamableHttpService::new(
        move || Ok(server.clone()),
        Arc::new(NeverSessionManager::default()),
        rmcp_config,
    )
}

/// The longest feed request body `eg serve` reads.
const FEED_BODY_MAX_BYTES: usize = 16 * 1024;

async fn feed(request: Request<Incoming>, feeds: Arc<Feeds>) -> Response<ServeBody> {
    if request.uri().path() == crate::serve_feed::FEED_STATUS_PATH {
        if request.method() != http::Method::GET {
            return error_response(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
        }
        return json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": true, "repos": feeds.status() }),
        );
    }
    if request.method() != http::Method::POST {
        return error_response(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    }
    let path = request.uri().path().to_owned();
    let limited = http_body_util::Limited::new(request.into_body(), FEED_BODY_MAX_BYTES);
    let Ok(body) = limited.collect().await else {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large");
    };
    let bytes = body.to_bytes();
    let started = if path == crate::serve_feed::FEED_GITHUB_PATH {
        let Ok(parsed) = serde_json::from_slice::<GithubFeedRequest>(&bytes) else {
            return error_response(StatusCode::BAD_REQUEST, "invalid_feed");
        };
        feeds.start_github(parsed)
    } else {
        let Ok(parsed) = serde_json::from_slice::<CodeFeedRequest>(&bytes) else {
            return error_response(StatusCode::BAD_REQUEST, "invalid_feed");
        };
        feeds.start(parsed)
    };
    match started {
        Started::Running => json_response(
            StatusCode::ACCEPTED,
            &serde_json::json!({ "ok": true, "state": "running" }),
        ),
        Started::Busy => error_response(StatusCode::CONFLICT, "feed_busy"),
        Started::Refused(error) => error_response(StatusCode::BAD_REQUEST, error.code()),
    }
}

async fn data_feed(
    request: Request<Incoming>,
    feed: DataFeed,
    data: Arc<DataFeeds>,
) -> Response<ServeBody> {
    if request.method() != http::Method::POST {
        return error_response(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
    }
    let query = request.uri().query().unwrap_or_default().to_owned();
    let limited =
        http_body_util::Limited::new(request.into_body(), crate::serve_data::DATA_BODY_MAX_BYTES);
    let Ok(body) = limited.collect().await else {
        return error_response(StatusCode::PAYLOAD_TOO_LARGE, "body_too_large");
    };
    let Ok(text) = String::from_utf8(body.to_bytes().to_vec()) else {
        return error_response(StatusCode::BAD_REQUEST, "invalid_batch");
    };
    let written = tokio::task::spawn_blocking(move || data.write(feed, &query, &text)).await;
    match written {
        Ok(Ok(records)) => json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": true, "records_sent": records }),
        ),
        Ok(Err(error)) => data_error_response(error),
        Err(_) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "feed_failed"),
    }
}

/// The answer to a data feed batch that was not written.
///
/// A busy daemon answers its own status and code with `retry_after_ms` and a
/// `Retry-After` header, never `502` (issue #639). A caller backs off on
/// that answer and sends the batch again. A daemon that does not answer in
/// time answers `504 daemon_timeout`.
fn data_error_response(error: DataError) -> Response<ServeBody> {
    match error {
        DataError::Invalid(line) => json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({
                "ok": false,
                "error": {
                    "code": "invalid_batch",
                    "line": line.line,
                    "field": line.field,
                    "problem": line.problem,
                },
            }),
        ),
        DataError::Busy => error_response(StatusCode::CONFLICT, "feed_busy"),
        error @ DataError::BadRequest(_) => error_response(StatusCode::BAD_REQUEST, error.code()),
        DataError::Overloaded(busy) => {
            let status = StatusCode::from_u16(busy.code.http_status())
                .unwrap_or(StatusCode::SERVICE_UNAVAILABLE);
            let mut response = json_response(
                status,
                &serde_json::json!({
                    "ok": false,
                    "error": {
                        "code": busy.code.as_str(),
                        "retry_after_ms": busy.retry_after_ms,
                    },
                }),
            );
            // Retry-After counts whole seconds. Round up, so a caller that
            // reads only the header never comes back too soon.
            let seconds = busy.retry_after_ms.div_ceil(1_000).max(1);
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, header::HeaderValue::from(seconds));
            response
        }
        DataError::TimedOut(detail) => json_response(
            StatusCode::GATEWAY_TIMEOUT,
            &serde_json::json!({
                "ok": false,
                "error": { "code": "daemon_timeout", "detail": detail },
            }),
        ),
        DataError::Failed(detail) => json_response(
            StatusCode::BAD_GATEWAY,
            &serde_json::json!({
                "ok": false,
                "error": { "code": "feed_failed", "detail": detail },
            }),
        ),
    }
}

async fn route(
    request: Request<Incoming>,
    token: Arc<str>,
    mcp: StreamableHttpService<EgregoreMcpServer, NeverSessionManager>,
    feeds: Arc<Feeds>,
    data: Arc<DataFeeds>,
) -> Result<Response<ServeBody>, Infallible> {
    let presented = presented_token(request.headers());
    let gate = gate(request.uri().path(), presented, &token);
    // A served call that runs past a second holds the Sprite until it
    // answers. The token check comes first, so a probe holds nothing.
    let _busy = matches!(gate, Gate::Mcp | Gate::Feed | Gate::Data(_)).then(sprite_task::soon);
    match gate {
        Gate::Health => Ok(json_response(
            StatusCode::OK,
            &serde_json::json!({ "ok": true }),
        )),
        Gate::NotFound => Ok(error_response(StatusCode::NOT_FOUND, "not_found")),
        Gate::Unauthorized => Ok(error_response(StatusCode::UNAUTHORIZED, "unauthorized")),
        Gate::Mcp => Ok(mcp.handle(request).await),
        Gate::Feed => Ok(feed(request, feeds).await),
        Gate::Data(kind) => Ok(data_feed(request, kind, data).await),
    }
}

/// How long the requests in flight may take once `eg serve` stops. A Sprite
/// kills a service ten seconds after its SIGTERM, so this leaves room.
const DRAIN: Duration = Duration::from_secs(5);

/// How long the threads of a tool or feed call may hold up the exit after
/// the drain.
const EXIT_GRACE: Duration = Duration::from_secs(1);

/// Runs `eg serve` until the process is stopped.
///
/// Prints one JSON line `{"listening":"<addr>"}` to stdout once the
/// listener is bound, so a caller that asked for port 0 learns the port.
///
/// SIGTERM or Ctrl-C stops it: it takes no new connection, and gives the
/// requests in flight [`DRAIN`] to end. A second signal ends it at once.
///
/// # Errors
///
/// Returns an error when the token is missing or short, the runtime cannot
/// start, or the address cannot be bound.
pub fn run_serve(config: &ServeConfig) -> anyhow::Result<()> {
    let token = validate_serve_token(std::env::var(SERVE_TOKEN_ENV).ok().as_deref())?;
    let runtime = tokio::runtime::Runtime::new().context("failed to create tokio runtime")?;
    // On a Sprite, served calls and feed runs hold the Sprite running.
    sprite_task::install(sprite_task::SERVE_TASK);
    let record = RunRecord::start("eg-serve", &config.feeds_dir.join(SERVE_RUN_FILE));
    // Before the address goes out: a server that answers has its store.
    let engine = match open_engine(config) {
        Ok(engine) => engine,
        Err(error) => {
            record.stop(StopReason::Failed);
            return Err(error);
        }
    };
    let result = runtime.block_on(serve(config, engine.clone(), token, &record));
    if let Some(engine) = engine {
        engine.stop();
    }
    // A drop of the runtime waits for every blocking call, and a tool call on
    // a daemon that does not answer lasts minutes.
    runtime.shutdown_timeout(EXIT_GRACE);
    record.stop(*result.as_ref().unwrap_or(&StopReason::Failed));
    result.map(drop)
}

/// Opens the store when this process owns it.
fn open_engine(config: &ServeConfig) -> anyhow::Result<Option<Arc<Engine>>> {
    let loader = match config.owner {
        StoreOwner::Daemon => return Ok(None),
        StoreOwner::Engine => None,
        #[cfg(feature = "embeddings")]
        StoreOwner::EngineWithVectors => {
            let load: Loader = Box::new(|| Ok(Arc::new(crate::code_search::CodeModel::load()?)));
            Some(load)
        }
    };
    let engine = Engine::open(&config.data_dir, loader)
        .with_context(|| format!("failed to open the store {}", config.data_dir.display()))?;
    Ok(Some(engine))
}

async fn serve(
    config: &ServeConfig,
    engine: Option<Arc<Engine>>,
    token: String,
    record: &RunRecord,
) -> anyhow::Result<StopReason> {
    let listener = tokio::net::TcpListener::bind(config.listen)
        .await
        .with_context(|| format!("failed to bind {}", config.listen))?;
    let bound = listener
        .local_addr()
        .context("failed to read the bound address")?;
    // Before the address goes out, so a stop right after it is a clean one.
    let mut signals = StopSignals::listen().context("failed to listen for stop signals")?;
    // A process killed after its `listening` line was serving.
    record.serving();
    println!("{}", serde_json::json!({ "listening": bound.to_string() }));
    let token: Arc<str> = Arc::from(token);
    let records = Arc::new(RecordsCache::new());
    let mcp = mcp_service(config, Arc::clone(&records), engine.clone());
    let feed_config = FeedConfig {
        data_dir: config.data_dir.clone(),
        feeds_dir: config.feeds_dir.clone(),
        allow_local_remotes: config.allow_local_remotes,
        eg: own_binary().context("failed to find the eg binary")?,
        limits: config.feed_limits,
        records,
        engine,
    };
    let data = Arc::new(DataFeeds::new(feed_config.clone()));
    let feeds = Arc::new(Feeds::new(feed_config));
    if let Some(old) = &config.copy_from {
        feeds.start_copy(old.clone());
    }
    // `open` counts the live connections: each one holds a clone, and
    // `closed` ends when the last one drops. `stop` tells each to finish.
    let (open, mut closed) = tokio::sync::mpsc::channel::<()>(1);
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let reason = loop {
        let accepted = tokio::select! {
            reason = signals.next() => break reason,
            accepted = listener.accept() => accepted,
        };
        let (stream, _peer) = match accepted {
            Ok(pair) => pair,
            Err(error) => {
                eprintln!("eg serve: accept failed: {error}");
                continue;
            }
        };
        let token = Arc::clone(&token);
        let mcp = mcp.clone();
        let feeds = Arc::clone(&feeds);
        let data = Arc::clone(&data);
        let open = open.clone();
        let mut stopped = stopped.clone();
        tokio::spawn(async move {
            let _open = open;
            let service = hyper::service::service_fn(move |request| {
                route(
                    request,
                    Arc::clone(&token),
                    mcp.clone(),
                    Arc::clone(&feeds),
                    Arc::clone(&data),
                )
            });
            let builder = hyper_util::server::conn::auto::Builder::new(TokioExecutor::new());
            let connection = builder.serve_connection(TokioIo::new(stream), service);
            tokio::pin!(connection);
            let served = tokio::select! {
                served = connection.as_mut() => served,
                // The one change is the stop. A dropped sender is one too.
                _ = stopped.changed() => {
                    connection.as_mut().graceful_shutdown();
                    connection.await
                }
            };
            if let Err(error) = served {
                eprintln!("eg serve: connection error: {error}");
            }
        });
    };
    record.stopping(reason);
    drop(listener);
    drop(open);
    let _ = stop.send(true);
    tokio::select! {
        _ = tokio::time::timeout(DRAIN, closed.recv()) => {}
        _ = signals.next() => exit_now(),
    }
    Ok(reason)
}

/// The feeds folder `eg serve` uses when the operator names none: a
/// sibling of the store, `<data-dir>.feeds`, so no clone lands in the store.
#[must_use]
pub fn default_feeds_dir(data_dir: &Path) -> PathBuf {
    let mut name = data_dir.as_os_str().to_owned();
    name.push(".feeds");
    PathBuf::from(name)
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

    /// The status, the `Retry-After` header and the JSON body of `response`.
    fn parts(response: Response<ServeBody>) -> (StatusCode, Option<String>, serde_json::Value) {
        let status = response.status();
        let retry_after = response
            .headers()
            .get(header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("a runtime builds");
        let bytes = runtime
            .block_on(response.into_body().collect())
            .expect("the body reads")
            .to_bytes();
        let body = serde_json::from_slice(&bytes).expect("the body is JSON");
        (status, retry_after, body)
    }

    #[test]
    fn a_full_write_queue_answers_429_with_its_wait_never_502() {
        let busy = crate::daemon::DaemonBusy {
            code: crate::daemon::BusyCode::QueueFull,
            retry_after_ms: 500,
        };
        let (status, retry_after, body) = parts(data_error_response(DataError::Overloaded(busy)));
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        // 500 ms rounds up to one whole second, never down to zero.
        assert_eq!(retry_after.as_deref(), Some("1"));
        assert_eq!(body["error"]["code"], "queue_full");
        assert_eq!(body["error"]["retry_after_ms"], 500);
        assert_eq!(body["ok"], false);
    }

    #[test]
    fn a_daemon_that_shuts_down_answers_503_with_its_wait() {
        let busy = crate::daemon::DaemonBusy {
            code: crate::daemon::BusyCode::ShutdownInProgress,
            retry_after_ms: 2_001,
        };
        let (status, retry_after, body) = parts(data_error_response(DataError::Overloaded(busy)));
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(retry_after.as_deref(), Some("3"));
        assert_eq!(body["error"]["code"], "shutdown_in_progress");
        assert_eq!(body["error"]["retry_after_ms"], 2_001);
    }

    #[test]
    fn a_daemon_that_does_not_answer_in_time_answers_504() {
        let error = DataError::TimedOut("failed to read daemon response: timed out".into());
        let (status, retry_after, body) = parts(data_error_response(error));
        assert_eq!(status, StatusCode::GATEWAY_TIMEOUT);
        assert_eq!(retry_after, None);
        assert_eq!(body["error"]["code"], "daemon_timeout");
        assert_eq!(
            body["error"]["detail"],
            "failed to read daemon response: timed out"
        );
    }

    #[test]
    fn another_daemon_failure_still_answers_502() {
        let error = DataError::Failed("daemon ingest failed with HTTP 500".into());
        let (status, _, body) = parts(data_error_response(error));
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["code"], "feed_failed");
    }

    #[test]
    fn health_needs_no_token() {
        assert_eq!(gate("/health", None, TOKEN), Gate::Health);
    }

    #[test]
    fn mcp_needs_the_bearer_token() {
        assert_eq!(gate("/mcp", None, TOKEN), Gate::Unauthorized);
        assert_eq!(gate("/mcp", Some(b"nope"), TOKEN), Gate::Unauthorized);
        assert_eq!(gate("/mcp", Some(TOKEN.as_bytes()), TOKEN), Gate::Mcp);
    }

    fn headers(pairs: &[(&'static str, &str)]) -> http::HeaderMap {
        let mut map = http::HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                *name,
                http::HeaderValue::from_str(value).expect("a header value"),
            );
        }
        map
    }

    #[test]
    fn the_token_comes_from_its_own_header_or_the_bearer() {
        let bearer = format!("Bearer {TOKEN}");
        assert_eq!(
            presented_token(&headers(&[("authorization", &bearer)])),
            Some(TOKEN.as_bytes())
        );
        assert_eq!(
            presented_token(&headers(&[("egregore-token", TOKEN)])),
            Some(TOKEN.as_bytes())
        );
        // A proxy in front owns `Authorization`: the own header wins.
        let both = headers(&[
            ("authorization", "Bearer org-token"),
            ("egregore-token", TOKEN),
        ]);
        assert_eq!(presented_token(&both), Some(TOKEN.as_bytes()));
        assert_eq!(gate("/mcp", presented_token(&both), TOKEN), Gate::Mcp);
        // A wrong own header does not fall back to a right bearer.
        let wrong = headers(&[("authorization", &bearer), ("egregore-token", "nope")]);
        assert_eq!(
            gate("/mcp", presented_token(&wrong), TOKEN),
            Gate::Unauthorized
        );
        assert_eq!(presented_token(&headers(&[("authorization", TOKEN)])), None);
        assert_eq!(presented_token(&headers(&[])), None);
    }

    #[test]
    fn other_paths_are_not_found_even_with_a_token() {
        let good = TOKEN;
        assert_eq!(gate("/", Some(good.as_bytes()), TOKEN), Gate::NotFound);
        assert_eq!(gate("/mcp/x", Some(good.as_bytes()), TOKEN), Gate::NotFound);
        assert_eq!(
            gate("/feed/x", Some(good.as_bytes()), TOKEN),
            Gate::NotFound
        );
    }

    #[test]
    fn feeds_need_the_bearer_token() {
        let good = TOKEN;
        assert_eq!(gate("/feed/code", None, TOKEN), Gate::Unauthorized);
        assert_eq!(gate("/feed/status", None, TOKEN), Gate::Unauthorized);
        assert_eq!(gate("/feed/code", Some(good.as_bytes()), TOKEN), Gate::Feed);
        assert_eq!(
            gate("/feed/status", Some(good.as_bytes()), TOKEN),
            Gate::Feed
        );
        assert_eq!(gate("/feed/github", None, TOKEN), Gate::Unauthorized);
        assert_eq!(
            gate("/feed/github", Some(good.as_bytes()), TOKEN),
            Gate::Feed
        );
        for (path, feed) in [
            ("/feed/runs", DataFeed::Runs),
            ("/feed/board", DataFeed::Board),
            ("/feed/project", DataFeed::Project),
            ("/feed/logs", DataFeed::Logs),
            ("/feed/spans", DataFeed::Spans),
        ] {
            assert_eq!(gate(path, None, TOKEN), Gate::Unauthorized, "{path}");
            assert_eq!(gate(path, Some(b"wrong"), TOKEN), Gate::Unauthorized);
            assert_eq!(gate(path, Some(good.as_bytes()), TOKEN), Gate::Data(feed));
        }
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
