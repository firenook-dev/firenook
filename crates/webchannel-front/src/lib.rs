//! `WebChannel` version 8 transport for Firenook's Firestore streams.
//!
//! The wire contract is implemented from the pinned Java, production-cloud,
//! Firebase JS SDK, closure-net, and Closure Library oracles recorded for
//! Phase 2. This crate owns HTTP session semantics; Firestore message handling
//! is supplied through [`Backend`].

#![forbid(unsafe_code)]

mod firestore_json;

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::convert::Infallible;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, RawQuery, State};
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS,
    CACHE_CONTROL, CONTENT_TYPE, ORIGIN, VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Response, StatusCode, Version};
use axum::routing::get;
use firenook_grpc_front::FirestoreService;
use futures_util::{StreamExt as _, stream};
use serde_json::{Value as JsonValue, json};
use tokio::sync::{Mutex as AsyncMutex, Notify, mpsc, watch};
use tokio::time::Instant;

/// `WebChannel` endpoint used by the Firestore browser SDK for Listen.
pub const LISTEN_CHANNEL_PATH: &str = "/google.firestore.v1.Firestore/Listen/channel";
/// `WebChannel` endpoint used by the Firestore browser SDK for streaming Write.
pub const WRITE_CHANNEL_PATH: &str = "/google.firestore.v1.Firestore/Write/channel";

const MAXIMUM_CONCURRENT_SESSIONS: usize = 4_096;
/// How long a session outlives its page. A closed page never terminates its
/// sessions, and each one re-evaluates its targets on every commit; a page
/// that only lost its connection asks again within 15 seconds (Closure's
/// `WebChannelBase`), and one that asks later opens a new session.
const DETACHED_SESSION_GRACE: Duration = Duration::from_secs(30);
/// How often the sweep looks for sessions past that grace.
const SWEEP_EVERY: Duration = Duration::from_secs(10);
const CAPACITY_EMPTY_SESSION_GRACE: Duration = Duration::from_secs(2);
const CAPACITY_REPLAY_GRACE: Duration = Duration::from_secs(10);
const MAXIMUM_UNACKNOWLEDGED_ARRAYS: usize = 4_096;
const MAXIMUM_UNACKNOWLEDGED_BYTES: usize = 64 * 1_024 * 1_024;
const MAXIMUM_FORWARD_BODY_BYTES: usize = 32 * 1_024 * 1_024;
const MAXIMUM_MAPS_PER_REQUEST: usize = 1_000;
const MAXIMUM_PENDING_FORWARD_MAPS: usize = 4_096;
const MAXIMUM_PENDING_FORWARD_BYTES: usize = 64 * 1_024 * 1_024;
const DEFAULT_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(30);
const MAXIMUM_LONG_POLL_TIMEOUT: Duration = Duration::from_secs(60);
const SERVER_WIRE_VERSION: u64 = 8;
const SERVER_VERSION: u64 = 14;
const KEEPALIVE_MILLISECONDS: u64 = 30_000;

// Closure checks `indexOf("Unknown SID") > 0`; the literal must not begin at
// offset zero. This is the exact production-cloud body locked by the fixture.
const UNKNOWN_SID_BODY: &str = include_str!("unknown_sid.html");

/// A Firestore bidirectional stream selected by a `WebChannel` endpoint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelKind {
    /// Firestore Listen.
    Listen,
    /// Firestore streaming Write.
    Write,
}

/// Parsed metadata supplied on the `WebChannel` handshake.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenRequest {
    /// `database` URL parameter supplied on all SDK channel requests.
    pub database: Option<String>,
    /// Initial request headers decoded from the body `headers` form field.
    pub initial_headers: BTreeMap<String, String>,
}

/// One backend stream connected to a `WebChannel` session.
pub struct BackendChannel {
    /// Requests decoded from `reqN___data__` maps.
    pub requests: mpsc::Sender<JsonValue>,
    /// Firestore response objects to enqueue as `WebChannel` arrays.
    pub responses: mpsc::Receiver<Result<JsonValue, BackendError>>,
}

/// Transport-neutral backend factory used by the HTTP session layer.
pub trait Backend: Clone + Send + Sync + 'static {
    /// Opens one Listen or Write stream for a new `WebChannel` session.
    fn open(&self, kind: ChannelKind, request: &OpenRequest) -> BackendChannel;
}

/// Firestore backend that bridges `WebChannel` JSON maps into the shared gRPC
/// Listen and Write engines.
#[derive(Clone)]
pub struct FirestoreBackend {
    service: FirestoreService,
}

impl FirestoreBackend {
    /// Creates a `WebChannel` backend over an existing Firestore service.
    #[must_use]
    pub const fn new(service: FirestoreService) -> Self {
        Self { service }
    }
}

impl Backend for FirestoreBackend {
    fn open(&self, kind: ChannelKind, request: &OpenRequest) -> BackendChannel {
        let (json_requests, mut request_receiver) = mpsc::channel(128);
        let (response_sender, json_responses) = mpsc::channel(128);
        let authorization = request.initial_headers.get("authorization").cloned();
        match kind {
            ChannelKind::Listen => {
                let (typed_requests, mut typed_responses) =
                    self.service.open_client_listen_channel(authorization);
                let request_errors = response_sender.clone();
                tokio::spawn(async move {
                    while let Some(value) = request_receiver.recv().await {
                        let request = match firestore_json::decode_listen_request(value) {
                            Ok(request) => request,
                            Err(error) => {
                                let _ = request_errors.send(Err(error)).await;
                                return;
                            }
                        };
                        if typed_requests.send(request).await.is_err() {
                            let _ = request_errors
                                .send(Err(BackendError::new(
                                    "CANCELLED",
                                    "Firestore Listen stream is closed",
                                )))
                                .await;
                            return;
                        }
                    }
                });
                tokio::spawn(async move {
                    while let Some(response) = typed_responses.next().await {
                        let response = match response {
                            Ok(response) => firestore_json::encode_listen_response(&response),
                            Err(error) => Err(backend_status(&error)),
                        };
                        let terminal = response.is_err();
                        if response_sender.send(response).await.is_err() || terminal {
                            return;
                        }
                    }
                });
            }
            ChannelKind::Write => {
                let (typed_requests, mut typed_responses) =
                    self.service.open_client_write_channel(authorization);
                let request_errors = response_sender.clone();
                tokio::spawn(async move {
                    while let Some(value) = request_receiver.recv().await {
                        let request = match firestore_json::decode_write_request(value) {
                            Ok(request) => request,
                            Err(error) => {
                                let _ = request_errors.send(Err(error)).await;
                                return;
                            }
                        };
                        if typed_requests.send(request).await.is_err() {
                            let _ = request_errors
                                .send(Err(BackendError::new(
                                    "CANCELLED",
                                    "Firestore Write stream is closed",
                                )))
                                .await;
                            return;
                        }
                    }
                });
                tokio::spawn(async move {
                    while let Some(response) = typed_responses.next().await {
                        let response = match response {
                            Ok(response) => firestore_json::encode_write_response(&response),
                            Err(error) => Err(backend_status(&error)),
                        };
                        let terminal = response.is_err();
                        if response_sender.send(response).await.is_err() || terminal {
                            return;
                        }
                    }
                });
            }
        }
        BackendChannel {
            requests: json_requests,
            responses: json_responses,
        }
    }
}

fn backend_status(status: &tonic::Status) -> BackendError {
    BackendError::new(canonical_code(status.code()), status.message())
}

const fn canonical_code(code: tonic::Code) -> &'static str {
    match code {
        tonic::Code::Ok => "OK",
        tonic::Code::Cancelled => "CANCELLED",
        tonic::Code::Unknown => "UNKNOWN",
        tonic::Code::InvalidArgument => "INVALID_ARGUMENT",
        tonic::Code::DeadlineExceeded => "DEADLINE_EXCEEDED",
        tonic::Code::NotFound => "NOT_FOUND",
        tonic::Code::AlreadyExists => "ALREADY_EXISTS",
        tonic::Code::PermissionDenied => "PERMISSION_DENIED",
        tonic::Code::ResourceExhausted => "RESOURCE_EXHAUSTED",
        tonic::Code::FailedPrecondition => "FAILED_PRECONDITION",
        tonic::Code::Aborted => "ABORTED",
        tonic::Code::OutOfRange => "OUT_OF_RANGE",
        tonic::Code::Unimplemented => "UNIMPLEMENTED",
        tonic::Code::Internal => "INTERNAL",
        tonic::Code::Unavailable => "UNAVAILABLE",
        tonic::Code::DataLoss => "DATA_LOSS",
        tonic::Code::Unauthenticated => "UNAUTHENTICATED",
    }
}

/// The HTTP status Google's APIs pair with a canonical status name, as an
/// error's `code` carries it.
fn http_status_code(status: &str) -> u16 {
    match status {
        "OK" => 200,
        "INVALID_ARGUMENT" | "FAILED_PRECONDITION" | "OUT_OF_RANGE" => 400,
        "UNAUTHENTICATED" => 401,
        "PERMISSION_DENIED" => 403,
        "NOT_FOUND" => 404,
        "ALREADY_EXISTS" | "ABORTED" => 409,
        "RESOURCE_EXHAUSTED" => 429,
        "CANCELLED" => 499,
        "UNIMPLEMENTED" => 501,
        "UNAVAILABLE" => 503,
        "DEADLINE_EXCEEDED" => 504,
        _ => 500,
    }
}

/// A backend error encoded into the channel rather than exposed as an HTTP
/// transport failure.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackendError {
    /// Canonical Google RPC status name.
    pub status: String,
    /// Human-readable diagnostic.
    pub message: String,
}

impl BackendError {
    /// Creates a canonical backend error.
    #[must_use]
    pub fn new(status: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            status: status.into(),
            message: message.into(),
        }
    }
}

/// Creates the two `WebChannel` routes with a shared bounded session registry.
pub fn router<B: Backend>(backend: B) -> Router {
    let sessions = SessionRegistry::default();
    sessions.spawn_sweep();
    let state = AppState { backend, sessions };
    Router::new()
        .route(
            LISTEN_CHANNEL_PATH,
            get(listen_get::<B>).post(listen_post::<B>),
        )
        .route(
            WRITE_CHANNEL_PATH,
            get(write_get::<B>).post(write_post::<B>),
        )
        .layer(DefaultBodyLimit::max(MAXIMUM_FORWARD_BODY_BYTES))
        .with_state(state)
}

#[derive(Clone)]
struct AppState<B> {
    backend: B,
    sessions: SessionRegistry,
}

#[derive(Clone, Default)]
struct SessionRegistry {
    inner: Arc<RegistryInner>,
}

#[derive(Default)]
struct RegistryInner {
    next_id: AtomicU64,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
}

/// The router is gone (the server stopped): every session ends with it. Each
/// one's response task keeps it, and the Firestore stream behind it, alive
/// until then or until the sweep finds its page gone; that stream holds the
/// store, which a stop must close.
impl Drop for RegistryInner {
    fn drop(&mut self) {
        let sessions = std::mem::take(
            self.sessions
                .get_mut()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for session in sessions.into_values() {
            session.terminate();
        }
    }
}

struct Session {
    sid: String,
    gsession_id: String,
    kind: ChannelKind,
    requests: mpsc::Sender<JsonValue>,
    forward_delivery: AsyncMutex<()>,
    state: Mutex<SessionState>,
    notify: Notify,
    termination: watch::Sender<bool>,
    active_backchannels: AtomicUsize,
}

struct SessionState {
    arrays: VecDeque<ArrayRecord>,
    array_bytes: usize,
    next_array_id: u64,
    acknowledged_array_id: u64,
    seen_maps: BTreeSet<(u64, u64)>,
    pending_maps: BTreeMap<u64, PendingMap>,
    pending_map_bytes: usize,
    next_forward_map_id: u64,
    last_activity: Instant,
    terminal_error: Option<BackendError>,
}

struct PendingMap {
    value: JsonValue,
    encoded_bytes: usize,
}

#[derive(Clone)]
struct ArrayRecord {
    id: u64,
    payload: JsonValue,
    encoded_bytes: usize,
}

#[derive(Debug)]
enum ProtocolError {
    BadRequest(String),
    Capacity(String),
    UnknownSession,
}

#[derive(Debug)]
struct ParsedForwardBody {
    headers: BTreeMap<String, String>,
    maps: Vec<MapMessage>,
}

#[derive(Debug)]
struct MapMessage {
    local_id: u64,
    value: JsonValue,
}

async fn listen_get<B: Backend>(
    State(state): State<AppState<B>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response<Body> {
    get_channel(state, ChannelKind::Listen, query.as_deref(), &headers).await
}

async fn listen_post<B: Backend>(
    State(state): State<AppState<B>>,
    RawQuery(query): RawQuery,
    version: Version,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    post_channel(
        state,
        ChannelKind::Listen,
        query.as_deref(),
        version,
        &headers,
        &body,
    )
    .await
}

async fn write_get<B: Backend>(
    State(state): State<AppState<B>>,
    RawQuery(query): RawQuery,
    headers: HeaderMap,
) -> Response<Body> {
    get_channel(state, ChannelKind::Write, query.as_deref(), &headers).await
}

async fn write_post<B: Backend>(
    State(state): State<AppState<B>>,
    RawQuery(query): RawQuery,
    version: Version,
    headers: HeaderMap,
    body: Bytes,
) -> Response<Body> {
    post_channel(
        state,
        ChannelKind::Write,
        query.as_deref(),
        version,
        &headers,
        &body,
    )
    .await
}

async fn post_channel<B: Backend>(
    state: AppState<B>,
    kind: ChannelKind,
    raw_query: Option<&str>,
    version: Version,
    request_headers: &HeaderMap,
    body: &[u8],
) -> Response<Body> {
    let query = parse_query(raw_query);
    let origin = request_origin(request_headers);
    if query.get("TYPE").is_some_and(|value| value == "terminate") {
        return terminate(&state.sessions, kind, &query, origin.as_deref());
    }

    let parsed = match parse_forward_body(body) {
        Ok(parsed) => parsed,
        Err(error) => return protocol_error_response(error, origin.as_deref()),
    };

    if let Some(sid) = query.get("SID") {
        let session =
            match state
                .sessions
                .get(sid, kind, query.get("gsessionid").map(String::as_str))
            {
                Ok(session) => session,
                Err(error) => return protocol_error_response(error, origin.as_deref()),
            };
        let aid = parse_u64_parameter(&query, "AID").unwrap_or(0);
        session.acknowledge(aid);
        let ofs = match required_u64_form_value(body, "ofs") {
            Ok(ofs) => ofs,
            Err(error) => return protocol_error_response(error, origin.as_deref()),
        };
        if let Err(error) = session.send_maps(ofs, parsed.maps).await {
            return protocol_error_response(error, origin.as_deref());
        }
        let acknowledgement = session.forward_acknowledgement();
        return text_response(
            StatusCode::OK,
            encode_frame(&acknowledgement),
            origin.as_deref(),
            &[],
        );
    }

    if !query.contains_key("CVER") {
        return protocol_error_response(
            ProtocolError::BadRequest("handshake requires CVER".to_owned()),
            origin.as_deref(),
        );
    }
    let open_request = OpenRequest {
        database: query.get("database").cloned(),
        initial_headers: parsed.headers,
    };
    let backend_channel = state.backend.open(kind, &open_request);
    let session = match state.sessions.create(kind, backend_channel) {
        Ok(session) => session,
        Err(error) => return protocol_error_response(error, origin.as_deref()),
    };
    if let Err(error) = session.send_maps(0, parsed.maps).await {
        state.sessions.remove(&session.sid);
        return protocol_error_response(error, origin.as_deref());
    }
    let handshake = json!([[
        0,
        [
            "c",
            session.sid,
            "",
            SERVER_WIRE_VERSION,
            SERVER_VERSION,
            KEEPALIVE_MILLISECONDS
        ]
    ]]);
    let http_session_header = [("x-http-session-id", session.gsession_id.as_str())];
    let http2_headers = [
        ("x-client-wire-protocol", "h2"),
        ("x-http-session-id", session.gsession_id.as_str()),
    ];
    let extra_headers = if version == Version::HTTP_2 {
        &http2_headers[..]
    } else {
        &http_session_header[..]
    };
    text_response(
        StatusCode::OK,
        encode_frame(&handshake),
        origin.as_deref(),
        extra_headers,
    )
}

async fn get_channel<B: Backend>(
    state: AppState<B>,
    kind: ChannelKind,
    raw_query: Option<&str>,
    request_headers: &HeaderMap,
) -> Response<Body> {
    let query = parse_query(raw_query);
    let origin = request_origin(request_headers);
    let Some(sid) = query.get("SID") else {
        return protocol_error_response(ProtocolError::UnknownSession, origin.as_deref());
    };
    let session = match state
        .sessions
        .get(sid, kind, query.get("gsessionid").map(String::as_str))
    {
        Ok(session) => session,
        Err(error) => return protocol_error_response(error, origin.as_deref()),
    };
    let aid = parse_u64_parameter(&query, "AID").unwrap_or(0);
    session.acknowledge(aid);
    let ci = parse_u64_parameter(&query, "CI").unwrap_or(0);
    if ci == 0 {
        if let Err(error) = session.enqueue(json!(["noop"])) {
            return protocol_error_response(error, origin.as_deref());
        }
        return streaming_response(session, aid, origin.as_deref());
    }
    if ci != 1 {
        return protocol_error_response(
            ProtocolError::BadRequest("CI must be 0 or 1".to_owned()),
            origin.as_deref(),
        );
    }
    let timeout = parse_u64_parameter(&query, "TO")
        .map_or(DEFAULT_LONG_POLL_TIMEOUT, Duration::from_millis)
        .min(MAXIMUM_LONG_POLL_TIMEOUT);
    let _backchannel = BackchannelGuard::new(Arc::clone(&session));
    let arrays = long_poll(&session, aid, timeout).await;
    text_response(
        StatusCode::OK,
        encode_arrays_frame(&arrays),
        origin.as_deref(),
        &[],
    )
}

fn streaming_response(
    session: Arc<Session>,
    after_id: u64,
    origin: Option<&str>,
) -> Response<Body> {
    let state = StreamingBackchannel {
        cursor: after_id,
        termination: session.termination.subscribe(),
        session: Arc::clone(&session),
        _guard: BackchannelGuard::new(session),
    };
    let body = Body::from_stream(stream::unfold(state, |mut state| async move {
        loop {
            if *state.termination.borrow() {
                return None;
            }
            let arrays = state.session.arrays_after(state.cursor);
            if let Some(last) = arrays.last() {
                state.cursor = last.id;
                let frame = encode_arrays_frame(&arrays);
                return Some((Ok::<Bytes, Infallible>(Bytes::from(frame)), state));
            }
            tokio::select! {
                changed = state.termination.changed() => {
                    if changed.is_err() || *state.termination.borrow() {
                        return None;
                    }
                }
                result = tokio::time::timeout(
                    Duration::from_millis(KEEPALIVE_MILLISECONDS),
                    state.session.notify.notified(),
                ) => {
                    if result.is_err() {
                        let _ = state.session.enqueue(json!(["noop"]));
                    }
                }
            }
        }
    }));
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;
    apply_common_headers(response.headers_mut(), "text/plain; charset=utf-8", origin);
    response
}

struct StreamingBackchannel {
    cursor: u64,
    session: Arc<Session>,
    termination: watch::Receiver<bool>,
    _guard: BackchannelGuard,
}

async fn long_poll(session: &Arc<Session>, after_id: u64, timeout: Duration) -> Vec<ArrayRecord> {
    let deadline = Instant::now() + timeout;
    let mut termination = session.termination.subscribe();
    loop {
        if *termination.borrow() {
            return Vec::new();
        }
        let arrays = session.arrays_after(after_id);
        if !arrays.is_empty() {
            return arrays;
        }
        tokio::select! {
            changed = termination.changed() => {
                if changed.is_err() || *termination.borrow() {
                    return Vec::new();
                }
            }
            result = tokio::time::timeout_at(deadline, session.notify.notified()) => {
                if result.is_err() {
                    if session.enqueue(json!(["noop"])).is_ok() {
                        return session.arrays_after(after_id);
                    }
                    return Vec::new();
                }
            }
        }
    }
}

fn terminate(
    sessions: &SessionRegistry,
    kind: ChannelKind,
    query: &BTreeMap<String, String>,
    origin: Option<&str>,
) -> Response<Body> {
    let Some(sid) = query.get("SID") else {
        return protocol_error_response(ProtocolError::UnknownSession, origin);
    };
    match sessions.get(sid, kind, query.get("gsessionid").map(String::as_str)) {
        Ok(_) => {
            sessions.remove(sid);
            text_response(StatusCode::OK, String::new(), origin, &[])
        }
        Err(error) => protocol_error_response(error, origin),
    }
}

impl SessionRegistry {
    fn create(
        &self,
        kind: ChannelKind,
        mut backend: BackendChannel,
    ) -> Result<Arc<Session>, ProtocolError> {
        let sequence = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let sid = format!("firenook-{time:032x}-{sequence:016x}");
        let gsession_id = format!("firenook-gsession-{time:032x}-{sequence:016x}");
        let (termination, _) = watch::channel(false);
        let session = Arc::new(Session {
            sid: sid.clone(),
            gsession_id,
            kind,
            requests: backend.requests,
            forward_delivery: AsyncMutex::new(()),
            state: Mutex::new(SessionState {
                arrays: VecDeque::new(),
                array_bytes: 0,
                next_array_id: 1,
                acknowledged_array_id: 0,
                seen_maps: BTreeSet::new(),
                pending_maps: BTreeMap::new(),
                pending_map_bytes: 0,
                next_forward_map_id: 0,
                last_activity: Instant::now(),
                terminal_error: None,
            }),
            notify: Notify::new(),
            termination,
            active_backchannels: AtomicUsize::new(0),
        });
        {
            let mut sessions = mutex_lock(&self.inner.sessions);
            if sessions.len() >= MAXIMUM_CONCURRENT_SESSIONS {
                let now = Instant::now();
                let dormant_sid = sessions
                    .iter()
                    .filter(|(_, session)| session.is_reclaimable(now))
                    .min_by_key(|(_, session)| session.last_activity())
                    .map(|(sid, _)| sid.clone());
                if let Some(dormant_sid) = dormant_sid {
                    if let Some(dormant) = sessions.remove(&dormant_sid) {
                        dormant.terminate();
                    }
                } else {
                    return Err(ProtocolError::Capacity(
                        "WebChannel session limit reached".to_owned(),
                    ));
                }
            }
            sessions.insert(sid, Arc::clone(&session));
        }
        let response_session = Arc::clone(&session);
        let mut termination = response_session.termination.subscribe();
        tokio::spawn(async move {
            loop {
                let response = tokio::select! {
                    changed = termination.changed() => {
                        if changed.is_err() || *termination.borrow() {
                            break;
                        }
                        continue;
                    }
                    response = backend.responses.recv() => {
                        let Some(response) = response else {
                            break;
                        };
                        response
                    }
                };
                match response {
                    Ok(message) => {
                        if let Err(error) = response_session.enqueue(json!([message])) {
                            response_session.fail(&BackendError::new(
                                "RESOURCE_EXHAUSTED",
                                protocol_error_message(&error),
                            ));
                            break;
                        }
                    }
                    Err(error) => {
                        response_session.fail(&error);
                        break;
                    }
                }
            }
        });
        Ok(session)
    }

    fn get(
        &self,
        sid: &str,
        kind: ChannelKind,
        gsession_id: Option<&str>,
    ) -> Result<Arc<Session>, ProtocolError> {
        let session = mutex_lock(&self.inner.sessions)
            .get(sid)
            .cloned()
            .ok_or(ProtocolError::UnknownSession)?;
        if session.kind != kind || gsession_id.is_some_and(|value| value != session.gsession_id) {
            return Err(ProtocolError::UnknownSession);
        }
        session.touch();
        Ok(session)
    }

    fn remove(&self, sid: &str) {
        if let Some(session) = mutex_lock(&self.inner.sessions).remove(sid) {
            session.terminate();
        }
    }

    /// Ends sessions past [`DETACHED_SESSION_GRACE`] until the router is gone.
    /// It runs on its own because no request follows the last page's close,
    /// and holds the registry weakly so the router's end still ends it.
    fn spawn_sweep(&self) {
        let registry = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(SWEEP_EVERY).await;
                let Some(registry) = registry.upgrade() else {
                    return;
                };
                let now = Instant::now();
                mutex_lock(&registry.sessions).retain(|_, session| {
                    let ended = session.is_detached_for(DETACHED_SESSION_GRACE, now);
                    if ended {
                        session.terminate();
                    }
                    !ended
                });
            }
        });
    }
}

impl Session {
    async fn send_maps(&self, ofs: u64, maps: Vec<MapMessage>) -> Result<(), ProtocolError> {
        // Concurrent forward POSTs can reach the server out of order. Serialize
        // delivery and hold future maps until every lower absolute map ID has
        // arrived; Firestore stream requests are order-sensitive.
        let _delivery = self.forward_delivery.lock().await;
        let ready_maps = {
            let mut state = mutex_lock(&self.state);
            state.last_activity = Instant::now();
            for message in maps {
                let absolute_id = ofs.checked_add(message.local_id).ok_or_else(|| {
                    ProtocolError::BadRequest("WebChannel forward map ID overflow".to_owned())
                })?;
                if !state.seen_maps.insert((ofs, message.local_id))
                    || absolute_id < state.next_forward_map_id
                    || state.pending_maps.contains_key(&absolute_id)
                {
                    continue;
                }
                let encoded_bytes = serde_json::to_vec(&message.value)
                    .map_err(|error| ProtocolError::BadRequest(error.to_string()))?
                    .len();
                if state.pending_maps.len() >= MAXIMUM_PENDING_FORWARD_MAPS
                    || state.pending_map_bytes.saturating_add(encoded_bytes)
                        > MAXIMUM_PENDING_FORWARD_BYTES
                {
                    return Err(ProtocolError::Capacity(
                        "WebChannel pending forward map buffer is full".to_owned(),
                    ));
                }
                state.pending_map_bytes = state.pending_map_bytes.saturating_add(encoded_bytes);
                state.pending_maps.insert(
                    absolute_id,
                    PendingMap {
                        value: message.value,
                        encoded_bytes,
                    },
                );
            }

            let mut ready = Vec::new();
            loop {
                let next_id = state.next_forward_map_id;
                let Some(map) = state.pending_maps.remove(&next_id) else {
                    break;
                };
                state.pending_map_bytes = state.pending_map_bytes.saturating_sub(map.encoded_bytes);
                state.next_forward_map_id = state.next_forward_map_id.saturating_add(1);
                ready.push(map.value);
            }
            ready
        };
        for map in ready_maps {
            self.requests
                .send(map)
                .await
                .map_err(|_| ProtocolError::BadRequest("Firestore stream is closed".to_owned()))?;
        }
        Ok(())
    }

    fn enqueue(&self, payload: JsonValue) -> Result<u64, ProtocolError> {
        let encoded_bytes = serde_json::to_vec(&payload)
            .map_err(|error| ProtocolError::BadRequest(error.to_string()))?
            .len();
        let mut state = mutex_lock(&self.state);
        if state.arrays.len() >= MAXIMUM_UNACKNOWLEDGED_ARRAYS
            || state.array_bytes.saturating_add(encoded_bytes) > MAXIMUM_UNACKNOWLEDGED_BYTES
        {
            return Err(ProtocolError::Capacity(
                "WebChannel unacknowledged replay buffer is full".to_owned(),
            ));
        }
        let id = state.next_array_id;
        state.next_array_id = state.next_array_id.saturating_add(1);
        state.array_bytes = state.array_bytes.saturating_add(encoded_bytes);
        state.arrays.push_back(ArrayRecord {
            id,
            payload,
            encoded_bytes,
        });
        drop(state);
        self.notify.notify_waiters();
        Ok(id)
    }

    fn fail(&self, error: &BackendError) {
        {
            let mut state = mutex_lock(&self.state);
            state.terminal_error = Some(error.clone());
        }
        match self.kind {
            // Production ends a Write stream with its status as a server
            // message, the error in an array in an array, and then closes
            // the channel (fixture `webchannel-v8` production
            // `write-missing-update-error`); the client reads the error
            // from either form.
            ChannelKind::Write => {
                let _ = self.enqueue(json!({
                    "__sm__": {
                        "status": [[{
                            "error": {
                                "code": http_status_code(&error.status),
                                "message": error.message,
                                "status": error.status
                            }
                        }]]
                    }
                }));
                let _ = self.enqueue(json!(["close"]));
            }
            // Not recorded from production on a Listen stream.
            ChannelKind::Listen => {
                let _ = self.enqueue(json!([{
                    "error": {
                        "status": error.status,
                        "message": error.message
                    }
                }]));
            }
        }
        self.notify.notify_waiters();
    }

    fn terminate(&self) {
        self.termination.send_replace(true);
        self.notify.notify_waiters();
    }

    fn acknowledge(&self, aid: u64) {
        let mut state = mutex_lock(&self.state);
        state.acknowledged_array_id = state.acknowledged_array_id.max(aid);
        while state.arrays.front().is_some_and(|array| array.id <= aid) {
            if let Some(array) = state.arrays.pop_front() {
                state.array_bytes = state.array_bytes.saturating_sub(array.encoded_bytes);
            }
        }
        state.last_activity = Instant::now();
    }

    fn arrays_after(&self, aid: u64) -> Vec<ArrayRecord> {
        let state = mutex_lock(&self.state);
        state
            .arrays
            .iter()
            .filter(|array| array.id > aid)
            .cloned()
            .collect()
    }

    fn forward_acknowledgement(&self) -> JsonValue {
        let state = mutex_lock(&self.state);
        let last_array_id = state.next_array_id.saturating_sub(1);
        json!([
            u64::from(self.active_backchannels.load(Ordering::Acquire) > 0),
            last_array_id,
            state.array_bytes
        ])
    }

    fn touch(&self) {
        mutex_lock(&self.state).last_activity = Instant::now();
    }

    fn is_reclaimable(&self, now: Instant) -> bool {
        let grace = if mutex_lock(&self.state).arrays.is_empty() {
            CAPACITY_EMPTY_SESSION_GRACE
        } else {
            CAPACITY_REPLAY_GRACE
        };
        self.is_detached_for(grace, now)
    }

    /// No backchannel, and nothing heard from the page for `grace`.
    fn is_detached_for(&self, grace: Duration, now: Instant) -> bool {
        self.active_backchannels.load(Ordering::Acquire) == 0
            && now.saturating_duration_since(self.last_activity()) >= grace
    }

    fn last_activity(&self) -> Instant {
        mutex_lock(&self.state).last_activity
    }
}

struct BackchannelGuard {
    session: Arc<Session>,
}

impl BackchannelGuard {
    fn new(session: Arc<Session>) -> Self {
        session.active_backchannels.fetch_add(1, Ordering::AcqRel);
        Self { session }
    }
}

impl Drop for BackchannelGuard {
    fn drop(&mut self) {
        self.session.touch();
        self.session
            .active_backchannels
            .fetch_sub(1, Ordering::AcqRel);
    }
}

fn parse_query(raw_query: Option<&str>) -> BTreeMap<String, String> {
    raw_query.map_or_else(BTreeMap::new, |query| {
        url::form_urlencoded::parse(query.as_bytes())
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect()
    })
}

fn parse_forward_body(body: &[u8]) -> Result<ParsedForwardBody, ProtocolError> {
    let form = url::form_urlencoded::parse(body)
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    let count = form
        .iter()
        .find(|(name, _)| name == "count")
        .map(|(_, value)| parse_u64(value, "count"))
        .transpose()?
        .unwrap_or(0);
    let count = usize::try_from(count)
        .map_err(|_| ProtocolError::BadRequest("count does not fit usize".to_owned()))?;
    if count > MAXIMUM_MAPS_PER_REQUEST {
        return Err(ProtocolError::Capacity(
            "WebChannel forward map limit exceeded".to_owned(),
        ));
    }
    let mut headers = BTreeMap::new();
    let mut maps = Vec::with_capacity(count);
    for (name, value) in form {
        if name == "headers" {
            headers.extend(parse_encoded_headers(&value)?);
        } else if let Some(local_id) = name
            .strip_prefix("req")
            .and_then(|name| name.strip_suffix("___data__"))
        {
            let local_id = parse_u64(local_id, "request map ID")?;
            let value = serde_json::from_str(&value).map_err(|error| {
                ProtocolError::BadRequest(format!("request map is not JSON: {error}"))
            })?;
            maps.push(MapMessage { local_id, value });
        }
    }
    maps.sort_by_key(|message| message.local_id);
    if maps.len() != count {
        return Err(ProtocolError::BadRequest(format!(
            "count declared {count} maps but {} were supplied",
            maps.len()
        )));
    }
    Ok(ParsedForwardBody { headers, maps })
}

fn parse_encoded_headers(value: &str) -> Result<BTreeMap<String, String>, ProtocolError> {
    value
        .split("\r\n")
        .filter(|line| !line.is_empty())
        .map(|line| {
            let (name, value) = line.split_once(':').ok_or_else(|| {
                ProtocolError::BadRequest("encoded header has no colon".to_owned())
            })?;
            if name.is_empty() {
                return Err(ProtocolError::BadRequest(
                    "encoded header name is empty".to_owned(),
                ));
            }
            Ok((name.to_ascii_lowercase(), value.to_owned()))
        })
        .collect()
}

fn required_u64_form_value(body: &[u8], name: &str) -> Result<u64, ProtocolError> {
    url::form_urlencoded::parse(body)
        .find(|(candidate, _)| candidate == name)
        .map(|(_, value)| parse_u64(&value, name))
        .transpose()?
        .ok_or_else(|| ProtocolError::BadRequest(format!("missing {name} form field")))
}

fn parse_u64_parameter(query: &BTreeMap<String, String>, name: &str) -> Option<u64> {
    query.get(name).and_then(|value| value.parse().ok())
}

fn parse_u64(value: &str, name: &str) -> Result<u64, ProtocolError> {
    value
        .parse()
        .map_err(|_| ProtocolError::BadRequest(format!("{name} must be an unsigned integer")))
}

fn encode_frame(value: &JsonValue) -> String {
    let payload = serde_json::to_string(value).expect("JSON values always serialize");
    let utf16_length = payload.encode_utf16().count();
    format!("{utf16_length}\n{payload}")
}

fn encode_arrays_frame(arrays: &[ArrayRecord]) -> String {
    let value = JsonValue::Array(
        arrays
            .iter()
            .map(|array| json!([array.id, array.payload]))
            .collect(),
    );
    encode_frame(&value)
}

fn protocol_error_response(error: ProtocolError, origin: Option<&str>) -> Response<Body> {
    match error {
        ProtocolError::UnknownSession => response(
            StatusCode::BAD_REQUEST,
            UNKNOWN_SID_BODY.to_owned(),
            "text/plain; charset=utf-8",
            origin,
            &[],
        ),
        ProtocolError::BadRequest(message) => response(
            StatusCode::BAD_REQUEST,
            message,
            "text/plain; charset=utf-8",
            origin,
            &[],
        ),
        ProtocolError::Capacity(message) => response(
            StatusCode::SERVICE_UNAVAILABLE,
            message,
            "text/plain; charset=utf-8",
            origin,
            &[],
        ),
    }
}

fn protocol_error_message(error: &ProtocolError) -> String {
    match error {
        ProtocolError::BadRequest(message) | ProtocolError::Capacity(message) => message.clone(),
        ProtocolError::UnknownSession => UNKNOWN_SID_BODY.to_owned(),
    }
}

fn text_response(
    status: StatusCode,
    body: String,
    origin: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> Response<Body> {
    response(
        status,
        body,
        "text/plain; charset=utf-8",
        origin,
        extra_headers,
    )
}

fn response(
    status: StatusCode,
    body: String,
    content_type: &'static str,
    origin: Option<&str>,
    extra_headers: &[(&str, &str)],
) -> Response<Body> {
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    apply_common_headers(response.headers_mut(), content_type, origin);
    for (name, value) in extra_headers {
        if let (Ok(name), Ok(value)) = (HeaderName::try_from(*name), HeaderValue::from_str(value)) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

fn apply_common_headers(headers: &mut HeaderMap, content_type: &'static str, origin: Option<&str>) {
    headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache, no-store, no-transform"),
    );
    headers.insert(VARY, HeaderValue::from_static("origin"));
    headers.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("x-client-wire-protocol,x-http-session-id"),
    );
    headers.insert(
        HeaderName::from_static("x-content-type-options"),
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if let Some(origin) = origin.and_then(|origin| HeaderValue::from_str(origin).ok()) {
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            ACCESS_CONTROL_ALLOW_CREDENTIALS,
            HeaderValue::from_static("true"),
        );
    }
}

fn request_origin(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ORIGIN)
        .and_then(|origin| origin.to_str().ok())
        .map(ToOwned::to_owned)
}

fn mutex_lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
mod expired_listen_tests;

#[cfg(test)]
mod global_checkpoint_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use http_body_util::BodyExt as _;
    use tower::ServiceExt as _;

    #[derive(Clone, Default)]
    struct EchoBackend {
        opened: Arc<Mutex<Vec<OpenRequest>>>,
    }

    impl Backend for EchoBackend {
        fn open(&self, _kind: ChannelKind, request: &OpenRequest) -> BackendChannel {
            mutex_lock(&self.opened).push(request.clone());
            let (request_sender, mut requests) = mpsc::channel(8);
            let (response_sender, responses) = mpsc::channel(8);
            tokio::spawn(async move {
                while let Some(request) = requests.recv().await {
                    if response_sender
                        .send(Ok(json!({ "echo": request })))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            });
            BackendChannel {
                requests: request_sender,
                responses,
            }
        }
    }

    fn quiet_backend_channel() -> BackendChannel {
        let (request_sender, _requests) = mpsc::channel(1);
        let (_response_sender, responses) = mpsc::channel(1);
        BackendChannel {
            requests: request_sender,
            responses,
        }
    }

    async fn open_session(application: &Router, path: &str) -> (String, String) {
        let handshake_body = "headers=Authorization%3ABearer+owner%0D%0Ax-goog-api-key%3Akey%0D%0A&count=1&ofs=0&req0___data__=%7B%22database%22%3A%22projects%2Fdemo%2Fdatabases%2F(default)%22%7D";
        let handshake = application
            .clone()
            .oneshot(
                Request::post(format!(
                    "{path}?VER=8&RID=123&CVER=22&X-HTTP-Session-Id=gsessionid&database=projects%2Fdemo%2Fdatabases%2F(default)"
                ))
                .header(ORIGIN, "http://127.0.0.1:5000")
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(handshake_body))
                .expect("handshake request should build"),
            )
            .await
            .expect("router should answer");
        assert_eq!(handshake.status(), StatusCode::OK);
        let gsession_id = handshake
            .headers()
            .get("x-http-session-id")
            .expect("handshake should return gsessionid")
            .to_str()
            .expect("gsessionid is text")
            .to_owned();
        let handshake_body = handshake
            .into_body()
            .collect()
            .await
            .expect("handshake body should read")
            .to_bytes();
        let handshake_text = String::from_utf8(handshake_body.to_vec()).expect("body is UTF-8");
        let (_, handshake_json) = handshake_text
            .split_once('\n')
            .expect("handshake is framed");
        let handshake_json: JsonValue =
            serde_json::from_str(handshake_json).expect("handshake is JSON");
        let sid = handshake_json[0][1][1]
            .as_str()
            .expect("handshake contains SID")
            .to_owned();
        (sid, gsession_id)
    }

    #[tokio::test]
    async fn firestore_backend_routes_write_handshakes_through_the_shared_engine() {
        let application = router(FirestoreBackend::new(FirestoreService::default()));
        let (sid, gsession_id) = open_session(&application, WRITE_CHANNEL_PATH).await;
        let response = application
            .oneshot(
                Request::get(format!(
                    "{WRITE_CHANNEL_PATH}?VER=8&RID=rpc&SID={sid}&AID=0&CI=1&TO=1000&TYPE=xmlhttp&t=1&gsessionid={gsession_id}"
                ))
                .body(Body::empty())
                .expect("backchannel request should build"),
            )
            .await
            .expect("router should answer");
        assert_eq!(response.status(), StatusCode::OK);
        let body = response
            .into_body()
            .collect()
            .await
            .expect("backchannel body should read")
            .to_bytes();
        let body = String::from_utf8(body.to_vec()).expect("body is UTF-8");
        let (_, payload) = body.split_once('\n').expect("backchannel is framed");
        let payload: JsonValue = serde_json::from_str(payload).expect("payload is JSON");
        assert!(
            payload[0][1][0]["streamId"]
                .as_str()
                .is_some_and(|stream_id| !stream_id.is_empty())
        );
        assert!(
            payload[0][1][0]["streamToken"]
                .as_str()
                .is_some_and(|token| !token.is_empty())
        );
    }

    #[tokio::test]
    async fn firestore_backend_enforces_body_encoded_client_authorization() {
        let service = FirestoreService::default();
        service
            .rules()
            .install_default(
                "rules_version = '2'; service cloud.firestore { match /databases/{database}/documents { match /{document=**} { allow read, write: if false; } } }",
            )
            .expect("deny rules");
        let backend = FirestoreBackend::new(service);

        let mut client = backend.open(
            ChannelKind::Write,
            &OpenRequest {
                database: Some("projects/demo/databases/(default)".to_owned()),
                initial_headers: BTreeMap::new(),
            },
        );
        client
            .requests
            .send(json!({"database":"projects/demo/databases/(default)"}))
            .await
            .expect("client handshake");
        let handshake = client
            .responses
            .recv()
            .await
            .expect("client handshake response")
            .expect("handshake is not a document operation");
        let token = handshake["streamToken"]
            .as_str()
            .expect("stream token")
            .to_owned();
        client
            .requests
            .send(json!({
                "streamToken": token,
                "writes": [{
                    "update": {
                        "name": "projects/demo/databases/(default)/documents/locked/item",
                        "fields": {"value": {"integerValue": "1"}}
                    }
                }]
            }))
            .await
            .expect("client write");
        let denial = client
            .responses
            .recv()
            .await
            .expect("client denial")
            .expect_err("missing browser auth must not inherit gRPC admin bypass");
        assert_eq!(denial.status, "PERMISSION_DENIED");

        let mut owner_headers = BTreeMap::new();
        owner_headers.insert("authorization".to_owned(), "Bearer owner".to_owned());
        let mut owner = backend.open(
            ChannelKind::Write,
            &OpenRequest {
                database: Some("projects/demo/databases/(default)".to_owned()),
                initial_headers: owner_headers,
            },
        );
        owner
            .requests
            .send(json!({"database":"projects/demo/databases/(default)"}))
            .await
            .expect("owner handshake");
        let handshake = owner
            .responses
            .recv()
            .await
            .expect("owner handshake response")
            .expect("owner handshake");
        owner
            .requests
            .send(json!({
                "streamToken": handshake["streamToken"].as_str().expect("stream token"),
                "writes": [{
                    "update": {
                        "name": "projects/demo/databases/(default)/documents/locked/owner",
                        "fields": {"value": {"integerValue": "2"}}
                    }
                }]
            }))
            .await
            .expect("owner write");
        owner
            .responses
            .recv()
            .await
            .expect("owner write response")
            .expect("body-encoded owner bypass should succeed");
    }

    #[tokio::test]
    async fn firestore_backend_returns_one_result_per_write_in_a_batch() {
        let backend = FirestoreBackend::new(FirestoreService::default());
        let mut client = backend.open(
            ChannelKind::Write,
            &OpenRequest {
                database: Some("projects/demo/databases/(default)".to_owned()),
                initial_headers: BTreeMap::new(),
            },
        );
        client
            .requests
            .send(json!({"database":"projects/demo/databases/(default)"}))
            .await
            .expect("client handshake");
        let handshake = client
            .responses
            .recv()
            .await
            .expect("client handshake response")
            .expect("client handshake");
        let writes = (0..6)
            .map(|index| {
                json!({
                    "update": {
                        "name": format!(
                            "projects/demo/databases/(default)/documents/batch/item-{index}"
                        ),
                        "fields": {"sequence": {"integerValue": index.to_string()}}
                    }
                })
            })
            .collect::<Vec<_>>();
        client
            .requests
            .send(json!({
                "streamToken": handshake["streamToken"],
                "writes": writes,
            }))
            .await
            .expect("six-write batch");
        let response = client
            .responses
            .recv()
            .await
            .expect("batch response")
            .expect("six-write batch response");
        assert_eq!(
            response["writeResults"]
                .as_array()
                .expect("writeResults are an array")
                .len(),
            6
        );
    }

    #[test]
    #[allow(clippy::unicode_not_nfc)]
    fn frame_lengths_use_decoded_utf16_code_units() {
        let frame = encode_frame(&json!({"text": "A火🔥éZ"}));
        let (prefix, payload) = frame.split_once('\n').expect("frame has a prefix");
        assert_eq!(
            prefix.parse::<usize>().expect("length is numeric"),
            payload.encode_utf16().count()
        );
        assert!(payload.len() > payload.encode_utf16().count());
    }

    #[test]
    fn folded_headers_and_ordered_maps_are_parsed_from_the_body() {
        let body = b"headers=Authorization%3ABearer+owner%0D%0Ax-goog-api-key%3Akey%0D%0A&count=2&ofs=7&req1___data__=%7B%22sequence%22%3A8%7D&req0___data__=%7B%22sequence%22%3A7%7D";
        let parsed = parse_forward_body(body).expect("captured body should parse");
        assert_eq!(
            parsed.headers.get("authorization"),
            Some(&"Bearer owner".to_owned())
        );
        assert_eq!(
            parsed.headers.get("x-goog-api-key"),
            Some(&"key".to_owned())
        );
        assert_eq!(
            parsed
                .maps
                .iter()
                .map(|message| message.local_id)
                .collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(required_u64_form_value(body, "ofs").expect("ofs exists"), 7);
    }

    #[tokio::test]
    async fn duplicate_forward_maps_are_delivered_once() {
        let (request_sender, mut requests) = mpsc::channel(8);
        let (_response_sender, responses) = mpsc::channel(8);
        let registry = SessionRegistry::default();
        let session = registry
            .create(
                ChannelKind::Write,
                BackendChannel {
                    requests: request_sender,
                    responses,
                },
            )
            .expect("session should open");
        session
            .send_maps(
                0,
                vec![MapMessage {
                    local_id: 0,
                    value: json!({"handshake": true}),
                }],
            )
            .await
            .expect("handshake succeeds");
        assert_eq!(requests.recv().await, Some(json!({"handshake": true})));
        let maps = || {
            vec![MapMessage {
                local_id: 0,
                value: json!({"write": 1}),
            }]
        };
        session
            .send_maps(1, maps())
            .await
            .expect("first send succeeds");
        session
            .send_maps(1, maps())
            .await
            .expect("retry is accepted");
        assert_eq!(requests.recv().await, Some(json!({"write": 1})));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn forward_maps_wait_for_gaps_and_preserve_absolute_order() {
        let (request_sender, mut requests) = mpsc::channel(8);
        let (_response_sender, responses) = mpsc::channel(8);
        let session = SessionRegistry::default()
            .create(
                ChannelKind::Write,
                BackendChannel {
                    requests: request_sender,
                    responses,
                },
            )
            .expect("session should open");
        session
            .send_maps(
                0,
                vec![MapMessage {
                    local_id: 0,
                    value: json!({"handshake": true}),
                }],
            )
            .await
            .expect("handshake succeeds");
        assert_eq!(requests.recv().await, Some(json!({"handshake": true})));

        session
            .send_maps(
                2,
                vec![MapMessage {
                    local_id: 0,
                    value: json!({"writes": ["later"]}),
                }],
            )
            .await
            .expect("future map is buffered");
        assert!(requests.try_recv().is_err());

        session
            .send_maps(
                1,
                vec![MapMessage {
                    local_id: 0,
                    value: json!({"writes": [1, 2, 3, 4, 5, 6]}),
                }],
            )
            .await
            .expect("missing map releases the consecutive sequence");
        assert_eq!(
            requests.recv().await,
            Some(json!({"writes": [1, 2, 3, 4, 5, 6]}))
        );
        assert_eq!(requests.recv().await, Some(json!({"writes": ["later"]})));
        assert!(requests.try_recv().is_err());
    }

    #[tokio::test]
    async fn replay_retains_only_arrays_above_aid_with_consecutive_ids() {
        let (request_sender, _requests) = mpsc::channel(1);
        let (_response_sender, responses) = mpsc::channel(1);
        let session = SessionRegistry::default()
            .create(
                ChannelKind::Listen,
                BackendChannel {
                    requests: request_sender,
                    responses,
                },
            )
            .expect("session should open");
        assert_eq!(session.enqueue(json!([{"one": 1}])).expect("enqueue"), 1);
        assert_eq!(session.enqueue(json!([{"two": 2}])).expect("enqueue"), 2);
        assert_eq!(session.enqueue(json!(["noop"])).expect("enqueue"), 3);
        session.acknowledge(1);
        let replay = session.arrays_after(1);
        assert_eq!(
            replay.iter().map(|array| array.id).collect::<Vec<_>>(),
            vec![2, 3]
        );
        session.acknowledge(3);
        assert!(session.arrays_after(3).is_empty());
    }

    /// Production ends a Write stream with `{__sm__: {status: [[{error}]]}}`
    /// and then a `close` array (fixture `webchannel-v8` production
    /// `write-missing-update-error`); a Listen stream keeps its one `error`
    /// array.
    #[tokio::test]
    async fn a_failed_write_stream_sends_its_status_then_closes() {
        let name = "projects/demo/databases/(default)/documents/items/missing";
        let mut arrays = Vec::new();
        for (kind, sent) in [(ChannelKind::Write, 2), (ChannelKind::Listen, 1)] {
            let (request_sender, _requests) = mpsc::channel(1);
            let (response_sender, responses) = mpsc::channel(1);
            // The registry ends its sessions when it is dropped.
            let registry = SessionRegistry::default();
            let session = registry
                .create(
                    kind,
                    BackendChannel {
                        requests: request_sender,
                        responses,
                    },
                )
                .expect("session should open");
            response_sender
                .send(Err(BackendError::new(
                    "NOT_FOUND",
                    format!("No document to update: {name}"),
                )))
                .await
                .expect("the session reads its backend");
            tokio::time::timeout(Duration::from_secs(5), async {
                while session.arrays_after(0).len() < sent {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("the failure is framed");
            arrays.push(
                session
                    .arrays_after(0)
                    .into_iter()
                    .map(|array| (array.id, array.payload))
                    .collect::<Vec<_>>(),
            );
        }
        let error = json!({
            "code": 404,
            "message": format!("No document to update: {name}"),
            "status": "NOT_FOUND"
        });
        assert_eq!(
            arrays[0],
            [
                (1, json!({"__sm__": {"status": [[{"error": error}]]}})),
                (2, json!(["close"])),
            ]
        );
        assert_eq!(
            arrays[1],
            [(
                1,
                json!([{"error": {"status": "NOT_FOUND", "message": format!("No document to update: {name}")}}])
            )]
        );
        assert_eq!(http_status_code("FAILED_PRECONDITION"), 400);
        assert_eq!(http_status_code("PERMISSION_DENIED"), 403);
        assert_eq!(http_status_code("ABORTED"), 409);
    }

    #[test]
    fn unknown_sid_body_takes_the_specialized_closure_path() {
        assert!(
            UNKNOWN_SID_BODY
                .find("Unknown SID")
                .is_some_and(|offset| offset > 0)
        );
        let fixture: JsonValue = serde_json::from_str(include_str!(
            "../../../conformance/fixtures/webchannel-v8/production-cloud-firestore/unknown-sid/decoded-contract.json"
        ))
        .expect("cloud fixture should be JSON");
        assert_eq!(
            UNKNOWN_SID_BODY,
            fixture["exchanges"][0]["response"]["bodyText"]
        );
    }

    #[tokio::test]
    async fn forward_acknowledgement_reports_backchannel_presence() {
        let (request_sender, _requests) = mpsc::channel(1);
        let (_response_sender, responses) = mpsc::channel(1);
        let session = SessionRegistry::default()
            .create(
                ChannelKind::Write,
                BackendChannel {
                    requests: request_sender,
                    responses,
                },
            )
            .expect("session should open");
        session.enqueue(json!(["noop"])).expect("enqueue");
        assert_eq!(session.forward_acknowledgement()[0], 0);
        let guard = BackchannelGuard::new(Arc::clone(&session));
        assert_eq!(session.forward_acknowledgement()[0], 1);
        drop(guard);
        assert_eq!(session.forward_acknowledgement()[0], 0);
    }

    #[tokio::test]
    async fn capacity_reclaims_only_sessions_beyond_the_reconnect_lease() {
        let registry = SessionRegistry::default();
        let mut sessions = Vec::with_capacity(MAXIMUM_CONCURRENT_SESSIONS);
        for _ in 0..MAXIMUM_CONCURRENT_SESSIONS {
            sessions.push(
                registry
                    .create(ChannelKind::Listen, quiet_backend_channel())
                    .expect("session within the bound should open"),
            );
        }

        let active_sid = sessions[0].sid.clone();
        let leased_replay_sid = sessions[1].sid.clone();
        let reclaimed_sid = sessions[2].sid.clone();
        let _active = BackchannelGuard::new(Arc::clone(&sessions[0]));
        sessions[1]
            .enqueue(json!([{"retained": "leased"}]))
            .expect("leased replay array should enqueue");
        sessions[2]
            .enqueue(json!([{"retained": "abandoned"}]))
            .expect("abandoned replay array should enqueue");
        let now = Instant::now();
        let seconds_ago = |seconds| {
            now.checked_sub(Duration::from_secs(seconds))
                .expect("short test duration should fit Instant")
        };
        mutex_lock(&sessions[0].state).last_activity = seconds_ago(30);
        mutex_lock(&sessions[1].state).last_activity = seconds_ago(5);
        mutex_lock(&sessions[2].state).last_activity = seconds_ago(20);
        for session in &sessions[3..] {
            mutex_lock(&session.state).last_activity = seconds_ago(10);
        }
        mutex_lock(&sessions[3].state).last_activity = seconds_ago(3);
        mutex_lock(&sessions[4].state).last_activity = seconds_ago(1);

        assert!(sessions[3].is_reclaimable(now));
        assert!(!sessions[4].is_reclaimable(now));

        let replacement = registry
            .create(ChannelKind::Listen, quiet_backend_channel())
            .expect("a dormant empty session should be reclaimed at capacity");
        assert!(
            registry.get(&active_sid, ChannelKind::Listen, None).is_ok(),
            "an active backchannel must never be reclaimed"
        );
        assert!(
            registry
                .get(&leased_replay_sid, ChannelKind::Listen, None)
                .is_ok(),
            "replay inside the reconnect lease must not be reclaimed"
        );
        assert!(matches!(
            registry.get(&reclaimed_sid, ChannelKind::Listen, None),
            Err(ProtocolError::UnknownSession)
        ));
        assert!(
            *sessions[2].termination.borrow(),
            "capacity eviction must terminate the reclaimed backend"
        );
        assert!(
            !*sessions[0].termination.borrow(),
            "an active backchannel must remain live"
        );
        assert!(
            registry
                .get(&replacement.sid, ChannelKind::Listen, None)
                .is_ok()
        );
        assert_eq!(
            mutex_lock(&registry.inner.sessions).len(),
            MAXIMUM_CONCURRENT_SESSIONS
        );
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn long_poll_http_flow_matches_the_version_8_contract() {
        let backend = EchoBackend::default();
        let application = router(backend.clone());
        let handshake_body = "headers=Authorization%3ABearer+owner%0D%0Ax-goog-api-key%3Akey%0D%0A&count=1&ofs=0&req0___data__=%7B%22database%22%3A%22projects%2Fdemo%2Fdatabases%2F(default)%22%7D";
        let handshake_request = Request::post(format!(
            "{LISTEN_CHANNEL_PATH}?VER=8&RID=123&CVER=22&X-HTTP-Session-Id=gsessionid&database=projects%2Fdemo%2Fdatabases%2F(default)"
        ))
        .header(ORIGIN, "http://127.0.0.1:5000")
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(handshake_body))
        .expect("handshake request should build");
        let handshake = application
            .clone()
            .oneshot(handshake_request)
            .await
            .expect("router should answer");
        assert_eq!(handshake.status(), StatusCode::OK);
        assert_eq!(handshake.headers().get("x-client-wire-protocol"), None);
        let gsession_id = handshake
            .headers()
            .get("x-http-session-id")
            .expect("handshake should return gsessionid")
            .to_str()
            .expect("gsessionid is text")
            .to_owned();
        let handshake_body = handshake
            .into_body()
            .collect()
            .await
            .expect("handshake body should read")
            .to_bytes();
        let handshake_text = String::from_utf8(handshake_body.to_vec()).expect("body is UTF-8");
        let (_, handshake_json) = handshake_text
            .split_once('\n')
            .expect("handshake is framed");
        let handshake_json: JsonValue =
            serde_json::from_str(handshake_json).expect("handshake is JSON");
        let sid = handshake_json[0][1][1]
            .as_str()
            .expect("handshake contains SID")
            .to_owned();
        assert_eq!(
            mutex_lock(&backend.opened)[0]
                .initial_headers
                .get("authorization"),
            Some(&"Bearer owner".to_owned())
        );

        let backchannel_request = Request::get(format!(
            "{LISTEN_CHANNEL_PATH}?VER=8&RID=rpc&SID={sid}&AID=0&CI=1&TYPE=xmlhttp&t=1&gsessionid={gsession_id}"
        ))
        .header(ORIGIN, "http://127.0.0.1:5000")
        .body(Body::empty())
        .expect("backchannel request should build");
        let backchannel = application
            .clone()
            .oneshot(backchannel_request)
            .await
            .expect("router should answer");
        assert_eq!(backchannel.status(), StatusCode::OK);
        assert_eq!(
            backchannel.headers().get(ACCESS_CONTROL_ALLOW_ORIGIN),
            Some(&HeaderValue::from_static("http://127.0.0.1:5000"))
        );
        assert!(backchannel.headers().get("content-encoding").is_none());
        let body = backchannel
            .into_body()
            .collect()
            .await
            .expect("backchannel body should read")
            .to_bytes();
        let body = String::from_utf8(body.to_vec()).expect("body is UTF-8");
        let (_, payload) = body.split_once('\n').expect("backchannel is framed");
        let payload: JsonValue = serde_json::from_str(payload).expect("payload is JSON");
        assert_eq!(payload[0][0], 1);
        assert_eq!(
            payload[0][1][0]["echo"]["database"],
            "projects/demo/databases/(default)"
        );

        let terminate_request = Request::post(format!(
            "{LISTEN_CHANNEL_PATH}?SID={sid}&RID=124&TYPE=terminate&gsessionid={gsession_id}"
        ))
        .body(Body::empty())
        .expect("terminate request should build");
        let terminate = application
            .clone()
            .oneshot(terminate_request)
            .await
            .expect("router should answer");
        assert_eq!(terminate.status(), StatusCode::OK);

        let unknown = application
            .oneshot(
                Request::get(format!(
                    "{LISTEN_CHANNEL_PATH}?SID={sid}&RID=rpc&AID=1&CI=1"
                ))
                .body(Body::empty())
                .expect("unknown request should build"),
            )
            .await
            .expect("router should answer");
        assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
        let unknown_body = unknown
            .into_body()
            .collect()
            .await
            .expect("unknown body should read")
            .to_bytes();
        assert_eq!(unknown_body.as_ref(), UNKNOWN_SID_BODY.as_bytes());
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn streaming_flushes_noop_tracks_overlap_and_replays_after_loss() {
        let application = router(EchoBackend::default());
        let (sid, gsession_id) = open_session(&application, LISTEN_CHANNEL_PATH).await;
        let streaming = application
            .clone()
            .oneshot(
                Request::get(format!(
                    "{LISTEN_CHANNEL_PATH}?VER=8&RID=rpc&SID={sid}&AID=0&CI=0&TYPE=xmlhttp&t=1&gsessionid={gsession_id}"
                ))
                .header(ORIGIN, "http://127.0.0.1:5000")
                .body(Body::empty())
                .expect("streaming request should build"),
            )
            .await
            .expect("router should answer");
        assert_eq!(streaming.status(), StatusCode::OK);
        assert_eq!(
            streaming.headers().get("x-accel-buffering"),
            Some(&HeaderValue::from_static("no"))
        );
        assert!(streaming.headers().get("content-encoding").is_none());
        let mut stream = streaming.into_body().into_data_stream();
        let first = tokio::time::timeout(Duration::from_millis(250), stream.next())
            .await
            .expect("first streaming chunk should flush immediately")
            .expect("stream should yield")
            .expect("stream chunk should succeed");
        let first = String::from_utf8(first.to_vec()).expect("chunk is UTF-8");
        assert!(first.contains("\"noop\""));

        let forward_body = "count=1&ofs=1&req0___data__=%7B%22forward%22%3A%22overlap%22%7D";
        let forward = application
            .clone()
            .oneshot(
                Request::post(format!(
                    "{LISTEN_CHANNEL_PATH}?VER=8&RID=124&SID={sid}&AID=0&t=1&gsessionid={gsession_id}"
                ))
                .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
                .body(Body::from(forward_body))
                .expect("forward request should build"),
            )
            .await
            .expect("router should answer");
        assert_eq!(forward.status(), StatusCode::OK);
        let forward = forward
            .into_body()
            .collect()
            .await
            .expect("forward body should read")
            .to_bytes();
        let forward = String::from_utf8(forward.to_vec()).expect("body is UTF-8");
        let (_, acknowledgement) = forward.split_once('\n').expect("ack is framed");
        let acknowledgement: JsonValue =
            serde_json::from_str(acknowledgement).expect("ack is JSON");
        assert_eq!(acknowledgement[0], 1);
        drop(stream);

        let retry = application
            .clone()
            .oneshot(
                Request::get(format!(
                    "{LISTEN_CHANNEL_PATH}?VER=8&RID=rpc&SID={sid}&AID=0&CI=0&TYPE=xmlhttp&t=2&gsessionid={gsession_id}"
                ))
                .body(Body::empty())
                .expect("retry request should build"),
            )
            .await
            .expect("router should answer");
        let mut retry = retry.into_body().into_data_stream();
        let replay = tokio::time::timeout(Duration::from_millis(250), retry.next())
            .await
            .expect("replay should flush immediately")
            .expect("stream should yield")
            .expect("stream chunk should succeed");
        let replay = String::from_utf8(replay.to_vec()).expect("chunk is UTF-8");
        let (_, replay) = replay.split_once('\n').expect("replay is framed");
        let replay: JsonValue = serde_json::from_str(replay).expect("replay is JSON");
        let ids = replay
            .as_array()
            .expect("replay is an array")
            .iter()
            .map(|array| array[0].as_u64().expect("array ID is numeric"))
            .collect::<Vec<_>>();
        assert_eq!(
            ids,
            (1..=u64::try_from(ids.len()).expect("length fits u64")).collect::<Vec<_>>()
        );

        let terminate = application
            .oneshot(
                Request::post(format!(
                    "{LISTEN_CHANNEL_PATH}?VER=8&RID=125&SID={sid}&TYPE=terminate&gsessionid={gsession_id}"
                ))
                .body(Body::empty())
                .expect("terminate request should build"),
            )
            .await
            .expect("router should answer");
        assert_eq!(terminate.status(), StatusCode::OK);
        tokio::time::timeout(Duration::from_millis(250), async {
            while retry.next().await.is_some() {}
        })
        .await
        .expect("terminate should close the live streaming response");
    }

    /// A backend whose streams say when their requests end: the Firestore
    /// stream behind a session holds the store until then.
    #[derive(Clone, Default)]
    struct EndingBackend {
        ended: Arc<Mutex<Vec<tokio::sync::oneshot::Receiver<()>>>>,
    }

    impl Backend for EndingBackend {
        fn open(&self, _kind: ChannelKind, _request: &OpenRequest) -> BackendChannel {
            let (request_sender, mut requests) = mpsc::channel::<JsonValue>(8);
            let (response_sender, responses) = mpsc::channel(8);
            let (ended, waiting) = tokio::sync::oneshot::channel();
            mutex_lock(&self.ended).push(waiting);
            tokio::spawn(async move {
                // Answers nothing, as an idle Listen stream does.
                let _responses = response_sender;
                while requests.recv().await.is_some() {}
                let _ = ended.send(());
            });
            BackendChannel {
                requests: request_sender,
                responses,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_ends_on_its_own_once_its_page_is_gone() {
        let registry = SessionRegistry::default();
        registry.spawn_sweep();
        let open = || {
            let session = registry
                .create(ChannelKind::Listen, quiet_backend_channel())
                .expect("session should open");
            (Arc::clone(&session), BackchannelGuard::new(session))
        };
        let (watching, _backchannel) = open();
        let (leaving, backchannel) = open();
        tokio::time::sleep(Duration::from_hours(1)).await;
        drop(backchannel);

        tokio::time::sleep(Duration::from_secs(15)).await;
        assert!(
            !*leaving.termination.borrow(),
            "the page may still reconnect"
        );

        leaving
            .enqueue(json!([{ "change": 1 }]))
            .expect("change should enqueue");
        tokio::time::sleep(Duration::from_secs(30)).await;
        assert!(
            *leaving.termination.borrow(),
            "what the server queues for a closed page must not keep it alive"
        );
        assert!(!*watching.termination.borrow());
        assert_eq!(mutex_lock(&registry.inner.sessions).len(), 1);
    }

    #[tokio::test]
    async fn the_end_of_the_router_ends_every_session() {
        // A page that is closed or navigated away never terminates its
        // sessions; a stop inside their grace ends them, so the Firestore
        // streams behind them let the store close.
        let backend = EndingBackend::default();
        let application = router(backend.clone());
        open_session(&application, LISTEN_CHANNEL_PATH).await;
        open_session(&application, WRITE_CHANNEL_PATH).await;
        drop(application);
        let ended = std::mem::take(&mut *mutex_lock(&backend.ended));
        assert_eq!(ended.len(), 2);
        for stream in ended {
            tokio::time::timeout(Duration::from_secs(2), stream)
                .await
                .expect("the session outlived the router")
                .expect("the stream ended");
        }
    }
}
