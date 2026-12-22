//! The local OTLP/HTTP receiver. Decodes native metrics + logs into per-session
//! totals, joins them to projects through the session index (the only source of
//! project identity, since OTel carries none on the wire), and renders a live
//! per-session view filtered to the current project. It also persists the cost snapshot on
//! every flush and when it stops, so reports survive offline.

use std::collections::{BTreeMap, BTreeSet};
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::FromRequestParts;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderMap, StatusCode, request::Parts};
use axum::routing::{get, post};
use axum::{Json, Router};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use hatel_core::config::Retention;
use hatel_core::cost::{self, CostRow};
use hatel_core::schema::build_registry;
use hatel_core::{
    Config, ExportConfig, OtlpSignal, Registry, SessionIndex, SessionIndexCache, Settings,
    resolve_project,
};

use crate::claude::{Accumulator, SessionTotals, UNATTRIBUTED, parse_logs, parse_metrics};
use crate::codex;
use crate::export::Exporter;
use crate::receiver;
use crate::throttle::{Tally, Throttle};

pub(crate) const FLUSH_INTERVAL: Duration = Duration::from_secs(30);
/// How long shutdown waits for the export queue to drain before abandoning the rest — bounded so
/// a dead downstream can't hang the receiver's exit.
pub(crate) const EXPORT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
/// OTLP/HTTP body cap. Far above any real batch (axum's 2 MB default would silently
/// 413 a large export and lose it), but bounded so a runaway body can't exhaust memory.
const MAX_BODY_BYTES: usize = 64 * 1024 * 1024;
/// Limit before buffering the body, including decode work that outlives a disconnected client.
const MAX_INGEST_REQUESTS: usize = 4;
#[derive(Clone)]
struct AppState {
    ingest_slots: Arc<Semaphore>,
    acc: Arc<Mutex<Accumulator>>,
    tracked: Arc<BTreeSet<String>>,
    registry: Arc<Registry>,
    counted: Arc<BTreeSet<String>>,
    cfg: Arc<Config>,
    /// The configuration file this receiver read when it started, read again by a step that
    /// deletes records ([`horizon`]), and the environment it resolves that file against: the
    /// process's own, which a test replaces.
    config_file: Option<PathBuf>,
    env: fn(&str) -> Option<std::ffi::OsString>,
    /// The change-gated session→project map, shared by the live render, each flush, and (via the
    /// exporter) egress — re-folded only when the index files change, so a growing index is not
    /// re-parsed on every batch. Taken before `acc` wherever both are held.
    index_cache: Arc<Mutex<SessionIndexCache>>,
    /// The persisted side of cost. Taken only by the flush and the sweep, ahead of `index_cache`.
    costs: Arc<Mutex<Result<Costs, String>>>,
    /// The current project's unique key (git-root path) — the default filter, so
    /// two same-named repositories are never conflated.
    current_key: Option<String>,
    /// An explicit `--project` override, matched against the key or the display label.
    project_filter: Option<String>,
    show_all: bool,
    /// Whether a terminal is attached to stdout, and so whether the live view has a reader.
    live: bool,
    /// The egress forwarder, present only when `[[export]]` destinations are configured. Each
    /// received body is queued here (fire-and-forget) before local decode.
    exporter: Option<Exporter>,
    undecodable: Arc<Undecodable>,
    failed_writes: Arc<FailedWrites>,
}

/// Bodies this build could not decode for its own view, per signal. A client on the wrong protocol
/// sends nothing else, so each signal's are noted through [`crate::throttle`], not per request.
#[derive(Default)]
struct Undecodable {
    metrics: Throttle,
    logs: Throttle,
}

/// The cost snapshot this receiver writes, and what it holds from before this receiver started.
struct Costs {
    snapshot: cost::Snapshot,
    /// Per-session totals already persisted before this receiver started, so a session that spans
    /// a receiver restart continues from its prior total rather than being overwritten by only the
    /// post-restart deltas. An entry lasts as long as its session's snapshot row, which is dated by
    /// when the session was last heard, not by when the entry was loaded.
    baseline: BTreeMap<String, CostRow>,
}

impl Costs {
    fn load(state_dir: &Path) -> Result<Self, String> {
        let snapshot = cost::Snapshot::load(state_dir).map_err(|e| e.to_string())?;
        let baseline = snapshot.rows().clone();
        Ok(Costs { snapshot, baseline })
    }
}

fn note_undecodable(bodies: &Throttle, signal: &str, e: &str) {
    if let Some(count) = bodies.occur(Instant::now()) {
        eprintln!("hatel: undecodable OTLP {signal} body — {e} ({count} so far)");
    }
}

/// Local writes that failed, per store. A store that stays unwritable fails on every flush, so
/// each is noted through [`crate::throttle`]; the write itself is retried by the next flush.
#[derive(Default)]
struct FailedWrites {
    cost: Throttle,
    records: Throttle,
    index: Throttle,
}

fn note_failed_write(writes: &Throttle, store: &str, result: std::io::Result<()>) {
    if let Err(e) = result
        && let Some(count) = writes.occur(Instant::now())
    {
        eprintln!("hatel: {store} write failed — {e} ({count} so far)");
    }
}

pub fn run(port: u16, project: Option<String>, show_all: bool, wait: bool) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("serve: failed to build runtime: {e}");
            return 1;
        }
    };
    runtime.block_on(serve(port, project, show_all, wait))
}

/// What a receiver needs before it serves: the configuration, the registry of Kinds, and the export
/// destinations. Each is fatal when broken, so `service` resolves them too before it starts a
/// receiver, since stopping a running one for one that will not start is an outage.
pub(crate) struct Startup {
    cfg: Config,
    registry: Registry,
    export: ExportConfig,
}

pub(crate) fn startup() -> Result<Startup, String> {
    let cfg = Config::load().map_err(|e| e.to_string())?;
    let registry = build_registry(&cfg).map_err(|e| e.to_string())?;
    // A misconfigured export file is fatal (like a bad registry) — fail fast rather than silently
    // drop a destination the operator asked for. Never reached by the hook.
    let export = cfg.export.as_ref().map_err(Clone::clone)?.clone();
    Ok(Startup {
        cfg,
        registry,
        export,
    })
}

async fn serve(port: u16, project: Option<String>, show_all: bool, wait: bool) -> i32 {
    // One stop request for the whole run, listened for from here on, so one sent while this
    // receiver waits or starts takes the graceful path as one sent while it serves does.
    let mut stop = match stop_requested() {
        Ok(stop) => Box::pin(stop),
        Err(e) => {
            eprintln!("serve: cannot listen for a stop request: {e}");
            return 1;
        }
    };
    let addr = format!("127.0.0.1:{port}");
    // Each attempt starts afresh: it reads the configuration, takes the single-writer lock on the
    // state dir that configuration names, and binds the port. The cost snapshot and the tool ledger
    // assume one receiver per state dir, so the lock comes before any write and is held in
    // `_state_lock` for the whole run; the OS releases it on exit. With `--wait`, as the service runs
    // it, a receiver that finds either held gives up both and tries again: it takes over as soon as
    // the holder exits, where a service manager would start it again only after its throttle, it
    // leaves the store to a receiver started meanwhile on another port, and it serves the file as it
    // is at takeover. Without `--wait`, it says which is held and exits non-zero.
    let mut waiting_for = None;
    let (started, _state_lock, listener) = loop {
        let started = match startup() {
            Ok(s) => s,
            Err(e) => {
                eprintln!("serve: {e}");
                return 1;
            }
        };
        let held = match acquire_state_lock(&started.cfg.state_dir) {
            LockOutcome::Acquired(lock) => match tokio::net::TcpListener::bind(&addr).await {
                Ok(listener) => break (started, lock, listener),
                Err(e) if wait && e.kind() == std::io::ErrorKind::AddrInUse => {
                    format!("{addr} is in use — waiting for it to be freed")
                }
                Err(e) => {
                    eprintln!("serve: cannot bind {addr}: {e}");
                    return 1;
                }
            },
            LockOutcome::Held if wait => format!(
                "another hatel receiver holds the lock on {} — waiting for it to exit",
                started.cfg.state_dir.display()
            ),
            LockOutcome::Held => {
                eprintln!(
                    "serve: another hatel receiver already holds the lock on {} — exiting (only \
                     one runs per state dir; `serve --wait` waits for it instead)",
                    started.cfg.state_dir.display()
                );
                return 1;
            }
            LockOutcome::Failed(e) => {
                eprintln!("serve: {e}");
                return 1;
            }
        };
        if waiting_for.as_ref() != Some(&held) {
            eprintln!("serve: {held}");
            waiting_for = Some(held);
        }
        if stopped_while_waiting(&mut stop).await {
            return 0;
        }
    };
    let Startup {
        cfg,
        registry,
        export: export_cfg,
    } = started;
    let cfg = Arc::new(cfg);
    let registry = Arc::new(registry);
    let current_key = std::env::current_dir()
        .ok()
        .and_then(|d| resolve_project(&d.to_string_lossy()))
        .map(|p| p.key);
    let (exporter, export_handle) = if export_cfg.targets.is_empty() {
        (None, None)
    } else {
        let (e, h) = Exporter::spawn_with_policy(
            export_cfg.targets.clone(),
            cfg.state_dir.clone(),
            Settings::path(),
        );
        (Some(e), Some(h))
    };
    let durable = Settings::path().map(|path| crate::export::durable::spawn(path, cfg.database()));
    let state = AppState {
        ingest_slots: Arc::new(Semaphore::new(MAX_INGEST_REQUESTS)),
        acc: Arc::new(Mutex::new(Accumulator::default())),
        tracked: Arc::new(registry.tracked_metrics.clone()),
        counted: Arc::new(registry.counted_events.clone()),
        registry: registry.clone(),
        cfg: cfg.clone(),
        config_file: Settings::path(),
        env: |key| std::env::var_os(key),
        index_cache: Arc::new(Mutex::new(SessionIndexCache::new(cfg.state_dir.clone()))),
        costs: Arc::new(Mutex::new(Costs::load(&cfg.state_dir))),
        current_key,
        project_filter: project,
        show_all,
        live: std::io::stdout().is_terminal(),
        exporter,
        undecodable: Arc::default(),
        failed_writes: Arc::default(),
    };

    let app = Router::new()
        .route("/v1/metrics", post(ingest_metrics))
        .route("/v1/logs", post(ingest_logs))
        .route("/v1/traces", post(ingest_traces))
        .route(receiver::IDENTITY_PATH, get(identity))
        .layer(DefaultBodyLimit::max(MAX_BODY_BYTES))
        .with_state(state.clone());

    println!(
        "hatel receiver on http://{addr} ({}) — point \
         OTEL_EXPORTER_OTLP_ENDPOINT here; Ctrl-C to stop",
        scope_label(&state)
    );
    // Announce egress so a forwarding deployment is visible in the log (endpoint + transform only;
    // header values are never printed).
    for t in &export_cfg.targets {
        let filter = t
            .describe_filters()
            .map(|d| format!(", {d}"))
            .unwrap_or_default();
        println!(
            "  → forwarding to {} ({}{filter})",
            t.endpoint,
            t.mode.as_str()
        );
    }

    // The state lock is what makes an unrenamed temp collectable: no other writer holds one, and
    // this receiver has not written yet.
    let orphans = hatel_core::cost::sweep_orphan_temps(&cfg.state_dir);
    if orphans > 0 {
        eprintln!("hatel: removed {orphans} cost-snapshot temp file(s) a previous run left behind");
    }
    // Filesystem work has one blocking worker. Shutdown joins it before the final flush, so an
    // in-flight write cannot overlap the final writer or block an async runtime worker.
    let flush_state = state.clone();
    let (stop_flush, flush_stop) = std::sync::mpsc::channel::<()>();
    let flush_task = tokio::task::spawn_blocking(move || {
        sweep(&flush_state);
        let sweep_every = flush_state.cfg.sweep_interval_secs();
        let mut last_prune = hatel_core::now_epoch();
        loop {
            persist_cost(&flush_state);
            renew_index(&flush_state);
            render(&flush_state);
            note_tallies(&flush_state, Tally::Overdue(Instant::now()));
            let now = hatel_core::now_epoch();
            if sweep_due(now, last_prune, sweep_every) {
                last_prune = now;
                sweep(&flush_state);
            }
            if flush_stop.recv_timeout(FLUSH_INTERVAL)
                != Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                break;
            }
        }
    });

    let (stop_codex, codex_stop) = std::sync::mpsc::channel::<()>();
    let codex_task = cfg
        .codex_home
        .clone()
        .filter(|_| !cfg.disabled)
        .map(|home| {
            let sessions = codex::Sessions::new(cfg.clone(), registry.clone(), home);
            tokio::task::spawn_blocking(move || sessions.run(&codex_stop))
        });

    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        stop.await;
        eprintln!("\nshutting down; persisting cost snapshot…");
    });
    if let Err(e) = server.await {
        eprintln!("serve: {e}");
    }
    drop(stop_codex);
    if let Some(task) = codex_task
        && let Err(e) = task.await
    {
        eprintln!("hatel: Codex session reader failed: {e}");
    }
    if let Some((stop, task)) = durable {
        let _ = stop.send(());
        let _ = task.await;
    }
    // A disconnected request can leave its blocking decoder running. Its permit is released
    // only after aggregation, so the final snapshot must wait for all permits to return.
    let _ingest_drained = state
        .ingest_slots
        .acquire_many(MAX_INGEST_REQUESTS as u32)
        .await
        .expect("receiver ingest semaphore remains open");
    let _ = stop_flush.send(());
    if let Err(e) = flush_task.await {
        eprintln!("hatel: persistence worker failed: {e}");
    }
    flush_on_stop(&state);
    // Flush the export queue before exiting (a routine `service` restart would otherwise lose the
    // last, most-recent batches), bounded so an unreachable downstream can't hang the exit.
    if let Some(exporter) = &state.exporter {
        exporter.shutdown();
    }
    if let Some(handle) = export_handle
        && tokio::time::timeout(EXPORT_DRAIN_TIMEOUT, handle)
            .await
            .is_err()
    {
        // The bound exists so a dead downstream can't hang the exit; crossing it means
        // whatever was still queued or deferred went undelivered — say so, since every
        // other drop in this binary is visible.
        eprintln!(
            "hatel: export drain exceeded {}s at shutdown — undelivered batches were dropped",
            EXPORT_DRAIN_TIMEOUT.as_secs()
        );
    }
    // After the drain, finished or given up on, so what the export held back is counted too.
    note_tallies(&state, Tally::Stopping);
    0
}

/// An accepted body is answered 200: the status reflects that the body was *received* (and, when
/// forwarding, queued for egress), not whether this build could decode it. An undecodable body is
/// noted to stderr and surfaced by `doctor` (which detects a wrong protocol from the settings),
/// never via a status code — so a raw tee of a protobuf body the local view can't read still
/// succeeds, and an OTLP client never retries (a retry would inflate downstream delta counts). The
/// non-retryable refusals are a body that claims OTLP/JSON but does not parse (400) and traces no
/// destination relays (501).
type IngestResponse = (StatusCode, Json<serde_json::Value>);

fn ok() -> IngestResponse {
    (StatusCode::OK, Json(serde_json::json!({})))
}

/// Which build is answering here, and the store it writes — what `doctor` compares its own
/// against.
async fn identity(State(st): State<AppState>) -> Json<receiver::Identity> {
    let mut identity = receiver::Identity::of(&st.cfg);
    identity.cost_error = lock(&st.costs).as_ref().err().cloned();
    identity.forwarding = st.exporter.as_ref().map(Exporter::forwarding);
    Json(identity)
}

async fn ingest_metrics(
    State(st): State<AppState>,
    permit: IngestPermit,
    headers: HeaderMap,
    body: Bytes,
) -> IngestResponse {
    if let Err(refused) = accept(&st, OtlpSignal::Metrics, &headers, &body) {
        return refused;
    }
    let undecodable = st.undecodable.clone();
    decode(permit, &undecodable.metrics, "metrics", move || {
        record_metrics(&st, &body)
    })
    .await
}

async fn ingest_logs(
    State(st): State<AppState>,
    permit: IngestPermit,
    headers: HeaderMap,
    body: Bytes,
) -> IngestResponse {
    if let Err(refused) = accept(&st, OtlpSignal::Logs, &headers, &body) {
        return refused;
    }
    let undecodable = st.undecodable.clone();
    decode(permit, &undecodable.logs, "logs", move || {
        record_logs(&st, &body)
    })
    .await
}

/// Traces are relayed, never decoded or stored, so they are accepted only while a destination
/// takes them; otherwise the client learns at once that nothing here keeps them.
async fn ingest_traces(
    State(st): State<AppState>,
    _permit: IngestPermit,
    headers: HeaderMap,
    body: Bytes,
) -> IngestResponse {
    if !st
        .exporter
        .as_ref()
        .is_some_and(|exporter| exporter.forwards(OtlpSignal::Traces))
    {
        return (
            StatusCode::NOT_IMPLEMENTED,
            Json(serde_json::json!({
                "code": 12,
                "message": "hatel stores no traces, and no [[export]] destination selects them",
            })),
        );
    }
    match accept(&st, OtlpSignal::Traces, &headers, &body) {
        Ok(()) => ok(),
        Err(refused) => refused,
    }
}

struct IngestPermit(OwnedSemaphorePermit);

impl FromRequestParts<AppState> for IngestPermit {
    type Rejection = StatusCode;

    async fn from_request_parts(
        _parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        state
            .ingest_slots
            .clone()
            .acquire_owned()
            .await
            .map(Self)
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)
    }
}

/// Refuse a body that claims OTLP/JSON but does not parse, then queue it for every destination
/// taking its signal. Forwarding is independent of local decode: a body this build cannot read
/// still reaches raw destinations.
fn accept(
    st: &AppState,
    signal: OtlpSignal,
    headers: &HeaderMap,
    body: &Bytes,
) -> Result<(), IngestResponse> {
    let is_json = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| {
            v.split(';')
                .next()
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
        });
    let uncompressed = headers
        .get("content-encoding")
        .and_then(|v| v.to_str().ok())
        .is_none_or(|v| v.eq_ignore_ascii_case("identity"));
    if is_json && uncompressed && serde_json::from_slice::<serde_json::Value>(body).is_err() {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(serde_json::json!({"code":3,"message":"invalid OTLP/JSON body"})),
        ));
    }
    if let Some(exporter) = &st.exporter {
        let (ct, ce) = body_headers(headers);
        exporter.enqueue(signal, body.clone(), ct, ce);
    }
    Ok(())
}

/// Run a signal's local decode off the async runtime while holding the ingest slot, noting a body
/// this build cannot read.
async fn decode(
    permit: IngestPermit,
    undecodable: &Throttle,
    signal: &str,
    work: impl FnOnce() -> Result<(), String> + Send + 'static,
) -> IngestResponse {
    let decoded = tokio::task::spawn_blocking(move || {
        let IngestPermit(_permit) = permit;
        work()
    })
    .await;
    match decoded {
        Ok(Ok(())) => {}
        Ok(Err(e)) => note_undecodable(undecodable, signal, &e),
        Err(e) => note_undecodable(undecodable, signal, &e.to_string()),
    }
    ok()
}

fn record_metrics(st: &AppState, body: &[u8]) -> Result<(), String> {
    let points = parse_metrics(body, &st.tracked)?;
    if !points.is_empty() {
        lock(&st.acc).update_metrics(points, jiff::Timestamp::now());
    }
    Ok(())
}

fn record_logs(st: &AppState, body: &[u8]) -> Result<(), String> {
    let events = parse_logs(body, &st.counted)?;
    if !events.is_empty() {
        lock(&st.acc).update_events(events, jiff::Timestamp::now());
    }
    let mut records = crate::claude::projection::records(body, &st.registry)?;
    let mut index = lock(&st.index_cache);
    index.refresh();
    for record in &mut records {
        if let Some(session) = record.payload.get("session_id").and_then(|v| v.as_str()) {
            if let Some(row) = index.get(session) {
                record.metadata.project = Some(hatel_core::ProjectRef {
                    key: row.project_key.clone(),
                    label: row.project_label.clone(),
                });
            } else if index.contains(session) {
                record.metadata.project = None;
            }
        }
    }
    drop(index);
    let mut sink = hatel_core::build_sink(&st.cfg, &st.registry);
    for record in records {
        note_failed_write(
            &st.failed_writes.records,
            "native projection",
            sink.write_record(&record)
                .map(|_| ())
                .map_err(|e| std::io::Error::other(e.to_string())),
        );
    }
    Ok(())
}

/// The inbound `Content-Type` and `Content-Encoding`, preserved so a raw tee forwards a body
/// byte-faithfully (a protobuf body stays protobuf; a gzip body keeps its encoding).
fn body_headers(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let get = |name| {
        headers
            .get(name)
            .and_then(|v: &axum::http::HeaderValue| v.to_str().ok())
            .map(str::to_string)
    };
    (
        get(axum::http::header::CONTENT_TYPE),
        get(axum::http::header::CONTENT_ENCODING),
    )
}

/// Recover a poisoned lock rather than cascading panics through every handler — a daemon stays up
/// even if one request panicked mid-update.
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The outcome of trying to take the receiver's single-writer lock: `Acquired` (the held file —
/// keep it alive for the process lifetime), `Held` (another receiver currently holds it — this
/// instance can't run yet: it waits for the lock under `--wait` and exits non-zero otherwise), or
/// `Failed` (a genuine I/O problem).
pub(crate) enum LockOutcome {
    Acquired(std::fs::File),
    Held,
    Failed(String),
}

/// Take the receiver's single-writer lock on the state dir — an advisory lock held for the process
/// lifetime, which the OS releases on exit (even a crash). A second receiver over the same state dir
/// is told to stand down instead of racing the cost snapshot and the tool ledger, which assume one
/// writer.
#[cfg(unix)]
pub(crate) fn acquire_state_lock(state_dir: &Path) -> LockOutcome {
    use std::os::unix::io::AsRawFd as _;
    if let Err(e) = hatel_core::config::create_state_dir(state_dir) {
        return LockOutcome::Failed(format!(
            "cannot create state dir {}: {e}",
            state_dir.display()
        ));
    }
    let path = state_dir.join("serve.lock");
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)
    {
        Ok(f) => f,
        Err(e) => {
            return LockOutcome::Failed(format!(
                "cannot open receiver lock {}: {e}",
                path.display()
            ));
        }
    };
    // SAFETY: `flock` on a valid borrowed fd; the kernel owns the lock and frees it when the fd
    // closes at process exit. `LOCK_NB` makes a held lock fail fast rather than block.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        LockOutcome::Acquired(file)
    } else {
        let e = std::io::Error::last_os_error();
        if e.raw_os_error() == Some(libc::EWOULDBLOCK) {
            LockOutcome::Held // another receiver holds it
        } else {
            LockOutcome::Failed(format!(
                "cannot lock state dir {}: {e}",
                state_dir.display()
            ))
        }
    }
}

#[cfg(windows)]
pub(crate) fn acquire_state_lock(state_dir: &Path) -> LockOutcome {
    use std::os::windows::fs::OpenOptionsExt as _;
    if let Err(e) = hatel_core::config::create_state_dir(state_dir) {
        return LockOutcome::Failed(format!(
            "cannot create state dir {}: {e}",
            state_dir.display()
        ));
    }
    let path = state_dir.join("serve.lock");
    // `share_mode(0)` denies all sharing, so a second receiver's open fails with a sharing violation
    // — the Windows analogue of the unix `flock`, released when the handle closes at process exit.
    match std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .share_mode(0)
        .open(&path)
    {
        Ok(f) => LockOutcome::Acquired(f),
        // ERROR_SHARING_VIOLATION (32) means another receiver already holds it.
        Err(e) if e.raw_os_error() == Some(32) => LockOutcome::Held,
        Err(e) => LockOutcome::Failed(format!("cannot open receiver lock {}: {e}", path.display())),
    }
}

#[cfg(not(any(unix, windows)))]
pub(crate) fn acquire_state_lock(_state_dir: &Path) -> LockOutcome {
    // No advisory-lock primitive on this platform: the cost snapshot and tool ledger require one
    // writer, so refuse rather than run without that guarantee (never a silent no-op). Unreachable
    // on real targets — unix and windows cover every platform that can run the receiver.
    LockOutcome::Failed("the receiver's single-writer lock is unsupported on this platform".into())
}

/// How often a receiver started with `--wait` tries the lock or the port again.
const WAIT_RETRY: Duration = Duration::from_secs(1);

/// Wait one [`WAIT_RETRY`]; `true` when a stop was requested meanwhile.
async fn stopped_while_waiting<F: Future<Output = ()>>(stop: &mut std::pin::Pin<Box<F>>) -> bool {
    tokio::select! {
        () = stop.as_mut() => true,
        () = tokio::time::sleep(WAIT_RETRY) => false,
    }
}

/// Listen for a stop request: SIGTERM, with which a service manager (launchd/systemd) stops the
/// daemon, or Ctrl-C (SIGINT) in an interactive run, so the graceful path and its final cost flush
/// run either way. The handlers are installed by this call, not when the future is first polled:
/// until they are, either signal ends the process by its default action.
fn stop_requested() -> std::io::Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate())?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        Ok(async move {
            tokio::select! {
                _ = terminate.recv() => {}
                _ = interrupt.recv() => {}
            }
        })
    }
    #[cfg(windows)]
    {
        let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
        Ok(async move {
            ctrl_c.recv().await;
        })
    }
}

/// Draw the live per-session rollup. Called on the flush tick, not on ingest: a frame is a human
/// view, so its cadence belongs to the reader rather than to whatever rate Claude Code happens to
/// export at. Skipped entirely when stdout is not a terminal — under a service manager that
/// stream is a log, and a repainted table is not something to keep forever.
fn render(st: &AppState) {
    if !st.live {
        return;
    }
    // Refresh the change-gated index cache, then build the whole frame under the locks and release
    // them before any stdout I/O, so a slow/blocked terminal can never stall OTLP ingestion. The
    // index cache is taken before the accumulator — the one lock order this and `persist` share.
    let out = {
        let mut index = lock(&st.index_cache);
        index.refresh();
        let acc = lock(&st.acc);
        let mut rows = String::new();
        for (sid, totals) in acc.sessions() {
            let row_ref = index.get(sid);
            let label = row_ref
                .map(|r| r.project_label.clone())
                .filter(|l| !l.is_empty())
                .unwrap_or_else(|| "(unknown)".to_string());
            let key = row_ref.map(|r| r.project_key.as_str()).unwrap_or("");
            if !passes_filter(st, key, &label) {
                continue;
            }
            rows.push_str(&row(sid, &label, totals));
            rows.push_str(&agent_rows(totals));
        }
        // A frame with no rows says nothing the header hasn't; drawing it every tick would fill an
        // idle receiver's terminal with empty tables.
        if rows.is_empty() {
            return;
        }
        let mut out = String::from("\n=== hatel (live) ===\n");
        out.push_str(&format!(
            "{:<8} {:<20} {:>9} {:>9} {:>8} {:>6} {:>7} {:>6} {:>9}\n",
            "session",
            "project",
            "tokens",
            "cost$",
            "active_s",
            "lines",
            "prompts",
            "skills",
            "decisions"
        ));
        out.push_str(&rows);
        out
    };
    print!("{out}");
    let _ = std::io::stdout().flush();
}

/// Filter on the unique project *key* by default; on the key or the *label* when the user
/// gave an explicit `--project`, as a report restriction matches.
fn passes_filter(st: &AppState, project_key: &str, project_label: &str) -> bool {
    if st.show_all {
        return true;
    }
    if let Some(filter) = &st.project_filter {
        return project_key == filter || project_label == filter;
    }
    match &st.current_key {
        Some(k) => project_key == k,
        None => true,
    }
}

/// How the receiver describes its scope at startup, stated in the terms `passes_filter` decides
/// by: a receiver that announced one scope while admitting another would misdescribe every row
/// shown under it.
fn scope_label(st: &AppState) -> &'static str {
    if st.show_all {
        "all projects"
    } else if st.project_filter.is_none() && st.current_key.is_none() {
        "all projects — no repository here to scope to"
    } else {
        "this project only"
    }
}

/// Indented per-subagent breakdown, shown only when a real subagent is present, so
/// single-agent sessions stay uncluttered (`main` / `(unattributed)` only → hidden).
fn agent_rows(t: &SessionTotals) -> String {
    let agents = t.by_agent();
    // Show the breakdown only when a real (named) subagent is present — hide it when
    // everything is top-level (`main` / `(unattributed)`), however many such buckets.
    let only_top_level = agents.keys().all(|a| a == "main" || a == UNATTRIBUTED);
    if only_top_level {
        return String::new();
    }
    let mut out = String::new();
    for (agent, spend) in &agents {
        out.push_str(&format!(
            "  └ {:<27} {:>9} {:>9.4}\n",
            truncate(agent, 27),
            spend.tokens,
            spend.cost_usd
        ));
    }
    out
}

fn row(sid: &str, label: &str, t: &SessionTotals) -> String {
    format!(
        "{:<8} {:<20} {:>9} {:>9.4} {:>8.1} {:>6} {:>7} {:>6} {:>9}\n",
        truncate(sid, 8),
        truncate(label, 20),
        t.tokens(),
        t.cost(),
        t.active_time_s(),
        t.lines(),
        t.event_count("user_prompt"),
        t.event_count("skill_activated"),
        t.event_count("tool_decision"),
    )
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

/// Report what this receiver's throttles hold back, per `when`: on each flush, the occurrences that
/// have waited an interval since their condition's last note; as it stops, all of them.
fn note_tallies(st: &AppState, when: Tally) {
    for (bodies, signal) in [
        (&st.undecodable.metrics, "metrics"),
        (&st.undecodable.logs, "logs"),
    ] {
        if let Some(count) = bodies.tally(when) {
            eprintln!("hatel: undecodable OTLP {signal} bodies: {count} so far");
        }
    }
    for (writes, store) in [
        (&st.failed_writes.cost, "cost snapshot"),
        (&st.failed_writes.index, "session index"),
        (&st.failed_writes.records, "native projection"),
    ] {
        if let Some(count) = writes.tally(when) {
            eprintln!("hatel: {store} writes failed: {count} so far");
        }
    }
    if let Some(exporter) = &st.exporter {
        exporter.note_tally(when);
    }
}

/// Whether the periodic retention sweep is due, `every` seconds after the `last` one. Timed on the
/// wall clock, as retention itself is: a monotonic clock can stop while the machine sleeps, which on
/// a laptop would stretch a day between sweeps into several. A clock stepped back sweeps at once
/// rather than waiting out the step.
fn sweep_due(now: i64, last: i64, every: i64) -> bool {
    now < last || now - last >= every
}

/// The configuration a step that deletes records applies: the receiver's own, with the longer of
/// its retention and the one `file` sets now, for every Kind. Raising a `retention_days` therefore
/// keeps records from the next sweep on, and through the stop of the restart that applies every
/// other setting; lowering one waits for that restart, as every other setting does. `Err` when the
/// file cannot be read now, since a horizon the file cannot confirm deletes nothing.
fn horizon(
    running: &Config,
    file: Option<&Path>,
    env: fn(&str) -> Option<std::ffi::OsString>,
) -> hatel_core::Result<Config> {
    let settings = file.map_or_else(|| Ok(Settings::default()), Settings::read)?;
    let mut cfg = running.clone();
    // The environment is the one `startup` accepted, so every variable in it resolves.
    let (now, _) = Config::from_settings_in(&settings, &env);
    cfg.retention_days = running.retention_days.max(now.retention_days);
    cfg.kind_retention_days = running
        .kind_retention_days
        .keys()
        .chain(now.kind_retention_days.keys())
        .map(|kind| {
            let days = running
                .retention_days_for(kind)
                .max(now.retention_days_for(kind));
            (kind.clone(), days)
        })
        .collect();
    Ok(cfg)
}

/// The retention sweep: the [`horizon`] applied to every record store at once — the ledger and the
/// session index (`prune_ledger`), and the cost snapshot. A session last heard before the horizon
/// leaves the snapshot and this receiver's memory together, so one heard again counts only what it
/// reports from then on.
fn sweep(st: &AppState) {
    let cfg = match horizon(&st.cfg, st.config_file.as_deref(), st.env) {
        Ok(cfg) => cfg,
        Err(e) => {
            eprintln!("hatel: retention sweep skipped, the configuration file cannot be read: {e}");
            return;
        }
    };
    let retention = cfg.retention(hatel_core::now_epoch());
    prune_ledger(&cfg, &retention);
    let mut costs = lock(&st.costs);
    if let Ok(Costs { snapshot, baseline }) = &mut *costs {
        let checkpoint = snapshot.checkpoint(retention.cutoff);
        note_failed_write(&st.failed_writes.cost, "cost snapshot", checkpoint);
        baseline.retain(|sid, _| snapshot.rows().contains_key(sid));
    }
    lock(&st.acc).forget_unheard_since(retention.cutoff);
}

/// Apply `retention` to the ledger and the session index, and drop the read positions of
/// transcripts Claude Code has removed.
///
/// Pruning the session index is safe even though it is the project-attribution join table.
/// Rotation only moves lines between its files, all of which attribution reads, and a file goes
/// only once its NEWEST line is past the horizon — which `renew_index` keeps from happening to a
/// session still sending telemetry, however long ago it started. Once a session goes unheard, its
/// project lasts the horizon less at most one rotation span; a session unheard that long — ended,
/// or running while no receiver listened — cannot be told apart from an ended one, and expires.
/// Tool records bake in their project label at write time, and a cost row keeps the project it
/// carries once the index no longer holds its session (`persist_cost`), so neither loses its
/// attribution to this prune.
fn prune_ledger(cfg: &Config, retention: &Retention) {
    let removed = hatel_core::sink::prune(cfg, retention);
    if removed > 0 {
        eprintln!("hatel: retention — removed {removed} ledger row(s) past their Kind's retention");
    }
    let index_removed = SessionIndex::new(cfg.state_dir.clone()).prune(retention);
    if index_removed > 0 {
        eprintln!(
            "hatel: retention — removed {index_removed} archived session-index file(s) older than {} days",
            cfg.retention_days
        );
    }
    let positions_removed = hatel_core::claude::transcript::prune_positions(&cfg.state_dir);
    if positions_removed > 0 {
        eprintln!(
            "hatel: retention — removed {positions_removed} read position(s) of transcripts Claude Code no longer keeps"
        );
    }
}

/// The receiver's last write before it exits: the final totals and renewals, then a checkpoint, so
/// a stopped receiver leaves every cost row in the snapshot file alone — the one file a reader that
/// predates the changes file reads.
fn flush_on_stop(st: &AppState) {
    persist_cost(st);
    renew_index(st);
    // A file that cannot be read now leaves the rows past the horizon to the next sweep.
    let retain_since = horizon(&st.cfg, st.config_file.as_deref(), st.env)
        .map_or(i64::MIN, |cfg| {
            cfg.retention(hatel_core::now_epoch()).cutoff
        });
    if let Ok(costs) = &mut *lock(&st.costs) {
        let checkpoint = costs.snapshot.checkpoint(retain_since);
        note_failed_write(&st.failed_writes.cost, "cost snapshot", checkpoint);
    }
}

/// Renew the session-index attribution of every session this receiver has heard from long enough
/// after it was last written down (`SessionIndexCache::due_renewal`). Run on the flush, a renewal
/// lands within one flush of the activity that made it due, so a restart cannot forget that
/// activity before it is written down.
fn renew_index(st: &AppState) {
    let due = {
        let mut index = lock(&st.index_cache);
        index.refresh();
        let acc = lock(&st.acc);
        index.due_renewal(
            acc.sessions()
                .iter()
                .map(|(sid, t)| (sid.as_str(), t.last_seen().as_second())),
            st.cfg.rotation_span_secs(),
        )
    };
    let index = SessionIndex::new(st.cfg.state_dir.clone());
    for (sid, row) in &due {
        let renewal = index.renew(sid, row, st.cfg.rotate_bytes);
        note_failed_write(&st.failed_writes.index, "session index", renewal);
    }
}

fn persist_cost(st: &AppState) {
    let mut costs = lock(&st.costs);
    let costs = match costs.as_mut() {
        Ok(costs) => costs,
        Err(error) => {
            note_failed_write(
                &st.failed_writes.cost,
                "cost snapshot",
                Err(std::io::Error::other(format!(
                    "baseline unreadable; repair it and restart the receiver: {error}"
                ))),
            );
            return;
        }
    };
    let mut index = lock(&st.index_cache);
    index.refresh();
    let acc = lock(&st.acc);
    let no_counts = BTreeMap::new();
    let no_spend = BTreeMap::new();
    let rows: Vec<CostRow> = acc
        .sessions()
        .iter()
        .filter(|(_, t)| !t.observed_metrics().is_empty())
        .map(|(sid, t)| {
            // The pre-restart baseline is added per metric, and only where that metric
            // is delta — a cumulative metric already reports its full total, so adding
            // it would double-count. Per-metric (not per-session) keeps a mixed-
            // temporality session correct. The dimensional breakdowns apply the same
            // rule per bucket key (`cost::merge_counts` / `merge_spend`), so a model
            // or subagent used only before the restart keeps its spend.
            let base = costs.baseline.get(sid);
            let add = |is_delta: bool, pick: fn(&CostRow) -> f64| -> f64 {
                if is_delta {
                    base.map_or(0.0, pick)
                } else {
                    0.0
                }
            };
            // The index decides a session's project. One it does not hold — its start not landed
            // yet, or its lines expired before this row — keeps the project its row carries, since
            // no longer knowing a session's project is not a change of it.
            let project = match index.get(sid) {
                Some(r) => r.project_label.clone(),
                None if index.contains(sid) => String::new(),
                None if t.project_conflicted() => String::new(),
                None if t.project().is_some() => {
                    t.project().expect("checked project").label.clone()
                }
                None => costs
                    .snapshot
                    .rows()
                    .get(sid)
                    .map(|r| r.project.clone())
                    .unwrap_or_default(),
            };
            CostRow {
                session_id: sid.clone(),
                project_key: index.get(sid).map(|r| r.project_key.clone()).or_else(|| {
                    if index.contains(sid) || t.project_conflicted() {
                        None
                    } else {
                        t.project().map(|p| p.key.clone()).or_else(|| {
                            costs
                                .snapshot
                                .rows()
                                .get(sid)
                                .and_then(|r| r.project_key.clone())
                        })
                    }
                }),
                project,
                observed_metrics: Some(
                    t.observed_metrics()
                        .into_iter()
                        .chain(
                            base.and_then(|b| b.observed_metrics.as_ref())
                                .into_iter()
                                .flatten()
                                .cloned(),
                        )
                        .collect(),
                ),
                tokens: t.tokens() + add(t.tokens_is_delta(), |b| b.tokens as f64) as i64,
                cost_usd: t.cost() + add(t.cost_is_delta(), |b| b.cost_usd),
                active_time_s: t.active_time_s()
                    + add(t.active_time_is_delta(), |b| b.active_time_s),
                lines: t.lines() + add(t.lines_is_delta(), |b| b.lines as f64) as i64,
                tokens_by_type: cost::merge_counts(
                    base.map_or(&no_counts, |b| &b.tokens_by_type),
                    t.tokens_by_type(),
                    t.tokens_is_delta(),
                ),
                by_model: cost::merge_spend(
                    base.map_or(&no_spend, |b| &b.by_model),
                    t.by_model(),
                    t.tokens_is_delta(),
                    t.cost_is_delta(),
                ),
                by_agent: cost::merge_spend(
                    base.map_or(&no_spend, |b| &b.by_agent),
                    t.by_agent(),
                    t.tokens_is_delta(),
                    t.cost_is_delta(),
                ),
                ts: t.last_seen().to_string(),
            }
        })
        .collect();
    // Release what ingestion and the live view share before the write; the snapshot's own lock is
    // the flush's alone.
    drop(acc);
    drop(index);
    let record = costs.snapshot.record(rows);
    note_failed_write(&st.failed_writes.cost, "cost snapshot", record);
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;

    /// A minimal receiver state over a scratch dir — just enough for the persist path.
    fn test_state(dir: &Path) -> AppState {
        let cfg = Config {
            state_dir: dir.to_path_buf(),
            plugins: vec![],
            plugin_source: hatel_core::config::PluginSource::ConfigFile,
            rotate_bytes: 10 * 1024 * 1024,
            retention_days: 90,
            kind_retention_days: Default::default(),
            codex_home: None,
            disabled: false,
            strict: false,
            export: Ok(Default::default()),
        };
        let registry = Arc::new(build_registry(&cfg).unwrap());
        AppState {
            ingest_slots: Arc::new(Semaphore::new(MAX_INGEST_REQUESTS)),
            config_file: Some(dir.join("config.toml")),
            env: |_| None,
            acc: Arc::new(Mutex::new(Accumulator::default())),
            tracked: Arc::new(registry.tracked_metrics.clone()),
            counted: Arc::new(registry.counted_events.clone()),
            registry: registry.clone(),
            index_cache: Arc::new(Mutex::new(SessionIndexCache::new(dir.to_path_buf()))),
            cfg: Arc::new(cfg),
            costs: Arc::new(Mutex::new(Costs::load(dir))),
            current_key: None,
            project_filter: None,
            show_all: true,
            live: false,
            exporter: None,
            undecodable: Arc::default(),
            failed_writes: Arc::default(),
        }
    }

    #[tokio::test]
    async fn saturated_ingest_does_not_block_identity_and_resumes_when_capacity_returns() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path());
        let held = state
            .ingest_slots
            .clone()
            .acquire_many_owned(MAX_INGEST_REQUESTS as u32)
            .await
            .unwrap();
        let app = Router::new()
            .route("/v1/metrics", post(ingest_metrics))
            .route(receiver::IDENTITY_PATH, get(identity))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let post_client = client.clone();
        let mut request = tokio::spawn(async move {
            post_client
                .post(format!("http://{addr}/v1/metrics"))
                .header("content-type", "application/json")
                .body(
                    serde_json::json!({"resourceMetrics": [{"scopeMetrics": [{"metrics": [{
                        "name": "claude_code.token.usage",
                        "sum": {"aggregationTemporality": 1, "dataPoints": [{
                            "asInt": "7",
                            "attributes": [{"key": "session.id", "value": {"stringValue": "S"}}]
                        }]}
                    }]}]}]})
                    .to_string(),
                )
                .send()
                .await
                .unwrap()
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(20), &mut request)
                .await
                .is_err()
        );
        let health = client
            .get(format!("http://{addr}{}", receiver::IDENTITY_PATH))
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .unwrap();
        assert!(health.status().is_success());
        assert!(lock(&state.acc).sessions().is_empty());
        drop(held);
        assert!(
            tokio::time::timeout(Duration::from_secs(2), request)
                .await
                .unwrap()
                .unwrap()
                .status()
                .is_success()
        );
        assert_eq!(lock(&state.acc).sessions().get("S").unwrap().tokens(), 7);
        assert_eq!(state.ingest_slots.available_permits(), MAX_INGEST_REQUESTS);
        server.abort();
    }

    #[test]
    fn the_announced_scope_is_the_one_applied() {
        // Whatever combination the flags and the current directory produce, the banner claims a
        // wide scope exactly when the filter admits a project it knows nothing about.
        let dir = tempfile::tempdir().unwrap();
        for show_all in [false, true] {
            for project_filter in [None, Some("acme".to_string())] {
                for current_key in [None, Some("/k/acme".to_string())] {
                    let mut st = test_state(dir.path());
                    st.show_all = show_all;
                    st.project_filter = project_filter.clone();
                    st.current_key = current_key.clone();
                    assert_eq!(
                        scope_label(&st).starts_with("all projects"),
                        passes_filter(&st, "/k/unrelated", "unrelated"),
                        "show_all={show_all} filter={project_filter:?} key={current_key:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn persist_cost_merges_dimensional_baselines_across_restart() {
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let st = test_state(dir.path());
        // A session persisted by the previous receiver run: 100 tokens (90 cacheRead /
        // 10 input), all on opus.
        let base_row = CostRow {
            session_id: "S1".into(),
            tokens: 100,
            cost_usd: 1.0,
            tokens_by_type: [("cacheRead".to_string(), 90), ("input".to_string(), 10)]
                .into_iter()
                .collect(),
            by_model: [(
                "opus".to_string(),
                cost::Spend {
                    tokens: 100,
                    cost_usd: 1.0,
                },
            )]
            .into_iter()
            .collect(),
            ts: hatel_core::now_iso_utc(),
            ..CostRow::default()
        };
        lock(&st.costs).as_mut().unwrap().baseline =
            [("S1".to_string(), base_row)].into_iter().collect();
        // Post-restart delta points: more opus cacheRead tokens, and cost on a model
        // the baseline never saw.
        lock(&st.acc).update_metrics(
            vec![
                MetricPoint {
                    project: None,
                    name: "token.usage".into(),
                    value: 50.0,
                    session_id: "S1".into(),
                    series: vec![
                        ("model".into(), "opus".into()),
                        ("type".into(), "cacheRead".into()),
                    ],
                    delta: true,
                },
                MetricPoint {
                    project: None,
                    name: "cost.usage".into(),
                    value: 0.5,
                    session_id: "S1".into(),
                    series: vec![("model".into(), "haiku".into())],
                    delta: true,
                },
            ],
            jiff::Timestamp::now(),
        );
        persist_cost(&st);
        let rows = cost::read_snapshot(&st.cfg.state_dir).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.tokens, 150, "scalar baseline added to the delta total");
        assert!((row.cost_usd - 1.5).abs() < 1e-9);
        assert_eq!(
            row.tokens_by_type.get("cacheRead"),
            Some(&140),
            "per-key delta merge: baseline 90 + current 50"
        );
        assert_eq!(
            row.tokens_by_type.get("input"),
            Some(&10),
            "a bucket only in the baseline keeps its pre-restart spend"
        );
        assert_eq!(
            row.by_model.get("opus"),
            Some(&cost::Spend {
                tokens: 150,
                cost_usd: 1.0
            })
        );
        assert_eq!(
            row.by_model.get("haiku"),
            Some(&cost::Spend {
                tokens: 0,
                cost_usd: 0.5
            }),
            "a model first seen after the restart needs no baseline"
        );
        assert_eq!(
            row.by_agent.get(UNATTRIBUTED),
            Some(&cost::Spend {
                tokens: 50,
                cost_usd: 0.5
            }),
            "agentless series are recorded as such, never guessed"
        );
    }

    #[test]
    fn a_session_still_heard_from_keeps_its_project_past_the_horizon_of_its_start() {
        // Both started past the 90-day horizon; the receiver hears from `live` now and never from
        // `quiet`. The flush renews what it heard, so the sweep after it expires only `quiet`.
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let st = test_state(dir.path());
        let now = jiff::Timestamp::now();
        let started = now - jiff::SignedDuration::from_hours(24 * 100);
        let line = |sid: &str| {
            format!(
                "{{\"session_id\":\"{sid}\",\"project_key\":\"/k/{sid}\",\"project_label\":\"{sid}\",\"ts\":\"{started}\"}}\n"
            )
        };
        let archive = dir.path().join("session_index.jsonl.20260101.1");
        std::fs::write(&archive, [line("live"), line("quiet")].concat()).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&archive)
            .unwrap()
            .set_modified(
                std::time::SystemTime::now() - std::time::Duration::from_secs(100 * 86_400),
            )
            .unwrap();
        lock(&st.acc).update_metrics(
            vec![MetricPoint {
                project: None,
                name: "cost.usage".into(),
                value: 0.5,
                session_id: "live".into(),
                series: vec![],
                delta: true,
            }],
            now,
        );
        renew_index(&st);
        sweep(&st);
        let map = SessionIndex::new(dir.path().to_path_buf()).load();
        assert!(!archive.exists(), "the expired starts are gone");
        assert_eq!(
            map.get("live").map(|r| r.project_label.as_str()),
            Some("live")
        );
        assert!(!map.contains_key("quiet"), "a quiet session expires");
    }

    #[test]
    fn the_sweep_runs_once_its_interval_has_passed_or_the_clock_stepped_back() {
        assert!(!sweep_due(1_000, 1_000, 86_400));
        assert!(sweep_due(1_000 + 86_400, 1_000, 86_400));
        assert!(
            sweep_due(1_000, 1_000 + 365 * 86_400, 86_400),
            "a clock corrected back by a year does not stop the sweep for a year"
        );
    }

    #[test]
    fn a_cost_row_keeps_its_project_once_the_index_forgets_its_session() {
        // Every flush recomputes every session the receiver holds. `kept` loses its index lines
        // while its cost row is still retained; `moved` resumes outside any repository.
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let st = test_state(dir.path());
        let index = SessionIndex::new(dir.path().to_path_buf());
        let a = hatel_core::ProjectRef {
            key: "/k/a".into(),
            label: "a".into(),
        };
        index.record("kept", Some(&a), 1 << 20);
        index.record("moved", Some(&a), 1 << 20);
        let heard = |sid: &str| MetricPoint {
            project: None,
            name: "cost.usage".into(),
            value: 0.5,
            session_id: sid.into(),
            series: vec![],
            delta: true,
        };
        lock(&st.acc).update_metrics(vec![heard("kept"), heard("moved")], jiff::Timestamp::now());
        persist_cost(&st);
        std::fs::remove_file(dir.path().join("session_index.jsonl")).unwrap();
        index.record("moved", None, 1 << 20);
        persist_cost(&st);
        let project = |sid: &str| {
            cost::read_snapshot(dir.path())
                .unwrap()
                .into_iter()
                .find(|r| r.session_id == sid)
                .map(|r| r.project)
        };
        assert_eq!(project("kept").as_deref(), Some("a"));
        assert_eq!(project("moved").as_deref(), Some(""));
    }

    #[test]
    fn a_sweep_forgets_a_session_past_retention_so_its_return_counts_anew() {
        // S1 was persisted by an earlier run and last heard by this one, both past the 90-day
        // horizon. Once the sweep expires its row, a point it sends again is all it counts: no
        // earlier total comes back from the baseline, from this run's memory, or from disk.
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let long_ago = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * 100);
        let mut earlier = cost::Snapshot::load(dir.path()).unwrap();
        earlier
            .record([CostRow {
                session_id: "S1".into(),
                tokens: 500,
                ts: long_ago.to_string(),
                ..CostRow::default()
            }])
            .unwrap();
        let st = test_state(dir.path());
        let tokens = |value: f64, at: jiff::Timestamp| {
            lock(&st.acc).update_metrics(
                vec![MetricPoint {
                    project: None,
                    name: "token.usage".into(),
                    value,
                    session_id: "S1".into(),
                    series: vec![],
                    delta: true,
                }],
                at,
            );
        };
        tokens(10.0, long_ago);
        sweep(&st);
        assert!(
            cost::read_snapshot(dir.path()).unwrap().is_empty(),
            "the expired row is gone"
        );
        tokens(7.0, jiff::Timestamp::now());
        persist_cost(&st);
        let rows = cost::read_snapshot(dir.path()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tokens, 7);
    }

    #[test]
    fn a_session_heard_past_the_horizon_of_its_baseline_keeps_its_earlier_total() {
        // This receiver loaded S1's row 100 days ago, when it was fresh, and has heard S1 since.
        // The flush dates the row by that, so the sweep keeps it, and with it what S1 counted
        // before this receiver started.
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let long_ago = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * 100);
        let mut earlier = cost::Snapshot::load(dir.path()).unwrap();
        earlier
            .record([CostRow {
                session_id: "S1".into(),
                tokens: 500,
                ts: long_ago.to_string(),
                ..CostRow::default()
            }])
            .unwrap();
        let st = test_state(dir.path());
        let tokens = |value: f64| {
            lock(&st.acc).update_metrics(
                vec![MetricPoint {
                    project: None,
                    name: "token.usage".into(),
                    value,
                    session_id: "S1".into(),
                    series: vec![],
                    delta: true,
                }],
                jiff::Timestamp::now(),
            );
            persist_cost(&st);
        };
        tokens(7.0);
        sweep(&st);
        tokens(3.0);
        let rows = cost::read_snapshot(dir.path()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tokens, 510);
    }

    #[test]
    fn the_horizon_is_the_longer_of_the_running_retention_and_the_files_now() {
        let dir = tempfile::tempdir().unwrap();
        let running = test_state(dir.path()).cfg;
        let file = dir.path().join("config.toml");
        let days = |text: &str| {
            std::fs::write(&file, text).unwrap();
            horizon(&running, Some(&file), |_| None).map(|cfg| cfg.retention_days)
        };
        assert_eq!(days("[storage]\nretention_days = 365\n").unwrap(), 365);
        assert_eq!(
            days("[storage]\nretention_days = 30\n").unwrap(),
            90,
            "a shorter retention waits for the restart"
        );
        assert!(days("[storage\n").is_err());
        let tool_days = |text: &str| {
            std::fs::write(&file, text).unwrap();
            horizon(&running, Some(&file), |_| None)
                .unwrap()
                .retention_days_for("tool")
        };
        assert_eq!(
            tool_days("[storage.kinds.tool]\nretention_days = 365\n"),
            365
        );
        assert_eq!(
            tool_days("[storage.kinds.tool]\nretention_days = 7\n"),
            90,
            "a Kind's shorter retention waits for the restart too"
        );
        std::fs::write(
            &file,
            "[storage]\nstate_dir = \"/elsewhere\"\nretention_days = 365\n",
        )
        .unwrap();
        let moved = horizon(&running, Some(&file), |_| None).unwrap();
        assert_eq!(
            moved.state_dir, running.state_dir,
            "the store stays the receiver's"
        );
    }

    #[test]
    fn a_sweep_or_a_stop_deletes_nothing_the_file_now_keeps_or_cannot_say() {
        let dir = tempfile::tempdir().unwrap();
        let long_ago = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * 100);
        cost::Snapshot::load(dir.path())
            .unwrap()
            .record([CostRow {
                session_id: "S1".into(),
                tokens: 500,
                ts: long_ago.to_string(),
                ..CostRow::default()
            }])
            .unwrap();
        let st = test_state(dir.path());
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[storage]\nretention_days = 365\n").unwrap();
        sweep(&st);
        assert_eq!(
            cost::read_snapshot(dir.path()).unwrap().len(),
            1,
            "the file keeps a year"
        );
        std::fs::write(&config, "[storage\n").unwrap();
        sweep(&st);
        flush_on_stop(&st);
        assert_eq!(
            cost::read_snapshot(dir.path()).unwrap().len(),
            1,
            "a file that cannot be read deletes nothing"
        );
        std::fs::remove_file(&config).unwrap();
        sweep(&st);
        assert!(
            cost::read_snapshot(dir.path()).unwrap().is_empty(),
            "the running 90 days apply once the file keeps no longer"
        );
    }

    #[test]
    fn a_stopped_receiver_leaves_every_row_in_the_snapshot_file() {
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let st = test_state(dir.path());
        lock(&st.acc).update_metrics(
            vec![MetricPoint {
                project: None,
                name: "token.usage".into(),
                value: 7.0,
                session_id: "S1".into(),
                series: vec![],
                delta: true,
            }],
            jiff::Timestamp::now(),
        );
        flush_on_stop(&st);
        assert!(!dir.path().join("cost_changes.jsonl").exists());
        let snapshot = std::fs::read_to_string(dir.path().join("cost_snapshot.jsonl")).unwrap();
        let rows: Vec<CostRow> = snapshot
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].session_id.as_str(), rows[0].tokens), ("S1", 7));
    }

    #[test]
    fn a_store_that_stays_unwritable_is_noted_through_its_throttle_and_retried() {
        // A non-empty directory where the changes file goes makes its rename fail, whoever runs.
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let changes = dir.path().join("cost_changes.jsonl");
        let st = test_state(dir.path());
        std::fs::create_dir_all(changes.join("blocker")).unwrap();
        lock(&st.acc).update_metrics(
            vec![MetricPoint {
                project: None,
                name: "cost.usage".into(),
                value: 0.5,
                session_id: "S1".into(),
                series: vec![],
                delta: true,
            }],
            jiff::Timestamp::now(),
        );
        persist_cost(&st);
        persist_cost(&st);
        assert_eq!(st.failed_writes.cost.count(), 2);
        std::fs::remove_dir_all(&changes).unwrap();
        persist_cost(&st);
        assert!(changes.is_file());
    }

    #[tokio::test]
    async fn an_unreadable_baseline_is_reported_and_never_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("cost_snapshot.jsonl");
        let original = "invalid snapshot\n";
        std::fs::write(&path, original).unwrap();
        let st = test_state(dir.path());
        let health = identity(State(st.clone())).await.0;
        assert!(health.cost_error.is_some());
        sweep(&st);
        flush_on_stop(&st);
        assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        assert!(!dir.path().join("cost_changes.jsonl").exists());
        assert!(lock(&st.costs).is_err());
    }

    #[test]
    fn a_stopping_receiver_reports_every_tally_its_throttles_hold_back() {
        let dir = tempfile::tempdir().unwrap();
        let st = test_state(dir.path());
        let now = Instant::now();
        let throttles = [
            &st.undecodable.metrics,
            &st.undecodable.logs,
            &st.failed_writes.cost,
            &st.failed_writes.index,
        ];
        for t in throttles {
            t.occur(now);
            t.occur(now);
        }
        note_tallies(&st, Tally::Stopping);
        for t in throttles {
            assert_eq!(t.tally(Tally::Stopping), None, "already reported");
        }
    }

    #[test]
    fn a_flush_in_which_no_session_changed_writes_nothing() {
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let st = test_state(dir.path());
        lock(&st.acc).update_metrics(
            vec![MetricPoint {
                project: None,
                name: "cost.usage".into(),
                value: 0.5,
                session_id: "S1".into(),
                series: vec![],
                delta: true,
            }],
            jiff::Timestamp::now(),
        );
        persist_cost(&st);
        let changes = dir.path().join("cost_changes.jsonl");
        std::fs::remove_file(&changes).unwrap();
        persist_cost(&st);
        assert!(!changes.exists());
    }

    #[test]
    fn a_flush_dates_each_session_by_when_it_was_last_heard_from() {
        // Every flush recomputes every session the receiver holds. Were a row dated by the flush, a
        // session silent for weeks would sit inside every report period and never expire.
        use crate::claude::decode::MetricPoint;

        let dir = tempfile::tempdir().unwrap();
        let st = test_state(dir.path());
        let heard = jiff::Timestamp::now() - jiff::SignedDuration::from_hours(24 * 5);
        lock(&st.acc).update_metrics(
            vec![MetricPoint {
                project: None,
                name: "cost.usage".into(),
                value: 0.5,
                session_id: "S1".into(),
                series: vec![],
                delta: true,
            }],
            heard,
        );
        persist_cost(&st);
        persist_cost(&st);
        let rows = cost::read_snapshot(&st.cfg.state_dir).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].ts, heard.to_string());
    }
    #[test]
    fn native_repository_identity_keeps_same_named_repositories_apart_without_a_hook() {
        let home = tempfile::tempdir().unwrap();
        let state = test_state(home.path());
        let body = serde_json::json!({"resourceMetrics":[
            {"resource":{"attributes":[{"key":"vcs.repository.url.full","value":{"stringValue":"https://example.com/a/repo"}},{"key":"vcs.repository.name","value":{"stringValue":"repo"}}]},"scopeMetrics":[{"metrics":[{"name":"claude_code.cost.usage","sum":{"aggregationTemporality":1,"dataPoints":[{"attributes":[{"key":"session.id","value":{"stringValue":"one"}}],"asDouble":1.0}]}}]}]},
            {"resource":{"attributes":[{"key":"vcs.repository.url.full","value":{"stringValue":"https://example.com/b/repo"}},{"key":"vcs.repository.name","value":{"stringValue":"repo"}}]},"scopeMetrics":[{"metrics":[{"name":"claude_code.cost.usage","sum":{"aggregationTemporality":1,"dataPoints":[{"attributes":[{"key":"session.id","value":{"stringValue":"two"}}],"asDouble":2.0}]}}]}]}
        ]});
        let points = parse_metrics(&serde_json::to_vec(&body).unwrap(), &state.tracked).unwrap();
        lock(&state.acc).update_metrics(points, jiff::Timestamp::now());
        persist_cost(&state);
        let rows = cost::read_snapshot(home.path()).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.project == "repo"));
        assert_ne!(rows[0].project_key, rows[1].project_key);
        assert_eq!(hatel_core::report::cost_by_project(&rows).len(), 2);
        assert!(
            rows.iter()
                .all(|r| r.observed_metrics.as_ref().unwrap().contains("cost.usage"))
        );
    }

    #[tokio::test]
    async fn malformed_json_is_rejected_before_it_can_enter_a_forwarding_queue() {
        let home = tempfile::tempdir().unwrap();
        let state = test_state(home.path());
        let permit = IngestPermit(state.ingest_slots.clone().acquire_owned().await.unwrap());
        let response = ingest_metrics(
            State(state),
            permit,
            HeaderMap::new(),
            Bytes::from_static(b"{bad"),
        )
        .await;
        assert_eq!(response.0, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn traces_are_accepted_only_while_a_destination_relays_them() {
        let home = tempfile::tempdir().unwrap();
        let mut state = test_state(home.path());
        let spans = Bytes::from_static(br#"{"resourceSpans":[]}"#);
        let permit =
            || async { IngestPermit(state.ingest_slots.clone().acquire_owned().await.unwrap()) };
        let refused = ingest_traces(
            State(state.clone()),
            permit().await,
            HeaderMap::new(),
            spans.clone(),
        )
        .await;
        assert_eq!(refused.0, StatusCode::NOT_IMPLEMENTED);

        let path = home.path().join("config.toml");
        std::fs::write(
            &path,
            "[[export]]\nendpoint='http://127.0.0.1:9'\nmode='raw'\nsignals=['traces']\n",
        )
        .unwrap();
        let config = ExportConfig::from_settings(&Settings::read(&path).unwrap()).unwrap();
        let (exporter, drain) = Exporter::spawn(config.targets, home.path().to_path_buf());
        state.exporter = Some(exporter);
        let accepted = ingest_traces(
            State(state.clone()),
            permit().await,
            HeaderMap::new(),
            spans,
        )
        .await;
        assert_eq!(accepted.0, StatusCode::OK);
        drain.abort();
    }
}
