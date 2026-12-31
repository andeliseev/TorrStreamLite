use crate::{
    Config,
    cache::RamFactory,
    playback::{History, PLAYER_PAUSE, Playback},
};
use anyhow::{Context, Result, ensure};
use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, DefaultBodyLimit, FromRequest, Path, Query, Request, State},
    http::{HeaderMap, Method, StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use futures::StreamExt;
use librqbit::{
    AddTorrent, AddTorrentOptions, ManagedTorrent, MetadataLookup, MetadataLookupCounts, Session,
    TorrentStats,
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    net::{IpAddr, SocketAddr},
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    io::AsyncReadExt,
    sync::{Mutex, OwnedMutexGuard, Semaphore},
};
use tokio_util::sync::CancellationToken;

const MAX_METADATA: usize = 2 * 1024 * 1024;
const IO_CHUNK: usize = 64 * 1024;
pub struct AppState {
    pub session: Arc<Session>,
    pub factory: RamFactory,
    pub config: Config,
    pub active: Mutex<Option<Active>>,
    /// Held while a torrent is added or stopped, including by the task that resolves a
    /// magnet link Lampa added.
    pub operation: Arc<Mutex<()>>,
    /// The torrent Lampa added by magnet link while its details are on the way.
    pub pending: parking_lot::Mutex<Option<Pending>>,
    /// How the lookup of a magnet link's details is going, while one runs.
    pub lookup: parking_lot::Mutex<Option<Lookup>>,
    /// Why the last torrent Lampa added didn't load, for the window: Lampa shows only its own
    /// timeout. The next add clears it.
    pub add_error: parking_lot::Mutex<Option<String>>,
    pub started: Instant,
    pub client: reqwest::Client,
    pub tv: Mutex<crate::network::TvAccess>,
    pub resume: parking_lot::Mutex<Option<Resume>>,
}
/// One torrent, RAM only. A drop keeps the original link and generic events. After an idle
/// release a player may still be paused, so keep its resolved metadata too.
/// Never hold a torrent handle here: that would retain the video cache.
pub struct Resume {
    hash: String,
    link: Option<String>,
    metadata: Option<Bytes>,
    history: History,
    last_peers: Option<Value>,
}
impl Resume {
    fn link_only(hash: String, link: String) -> Self {
        Self {
            hash,
            link: Some(link),
            metadata: None,
            history: Default::default(),
            last_peers: None,
        }
    }
}
#[derive(Clone)]
pub struct Active {
    discovery: Arc<MetadataLookup>,
    handle: Arc<ManagedTorrent>,
    playback: Arc<parking_lot::Mutex<Playback>>,
    pub cancel: CancellationToken,
    readers: Arc<Semaphore>,
    max_readers: usize,
    idle_since: Arc<parking_lot::Mutex<Instant>>,
    title: String,
    poster: String,
    category: String,
    data: String,
    timestamp: u64,
    viewed: Arc<parking_lot::Mutex<HashMap<usize, f64>>>,
    preload: Arc<parking_lot::Mutex<Option<Arc<Preload>>>>,
    /// The link it was added with; none for a .torrent file.
    link: Option<String>,
}

/// A paused player can spend hours waiting to read from the socket. Start
/// the idle countdown when its request ends, even if it closed mid-stream.
struct Reader {
    idle_since: Arc<parking_lot::Mutex<Instant>>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}
impl Drop for Reader {
    fn drop(&mut self) {
        *self.idle_since.lock() = Instant::now();
    }
}
pub struct Pending {
    hash: String,
    link: String,
    title: String,
    poster: String,
    category: String,
    data: String,
    timestamp: u64,
    cancel: CancellationToken,
}
pub struct Lookup {
    counts: Arc<MetadataLookup>,
    started: Instant,
}
/// Clears a lookup's progress when its add ends, also when the add is cancelled.
struct ClearLookup<'a>(&'a parking_lot::Mutex<Option<Lookup>>);
impl Drop for ClearLookup<'_> {
    fn drop(&mut self) {
        *self.0.lock() = None;
    }
}
struct Preload {
    started: Instant,
    file: usize,
    target: u64,
    loaded: AtomicU64,
    running: AtomicBool,
    cancel: CancellationToken,
    error: parking_lot::Mutex<Option<String>>,
}
pub struct ApiError(StatusCode, String);
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({"error":self.1}))).into_response()
    }
}
impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        Self(StatusCode::BAD_REQUEST, format!("{e:#}"))
    }
}
type ApiResult<T> = std::result::Result<T, ApiError>;

// Lampa passes a JSON string to jQuery without overriding its form content
// type. TorrServer's ShouldBindJSON accepts that body; native API routes keep
// Axum's strict application/json requirement.
struct CompatJson<T>(T);
impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for CompatJson<T> {
    type Rejection = Response;
    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let bytes = Bytes::from_request(req, state)
            .await
            .map_err(IntoResponse::into_response)?;
        serde_json::from_slice(&bytes).map(Self).map_err(|error| {
            (
                StatusCode::BAD_REQUEST,
                Json(json!({"error":format!("Invalid JSON: {error}")})),
            )
                .into_response()
        })
    }
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
fn conflict(s: &str) -> ApiError {
    ApiError(StatusCode::CONFLICT, s.into())
}
fn busy() -> ApiError {
    conflict("Another add/stop operation is running")
}

fn magnet_hash(link: &str) -> Option<String> {
    librqbit::Magnet::parse(link)
        .ok()
        .and_then(|m| m.as_id20())
        .map(|id| id.as_string())
}
fn link_matches(link: &str, hash: &str) -> bool {
    link.eq_ignore_ascii_case(hash) || magnet_hash(link).is_some_and(|h| h == hash)
}

/// `lan` is true for listeners that face the home network: TV access, or `--listen`
/// on a non-loopback address. Only they accept the opaque origin of TV apps.
pub fn router(state: Arc<AppState>, lan: bool) -> Router {
    let guard = Guard {
        state: state.clone(),
        lan,
    };
    Router::new()
        .route(
            "/",
            get(|| async { Html(include_str!("../ui/index.html")) }),
        )
        .route(
            "/styles.css",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../ui/styles.css"),
                )
            }),
        )
        .route(
            "/app.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../ui/app.js"),
                )
            }),
        )
        .route(
            "/echo",
            get(|| async { format!("TorrStreamLite.{}", env!("CARGO_PKG_VERSION")) }),
        )
        .route("/api/status", get(status))
        .route("/api/files", get(files))
        .route("/api/peers", get(peer_details))
        .route(
            "/peer-rates.js",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../ui/peer-rates.js"),
                )
            }),
        )
        .route(
            "/licenses/app",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    include_str!("../LICENSE"),
                )
            }),
        )
        .route(
            "/licenses/third-party",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/plain; charset=utf-8")],
                    include_str!("../THIRD_PARTY_NOTICES.txt"),
                )
            }),
        )
        .route(
            "/api/network",
            get(crate::network::status).post(crate::network::update),
        )
        .route("/api/cache", post(update_cache))
        .route("/api/torrents", post(add_json).delete(remove_active))
        .route("/api/torrents/file", post(add_file))
        .route("/api/stream/{file}", get(native_stream))
        .route("/torrents", post(compat_torrents))
        .route("/settings", post(settings))
        .route("/cache", post(compat_cache))
        .route("/viewed", post(compat_viewed))
        .route("/stream", get(compat_stream))
        .route("/stream/{name}", get(compat_stream))
        .layer(DefaultBodyLimit::max(MAX_METADATA))
        .layer(middleware::from_fn_with_state(guard, request_guard))
        .with_state(state)
}

#[derive(Clone)]
struct Guard {
    state: Arc<AppState>,
    lan: bool,
}

async fn request_guard(State(guard): State<Guard>, req: Request, next: Next) -> Response {
    let config = &guard.state.config;
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    // Clients without a Host header aren't browsers, so they can't be a rebound page.
    if !host.is_empty() && !host_allowed(&host, &config.allow_host, guard.lan) {
        return (
            StatusCode::FORBIDDEN,
            "Unknown host name. Use the server's IP address, or start it with --allow-host <name>",
        )
            .into_response();
    }
    let private_network = req
        .headers()
        .get("access-control-request-private-network")
        .is_some_and(|value| value == "true");
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if let Some(origin) = &origin
        && !origin_allowed(
            origin,
            &host,
            req.uri().path(),
            &config.allow_origin,
            guard.lan,
        )
    {
        return (StatusCode::FORBIDDEN, "Browser origin is not allowed").into_response();
    }
    // Other sites can't read /api replies, but a <video> or <img> they show still loads one:
    // it would take a reader slot or tell them what's playing.
    if req.uri().path().starts_with("/api/") && cross_site(req.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "Pages on other sites can't use TorrStream Lite's controls",
        )
            .into_response();
    }
    let mut response = if req.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    // No other site may show these pages in a frame and steer a click onto their switches.
    let headers = response.headers_mut();
    headers.insert(
        header::X_FRAME_OPTIONS,
        header::HeaderValue::from_static("DENY"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        header::HeaderValue::from_static("frame-ancestors 'none'"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        header::HeaderValue::from_static("nosniff"),
    );
    if let Some(origin) = origin {
        if let Ok(v) = origin.parse() {
            response
                .headers_mut()
                .insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, v);
        }
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            "GET, HEAD, POST, DELETE, OPTIONS".parse().unwrap(),
        );
        response.headers_mut().insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            "Content-Type, Range, Authorization, X-Requested-With"
                .parse()
                .unwrap(),
        );
        response.headers_mut().insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            "Content-Length, Content-Range, Accept-Ranges"
                .parse()
                .unwrap(),
        );
        if private_network {
            response.headers_mut().insert(
                "access-control-allow-private-network",
                "true".parse().unwrap(),
            );
        }
        response
            .headers_mut()
            .insert(header::VARY, "Origin".parse().unwrap());
    }
    response
}

fn origin_allowed(origin: &str, host: &str, path: &str, configured: &[String], lan: bool) -> bool {
    if origin == format!("http://{host}") || configured.iter().any(|item| item == origin) {
        return true;
    }
    // Lampa's defaults apply only to the compatibility API, never to network
    // controls or /api/*. A TV app with its pages built in has no web address: its
    // origin is the opaque "null", or "file://" from older engines (Lampa on a Samsung
    // TV with Tizen 5.5 sends that with every POST). Any web page's sandboxed frame has
    // "null" too, and a page saved to a computer and opened there has one of the two.
    // So both are accepted only on listeners that face the home network, where the TV
    // is, never on the Mac's loopback server.
    let compat = matches!(
        path,
        "/" | "/echo" | "/settings" | "/torrents" | "/cache" | "/viewed" | "/stream"
    ) || path.starts_with("/stream/");
    compat
        && match origin {
            "null" | "file://" => lan,
            "https://lampa.mx" | "https://lampa.app" => true,
            // Plain HTTP can be faked on the way, so only on listeners that face the TV.
            "http://lampa.mx" | "http://lampa.app" => lan,
            _ => false,
        }
}

/// A page that rebinds its own domain to this server still sends that domain as the Host.
/// Accepted: IP addresses, localhost and names passed with `--allow-host`, and mDNS `.local`
/// names only on listeners that face the home network: any device there can answer for a
/// `.local` name, and point it at the Mac's loopback server.
fn host_allowed(host: &str, allowed: &[String], lan: bool) -> bool {
    let Some(name) = host_name(host) else {
        return false;
    };
    let name = name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase();
    !name.is_empty()
        && (name.parse::<IpAddr>().is_ok()
            || name == "localhost"
            || name.ends_with(".localhost")
            || (lan && name.ends_with(".local"))
            || allowed.iter().any(|item| item.eq_ignore_ascii_case(&name)))
}

/// The name in a Host header: `[::1]:8090` → `::1`, `mac.local:8090` → `mac.local`. None
/// for a malformed one: a port that isn't a number, or longer than any real host name (the
/// playlist repeats the Host for every file).
fn host_name(host: &str) -> Option<&str> {
    if host.len() > 262 {
        return None;
    }
    let (name, port) = match host.strip_prefix('[') {
        Some(rest) => {
            let (ip, after) = rest.split_once(']')?;
            match after {
                "" => (ip, None),
                _ => (ip, Some(after.strip_prefix(':')?)),
            }
        }
        None => match host.split_once(':') {
            Some((name, port)) => (name, Some(port)),
            None => (host, None),
        },
    };
    let numeric = |port: &str| {
        !port.is_empty() && port.len() <= 5 && port.bytes().all(|b| b.is_ascii_digit())
    };
    port.is_none_or(numeric).then_some(name)
}

/// Browsers send fetch metadata; players and the native code of TV apps don't.
/// Anything but a same-origin request or one the user typed counts as cross-site.
fn cross_site(headers: &HeaderMap) -> bool {
    headers
        .get("sec-fetch-site")
        .is_some_and(|value| !matches!(value.as_bytes(), b"same-origin" | b"none"))
}

fn files_json(a: &Active) -> Vec<Value> {
    a.handle
        .with_metadata(|m| {
            m.file_infos
                .iter()
                .enumerate()
                .map(|(i, f)| {
                    json!({
                        "id":i+1, "path":f.relative_filename.to_string_lossy(), "length":f.len,
                        "stream_url":format!("/api/stream/{}",i+1)
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
}

/// The state shared by the control page's status and the TorrServer-compatible torrent JSON.
struct Progress {
    stats: TorrentStats,
    preload: Option<Arc<Preload>>,
    preload_error: Option<String>,
    /// TorrServer's `stat`: 2 while preloading, 3 working, 4 on an error.
    stat: u8,
    /// Bytes per second.
    speed: f64,
    torrent_size: u64,
}
fn progress(a: &Active) -> Progress {
    let stats = a.handle.stats();
    let preload = a.preload.lock().clone();
    let warming = preload
        .as_ref()
        .is_some_and(|p| p.running.load(Ordering::Relaxed));
    let preload_error = preload.as_ref().and_then(|p| p.error.lock().clone());
    let stat = if stats.error.is_some() || preload_error.is_some() {
        4
    } else if warming {
        2
    } else {
        3
    };
    let speed = stats
        .live
        .as_ref()
        .map_or(0.0, |live| live.download_speed.mbps * 1024.0 * 1024.0);
    let torrent_size = a
        .handle
        .with_metadata(|m| m.lengths().total_length())
        .unwrap_or(0);
    Progress {
        stats,
        preload,
        preload_error,
        stat,
        speed,
        torrent_size,
    }
}
fn active_readers(a: &Active) -> usize {
    a.max_readers - a.readers.available_permits()
}

/// A torrent in TorrServer's shape, for Lampa and the reply to adding one.
fn active_json(a: &Active) -> Value {
    let p = progress(a);
    let peers = p.stats.live.as_ref().map(|s| &s.snapshot.peer_stats);
    json!({"title":a.title, "name":a.handle.name(), "hash":a.handle.info_hash().as_string(), "poster":a.poster,
        "category":a.category, "data":a.data, "timestamp":a.timestamp,
        "stat":p.stat, "stat_string":match p.stat {4 => "Torrent error", 2 => "Torrent preload", _ => "Torrent working"},
        "preload_size":p.preload.as_ref().map_or(0, |p| p.target),
        "preloaded_bytes":p.preload.as_ref().map_or(0, |p| p.loaded.load(Ordering::Relaxed)),
        "preload_error":p.preload_error,
        "torrent_size":p.torrent_size, "loaded_size":cached_bytes(a), "download_speed":p.speed,
        "active_peers":peers.map_or(0, |p| p.live),
        // Also the peers set aside while nothing is asked of them: they come back with the next piece.
        "total_peers":peers.map_or(0, |p| p.live + p.queued + p.connecting + p.not_needed),
        "file_stats":files_json(a), "active_readers":active_readers(a)})
}
/// A torrent whose details are on the way, in TorrServer's shape. Without a file list,
/// Lampa keeps asking.
fn pending_json(p: &Pending) -> Value {
    json!({"title":p.title, "hash":p.hash, "poster":p.poster, "category":p.category,
        "data":p.data, "timestamp":p.timestamp, "stat":1, "stat_string":"Torrent getting info"})
}

/// What the control page needs every 1.5 s. The file list, up to 4,096 paths, comes once per
/// torrent from `/api/files`.
fn status_json(a: &Active) -> Value {
    let p = progress(a);
    let peers = p.stats.live.as_ref().map(|s| &s.snapshot.peer_stats);
    let (promotions, rotations, lookups) = a
        .handle
        .live()
        .map_or((0, 0, 0), |l| l.playback_recovery_counts());
    json!({"title":a.title, "hash":a.handle.info_hash().as_string(),
        "file_count":a.handle.with_metadata(|m| m.file_infos.len()).unwrap_or(0),
        "torrent_size":p.torrent_size, "download_speed":p.speed,
        "active_peers":peers.map_or(0, |p| p.live),
        "standby_peers":peers.map_or(0, |p| p.not_needed),
        "playback":a.playback.lock().snapshot(&a.handle),
        "recovery":{"promotions":promotions,"rotations":rotations,"lookups":lookups,
            "takeovers":peers.map_or(0, |p| p.steals)},
        "stat":p.stat, "error":p.stats.error, "preload_error":p.preload_error,
        "active_readers":active_readers(a)})
}
async fn files(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    let a = current(&state).await?;
    Ok(Json(
        json!({"hash":a.handle.info_hash().as_string(), "files":files_json(&a)}),
    ))
}
fn cached_bytes(a: &Active) -> u64 {
    // Engine progress tracks selected download files; RAM mode selects none.
    // HAVE accounting measures verified cache contents and subtracts evictions.
    a.handle
        .live()
        .and_then(|live| live.get_hns())
        .map_or(0, |hns| hns.have_bytes)
}
async fn status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let active = state.active.lock().await.as_ref().map(status_json);
    Json(
        json!({"server":"TorrStream Lite", "version":env!("CARGO_PKG_VERSION"), "mode":"RAM only",
        "memory_bytes":crate::memory::memory_bytes(), "resident_bytes":crate::memory::resident_bytes(),
        "peak_resident_bytes":crate::memory::peak_resident_bytes(),
        "cpu_seconds":crate::memory::cpu_seconds().map(|seconds| (seconds * 1000.0).round() / 1000.0),
        "cache":state.factory.snapshot(), "cache_setting_mib":state.factory.budget() >> 20, "peer_limit":state.config.peers, "uptime_seconds":state.started.elapsed().as_secs(),
        "torrent":active, "resolving":state.operation.try_lock().is_err(),
        "lookup":state.lookup.lock().as_ref().map(lookup_json), "add_error":state.add_error.lock().clone()}),
    )
}
/// How a magnet link's lookup is going, for the window.
fn lookup_json(l: &Lookup) -> Value {
    let c = l.counts.counts();
    json!({"peers_found":c.found, "peers_asked":c.asked, "peers_failed":c.failed,
        "trackers_answered":c.trackers_answered, "trackers_refused":c.trackers_refused,
        "tracker_error":l.counts.tracker_refusal(),
        "seconds":l.started.elapsed().as_secs()})
}
/// Why a magnet link's details didn't come in time, from what its lookup saw. `refusal` is
/// the reason trackers gave for refusing the torrent, if any did.
fn lookup_failed(c: MetadataLookupCounts, refusal: Option<&str>, seconds: u64) -> String {
    let nobody_answered = c.found == 0 || c.failed >= c.found;
    let what = if c.found == 0 {
        format!("Couldn't get the torrent's details: no peers were found in {seconds} seconds.")
    } else if nobody_answered && c.found == 1 {
        format!(
            "Couldn't get the torrent's details: the one peer found in {seconds} seconds didn't \
             answer."
        )
    } else if nobody_answered {
        format!(
            "Couldn't get the torrent's details: none of the {} peers found in {seconds} seconds \
             answered.",
            c.found
        )
    } else if c.failed == 0 && c.found == 1 {
        format!(
            "Couldn't get the torrent's details in {seconds} seconds: 1 peer found, but it \
             hadn't sent them yet."
        )
    } else if c.failed == 0 {
        format!(
            "Couldn't get the torrent's details in {seconds} seconds: {} peers found, but none \
             had sent them yet.",
            c.found
        )
    } else {
        format!(
            "Couldn't get the torrent's details in {seconds} seconds: {} peers found, {} didn't \
             answer, and the rest hadn't sent them yet.",
            c.found, c.failed
        )
    };
    // What a tracker says comes first: it knows whether the torrent still exists there. Open
    // trackers answer for any torrent, so their answers don't make a refusal less telling, but
    // with them it's one tracker's word.
    let whose = if c.trackers_answered == 0 {
        "Its tracker"
    } else {
        "One of its trackers"
    };
    let why = match refusal {
        Some(reason) if says_unregistered(reason) && c.trackers_answered == 0 => format!(
            " {whose} answered “{reason}”: the torrent was probably removed there or replaced \
             with a newer one. Look for it again, or pick another."
        ),
        Some(reason) if says_unregistered(reason) => format!(
            " {whose} answered “{reason}”: the torrent may have been removed there or replaced \
             with a newer one. Look for it again, or pick another."
        ),
        Some(reason) => format!(" {whose} answered “{reason}”."),
        None if !nobody_answered => String::new(),
        None if c.found == 0 && c.trackers_answered > 0 => {
            " Its trackers know no peers and the DHT returned none, so it probably has no \
             seeders right now."
                .into()
        }
        None if c.found == 0 => " Its trackers and the DHT returned none; it may have no \
                                 seeders, or a VPN or your network may be blocking them."
            .into(),
        None if c.found == 1 => {
            " It may be offline, or behind a router that doesn't accept connections.".into()
        }
        None => " They may be offline, or behind routers that don't accept connections.".into(),
    };
    what + &why
}
/// True when a tracker's reason for refusing says it doesn't have the torrent (any more), and
/// not, say, that it doesn't know the user.
fn says_unregistered(reason: &str) -> bool {
    let reason = reason.to_ascii_lowercase();
    [
        "not registered",
        "unregistered",
        "torrent not found",
        "hash not found",
        "unknown torrent",
        "torrent does not exist",
        "not authorized for use",
    ]
    .iter()
    .any(|phrase| reason.contains(phrase))
}
fn peer_report(a: &Active) -> Option<Value> {
    let live = a.handle.live()?;
    let mut report = live.peer_diagnostics();
    report["trackers"] = a.discovery.tracker_summary();
    report["active"] = json!(true);
    Some(report)
}

fn saved_peer_report(a: &Active) -> Option<Value> {
    let mut report = peer_report(a)?;
    report["active"] = json!(false);
    Some(report)
}

fn discovery_report(state: &AppState, active: Option<&Active>) -> Option<Value> {
    match active {
        Some(a) => peer_report(a),
        None => state
            .resume
            .lock()
            .as_ref()
            .and_then(|r| r.last_peers.clone()),
    }
}

async fn peer_details(State(state): State<Arc<AppState>>) -> Response {
    let active = state.active.lock().await.clone();
    let events = match &active {
        Some(a) => a.playback.lock().history.events(),
        None => state
            .resume
            .lock()
            .as_ref()
            .map(|r| r.history.events())
            .unwrap_or_default(),
    };
    let session = active
        .as_ref()
        .map(|a| format!("{}:{}", a.handle.info_hash().as_string(), a.handle.id()));
    // Connected peers only. No history or sampling task is retained on the
    // server; the open UI computes rates from counters and monotonic time.
    let mut peers = active
        .as_ref()
        .and_then(|a| a.handle.live())
        .map(|live| {
            live.per_peer_stats_snapshot(Default::default())
                .peers
                .into_iter()
                .take(state.config.peers as usize)
                .map(|(address, peer)| {
                    json!({
                        "address":address, "client":peer.client_name,
                        "protocol":peer.conn_kind,
                        "received_bytes":peer.counters.fetched_bytes,
                        "connections":peer.counters.connections
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    peers.sort_by(|a, b| a["address"].as_str().cmp(&b["address"].as_str()));
    (
        [(header::CACHE_CONTROL, "no-store")],
        Json(json!({
            "session":session, "sampled_at_ms":state.started.elapsed().as_millis(),
            "discovery":discovery_report(&state, active.as_ref()),
            "peer_limit":state.config.peers, "peers":peers, "events":events
        })),
    )
        .into_response()
}
#[derive(Deserialize)]
struct CacheUpdate {
    mib: u16,
}
/// Settings → Cache: the size of the next torrent's cache. Like TV access, only the
/// computer running the server may change it; a loaded torrent keeps its own cache.
async fn update_cache(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Json(update): Json<CacheUpdate>,
) -> ApiResult<Json<Value>> {
    if !peer.ip().is_loopback() {
        return Err(ApiError(
            StatusCode::FORBIDDEN,
            "Change the cache on the computer that runs TorrStream Lite.".into(),
        ));
    }
    if !(4..=256).contains(&update.mib) {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Choose a cache from 4 to 256 MiB.".into(),
        ));
    }
    state.factory.set_budget(update.mib as usize * 1024 * 1024);
    Ok(Json(json!({"mib": update.mib})))
}
#[derive(Default, Deserialize)]
struct AddRequest {
    #[serde(default)]
    link: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    poster: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    data: String,
}
/// Lampa plays a torrent by its info hash. A hash that matches the torrent released by the
/// idle timer or Lampa's "drop" brings back the link it was added with; another hash becomes
/// a magnet link that DHT can resolve.
fn resume_link(remembered: &Option<Resume>, link: &str) -> String {
    if link.len() == 40 && link.bytes().all(|b| b.is_ascii_hexdigit()) {
        let hash = link.to_ascii_lowercase();
        return match remembered {
            Some(Resume {
                hash: released,
                link: Some(original),
                ..
            }) if *released == hash => original.clone(),
            _ => format!("magnet:?xt=urn:btih:{hash}"),
        };
    }
    link.to_owned()
}
async fn input_from_link(state: &AppState, link: &str) -> Result<AddTorrent<'static>> {
    ensure!(link.len() <= 16 * 1024, "Link is too long");
    if link.starts_with("magnet:?") {
        return Ok(AddTorrent::from_url(link.to_owned()));
    }
    let url = url::Url::parse(link).context("Use a magnet link or an HTTP(S) .torrent URL")?;
    ensure!(
        matches!(url.scheme(), "http" | "https"),
        "Only magnet and HTTP(S) links are supported"
    );
    let response = state.client.get(url).send().await?.error_for_status()?;
    ensure!(
        response.content_length().unwrap_or(0) <= MAX_METADATA as u64,
        "Torrent metadata exceeds 2 MiB"
    );
    let mut parts = response.bytes_stream();
    let mut data = Vec::new();
    while let Some(part) = parts.next().await {
        let part = part?;
        ensure!(
            data.len() + part.len() <= MAX_METADATA,
            "Torrent metadata exceeds 2 MiB"
        );
        data.extend_from_slice(&part);
    }
    Ok(AddTorrent::TorrentFileBytes(data.into()))
}
async fn add(state: &Arc<AppState>, req: AddRequest, bytes: Option<Bytes>) -> ApiResult<Active> {
    // Two ranges can race to restart the same idle torrent. Let the first
    // install its handle, then reuse it. Unrelated adds still fail fast.
    let restoring = state
        .resume
        .lock()
        .as_ref()
        .is_some_and(|r| r.metadata.is_some() && r.hash.eq_ignore_ascii_case(&req.link));
    let _op = if restoring {
        tokio::time::timeout(Duration::from_secs(2), state.operation.lock())
            .await
            .map_err(|_| busy())?
    } else {
        state.operation.try_lock().map_err(|_| busy())?
    };
    if let Some(a) = state.active.lock().await.as_ref() {
        let hash = a.handle.info_hash().as_string();
        if link_matches(&req.link, &hash) {
            return Ok(a.clone());
        }
        return Err(conflict(
            "Stop the current torrent before adding another; the RAM budget is shared",
        ));
    }
    if state.factory.is_occupied() {
        return Err(conflict(
            "Previous torrent is still releasing memory; retry shortly",
        ));
    }
    // For a range after an idle release the TV has only seconds. Repeating a
    // magnet lookup can take 85 s, and a .torrent URL may have expired.
    let restored = state
        .resume
        .lock()
        .as_ref()
        .filter(|r| r.hash.eq_ignore_ascii_case(&req.link))
        .and_then(|r| Some((r.metadata.clone()?, r.link.clone())));
    let (input, link) = if let Some(b) = bytes {
        (AddTorrent::TorrentFileBytes(b), None)
    } else if let Some((metadata, link)) = restored {
        tracing::debug!("Resuming playback from idle torrent metadata");
        (AddTorrent::TorrentFileBytes(metadata), link)
    } else {
        let link = resume_link(&state.resume.lock(), &req.link);
        (input_from_link(state, &link).await?, Some(link))
    };
    let active = start_torrent(state, input, link, req).await?;
    Ok(load(state, active).await)
}
/// Lampa gives "add" 30 s, then asks "get" every 2 s until the file list is there, because
/// TorrServer answers at once and resolves a magnet link in the background. Do the same.
/// Lampa adds the next torrent before it drops the last. Allow that switch
/// unless it would cut off a stream still open on another device.
async fn add_from_lampa(
    state: &Arc<AppState>,
    req: AddRequest,
    client: IpAddr,
) -> ApiResult<Value> {
    let link = resume_link(&state.resume.lock(), &req.link);
    if let Some(value) = loaded(state, &link).await {
        return Ok(value);
    }
    // Read the link before letting go of the torrent that's loaded.
    let input = input_from_link(state, &link).await?;
    let op = lock_cancelling(state, true, None).await?;
    // The URL fetch may have overlapped a request for the same torrent.
    if let Some(value) = loaded(state, &link).await {
        return Ok(value);
    }
    release(state, true, Some(client)).await?;
    if state.factory.is_occupied() {
        return Err(conflict(
            "Previous torrent is still releasing memory; retry shortly",
        ));
    }
    let Some(hash) = magnet_hash(&link) else {
        // A .torrent file comes with its details.
        let active = start_torrent(state, input, Some(link), req).await?;
        return Ok(active_json(&load(state, active).await));
    };
    let cancel = CancellationToken::new();
    let pending = Pending {
        hash: hash.clone(),
        link: link.clone(),
        title: req.title.clone(),
        poster: req.poster.clone(),
        category: req.category.clone(),
        data: req.data.clone(),
        timestamp: now(),
        cancel: cancel.clone(),
    };
    let value = pending_json(&pending);
    *state.pending.lock() = Some(pending);
    let state = state.clone();
    let title = req.title.clone();
    tokio::spawn(async move {
        let _op = op;
        tokio::select! {
            result = start_torrent(&state, input, Some(link), req) => match result {
                Ok(active) => {
                    load(&state, active).await;
                }
                Err(ApiError(_, error)) => {
                    tracing::warn!(%error, "A torrent Lampa added didn't start");
                    // Lampa shows only its own timeout, so the window says why.
                    *state.add_error.lock() = Some(if title.is_empty() {
                        format!("The torrent Lampa added didn't load. {error}")
                    } else {
                        format!("“{title}” didn't load. {error}")
                    });
                }
            },
            // Stop, or Lampa's "drop": they wait for this task to let go of the lock.
            _ = cancel.cancelled() => remove_all(&state).await,
        }
        let mut pending = state.pending.lock();
        if pending.as_ref().is_some_and(|p| p.hash == hash) {
            *pending = None;
        }
    });
    Ok(value)
}
/// What Lampa gets when it adds the torrent that's loaded or resolving already.
async fn loaded(state: &AppState, link: &str) -> Option<Value> {
    let pending = state
        .pending
        .lock()
        .as_ref()
        .filter(|p| link_matches(link, &p.hash))
        .map(pending_json);
    if pending.is_some() {
        return pending;
    }
    let active = state.active.lock().await;
    let a = active.as_ref()?;
    (a.link.as_deref() == Some(link) || link_matches(link, &a.handle.info_hash().as_string()))
        .then(|| active_json(a))
}
/// Adds the torrent to the engine and waits until it can stream. The caller holds the
/// add/stop lock, and no torrent is loaded.
async fn start_torrent(
    state: &AppState,
    input: AddTorrent<'static>,
    link: Option<String>,
    req: AddRequest,
) -> ApiResult<Active> {
    *state.add_error.lock() = None;
    // A magnet link's details come from peers; the window shows how finding them goes.
    let lookup = matches!(&input, AddTorrent::Url(url) if url.starts_with("magnet:"))
        .then(|| Arc::new(MetadataLookup::default()));
    *state.lookup.lock() = lookup.clone().map(|counts| Lookup {
        counts,
        started: Instant::now(),
    });
    let clear = ClearLookup(&state.lookup);
    let discovery = lookup.clone().unwrap_or_default();
    let seconds = state.config.lookup_seconds;
    let result = tokio::time::timeout(
        Duration::from_secs(seconds),
        state.session.add_torrent(
            input,
            Some(AddTorrentOptions {
                only_files: Some(Vec::new()),
                overwrite: true,
                metadata_lookup: Some(discovery.clone()),
                ..Default::default()
            }),
        ),
    )
    .await;
    drop(clear);
    let handle = match result {
        Ok(Ok(response)) => response.into_handle().context("Torrent was not added")?,
        other => {
            remove_all(state).await;
            return Err(match other {
                Ok(Err(e)) => anyhow::anyhow!(e).into(),
                _ => ApiError(
                    StatusCode::GATEWAY_TIMEOUT,
                    match &lookup {
                        Some(l) => {
                            lookup_failed(l.counts(), l.tracker_refusal().as_deref(), seconds)
                        }
                        None => format!("The torrent didn't start in {seconds} seconds."),
                    },
                ),
            });
        }
    };
    if let Err(e) = handle.wait_until_initialized().await {
        let _ = state.session.delete(handle.id().into(), false).await;
        return Err(e.into());
    }
    let max_readers = state.factory.snapshot().slots.saturating_sub(1).clamp(1, 4);
    Ok(Active {
        discovery,
        playback: Default::default(),
        title: if req.title.is_empty() {
            handle.name().unwrap_or_else(|| "Torrent".into())
        } else {
            req.title
        },
        handle,
        cancel: CancellationToken::new(),
        readers: Arc::new(Semaphore::new(max_readers)),
        max_readers,
        idle_since: Arc::new(parking_lot::Mutex::new(Instant::now())),
        poster: req.poster,
        category: req.category,
        data: req.data,
        timestamp: now(),
        viewed: Default::default(),
        preload: Default::default(),
        link,
    })
}
/// Makes it the loaded torrent, and forgets the one kept for Lampa to play again.
async fn load(state: &AppState, active: Active) -> Active {
    let mut slot = state.active.lock().await;
    if let Some(r) = state.resume.lock().take()
        && r.hash == active.handle.info_hash().as_string()
    {
        let mut p = active.playback.lock();
        p.history = r.history;
        p.history.push(if r.metadata.is_some() {
            "Torrent reopened after idle release"
        } else {
            "Torrent reopened"
        });
    }
    *slot = Some(active.clone());
    active
}
/// Deletes what the engine holds after an add failed or was cancelled. The caller holds
/// the add/stop lock and no torrent is loaded, so nothing else is in the engine.
async fn remove_all(state: &AppState) {
    let ids = state
        .session
        .with_torrents(|it| it.map(|(id, _)| id).collect::<Vec<_>>());
    for id in ids {
        let _ = state.session.delete(id.into(), false).await;
    }
}
async fn add_json(
    State(state): State<Arc<AppState>>,
    Json(req): Json<AddRequest>,
) -> ApiResult<Json<Value>> {
    Ok(Json(active_json(&add(&state, req, None).await?)))
}
async fn add_file(State(state): State<Arc<AppState>>, bytes: Bytes) -> ApiResult<Json<Value>> {
    let a = add(&state, AddRequest::default(), Some(bytes)).await?;
    Ok(Json(active_json(&a)))
}
/// Releases the loaded torrent, or cancels the one Lampa added that's still resolving.
/// Lampa's "drop" keeps the link. Stop and "rem" forget it, even after an idle release.
async fn stop(state: &AppState, resume: bool, lampa: Option<(&str, IpAddr)>) -> ApiResult<()> {
    let _op = lock_cancelling(state, resume, lampa.map(|(hash, _)| hash)).await?;
    release(state, resume, lampa.map(|(_, client)| client)).await
}
/// Takes the add/stop lock. A torrent Lampa added that's still resolving is cancelled, and
/// its task lets go of the lock as soon as it sees that.
async fn lock_cancelling(
    state: &AppState,
    resume: bool,
    hash: Option<&str>,
) -> ApiResult<OwnedMutexGuard<()>> {
    let missing = || ApiError(StatusCode::NOT_FOUND, "Torrent not found".into());
    let pending = {
        let mut pending = state.pending.lock();
        if let (Some(p), Some(hash)) = (pending.as_ref(), hash)
            && p.hash != hash
        {
            return Err(missing());
        }
        pending.take()
    };
    let op = match &pending {
        Some(p) => {
            p.cancel.cancel();
            tokio::time::timeout(
                Duration::from_secs(10),
                state.operation.clone().lock_owned(),
            )
            .await
            .map_err(|_| busy())?
        }
        None => state
            .operation
            .clone()
            .try_lock_owned()
            .map_err(|_| busy())?,
    };
    if let Some(p) = pending {
        *state.resume.lock() = resume.then(|| Resume::link_only(p.hash, p.link));
    } else if let Some(hash) = hash {
        // Check under the operation lock. A late drop for another torrent
        // must never stop the one that replaced it.
        if let Some(active) = state.active.lock().await.as_ref() {
            ensure_hash(active, hash)?;
        } else if !state.resume.lock().as_ref().is_some_and(|r| r.hash == hash) {
            return Err(missing());
        }
    }
    Ok(op)
}
/// Releases the loaded torrent. The caller holds the add/stop lock.
async fn release(state: &AppState, resume: bool, client: Option<IpAddr>) -> ApiResult<()> {
    let mut slot = state.active.lock().await;
    if let Some(active) = slot.as_ref()
        && let Some(client) = client
    {
        // Check and cancel under the same lock used to register readers.
        // The control page's explicit Stop remains available from anywhere.
        let mut playback = active.playback.lock();
        if playback.has_other_player(client) {
            playback
                .history
                .push("Kept playing when another device tried to change the torrent");
            return Err(conflict(
                "Another device is playing or paused. Close its player or press Stop on the server page first.",
            ));
        }
        active.cancel.cancel();
    }
    if !resume {
        *state.resume.lock() = None;
    } else if let Some(r) = state.resume.lock().as_mut() {
        r.metadata = None;
        r.history.push("Torrent dropped");
    }
    if let Some(active) = slot.take() {
        let hash = active.handle.info_hash().as_string();
        *state.resume.lock() = active.link.clone().filter(|_| resume).map(|link| {
            let mut saved = Resume::link_only(hash, link);
            saved.last_peers = saved_peer_report(&active);
            saved.history = active.playback.lock().history.clone();
            saved.history.push("Torrent dropped");
            saved
        });
        unload(state, active).await?;
    }
    Ok(())
}

async fn unload(state: &AppState, active: Active) -> ApiResult<()> {
    active.cancel.cancel();
    state
        .session
        .delete(active.handle.id().into(), false)
        .await?;
    drop(active);
    for _ in 0..30 {
        if !state.factory.is_occupied() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}
async fn remove_active(State(state): State<Arc<AppState>>) -> ApiResult<Json<Value>> {
    stop(&state, false, None).await?;
    Ok(Json(json!({"ok":true})))
}
pub async fn idle_watchdog(weak: Weak<AppState>) {
    loop {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let Some(state) = weak.upgrade() else {
            return;
        };
        if let Some(a) = state.active.lock().await.as_ref()
            && let Some(live) = a.handle.live()
        {
            let warming = a.preload.lock().as_ref().is_some_and(|p| {
                p.running.load(Ordering::Relaxed) && p.started.elapsed() >= Duration::from_secs(5)
            });
            let mut playback = a.playback.lock();
            playback.observe(
                live.stats_snapshot().peer_stats.live > 0,
                live.playback_recovery_counts(),
            );
            live.set_low_buffer(
                warming || playback.needs_peers(&a.handle, live.get_downloaded_bytes()),
            );
        }
        if state.config.idle_seconds == 0 {
            continue;
        }
        // Under the add/stop lock, so the torrent found idle is the one released, not one
        // Lampa added in between.
        let Ok(_op) = state.operation.try_lock() else {
            continue;
        };
        let mut slot = state.active.lock().await;
        if let Some(active) = slot.take_if(|a| {
            a.readers.available_permits() == a.max_readers
                && a.idle_since.lock().elapsed().as_secs() >= state.config.idle_seconds
        }) {
            let metadata = active
                .handle
                .with_metadata(|m| m.torrent_bytes.clone())
                .ok()
                .filter(|bytes| bytes.len() <= MAX_METADATA);
            tracing::debug!(
                metadata_bytes = metadata.as_ref().map_or(0, Bytes::len),
                "Releasing an idle torrent's video cache"
            );
            *state.resume.lock() = Some(Resume {
                hash: active.handle.info_hash().as_string(),
                link: active.link.clone(),
                metadata,
                last_peers: saved_peer_report(&active),
                history: {
                    let mut history = active.playback.lock().history.clone();
                    history.push("Idle video cache released");
                    history
                },
            });
            let _ = unload(&state, active).await;
        }
    }
}
async fn current(state: &AppState) -> ApiResult<Active> {
    state.active.lock().await.clone().ok_or(ApiError(
        StatusCode::NOT_FOUND,
        "Add a torrent first".into(),
    ))
}
async fn native_stream(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(file): Path<usize>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    stream_file(current(&state).await?, file, method, headers, peer.ip()).await
}
fn mime(path: &str) -> &'static str {
    match path
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "ts" | "m2ts" => "video/mp2t",
        "avi" => "video/x-msvideo",
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        _ => "application/octet-stream",
    }
}
async fn stream_file(
    active: Active,
    one_based: usize,
    method: Method,
    headers: HeaderMap,
    client: IpAddr,
) -> ApiResult<Response> {
    let file = one_based
        .checked_sub(1)
        .ok_or_else(|| ApiError(StatusCode::BAD_REQUEST, "File indices start at 1".into()))?;
    let (size, name) = active
        .handle
        .with_metadata(|m| {
            m.file_infos
                .get(file)
                .map(|f| (f.len, f.relative_filename.to_string_lossy().into_owned()))
        })?
        .ok_or_else(|| ApiError(StatusCode::NOT_FOUND, "File not found".into()))?;
    // What a player asked for and how it ended, for finding out why one of them can't play
    // or seek: RUST_LOG=torrstream_lite=debug shows it. No file names, only numbers.
    static REQUESTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = REQUESTS.fetch_add(1, Ordering::Relaxed);
    let started = std::time::Instant::now();
    let asked = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("-")
            .to_owned()
    };
    tracing::trace!(id, headers = ?headers.iter().filter(|(name, _)| *name != header::AUTHORIZATION).collect::<Vec<_>>(), "Every header of a stream request");
    let range = match crate::range::parse(&headers, size) {
        Ok(r) => r,
        Err(()) => {
            tracing::debug!(id, method = %method, file = one_based, range = asked("range"), size, "A player asks for a range the file doesn't have");
            return Ok(Response::builder()
                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                .header(header::CONTENT_RANGE, format!("bytes */{size}"))
                .body(Body::empty())
                .unwrap());
        }
    };
    tracing::debug!(
        id,
        method = %method,
        file = one_based,
        range = asked("range"),
        start = range.start,
        len = range.len,
        size,
        reading_now = active_readers(&active),
        asks_dlna = headers.contains_key("getcontentfeatures.dlna.org"),
        time_seek = asked("timeseekrange.dlna.org"),
        agent = asked("user-agent"),
        "A player asks for a stream"
    );
    let mut builder = Response::builder()
        .status(if range.partial {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::ACCEPT_RANGES, "bytes")
        .header(header::CONTENT_LENGTH, range.len)
        .header(header::CONTENT_TYPE, mime(&name))
        .header(header::CACHE_CONTROL, "no-store");
    if range.partial {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!(
                "bytes {}-{}/{size}",
                range.start,
                range.start + range.len - 1
            ),
        );
    }
    if method == Method::HEAD || range.len == 0 {
        return Ok(builder.body(Body::empty()).unwrap());
    }
    // Playback replaces a preload: its progress and any error no longer apply.
    if let Some(preload) = active.preload.lock().take() {
        preload.cancel.cancel();
    }
    // A cancelled preload gives its reader slot back a moment later.
    let permit = tokio::time::timeout(
        Duration::from_secs(2),
        active.readers.clone().acquire_owned(),
    )
    .await
    .ok()
    .and_then(Result::ok)
    .ok_or_else(|| {
        tracing::debug!(id, "No reader slot came free in two seconds: 429");
        ApiError(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many players are reading at once for this cache size. Close one, or choose a bigger cache.".into(),
        )
    })?;
    let permit = Reader {
        idle_since: active.idle_since.clone(),
        _permit: permit,
    };
    let mut reader = active.handle.clone().stream_from(file, range.start).await?;
    let playback = active.playback.clone();
    {
        let mut playback = playback.lock();
        if active.cancel.is_cancelled() {
            return Err(conflict("The torrent was stopped"));
        }
        playback.open(id, client, file, range.start, range.len);
    }
    // One queued chunk bounds HTTP buffering. The producer observes cancellation
    // even when a slow player stops polling the response body.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(1);
    tokio::spawn(async move {
        let _permit = permit;
        let mut handed_over = 0u64;
        let mut first_bytes = None;
        let result: std::io::Result<&'static str> = async {
            let mut remaining = range.len;
            while remaining > 0 {
                // Wait for the previous chunk to leave the queue *before*
                // starting a torrent read and its timeout. A paused TV can
                // keep that chunk here for hours.
                let waiting = Instant::now();
                let slot = tokio::select! {
                    _ = active.cancel.cancelled() => return Ok("Torrent stopped"),
                    result = tx.reserve() => match result {
                        Ok(slot) => slot,
                        Err(_) => return Ok("Player closed the connection"),
                    },
                };
                if handed_over != 0 {
                    playback.lock().advance(id, 0);
                    if waiting.elapsed() >= PLAYER_PAUSE
                        && active.handle.ready_bytes(file, reader.position(), remaining) != Some(remaining)
                        && let Some(live) = active.handle.live()
                    {
                        live.resume_playback();
                    }
                }
                let mut buffer = vec![0u8; IO_CHUNK.min(remaining as usize)];
                let read = tokio::select! {
                    _ = active.cancel.cancelled() => return Ok("Torrent stopped"),
                    _ = tx.closed() => return Ok("Player closed the connection"),
                    // The player decides how long to wait for a slow torrent. Ending the
                    // response sends TV apps back to their menu, so give up only when the
                    // torrent sent nothing for as long as an idle one is kept.
                    r = tokio::time::timeout(Duration::from_secs(300),reader.read(&mut buffer)) => r.map_err(|_|std::io::Error::new(std::io::ErrorKind::TimedOut,"No torrent data for 5 minutes"))??,
                };
                if read==0 { return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof,"Torrent stream ended early")); }
                buffer.truncate(read); remaining-=read as u64;
                playback.lock().advance(id, read);
                slot.send(Ok(Bytes::from(buffer)));
                first_bytes.get_or_insert_with(|| started.elapsed().as_millis() as u64);
                handed_over += read as u64;
            }
            Ok("Range completed")
        }.await;
        playback.lock().close(
            id,
            match &result {
                Ok(reason) => reason,
                Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                    "No video data for five minutes"
                }
                Err(_) => "Server could not read the video",
            },
        );
        drop(reader);
        tracing::debug!(
            id,
            handed_over,
            of = range.len,
            first_bytes_ms = ?first_bytes,
            ms = started.elapsed().as_millis() as u64,
            outcome = %match &result { Ok(why) => (*why).to_owned(), Err(error) => error.to_string() },
            "A stream ended"
        );
        if let Err(e) = result {
            let _ = tx.try_send(Err(e));
        }
    });
    let stream = async_stream::stream! { while let Some(chunk) = rx.recv().await { yield chunk; } };
    let body = Body::from_stream(stream);
    Ok(builder.body(body).unwrap())
}
#[derive(Deserialize)]
struct CompatRequest {
    action: String,
    #[serde(default)]
    hash: String,
    #[serde(flatten)]
    add: AddRequest,
}
async fn compat_torrents(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    CompatJson(req): CompatJson<CompatRequest>,
) -> ApiResult<Json<Value>> {
    match req.action.as_str() {
        "add" => Ok(Json(add_from_lampa(&state, req.add, peer.ip()).await?)),
        "list" => {
            let active = state.active.lock().await.as_ref().map(active_json);
            let pending = state.pending.lock().as_ref().map(pending_json);
            Ok(Json(json!(
                active.or(pending).into_iter().collect::<Vec<_>>()
            )))
        }
        "get" => {
            if let Some(a) = state.active.lock().await.as_ref()
                && a.handle.info_hash().as_string() == req.hash
            {
                return Ok(Json(active_json(a)));
            }
            let pending = state
                .pending
                .lock()
                .as_ref()
                .filter(|p| p.hash == req.hash)
                .map(pending_json);
            pending
                .map(Json)
                .ok_or(ApiError(StatusCode::NOT_FOUND, "Torrent not found".into()))
        }
        "rem" | "drop" => {
            stop(&state, req.action == "drop", Some((&req.hash, peer.ip()))).await?;
            Ok(Json(json!({})))
        }
        "set" => {
            let mut g = state.active.lock().await;
            let a = g
                .as_mut()
                .ok_or(ApiError(StatusCode::NOT_FOUND, "Torrent not found".into()))?;
            ensure_hash(a, &req.hash)?;
            a.title = req.add.title;
            a.poster = req.add.poster;
            a.category = req.add.category;
            a.data = req.add.data;
            Ok(Json(active_json(a)))
        }
        _ => Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Supported actions: add, list, get, set, rem, drop".into(),
        )),
    }
}
fn ensure_hash(a: &Active, hash: &str) -> ApiResult<()> {
    if hash != a.handle.info_hash().as_string() {
        return Err(ApiError(StatusCode::NOT_FOUND, "Torrent not found".into()));
    }
    Ok(())
}
async fn settings(
    State(state): State<Arc<AppState>>,
    CompatJson(req): CompatJson<Value>,
) -> ApiResult<Json<Value>> {
    if req.get("action").and_then(Value::as_str) != Some("get") {
        return Err(ApiError(
            StatusCode::UNPROCESSABLE_ENTITY,
            "TorrStream Lite's settings can only be changed in the app. The cache size is in its Settings; peer limits are startup options.".into(),
        ));
    }
    Ok(Json(
        json!({"CacheSize":state.factory.budget(),"ConnectionsLimit":state.config.peers,"UseDisk":false,"DisableUpload":true}),
    ))
}
async fn compat_cache(
    State(state): State<Arc<AppState>>,
    CompatJson(req): CompatJson<CompatRequest>,
) -> ApiResult<Json<Value>> {
    if req.action != "get" {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Supported action: get".into(),
        ));
    }
    let active = current(&state).await?;
    ensure_hash(&active, &req.hash)?;
    let cache = state.factory.snapshot();
    let (piece_length, piece_count) = active.handle.with_metadata(|m| {
        (
            m.lengths().default_piece_length(),
            m.lengths().total_pieces(),
        )
    })?;
    Ok(Json(json!({
        "Hash":req.hash, "Capacity":cache.budget_bytes,
        "Filled":cached_bytes(&active),
        "PiecesLength":piece_length, "PiecesCount":piece_count,
        "Torrent":active_json(&active), "Pieces":{}, "Readers":[]
    })))
}

#[derive(Deserialize)]
struct ViewedRequest {
    action: String,
    hash: String,
    #[serde(default)]
    file_index: i64,
    #[serde(default)]
    timecode: f64,
}
async fn compat_viewed(
    State(state): State<Arc<AppState>>,
    CompatJson(req): CompatJson<ViewedRequest>,
) -> ApiResult<Json<Value>> {
    let active = state.active.lock().await.clone();
    let Some(active) = active.filter(|a| a.handle.info_hash().as_string() == req.hash) else {
        return if req.action == "list" {
            Ok(Json(json!([])))
        } else {
            Err(ApiError(StatusCode::NOT_FOUND, "Torrent not found".into()))
        };
    };
    if req.action == "list" {
        let mut items = active.viewed.lock().iter().map(|(&index, &timecode)| {
            json!({"hash":req.hash, "file_index":index, "timecode":timecode})
        }).collect::<Vec<_>>();
        items.sort_by_key(|item| item["file_index"].as_u64());
        return Ok(Json(json!(items)));
    }
    if req.action == "rem" && req.file_index == -1 {
        active.viewed.lock().clear();
        return Ok(Json(json!({})));
    }
    let count = active.handle.with_metadata(|m| m.file_infos.len())?;
    if req.file_index < 1 || req.file_index as usize > count {
        return Err(ApiError(
            StatusCode::BAD_REQUEST,
            "Invalid file index".into(),
        ));
    }
    let index = req.file_index as usize;
    match req.action.as_str() {
        "set" if req.timecode.is_finite() && req.timecode >= 0.0 => {
            // At most one entry per file in the current torrent (4096 maximum).
            active.viewed.lock().insert(index, req.timecode);
        }
        "rem" => {
            active.viewed.lock().remove(&index);
        }
        _ => {
            return Err(ApiError(
                StatusCode::BAD_REQUEST,
                "Invalid viewed action or timecode".into(),
            ));
        }
    }
    Ok(Json(json!({})))
}

fn start_preload(active: &Active, index: usize, cache_bytes: usize) -> ApiResult<()> {
    let file = index.checked_sub(1).context("File indices start at 1")?;
    let size = active
        .handle
        .with_metadata(|m| m.file_infos.get(file).map(|f| f.len))?
        .context("File not found")?;
    let mut slot = active.preload.lock();
    if slot
        .as_ref()
        .is_some_and(|p| p.file == file && !p.cancel.is_cancelled() && p.error.lock().is_none())
    {
        return Ok(());
    }
    let permit = active
        .readers
        .clone()
        .try_acquire_owned()
        .map_err(|_| conflict("Playback requests are already using the cache"))?;
    if let Some(previous) = slot.as_ref() {
        previous.cancel.cancel();
    }
    // Warm a small head window within the existing cache, not a second buffer.
    let preload = Arc::new(Preload {
        started: Instant::now(),
        file,
        target: size.min(8 * 1024 * 1024).min((cache_bytes / 4) as u64),
        loaded: AtomicU64::new(0),
        running: AtomicBool::new(true),
        cancel: active.cancel.child_token(),
        error: Default::default(),
    });
    *slot = Some(preload.clone());
    let active = active.clone();
    let permit = Reader {
        idle_since: active.idle_since.clone(),
        _permit: permit,
    };
    tokio::spawn(async move {
        let _permit = permit;
        let result: Result<()> = tokio::select! {
            _ = preload.cancel.cancelled() => Ok(()),
            // As long as a stream waits for a slow torrent.
            result = tokio::time::timeout(Duration::from_secs(300), async {
                let mut reader = active.handle.clone().stream(file).await?;
                let mut buffer = vec![0; IO_CHUNK];
                let mut loaded = 0;
                while loaded < preload.target {
                    let length = IO_CHUNK.min((preload.target - loaded) as usize);
                    let n = reader.read(&mut buffer[..length]).await?;
                    ensure!(n > 0, "Torrent stream ended during preload");
                    loaded += n as u64;
                    preload.loaded.store(loaded, Ordering::Relaxed);
                }
                Ok(())
            }) => result.unwrap_or_else(|_| Err(anyhow::anyhow!("The torrent sent nothing to preload for 5 minutes"))),
        };
        if let Err(error) = result {
            *preload.error.lock() = Some(format!("{error:#}"));
        }
        preload.running.store(false, Ordering::Relaxed);
    });
    Ok(())
}

async fn compat_stream(
    State(state): State<Arc<AppState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(q): Query<HashMap<String, String>>,
    method: Method,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let link = q.get("link").context("Missing link")?;
    let existing = {
        let slot = state.active.lock().await;
        slot.as_ref()
            .filter(|a| link_matches(link, &a.handle.info_hash().as_string()))
            .map(|a| {
                // Close the gap between selecting the torrent and claiming a
                // reader. Status polls must still let the idle timer run.
                if method == Method::GET && !q.contains_key("stat") && !q.contains_key("m3u") {
                    *a.idle_since.lock() = Instant::now();
                }
                a.clone()
            })
    };
    let active = if let Some(active) = existing {
        active
    } else {
        // An <img> or <video> tag on another site sends no Origin header. Loading a
        // stream URL that way must not make this computer join a new swarm.
        if cross_site(&headers) {
            return Err(ApiError(
                StatusCode::FORBIDDEN,
                "Add the torrent first with POST /torrents; a stream URL loaded from another site can't add one".into(),
            ));
        }
        add(
            &state,
            AddRequest {
                link: link.clone(),
                ..Default::default()
            },
            None,
        )
        .await?
    };
    if q.contains_key("stat") {
        return Ok(Json(active_json(&active)).into_response());
    }
    if q.contains_key("m3u") {
        let host = headers
            .get(header::HOST)
            .and_then(|h| h.to_str().ok())
            .unwrap_or("127.0.0.1:8090");
        let mut playlist = String::from("#EXTM3U\n");
        active.handle.with_metadata(|m| {
            for (i, f) in m.file_infos.iter().enumerate() {
                let name = f
                    .relative_filename
                    .to_string_lossy()
                    .replace(['\r', '\n'], " ");
                playlist.push_str(&format!(
                    "#EXTINF:-1,{name}\nhttp://{host}/stream?link={}&index={}&play\n",
                    active.handle.info_hash().as_string(),
                    i + 1
                ));
            }
        })?;
        return Ok(([(header::CONTENT_TYPE, "audio/x-mpegurl")], playlist).into_response());
    }
    let index = q
        .get("index")
        .map(|s| s.parse::<usize>())
        .transpose()
        .map_err(|_| {
            ApiError(
                StatusCode::BAD_REQUEST,
                "The file index must be a number, starting at 1".into(),
            )
        })?
        .unwrap_or(1);
    if q.contains_key("preload") {
        start_preload(&active, index, state.factory.snapshot().budget_bytes)?;
        return Ok(Json(active_json(&active)).into_response());
    }
    stream_file(active, index, method, headers, peer.ip()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: [String; 0] = [];

    #[test]
    fn a_failed_lookup_says_whether_peers_were_found_and_answered() {
        let counts = |found, asked, failed, trackers_answered| MetadataLookupCounts {
            found,
            asked,
            failed,
            trackers_answered,
            trackers_refused: 0,
        };
        let failed =
            |found, asked, failed| lookup_failed(counts(found, asked, failed, 0), None, 85);
        assert!(failed(0, 0, 0).contains("no peers were found in 85 seconds"));
        assert!(failed(0, 0, 0).contains("a VPN or your network may be blocking them"));
        assert!(failed(1, 1, 1).contains("the one peer found in 85 seconds didn't answer"));
        assert!(failed(12, 12, 12).contains("none of the 12 peers found in 85 seconds answered"));
        assert!(failed(12, 12, 12).contains("behind routers that don't accept connections"));
        assert!(
            !failed(12, 12, 12).contains("VPN"),
            "silent peers aren't the VPN's doing"
        );
        assert!(failed(40, 34, 30).contains("40 peers found, 30 didn't answer"));
        assert!(failed(1, 1, 0).contains("1 peer found, but it hadn't sent them yet"));
        assert!(failed(3, 3, 0).ends_with("3 peers found, but none had sent them yet."));
        // Trackers that answer with no peers aren't blocked.
        let empty = lookup_failed(counts(0, 0, 0, 2), None, 85);
        assert!(
            empty.contains("probably has no seeders right now"),
            "{empty}"
        );
    }

    #[test]
    fn a_failed_lookup_says_what_the_tracker_answered() {
        let counts = MetadataLookupCounts {
            found: 7,
            asked: 7,
            failed: 7,
            trackers_answered: 0,
            trackers_refused: 4,
        };
        let gone = lookup_failed(counts, Some("Torrent not registered"), 85);
        assert!(
            gone.contains("none of the 7 peers found in 85 seconds answered"),
            "{gone}"
        );
        assert!(
            gone.contains("Its tracker answered “Torrent not registered”"),
            "{gone}"
        );
        assert!(
            gone.contains("removed there or replaced with a newer one"),
            "{gone}"
        );
        assert!(!gone.contains("behind routers"), "{gone}");
        let other = lookup_failed(counts, Some("Slow down"), 85);
        assert!(
            other.ends_with("Its tracker answered “Slow down”."),
            "{other}"
        );
        // Open trackers answer for any torrent; the refusal still shows, as one tracker's word.
        let counts = MetadataLookupCounts {
            trackers_answered: 3,
            ..counts
        };
        let mixed = lookup_failed(counts, Some("Torrent not registered"), 85);
        assert!(
            mixed.ends_with(
                "none of the 7 peers found in 85 seconds answered. One of its trackers answered \
                 “Torrent not registered”: the torrent may have been removed there or replaced \
                 with a newer one. Look for it again, or pick another."
            ),
            "{mixed}"
        );
        assert!(says_unregistered("unregistered torrent"));
        assert!(says_unregistered(
            "Torrent is not authorized for use on this tracker"
        ));
        assert!(!says_unregistered("Rate limit exceeded"));
        assert!(!says_unregistered("User not found"));
    }

    #[test]
    fn tv_app_origins_only_on_home_network_listeners() {
        // "null", and "file://" from older TVs: a Samsung with Tizen 5.5 sends it.
        for origin in ["null", "file://"] {
            for path in ["/torrents", "/settings", "/stream"] {
                assert!(
                    !origin_allowed(origin, "127.0.0.1:8090", path, &NONE, false),
                    "{origin} {path}"
                );
            }
            for path in [
                "/",
                "/echo",
                "/settings",
                "/torrents",
                "/cache",
                "/viewed",
                "/stream",
                "/stream/a.mkv",
            ] {
                assert!(
                    origin_allowed(origin, "192.168.1.35:8090", path, &NONE, true),
                    "{origin} {path}"
                );
            }
            for path in [
                "/api/torrents",
                "/api/network",
                "/api/status",
                "/licenses/app",
            ] {
                assert!(
                    !origin_allowed(origin, "192.168.1.35:8090", path, &NONE, true),
                    "{origin} {path}"
                );
            }
        }
        // Only the bare scheme is a TV app's origin, not a file's path or a look-alike.
        for origin in ["file:///", "file://tv", "file:", "files://", "FILE://"] {
            assert!(
                !origin_allowed(origin, "192.168.1.35:8090", "/settings", &NONE, true),
                "{origin}"
            );
        }
    }

    #[test]
    fn lampa_web_origins_reach_only_the_compatibility_api() {
        for origin in [
            "http://lampa.mx",
            "https://lampa.mx",
            "http://lampa.app",
            "https://lampa.app",
        ] {
            assert!(origin_allowed(
                origin,
                "192.168.1.35:8090",
                "/settings",
                &NONE,
                true
            ));
            // Plain HTTP can be faked on the way: not on the Mac's own server.
            let secure = origin.starts_with("https:");
            assert_eq!(
                origin_allowed(origin, "127.0.0.1:8090", "/settings", &NONE, false),
                secure,
                "{origin}"
            );
            assert!(!origin_allowed(
                origin,
                "127.0.0.1:8090",
                "/api/network",
                &NONE,
                true
            ));
        }
        for origin in ["https://lampa.mx.example", "https://example.com"] {
            assert!(
                !origin_allowed(origin, "192.168.1.35:8090", "/settings", &NONE, true),
                "{origin}"
            );
        }
        assert!(origin_allowed(
            "http://127.0.0.1:8090",
            "127.0.0.1:8090",
            "/api/network",
            &NONE,
            false
        ));
        let configured = ["https://player.example".to_owned()];
        assert!(origin_allowed(
            "https://player.example",
            "127.0.0.1:8090",
            "/api/status",
            &configured,
            false
        ));
    }

    #[test]
    fn a_released_torrent_comes_back_from_its_hash() {
        let hash = "0123456789abcdef0123456789abcdef01234567";
        let remembered = Some(Resume::link_only(
            hash.to_owned(),
            "http://tracker/file.torrent".to_owned(),
        ));
        assert_eq!(
            resume_link(&remembered, &hash.to_ascii_uppercase()),
            "http://tracker/file.torrent"
        );
        let other = "f".repeat(40);
        assert_eq!(
            resume_link(&remembered, &other),
            format!("magnet:?xt=urn:btih:{other}")
        );
        assert_eq!(
            resume_link(&None, hash),
            format!("magnet:?xt=urn:btih:{hash}")
        );
        assert_eq!(resume_link(&remembered, "magnet:?xt=x"), "magnet:?xt=x");
        assert_eq!(
            resume_link(&remembered, &hash[1..]),
            &hash[1..],
            "not a hash"
        );
    }

    #[test]
    fn refuses_host_names_a_rebound_page_would_send() {
        for host in [
            "127.0.0.1:8090",
            "[::1]:8090",
            "192.168.1.35:8090",
            "0.0.0.0:8090",
            "localhost:8090",
            "LOCALHOST",
            "app.localhost:8090",
        ] {
            assert!(host_allowed(host, &NONE, false), "{host}");
            assert!(host_allowed(host, &NONE, true), "{host}");
        }
        // Any device on the network can answer for a .local name.
        for host in ["macbook.local:8090", "MacBook.local.:8090"] {
            assert!(host_allowed(host, &NONE, true), "{host}");
            assert!(!host_allowed(host, &NONE, false), "{host}");
        }
        for host in [
            "",
            "evil.example:8090",
            "127.0.0.1.evil.example:8090",
            "localhost.evil.example",
            "local:8090",
            "[::1:8090",
            "my.keenetic.net:8090",
            "127.0.0.1:80x",
            "127.0.0.1:",
            "[::1]8090",
            "::1",
        ] {
            assert!(!host_allowed(host, &NONE, true), "{host}");
        }
        let long = format!("127.0.0.1:{}", "9".repeat(400));
        assert!(!host_allowed(&long, &NONE, true), "a port too long");
        let allowed = ["my.keenetic.net".to_owned()];
        assert!(host_allowed("My.Keenetic.Net:8090", &allowed, false));
        assert!(!host_allowed("keenetic.net", &allowed, false));
    }

    #[test]
    fn only_same_origin_or_typed_requests_count_as_same_site() {
        let mut headers = HeaderMap::new();
        assert!(!cross_site(&headers), "players send no fetch metadata");
        for (value, expected) in [
            ("same-origin", false),
            ("none", false),
            ("same-site", true),
            ("cross-site", true),
        ] {
            headers.insert("sec-fetch-site", value.parse().unwrap());
            assert_eq!(cross_site(&headers), expected, "{value}");
        }
    }
}
