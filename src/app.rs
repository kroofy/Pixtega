//! HTTP application: composes request parsing, the Source registry, the
//! image processor, response headers, JSON error bodies, and completion
//! logging.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::response::Builder;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore};

use crate::allocator;
use crate::config::AppConfig;
use crate::errors::{ConfigError, Outcome, ProcessError, RequestError, SourceError};
use crate::etag::derived_etag;
use crate::logging::{Completion, ErrorEvent, Phase};
use crate::processor::{self, PixelLimits};
use crate::request::parse_request;
use crate::sources::SourceRegistry;
use crate::types::{ObjectIdentity, ResolvedRequest, Transform};

/// The synchronous processing function run on a blocking thread. The real
/// pipeline is [`processor::process_image`]; tests may substitute a slow or
/// instrumented processor instead of relying on multi-second image fixtures.
pub type ProcessFn =
    Arc<dyn Fn(Vec<u8>, &Transform, &PixelLimits) -> Result<Vec<u8>, ProcessError> + Send + Sync>;

/// Stable public message for a request that ran out of its
/// `request_timeout_ms` budget. Like the taxonomy messages, it never
/// contains caller input.
pub const REQUEST_TIMEOUT_MESSAGE: &str = "request timed out";

/// How long derivations must have been quiet before [`reclaim_when_idle`]
/// hands freed heap back. Long enough that steady traffic, however slow,
/// keeps reusing its scratch memory and never pays for a reclaim.
const IDLE_RECLAIM_DELAY: Duration = Duration::from_secs(5);

/// Shared state for the HTTP application.
pub struct AppState {
    pub config: AppConfig,
    /// One adapter per entry of `config.sources`, in the same order.
    registry: SourceRegistry,
    /// Process-wide derivation permits: no more than
    /// `max_concurrent_derivations` Source Objects are fetched or processed
    /// at once. Acquired before fetching; released only when the blocking
    /// processing work actually finishes (libvips cannot be cancelled, so a
    /// timed-out derivation keeps occupying its slot until then).
    derivation_permits: Arc<Semaphore>,
    /// Notified each time a derivation's blocking work ends; the wake-up
    /// for [`reclaim_when_idle`].
    derivation_ended: Arc<Notify>,
    process: ProcessFn,
}

impl AppState {
    /// Build the state for `config`, constructing its Source adapters.
    pub async fn new(config: AppConfig) -> Result<Arc<Self>, ConfigError> {
        Self::with_processor(config, Arc::new(processor::process_image)).await
    }

    /// [`AppState::new`] with an explicit processing function (test seam).
    pub async fn with_processor(
        config: AppConfig,
        process: ProcessFn,
    ) -> Result<Arc<Self>, ConfigError> {
        let registry = SourceRegistry::from_config(&config).await?;
        let permits = config.max_concurrent_derivations;
        Ok(Arc::new(AppState {
            config,
            registry,
            derivation_permits: Arc::new(Semaphore::new(permits)),
            derivation_ended: Arc::new(Notify::new()),
            process,
        }))
    }

    /// Derivation permits not currently held.
    pub fn available_derivation_permits(&self) -> usize {
        self.derivation_permits.available_permits()
    }
}

/// One held derivation slot. Dropping it, on success, error, or a panic in
/// the processor, releases the permit and wakes [`reclaim_when_idle`].
struct DerivationSlot {
    permit: Option<OwnedSemaphorePermit>,
    ended: Arc<Notify>,
}

impl Drop for DerivationSlot {
    fn drop(&mut self) {
        // Release before notifying: `Drop::drop` runs before the fields
        // drop, and the reclaim checks that every permit is free.
        drop(self.permit.take());
        self.ended.notify_one();
    }
}

/// Build the router serving the image contract.
///
/// One fallback handler owns every path: the URL grammar (prefix, Mount,
/// source path, Transform) belongs to [`parse_request`], not to the router.
pub fn build_router(state: Arc<AppState>) -> axum::Router {
    axum::Router::new().fallback(handle).with_state(state)
}

/// Bind `config.listen_address` and serve until SIGTERM or SIGINT, then let
/// in-flight requests finish.
///
/// libvips initialization and encoder verification happen in `main` before
/// this is called. Prints one `{"event":"listening",...}` JSON line to
/// standard output once the socket is bound, so a supervisor or test can
/// wait for readiness.
pub async fn run(config: AppConfig) -> Result<(), Box<dyn std::error::Error>> {
    let listen_address = config.listen_address;
    let state = AppState::new(config).await?;
    tokio::spawn(reclaim_when_idle(
        state.clone(),
        IDLE_RECLAIM_DELAY,
        allocator::release_free_memory,
    ));
    let router = build_router(state);

    // Handlers are installed before the socket is announced, so a signal
    // can never arrive between "listening" and being able to act on it.
    let shutdown = shutdown_signal()?;
    let listener = tokio::net::TcpListener::bind(listen_address).await?;
    let local_address = listener.local_addr()?;
    crate::logging::emit_listening(local_address);

    axum::serve(listener, router)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// Resolves on the first SIGTERM or SIGINT.
///
/// SIGTERM is what `docker stop`, ECS, and Kubernetes send. The service runs
/// as PID 1 in its container, where a signal without a handler is ignored
/// rather than fatal: unhandled, a stop waits out the whole grace period
/// and ends in SIGKILL, cutting off whatever was in flight.
fn shutdown_signal() -> std::io::Result<impl std::future::Future<Output = ()>> {
    let mut terminate = signal(SignalKind::terminate())?;
    let mut interrupt = signal(SignalKind::interrupt())?;
    Ok(async move {
        tokio::select! {
            _ = terminate.recv() => {}
            _ = interrupt.recv() => {}
        }
    })
}

/// Hand freed heap back to the operating system once derivations have gone
/// quiet.
///
/// A derivation's decode and encode scratch is freed when it ends, but the
/// allocator keeps it mapped for reuse (see [`crate::allocator`]). Under
/// traffic that reuse is the point. After a burst it is only resident
/// memory nobody is using. So `reclaim` runs once no derivation has ended
/// for `quiet` and none is in flight, and never while work is under way.
pub async fn reclaim_when_idle<F>(state: Arc<AppState>, quiet: Duration, reclaim: F)
where
    F: Fn() + Clone + Send + 'static,
{
    let idle_permits = state.config.max_concurrent_derivations;
    loop {
        state.derivation_ended.notified().await;
        // Another derivation ending restarts the quiet period, and so does
        // one still in flight when the period runs out.
        loop {
            let ended_again = tokio::time::timeout(quiet, state.derivation_ended.notified())
                .await
                .is_ok();
            if !ended_again && state.derivation_permits.available_permits() == idle_permits {
                break;
            }
        }
        // The reclaim walks every allocator arena; keep it off the async
        // workers. A panic in it must not end this loop.
        let _ = tokio::task::spawn_blocking(reclaim.clone()).await;
    }
}

/// The single request handler. Emits exactly one completion event per
/// request, covering the whole handler in `elapsed_ms`.
async fn handle(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let started = Instant::now();
    // Only the request line matters; the body (never read) is not Sync and
    // must not be captured across await points.
    let (parts, _body) = request.into_parts();
    let request_id = request_id(&parts.headers);
    let (response, mut report) = respond(
        &state,
        &parts.method,
        &parts.uri,
        &parts.headers,
        &request_id,
    )
    .await;
    report.request_id = Some(request_id);
    // 304 already has an empty body. Rebuilding it through `drop_body`
    // would advertise `Content-Length: 0`, which the matching GET 304
    // does not.
    let response = if parts.method == Method::HEAD && response.status() != StatusCode::NOT_MODIFIED
    {
        drop_body(response).await
    } else {
        response
    };

    let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    report.emit(response.status().as_u16(), elapsed_ms);

    response
}

/// The id that ties a request's log lines together: the caller's
/// `X-Request-Id`, else CloudFront's `X-Amz-Cf-Id`, else one generated
/// here. A forwarded id is used only when it is 1..=128 visible ASCII
/// characters, so a caller cannot put arbitrary text in the logs.
fn request_id(headers: &HeaderMap) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    static BOOT: OnceLock<u64> = OnceLock::new();

    let forwarded = [
        HeaderName::from_static("x-request-id"),
        HeaderName::from_static("x-amz-cf-id"),
    ]
    .into_iter()
    .find_map(|name| {
        let value = headers.get(name)?.to_str().ok()?;
        let valid = (1..=128).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_graphic());
        valid.then(|| value.to_string())
    });
    forwarded.unwrap_or_else(|| {
        // Unique within the process; the start time and pid make
        // collisions between instances unlikely.
        let boot = *BOOT.get_or_init(|| {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64);
            nanos ^ (u64::from(std::process::id()) << 32)
        });
        let sequence = COUNTER.fetch_add(1, Ordering::Relaxed);
        format!("{boot:016x}-{sequence:x}")
    })
}

/// Milliseconds since `start`, for the completion event's phase timings.
fn ms_since(start: tokio::time::Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn respond<'a>(
    state: &'a AppState,
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    request_id: &str,
) -> (Response, Completion<'a>) {
    // The whole-request budget. Waiting for a derivation permit, fetching
    // the Source Object, and processing all spend from this one deadline,
    // so an operator can keep the service's own answer (a real 504 with
    // `no-store`) below a host kill deadline such as a Lambda timeout.
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(state.config.request_timeout_ms);

    // HEAD takes exactly the GET path — same routing, derivation, status,
    // and headers. The body is dropped at the end of `handle`, so the
    // advertised Content-Length stays that of the equivalent GET response.
    if method != Method::GET && method != Method::HEAD {
        let response = error_response(state, StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
        return (response, Completion::new(Outcome::RejectedRequest));
    }

    // `parse_request` bounds the origin-form target (path + query). An
    // HTTP/1.1 absolute-form target additionally carries a scheme and
    // authority; bound the whole received target here so no request-target
    // form evades the 8192-byte limit.
    if uri.to_string().len() > crate::request::MAX_TARGET_BYTES {
        let err = RequestError::TargetTooLong;
        let response = error_response(state, err.status(), err.public_message());
        return (response, Completion::new(err.outcome()));
    }

    // `Uri` exposes the raw, still-percent-encoded path and query.
    let resolved = match parse_request(&state.config, uri.path(), uri.query()) {
        Ok(resolved) => resolved,
        Err(err) => {
            let response = error_response(state, err.status(), err.public_message());
            return (response, Completion::new(err.outcome()));
        }
    };

    let source = state.registry.source(resolved.source);
    let mut report = Completion::new(Outcome::Success);
    report.mount = Some(state.config.sources[resolved.source].mount());
    report.width = Some(resolved.transform.width);
    report.format = Some(resolved.transform.format);

    // Identify before the permit so a matching revalidation can 304
    // while encodes occupy every slot. Non-timeout identify errors
    // fall through: a WAF that blocks HEAD must not become the answer.
    if let Some(if_none_match) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
    {
        let started = tokio::time::Instant::now();
        let identified =
            tokio::time::timeout_at(deadline, source.identify(&resolved.upstream_key)).await;
        report.identify_ms = Some(ms_since(started));
        match identified {
            Ok(Ok(Some(identified))) => {
                report.upstream_status = identified.upstream_status;
                let etag = derived_etag(&identified.identity, &resolved.transform);
                if etag.matches_if_none_match(if_none_match) {
                    return (
                        not_modified_response(state, &resolved, &identified.identity),
                        report,
                    );
                }
            }
            Ok(Ok(None)) => {}
            Ok(Err(SourceError::Timeout)) => {
                report.outcome = Outcome::Timeout;
                report.timeout_phase = Some(Phase::Identify);
                let response = error_response(
                    state,
                    StatusCode::GATEWAY_TIMEOUT,
                    SourceError::Timeout.public_message(),
                );
                return (response, report);
            }
            Ok(Err(err)) => {
                if let Some(detail) = err.detail() {
                    ErrorEvent::source(request_id, detail).emit();
                }
            }
            Err(_elapsed) => return timeout_response(state, report, Phase::Identify),
        }
    }

    // One process-wide permit bounds fetching AND processing together. It
    // is owned so it can ride with the blocking work below and be released
    // only when that work truly finishes.
    let started = tokio::time::Instant::now();
    let acquired =
        tokio::time::timeout_at(deadline, state.derivation_permits.clone().acquire_owned()).await;
    report.wait_ms = Some(ms_since(started));
    let permit = match acquired {
        Ok(acquired) => acquired.expect("derivation semaphore is never closed"),
        Err(_elapsed) => return timeout_response(state, report, Phase::Queue),
    };

    // The fetch spends from the same budget. The adapter's own
    // `download_timeout_ms` (validated to never exceed the request budget)
    // usually fires first; this outer bound only wins when earlier waiting
    // already consumed part of the budget. Dropping the fetch future
    // cancels the in-flight download.
    let started = tokio::time::Instant::now();
    let fetched = tokio::time::timeout_at(deadline, source.fetch(&resolved.upstream_key)).await;
    report.fetch_ms = Some(ms_since(started));
    let fetched = match fetched {
        Ok(Ok(fetched)) => fetched,
        Ok(Err(err)) => {
            report.outcome = err.outcome();
            report.upstream_status = err.upstream_status();
            if err == SourceError::Timeout {
                report.timeout_phase = Some(Phase::Fetch);
            }
            if let Some(detail) = err.detail() {
                ErrorEvent::source(request_id, detail).emit();
            }
            let response = error_response(state, err.status(), err.public_message());
            return (response, report);
        }
        Err(_elapsed) => return timeout_response(state, report, Phase::Fetch),
    };
    report.upstream_status = fetched.upstream_status;
    report.input_bytes = Some(fetched.bytes.len() as u64);

    // Whatever the fetch left of the budget is what processing gets. A
    // fetch that exhausted it — a deadline in the past or exactly zero
    // remaining — means 504 without starting libvips at all.
    if deadline <= tokio::time::Instant::now() {
        return timeout_response(state, report, Phase::Fetch);
    }

    // CPU-bound synchronous work on a blocking thread. The permit moves
    // into the closure: libvips cannot be cancelled, so when the deadline
    // below fires the abandoned encode keeps running — and keeps its
    // derivation slot — until it actually returns. Releasing the permit on
    // timeout instead would let abandoned encodes pile up past
    // `max_concurrent_derivations`.
    let transform = resolved.transform;
    let limits = PixelLimits {
        max_source_megapixels: state.config.max_source_megapixels,
        max_avif_source_megapixels: state.config.max_avif_source_megapixels,
    };
    let source_bytes = fetched.bytes;
    let process = state.process.clone();
    let slot = DerivationSlot {
        permit: Some(permit),
        ended: state.derivation_ended.clone(),
    };
    let started = tokio::time::Instant::now();
    let join = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        process(source_bytes, &transform, &limits)
    });
    let joined = tokio::time::timeout_at(deadline, join).await;
    report.process_ms = Some(ms_since(started));
    let processed = match joined {
        // A JoinError's text can carry the panic payload; log only which
        // way the task failed.
        Ok(joined) => joined.unwrap_or_else(|join_error| {
            let how = if join_error.is_panic() {
                "panicked"
            } else {
                "was cancelled"
            };
            Err(ProcessError::Encode {
                detail: format!("processing task {how}"),
            })
        }),
        Err(_elapsed) => return timeout_response(state, report, Phase::Process),
    };

    let derived = match processed {
        Ok(bytes) => bytes,
        Err(err) => {
            report.outcome = err.outcome();
            if let Some(detail) = err.detail() {
                ErrorEvent::process(request_id, detail).emit();
            }
            let response = error_response(state, err.status(), err.public_message());
            return (response, report);
        }
    };
    report.output_bytes = Some(derived.len() as u64);

    (
        success_response(state, &resolved, derived, fetched.identity.as_ref()),
        report,
    )
}

/// The request ran out of its `request_timeout_ms` budget: a real 504
/// through the existing failure path, so the client sees
/// `Cache-Control: no-store` instead of a host-killed 200 envelope.
fn timeout_response<'a>(
    state: &AppState,
    mut report: Completion<'a>,
    phase: Phase,
) -> (Response, Completion<'a>) {
    report.outcome = Outcome::Timeout;
    report.timeout_phase = Some(phase);
    let response = error_response(state, StatusCode::GATEWAY_TIMEOUT, REQUEST_TIMEOUT_MESSAGE);
    (response, report)
}

/// Replace the response body with an empty one, advertising the dropped
/// body's length through an explicit `Content-Length`. A HEAD response
/// thus carries exactly the headers of the equivalent GET — including a
/// truthful `Content-Length` — with no body on the wire.
async fn drop_body(response: Response) -> Response {
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, usize::MAX)
        .await
        .expect("responses are built from in-memory bodies");
    parts
        .headers
        .insert(header::CONTENT_LENGTH, HeaderValue::from(bytes.len()));
    Response::from_parts(parts, Body::empty())
}

fn security_headers(builder: Builder) -> Builder {
    builder
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .header(header::CONTENT_SECURITY_POLICY, "default-src 'none'")
        .header(header::X_FRAME_OPTIONS, "DENY")
}

fn cache_control_value(state: &AppState) -> String {
    let immutable = if state.config.success_immutable {
        ", immutable"
    } else {
        ""
    };
    let shared = match state.config.success_shared_ttl_seconds {
        Some(seconds) => format!(", s-maxage={seconds}"),
        None => String::new(),
    };
    format!(
        "public, max-age={}{shared}{immutable}",
        state.config.success_ttl_seconds
    )
}

fn etag_header(identity: &ObjectIdentity, resolved: &ResolvedRequest) -> HeaderValue {
    HeaderValue::from_str(derived_etag(identity, &resolved.transform).as_str())
        .expect("derived etag is ASCII")
}

fn success_response(
    state: &AppState,
    resolved: &ResolvedRequest,
    body: Vec<u8>,
    identity: Option<&ObjectIdentity>,
) -> Response {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(
            header::CONTENT_TYPE,
            resolved.transform.format.content_type(),
        )
        .header(header::CACHE_CONTROL, cache_control_value(state));
    if let Some(identity) = identity {
        builder = builder.header(header::ETAG, etag_header(identity, resolved));
    }
    security_headers(builder)
        .body(Body::from(body))
        .expect("static header set is always valid")
}

fn not_modified_response(
    state: &AppState,
    resolved: &ResolvedRequest,
    identity: &ObjectIdentity,
) -> Response {
    let builder = Response::builder()
        .status(StatusCode::NOT_MODIFIED)
        .header(
            header::CONTENT_TYPE,
            resolved.transform.format.content_type(),
        )
        .header(header::CACHE_CONTROL, cache_control_value(state))
        .header(header::ETAG, etag_header(identity, resolved));
    security_headers(builder)
        .body(Body::empty())
        .expect("static header set is always valid")
}

fn error_response(state: &AppState, status: StatusCode, message: &str) -> Response {
    let body = serde_json::json!({ "error": message }).to_string();
    let cache_control = if status == StatusCode::NOT_FOUND {
        format!("public, max-age={}", state.config.not_found_ttl_seconds)
    } else {
        "no-store".to_string()
    };
    let mut builder = Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, cache_control);
    if status == StatusCode::METHOD_NOT_ALLOWED {
        builder = builder.header(header::ALLOW, "GET, HEAD");
    }
    security_headers(builder)
        .body(Body::from(body))
        .expect("static header set is always valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn request_id_prefers_x_request_id_then_cloudfront() {
        let both = headers(&[("x-request-id", "app-1"), ("x-amz-cf-id", "cf-1")]);
        assert_eq!(request_id(&both), "app-1");
        assert_eq!(request_id(&headers(&[("x-amz-cf-id", "cf-1")])), "cf-1");
    }

    /// A forwarded id that is empty, too long, or not visible ASCII is
    /// replaced by a generated one, which is unique per request.
    #[test]
    fn unusable_forwarded_ids_are_replaced() {
        let long = "a".repeat(129);
        for bad in ["", "has space", long.as_str()] {
            let id = request_id(&headers(&[("x-request-id", bad)]));
            assert_ne!(id, bad);
            assert!(id.contains('-'), "generated id, got {id:?}");
        }
        assert_eq!(
            request_id(&headers(&[("x-request-id", &long[..128])])),
            &long[..128]
        );
        let none = HeaderMap::new();
        assert_ne!(request_id(&none), request_id(&none));
    }
}
