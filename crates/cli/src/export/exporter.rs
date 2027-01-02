//! Bounded native OTLP forwarding with one independent queue and worker per destination.
//! Native batches remain best-effort without retries; local records use the durable outbox.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;

use hatel_core::{ExportMode, ExportTarget, OtlpSignal, SessionIndexCache};

use super::client::Egress;
use super::transform::{attribute_values, enrich};
use crate::claude::{SESSION_ID, USER_EMAIL};
use crate::throttle::{Tally, Throttle};

/// Queue depth (slot backstop) before new batches are dropped. The memory bound is `MAX_QUEUED_BYTES`
/// below; this caps slot count so the channel itself stays small.
const EXPORT_QUEUE_CAP: usize = 1024;
/// Memory ceiling for queued bodies — the queue is bounded by *bytes*, not just slot count, so a
/// dead downstream can't accumulate unbounded memory even if individual bodies are large.
const MAX_QUEUED_BYTES: usize = 256 * 1024 * 1024;
/// Per-request timeout when a target doesn't set one.
const DEFAULT_TIMEOUT_MS: u64 = 5_000;
/// Cap on bodies parked awaiting a session-index catch-up (see `Deferred`). Their bytes stay
/// reserved in `queued_bytes`, so memory is doubly bounded; `DEFER_TIMEOUT` bounds how long a
/// slot can stay held, so a never-indexed session can't monopolize the park list.
const MAX_DEFERRED: usize = 64;
/// How long a deferred body waits for *its own* sessions to reach the index before it is dropped
/// for the filtered destinations. The race it absorbs (an OTLP batch beating the SessionStart
/// hook's index append) resolves in seconds; minutes is generous, and past that the session is
/// evidently never going to be indexed (it predates the wiring). Egress privacy outranks delivery,
/// so an unresolved body fails closed.
const DEFER_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// One received body queued for forwarding. `content_type`/`content_encoding` are the inbound
/// headers, preserved for raw forwarding (so a compressed or protobuf tee stays byte-faithful);
/// enriched re-sends uncompressed `application/json`.
#[derive(Clone)]
struct Outbound {
    signal: OtlpSignal,
    body: Bytes,
    content_type: Option<String>,
    content_encoding: Option<String>,
}

/// A cheap-clone handle: enqueue bodies and signal drain. Cloned into the receiver's request
/// state; dropping all clones (or calling `shutdown`) ends the drain task.
#[derive(Clone)]
pub struct Exporter {
    routes: Vec<Route>,
    tallies: Arc<Tallies>,
    shutdown: Arc<Notify>,
}

#[derive(Clone)]
struct Route {
    tx: mpsc::Sender<Outbound>,
    queued_bytes: Arc<AtomicUsize>,
    signals: BTreeSet<OtlpSignal>,
}

impl Exporter {
    /// Build the client, channel, and drain task. Returns the handle plus the task's
    /// `JoinHandle` so the receiver can await a bounded drain on shutdown.
    #[cfg(test)]
    pub fn spawn(targets: Vec<ExportTarget>, state_dir: PathBuf) -> (Exporter, JoinHandle<()>) {
        Self::spawn_with_policy(targets, state_dir, None)
    }

    pub fn spawn_with_policy(
        targets: Vec<ExportTarget>,
        state_dir: PathBuf,
        policy_file: Option<PathBuf>,
    ) -> (Exporter, JoinHandle<()>) {
        let shutdown = Arc::new(Notify::new());
        let tallies = Arc::new(Tallies::new(&targets));
        let mut routes = Vec::new();
        let mut stops = Vec::new();
        let mut tasks = tokio::task::JoinSet::new();
        for target in targets.into_iter().filter(|t| !t.signals.is_empty()) {
            let (tx, rx) = mpsc::channel(EXPORT_QUEUE_CAP);
            let queued_bytes = Arc::new(AtomicUsize::new(0));
            let stopped = Arc::new(Notify::new());
            routes.push(Route {
                tx,
                queued_bytes: queued_bytes.clone(),
                signals: target.signals.clone(),
            });
            let mut worker = Worker::new(vec![target], state_dir.clone(), queued_bytes);
            worker.tallies = tallies.clone();
            worker.policy = policy_file.clone().map(|path| {
                (
                    path,
                    worker.targets.iter().map(|t| t.endpoint.clone()).collect(),
                )
            });
            tasks.spawn(worker.run(rx, stopped.clone()));
            stops.push(stopped);
        }
        let stop = shutdown.clone();
        let handle = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = stop.notified() => { for stopped in &stops { stopped.notify_one(); } break; },
                    Some(_) = tasks.join_next(), if !tasks.is_empty() => { if tasks.is_empty() { return; } },
                    else => return,
                }
            }
            while tasks.join_next().await.is_some() {}
        });
        (
            Exporter {
                routes,
                tallies,
                shutdown,
            },
            handle,
        )
    }

    /// Queue a received body for all destinations — non-blocking. A full queue (by slot count or
    /// memory) drops the batch and counts it: a permanent downstream undercount, surfaced to
    /// stderr, never a blocked tool call.
    pub fn enqueue(
        &self,
        signal: OtlpSignal,
        body: Bytes,
        content_type: Option<String>,
        content_encoding: Option<String>,
    ) {
        let per_target_bytes = MAX_QUEUED_BYTES / self.routes.len().max(1);
        let out = Outbound {
            signal,
            body,
            content_type,
            content_encoding,
        };
        for route in self.routes.iter().filter(|r| r.signals.contains(&signal)) {
            let len = out.body.len();
            let reserved =
                route
                    .queued_bytes
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        (cur.saturating_add(len) <= per_target_bytes).then(|| cur + len)
                    });
            if reserved.is_err() {
                self.record_drop();
                continue;
            }
            if route.tx.try_send(out.clone()).is_err() {
                route.queued_bytes.fetch_sub(len, Ordering::Relaxed);
                self.record_drop();
            }
        }
    }

    /// Whether some destination takes `signal` from the native stream.
    pub fn forwards(&self, signal: OtlpSignal) -> bool {
        self.routes.iter().any(|r| r.signals.contains(&signal))
    }

    fn record_drop(&self) {
        if let Some(count) = self.tallies.queue_full.occur(Instant::now()) {
            note_queue_full(count);
        }
    }

    /// Report what the export throttles hold back, per `when` — the receiver's to call: on each
    /// flush, and once the drain has finished or been given up on, when the drain task may be gone.
    pub fn note_tally(&self, when: Tally) {
        let tallies = &self.tallies;
        if let Some(count) = tallies.queue_full.tally(when) {
            note_queue_full(count);
        }
        for (endpoint, destination) in &tallies.destinations {
            if let Some(count) = destination.unknown_session.tally(when) {
                note_unknown_session(endpoint, count);
            }
            if let Some(count) = destination.failed.tally(when) {
                eprintln!("hatel: export to {endpoint}: {count} failed delivery(ies) so far");
            }
        }
    }

    /// What forwarding has done since the receiver started, for `/healthz`.
    pub fn forwarding(&self) -> crate::receiver::Forwarding {
        let tallies = &self.tallies;
        let mut destinations: Vec<_> = tallies
            .destinations
            .iter()
            .map(|(endpoint, d)| crate::receiver::ForwardingDestination {
                endpoint: endpoint.clone(),
                delivered: d.delivered.load(Ordering::Relaxed),
                failed: d.failed.count(),
                last_failure: d
                    .last_failure
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
                withheld: crate::receiver::Withheld {
                    project: d.other_project.load(Ordering::Relaxed),
                    account: d.other_account.load(Ordering::Relaxed),
                    unknown_session: d.unknown_session.count(),
                },
            })
            .collect();
        destinations.sort_by(|a, b| a.endpoint.cmp(&b.endpoint));
        crate::receiver::Forwarding {
            destinations,
            dropped_queue_full: tallies.queue_full.count(),
        }
    }

    /// Tell the drain task to flush what's queued and exit. Pair with awaiting the `JoinHandle`
    /// under a timeout so a dead downstream can't hang shutdown.
    pub fn shutdown(&self) {
        self.shutdown.notify_one();
    }
}

/// Every repeated export condition, shared by the handle and the drain task, so the receiver can
/// report what they hold back after a drain it gave up on.
#[derive(Default)]
struct Tallies {
    /// Batches dropped because the queue was full.
    queue_full: Throttle,
    /// What each destination's forwarding has come to, by endpoint — built from the destinations up
    /// front, so the handle and the drain task share it without another lock.
    destinations: HashMap<String, DestinationTally>,
}

impl Tallies {
    fn new(targets: &[ExportTarget]) -> Self {
        Tallies {
            destinations: targets
                .iter()
                .map(|t| (t.endpoint.clone(), DestinationTally::default()))
                .collect(),
            ..Tallies::default()
        }
    }
}

/// What became of one destination's batches since the receiver started. Native forwarding does not
/// retry, so a failed batch never reached the destination. The other counts are
/// [`crate::receiver::Withheld`]'s.
#[derive(Default)]
struct DestinationTally {
    delivered: AtomicU64,
    failed: Throttle,
    last_failure: Mutex<Option<String>>,
    other_project: AtomicU64,
    other_account: AtomicU64,
    unknown_session: Throttle,
}

/// An error with every cause beneath it. A request error's own message names only the request; what
/// failed (name resolution, a connect timeout, a certificate) is in its sources.
fn causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause = cause.to_string();
        if !text.contains(&cause) {
            text.push_str(": ");
            text.push_str(&cause);
        }
        source = source.and_then(std::error::Error::source);
    }
    text
}

/// Resolution of a batch's project set, for project-filtered destinations.
#[derive(Debug)]
enum BatchProjects {
    /// Every `session.id` in the body resolved to a project.
    Resolved(BTreeSet<(String, String)>),
    /// The body carries session ids but the listed ones aren't in the index yet — the
    /// SessionStart hook's index append may simply not have landed, so the batch is worth
    /// parking until *those* sessions appear rather than dropping it forever.
    Unindexed(BTreeSet<String>),
    /// Structurally unattributable — not JSON, or no `session.id` anywhere. No index catch-up
    /// can resolve it, so a filtered destination fails closed immediately.
    Unattributable,
}

/// One body parked because a `session.id` it carries wasn't in the index yet. Its bytes stay
/// reserved in `queued_bytes` until it is finally forwarded or dropped.
struct Deferred {
    out: Outbound,
    /// The session ids that failed to resolve at deferral time. The body is forwarded once ALL
    /// of them have reached the index — an unrelated session's append releases nothing — and is
    /// dropped (fail closed, counted) once `DEFER_TIMEOUT` passes without them, or on the
    /// shutdown pass.
    missing: BTreeSet<String>,
    /// On tokio's clock, so the run loop can sleep precisely until the earliest deadline and
    /// tests can drive the timeout deterministically with a paused clock.
    deferred_at: tokio::time::Instant,
}

/// Which destinations a forwarding pass addresses. A fresh, fully-resolved body goes to every
/// target (`All`); a body parked while its session was unindexed reaches the unfiltered targets
/// immediately (`UnfilteredOnly`) and its retry then addresses only the filtered ones
/// (`FilteredOnly`) — so no target ever receives the same body twice.
#[derive(Clone, Copy)]
enum TargetSet {
    All,
    UnfilteredOnly,
    FilteredOnly,
}

struct Worker {
    policy: Option<(PathBuf, BTreeSet<String>)>,
    targets: Vec<ExportTarget>,
    client: Egress,
    index: SessionIndexCache,
    queued_bytes: Arc<AtomicUsize>,
    /// Whether any target enriches or filters by project — both need the session→project map, so
    /// either gates the per-batch index refresh; a config with neither does no session-index I/O.
    index_needed: bool,
    /// Endpoints whose enrich-skip has already been logged, so a steady non-JSON stream warns once
    /// per destination rather than once per batch.
    enrich_skip_warned: HashSet<String>,
    /// Bodies awaiting their sessions' index arrival before the filtered targets can have them —
    /// each forwarded once its `missing` set resolves, or dropped at its deadline (see `Deferred`).
    deferred: Vec<Deferred>,
    /// The repeated conditions it meets, shared with the handle.
    tallies: Arc<Tallies>,
}

impl Worker {
    fn new(targets: Vec<ExportTarget>, state_dir: PathBuf, queued_bytes: Arc<AtomicUsize>) -> Self {
        // The only way this fails is a broken TLS backend (the rustls provider is compiled in), so
        // a fallback `Client::new()` would fail identically — fail loud instead of pretending.
        let client = Egress::new().expect("reqwest client (rustls) initialises");
        let index_needed = targets
            .iter()
            .any(|t| t.mode == ExportMode::Enriched || t.projects.is_filtered());
        Worker {
            policy: None,
            client,
            index: SessionIndexCache::new(state_dir),
            queued_bytes,
            index_needed,
            enrich_skip_warned: HashSet::new(),
            deferred: Vec::new(),
            tallies: Arc::new(Tallies::new(&targets)),
            targets,
        }
    }

    async fn run(mut self, mut rx: mpsc::Receiver<Outbound>, shutdown: Arc<Notify>) {
        loop {
            // Wake at the earliest park deadline even with no inbound traffic — a timed-out
            // parked body's reserved bytes must not hold the queue budget hostage on an idle
            // stream. No deadline (nothing parked) sleeps forever; no polling either way.
            let deadline = self
                .deferred
                .iter()
                .map(|d| d.deferred_at + DEFER_TIMEOUT)
                .min();
            tokio::select! {
                msg = rx.recv() => match msg {
                    Some(out) => self.handle(out).await,
                    None => break, // all senders dropped
                },
                _ = shutdown.notified() => break,
                _ = async {
                    match deadline {
                        Some(at) => tokio::time::sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if self.index_needed {
                        self.index.refresh();
                    }
                    self.retry_deferred(false).await;
                }
            }
        }
        // Drain whatever is already queued before exiting (the caller bounds total time).
        while let Ok(out) = rx.try_recv() {
            self.handle(out).await;
        }
        // Final disposition for parked bodies: one last look at the index, then forward or fail
        // closed — nothing stays parked past shutdown.
        if self.index_needed {
            self.index.refresh();
        }
        self.retry_deferred(true).await;
    }

    /// Process one queued body: refresh the index, retry anything parked against an older index,
    /// then forward this body — parking it instead when a filtered destination needs a project the
    /// index doesn't know *yet*. Bytes are released only on final disposition (forwarded/dropped),
    /// never while parked, so the queue's memory ceiling stays a hard bound.
    async fn handle(&mut self, out: Outbound) {
        if let Some((path, endpoints)) = &self.policy {
            match hatel_core::Settings::read(path)
                .and_then(|s| hatel_core::ExportConfig::from_settings(&s))
            {
                Ok(config) => {
                    self.targets = config
                        .targets
                        .into_iter()
                        .filter(|t| endpoints.contains(&t.endpoint))
                        .collect()
                }
                Err(error) => {
                    self.targets.clear();
                    if self.enrich_skip_warned.insert("policy".into()) {
                        eprintln!("hatel: native forwarding stopped: {error}");
                    }
                }
            }
            self.index_needed = self
                .targets
                .iter()
                .any(|t| t.mode == ExportMode::Enriched || t.projects.is_filtered());
        }
        // Refresh the session→project map only when something actually enriches or filters, and
        // only when the index file changed since last load (mtime-gated) — no per-batch file read,
        // no read storm on a session that never appears in the index.
        if self.index_needed {
            self.index.refresh();
        }
        self.retry_deferred(false).await;
        if !self.targets.iter().any(|t| t.projects.is_filtered()) {
            self.forward(&out, TargetSet::All, None).await;
            self.release(&out);
            return;
        }
        match self.resolve_batch_projects(&out.body, out.signal) {
            BatchProjects::Resolved(projects) => {
                self.forward(&out, TargetSet::All, Some(&projects)).await;
                self.release(&out);
            }
            BatchProjects::Unindexed(missing) if self.deferred.len() < MAX_DEFERRED => {
                // The OTLP batch raced the SessionStart hook's index append. The unfiltered
                // targets get the body now; the filtered pass is parked until the missing
                // sessions reach the index, instead of being dropped forever.
                self.forward(&out, TargetSet::UnfilteredOnly, None).await;
                self.deferred.push(Deferred {
                    out,
                    missing,
                    deferred_at: tokio::time::Instant::now(),
                });
            }
            BatchProjects::Unindexed(_) => {
                // Park list full — fail closed for the filtered targets, visibly.
                self.forward(&out, TargetSet::UnfilteredOnly, None).await;
                self.withhold_unknown_session();
                self.release(&out);
            }
            BatchProjects::Unattributable => {
                // Not JSON, or no session.id anywhere — no index catch-up can change that, so the
                // filtered targets fail closed now (`doctor` explains a wrong-protocol setup).
                self.forward(&out, TargetSet::UnfilteredOnly, None).await;
                self.withhold_other_project();
                self.release(&out);
            }
        }
    }

    /// Dispose of parked bodies whose wait is over. A body is resolved and forwarded once ALL of
    /// its missing sessions have reached the index — an unrelated session's append never burns
    /// its chance — and is dropped for the filtered targets (fail closed, counted) once
    /// `DEFER_TIMEOUT` passes without them, or unconditionally on the shutdown `final_pass`.
    /// Everything else stays parked, bytes still reserved.
    async fn retry_deferred(&mut self, final_pass: bool) {
        if self.deferred.is_empty() {
            return;
        }
        for d in std::mem::take(&mut self.deferred) {
            let ready = d.missing.iter().all(|sid| self.index.contains(sid));
            if !final_pass && !ready && d.deferred_at.elapsed() < DEFER_TIMEOUT {
                self.deferred.push(d);
                continue;
            }
            match self.resolve_batch_projects(&d.out.body, d.out.signal) {
                BatchProjects::Resolved(projects) => {
                    self.forward(&d.out, TargetSet::FilteredOnly, Some(&projects))
                        .await;
                }
                BatchProjects::Unindexed(_) => self.withhold_unknown_session(),
                BatchProjects::Unattributable => self.withhold_other_project(),
            }
            self.release(&d.out);
        }
    }

    /// Release a body's bytes from the queue's memory accounting — called exactly once per body,
    /// at its final disposition.
    fn release(&self, out: &Outbound) {
        self.queued_bytes
            .fetch_sub(out.body.len(), Ordering::Relaxed);
    }

    fn project_filtered(&self) -> impl Iterator<Item = (&str, &DestinationTally)> {
        self.targets
            .iter()
            .filter(|t| t.projects.is_filtered())
            .map(|t| (t.endpoint.as_str(), &self.tallies.destinations[&t.endpoint]))
    }

    /// Count a batch whose session never made it into the index, noted through
    /// [`crate::throttle`] like `record_drop`.
    fn withhold_unknown_session(&self) {
        for (endpoint, destination) in self.project_filtered() {
            if let Some(count) = destination.unknown_session.occur(Instant::now()) {
                note_unknown_session(endpoint, count);
            }
        }
    }

    fn withhold_other_project(&self) {
        for (_, destination) in self.project_filtered() {
            destination.other_project.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Forward one body to the destinations selected by `set`. `projects` is the batch's resolved
    /// project set; a project-filtered destination forwards only when every project passes its
    /// filter and fails closed when the set is absent. Accounts need no resolution: an
    /// account-filtered destination reads them from the body, and forwards only when every record
    /// names a listed account.
    async fn forward(
        &mut self,
        out: &Outbound,
        set: TargetSet,
        projects: Option<&BTreeSet<(String, String)>>,
    ) {
        // Disjoint field borrows: the loop reads targets/client/index and mutates the warned set.
        let policy = self.policy.as_ref().map(|(path, _)| {
            hatel_core::Settings::read(path)
                .and_then(|s| hatel_core::ExportConfig::from_settings(&s))
        });
        if matches!(&policy, Some(Err(_))) {
            return;
        }
        let native = crate::claude::decode::repository_projects(&out.body, out.signal).ok();
        let index = &self.index;
        let client = &self.client;
        let targets = &self.targets;
        let warned = &mut self.enrich_skip_warned;
        let destinations = &self.tallies.destinations;
        // The enriched body is identical for every enriched target — the project label is resolved
        // from the index, not the target — so it is built at most once per forward and reused.
        let mut enriched: Option<Result<Bytes, String>> = None;
        let mut accounts: Option<Option<BTreeSet<String>>> = None;
        for original in targets {
            let target = if let Some(Ok(policy)) = &policy {
                let Some(target) = policy
                    .targets
                    .iter()
                    .find(|t| t.endpoint == original.endpoint)
                else {
                    continue;
                };
                target
            } else {
                original
            };
            if !target.signals.contains(&out.signal) {
                continue;
            }
            let filtered = target.projects.is_filtered();
            let addressed = match set {
                TargetSet::All => true,
                TargetSet::UnfilteredOnly => !filtered,
                TargetSet::FilteredOnly => filtered,
            };
            if !addressed {
                continue;
            }
            let destination = &destinations[&target.endpoint];
            if filtered {
                let allowed = projects.is_some_and(|ps| {
                    ps.iter()
                        .all(|(label, key)| target.projects.allows(label, key))
                });
                if !allowed {
                    // project not allowed here, or undeterminable → fail closed
                    destination.other_project.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            if target.accounts.is_filtered() {
                let emails = accounts
                    .get_or_insert_with(|| attribute_values(&out.body, out.signal, USER_EMAIL));
                let allowed = emails
                    .as_ref()
                    .is_some_and(|emails| emails.iter().all(|e| target.accounts.allows(e)));
                if !allowed {
                    // account not allowed here, or a record names none → fail closed
                    destination.other_account.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
            }
            let url = format!("{}{}", target.endpoint, out.signal.path());
            // (payload, content-type, content-encoding-to-forward)
            let prepared: Option<(reqwest::Body, &str, Option<&str>)> = match target.mode {
                ExportMode::Raw => Some((
                    out.body.clone().into(),
                    out.content_type.as_deref().unwrap_or("application/json"),
                    out.content_encoding.as_deref(),
                )),
                ExportMode::Enriched => {
                    let body = enriched.get_or_insert_with(|| {
                        let resolve = |sid: &str| {
                            index.label(sid).or_else(|| {
                                if index.contains(sid) {
                                    None
                                } else {
                                    native
                                        .as_ref()
                                        .and_then(|projects| projects.get(sid))
                                        .map(|p| p.label.clone())
                                }
                            })
                        };
                        enrich(&out.body, out.signal, &resolve).map(Bytes::from)
                    });
                    match body {
                        // Enriched output is freshly serialized JSON — no inbound encoding carries over.
                        Ok(bytes) => Some((bytes.clone().into(), "application/json", None)),
                        Err(e) => {
                            // Can't enrich (e.g. the inbound body isn't JSON). Skip this
                            // destination — never forward a non-enriched stream in its place. Warn
                            // once per endpoint so a steady non-JSON stream doesn't spam stderr.
                            if warned.insert(target.endpoint.clone()) {
                                eprintln!(
                                    "hatel: export enrich failed for {} ({e}) — skipping its batches \
                                     (enriched needs http/json; see `hatel doctor`)",
                                    target.endpoint
                                );
                            }
                            None
                        }
                    }
                }
            };
            let Some((payload, content_type, content_encoding)) = prepared else {
                continue;
            };
            let timeout = Duration::from_millis(target.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS));
            let mut req = client
                .post(&url)
                .header(reqwest::header::CONTENT_TYPE, content_type)
                .timeout(timeout)
                .body(payload);
            if let Some(enc) = content_encoding {
                req = req.header(reqwest::header::CONTENT_ENCODING, enc);
            }
            for (k, v) in &target.headers {
                req = req.header(k, v);
            }
            let failure = match req.send().await {
                Ok(resp) if resp.status().is_success() => {
                    destination.delivered.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                Ok(resp) => format!("returned {}", resp.status()),
                Err(e) => format!("failed: {}", causes(&e)),
            };
            *destination
                .last_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner) = Some(failure.clone());
            if let Some(count) = destination.failed.occur(Instant::now()) {
                eprintln!(
                    "hatel: export to {} {failure} ({count} failed delivery(ies) so far)",
                    target.endpoint
                );
            }
        }
    }

    /// The `(label, key)` of every project a batch belongs to, for project-filtered destinations.
    /// `Resolved` only when every `session.id` in the body carries a project; the two failure
    /// shapes are kept distinct because they behave differently — `Unindexed` (sessions not in the
    /// index *yet*, all of them listed) earns a park until those sessions appear, while
    /// `Unattributable` (not JSON, no `session.id` at all, or a session the index has already
    /// decided has no project) fails closed immediately, since no wait can change the answer.
    /// Resolution is over the `session.id`s actually present; in practice every Claude Code
    /// datapoint carries one and a single export body is a single session, so the set is one
    /// project the filter then accepts or rejects.
    fn resolve_batch_projects(&self, body: &[u8], signal: OtlpSignal) -> BatchProjects {
        let Some(ids) = attribute_values(body, signal, SESSION_ID) else {
            return BatchProjects::Unattributable;
        };
        let native = crate::claude::decode::repository_projects(body, signal).ok();
        let mut projects = BTreeSet::new();
        let mut missing = BTreeSet::new();
        for sid in ids {
            match self.index.project(&sid) {
                Some((label, key)) => {
                    projects.insert((label.to_string(), key.to_string()));
                }
                None if self.index.is_unattributed(&sid) => {
                    return BatchProjects::Unattributable;
                }
                None => {
                    if let Some(project) = native.as_ref().and_then(|p| p.get(&sid)) {
                        projects.insert((project.label.clone(), project.key.clone()));
                    } else {
                        missing.insert(sid);
                    }
                }
            }
        }
        if missing.is_empty() {
            BatchProjects::Resolved(projects)
        } else {
            BatchProjects::Unindexed(missing)
        }
    }
}

fn note_queue_full(count: u64) {
    eprintln!(
        "hatel: export queue full — dropped {count} batch(es) so far (downstream slow/unreachable)"
    );
}

fn note_unknown_session(endpoint: &str, count: u64) {
    eprintln!(
        "hatel: withheld {count} batch(es) so far from {endpoint} — no hook reported the start of \
         their sessions, so their project is not known"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every body a stub collector received, with the path it was posted to.
    type Received = Arc<std::sync::Mutex<Vec<(String, Vec<u8>)>>>;

    /// A stub downstream OTLP collector on a loopback port, recording every body it receives on
    /// any signal's path.
    async fn stub_collector() -> (std::net::SocketAddr, Received, tokio::task::JoinHandle<()>) {
        use axum::Router;
        use axum::routing::post;
        let received = Received::default();
        let mut app = Router::new();
        for signal in OtlpSignal::ALL {
            let received = received.clone();
            app = app.route(
                signal.path(),
                post(move |body: Bytes| {
                    let received = received.clone();
                    async move {
                        received
                            .lock()
                            .unwrap()
                            .push((signal.path().to_string(), body.to_vec()));
                        axum::http::StatusCode::OK
                    }
                }),
            );
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, received, server)
    }

    #[test]
    fn enqueue_never_blocks_and_counts_drops_past_capacity() {
        // A receiver whose worker never drains: try_send fills the channel, then every further
        // enqueue is dropped and counted — and none of them block.
        let (tx, _rx) = mpsc::channel::<Outbound>(2);
        let exp = Exporter {
            routes: vec![Route {
                tx,
                queued_bytes: Arc::new(AtomicUsize::new(0)),
                signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            }],
            tallies: Arc::default(),
            shutdown: Arc::new(Notify::new()),
        };
        for _ in 0..10 {
            exp.enqueue(OtlpSignal::Metrics, Bytes::from_static(b"{}"), None, None);
        }
        assert!(
            exp.tallies.queue_full.count() >= 8,
            "excess beyond capacity is dropped"
        );
    }

    /// Record the start of `session` in the project labelled `label`, or in none.
    fn started(state_dir: &std::path::Path, session: &str, label: Option<&str>) {
        let project = label.map(|label| hatel_core::ProjectRef {
            key: format!("/k/{label}"),
            label: label.to_string(),
        });
        hatel_core::SessionIndex::new(state_dir.to_path_buf()).record(
            session,
            project.as_ref(),
            u64::MAX,
        );
    }

    #[test]
    fn batch_projects_resolves_known_and_fails_closed_on_unknown() {
        let dir = tempfile::tempdir().unwrap();
        started(dir.path(), "S1", Some("alpha"));
        let mut worker = Worker::new(
            vec![],
            dir.path().to_path_buf(),
            Arc::new(AtomicUsize::new(0)),
        );
        worker.index.refresh();
        let body = |sid: &str| {
            serde_json::to_vec(&serde_json::json!({
                "resourceMetrics": [{ "scopeMetrics": [{ "metrics": [{
                    "sum": { "dataPoints": [{
                        "attributes": [{ "key": "session.id", "value": { "stringValue": sid } }]
                    }]}
                }]}]}]
            }))
            .unwrap()
        };
        // Known session → its (label, key); the allow/exclude decision is then plain set logic.
        match worker.resolve_batch_projects(&body("S1"), OtlpSignal::Metrics) {
            BatchProjects::Resolved(p) => assert_eq!(
                p,
                BTreeSet::from([("alpha".to_string(), "/k/alpha".to_string())])
            ),
            other => panic!("known session should resolve, got {other:?}"),
        }
        // An unknown-but-plausible session is `Unindexed` carrying exactly the missing ids; a
        // body with no session.id at all, or a non-JSON body, is `Unattributable` (fails closed
        // immediately).
        match worker.resolve_batch_projects(&body("GHOST"), OtlpSignal::Metrics) {
            BatchProjects::Unindexed(missing) => {
                assert_eq!(missing, BTreeSet::from(["GHOST".to_string()]))
            }
            other => panic!("unknown session is unindexed (parkable), got {other:?}"),
        }
        assert!(
            matches!(
                worker.resolve_batch_projects(b"\x00proto", OtlpSignal::Metrics),
                BatchProjects::Unattributable
            ),
            "non-JSON is unattributable (never retried)"
        );
    }

    #[test]
    fn a_mixed_project_batch_is_forwarded_only_when_every_project_passes() {
        // A batch spanning two sessions resolves to both projects; an allow-list missing one of
        // them rejects the whole batch (fail closed), so a disallowed session can never ride along
        // with an allowed one.
        let dir = tempfile::tempdir().unwrap();
        started(dir.path(), "S1", Some("alpha"));
        started(dir.path(), "S2", Some("beta"));
        let mut worker = Worker::new(
            vec![],
            dir.path().to_path_buf(),
            Arc::new(AtomicUsize::new(0)),
        );
        worker.index.refresh();
        let body = serde_json::to_vec(&serde_json::json!({
            "resourceMetrics": [{ "scopeMetrics": [{ "metrics": [{ "sum": { "dataPoints": [
                { "attributes": [{ "key": "session.id", "value": { "stringValue": "S1" } }] },
                { "attributes": [{ "key": "session.id", "value": { "stringValue": "S2" } }] }
            ]}}]}]}]
        }))
        .unwrap();
        let projects = match worker.resolve_batch_projects(&body, OtlpSignal::Metrics) {
            BatchProjects::Resolved(p) => p,
            other => panic!("both sessions are indexed, got {other:?}"),
        };
        assert_eq!(projects.len(), 2, "both sessions resolved");
        let only_alpha =
            hatel_core::ProjectFilter::Only(["alpha".to_string()].into_iter().collect());
        let passes = projects
            .iter()
            .all(|(label, key)| only_alpha.allows(label, key));
        assert!(
            !passes,
            "a batch with a disallowed project (beta) is rejected as a whole"
        );
    }

    /// A metrics body carrying one datapoint for `sid`.
    fn metrics_body(sid: &str) -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "resourceMetrics": [{ "scopeMetrics": [{ "metrics": [{
                "name": "claude_code.token.usage",
                "sum": { "aggregationTemporality": 1, "dataPoints": [{
                    "attributes": [{ "key": "session.id", "value": { "stringValue": sid } }],
                    "asInt": "10"
                }]}
            }]}]}]
        }))
        .unwrap()
    }

    fn outbound(body: Vec<u8>) -> Outbound {
        Outbound {
            signal: OtlpSignal::Metrics,
            body: Bytes::from(body),
            content_type: Some("application/json".to_string()),
            content_encoding: None,
        }
    }

    #[test]
    fn a_session_with_no_project_fails_closed_rather_than_parking() {
        // Waiting only helps a session the index has not seen yet. One recorded as having no
        // project is already answered, so parking it would hold a slot for the full timeout to
        // arrive at the same fail-closed end.
        let dir = tempfile::tempdir().unwrap();
        started(dir.path(), "S1", None);
        let mut worker = Worker::new(
            vec![],
            dir.path().to_path_buf(),
            Arc::new(AtomicUsize::new(0)),
        );
        worker.index.refresh();
        assert!(
            matches!(
                worker.resolve_batch_projects(&metrics_body("S1"), OtlpSignal::Metrics),
                BatchProjects::Unattributable
            ),
            "a session with no project is answered, not awaited"
        );
        assert!(
            matches!(
                worker.resolve_batch_projects(&metrics_body("GHOST"), OtlpSignal::Metrics),
                BatchProjects::Unindexed(_)
            ),
            "a session never seen is still worth waiting for"
        );
    }

    #[tokio::test]
    async fn an_account_filtered_destination_takes_only_batches_whose_every_record_is_listed() {
        let (addr, received, server) = stub_collector().await;
        let dir = tempfile::tempdir().unwrap();
        let target = ExportTarget {
            endpoint: format!("http://{addr}"),
            mode: ExportMode::Raw,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::All,
            accounts: hatel_core::AccountFilter::Only(["me@company.example".to_string()].into()),
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(2_000),
        };
        let qb = Arc::new(AtomicUsize::new(0));
        let mut worker = Worker::new(vec![target], dir.path().to_path_buf(), qb.clone());
        let body = |emails: &[Option<&str>]| {
            let points: Vec<_> = emails
                .iter()
                .map(|email| {
                    let attributes: Vec<_> = email
                        .map(|e| serde_json::json!({"key":"user.email","value":{"stringValue":e}}))
                        .into_iter()
                        .collect();
                    serde_json::json!({"attributes": attributes, "asInt": "1"})
                })
                .collect();
            serde_json::to_vec(&serde_json::json!({"resourceMetrics":[{"scopeMetrics":[{"metrics":[
                {"name":"claude_code.token.usage","sum":{"aggregationTemporality":1,"dataPoints":points}}
            ]}]}]}))
            .unwrap()
        };

        for batch in [
            body(&[Some("Me@Company.example")]),
            body(&[Some("me@personal.example")]),
            body(&[Some("me@company.example"), None]),
        ] {
            qb.fetch_add(batch.len(), Ordering::Relaxed);
            worker.handle(outbound(batch)).await;
        }

        let received = received.lock().unwrap();
        assert_eq!(
            received.len(),
            1,
            "an unlisted or unnamed account fails closed"
        );
        assert!(String::from_utf8_lossy(&received[0].1).contains("Me@Company.example"));
        let destination = &worker.tallies.destinations[&format!("http://{addr}")];
        assert_eq!(destination.delivered.load(Ordering::Relaxed), 1);
        assert_eq!(
            destination.failed.count(),
            0,
            "a filtered batch is not a failure"
        );
        assert_eq!(destination.other_account.load(Ordering::Relaxed), 2);
        server.abort();
    }

    #[tokio::test]
    async fn a_batch_from_a_session_with_no_project_takes_no_park_slot() {
        let (addr, received, server) = stub_collector().await;
        let dir = tempfile::tempdir().unwrap();
        let target = ExportTarget {
            endpoint: format!("http://{addr}"),
            mode: ExportMode::Raw,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::Only(["alpha".to_string()].into_iter().collect()),
            accounts: hatel_core::AccountFilter::All,
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(2_000),
        };
        let qb = Arc::new(AtomicUsize::new(0));
        let mut worker = Worker::new(vec![target], dir.path().to_path_buf(), qb.clone());
        started(dir.path(), "S1", None);

        let body = metrics_body("S1");
        qb.fetch_add(body.len(), Ordering::Relaxed);
        worker.handle(outbound(body)).await;

        assert!(
            worker.deferred.is_empty(),
            "a session with no project never occupies the park a racing one needs"
        );
        assert!(
            received.lock().unwrap().is_empty(),
            "and the filtered destination never receives it"
        );
        assert_eq!(
            qb.load(Ordering::Relaxed),
            0,
            "bytes released at disposition"
        );
        server.abort();
    }

    #[tokio::test]
    async fn an_unindexed_batch_is_parked_then_forwarded_after_the_index_catches_up() {
        let (addr, received, server) = stub_collector().await;
        let dir = tempfile::tempdir().unwrap();
        let target = ExportTarget {
            endpoint: format!("http://{addr}"),
            mode: ExportMode::Raw,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::Only(["alpha".to_string()].into_iter().collect()),
            accounts: hatel_core::AccountFilter::All,
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(2_000),
        };
        let qb = Arc::new(AtomicUsize::new(0));
        let mut worker = Worker::new(vec![target], dir.path().to_path_buf(), qb.clone());

        // The batch arrives before the SessionStart hook indexed S1 — it must be parked for the
        // filtered destination, not dropped.
        let first = metrics_body("S1");
        qb.fetch_add(first.len(), Ordering::Relaxed);
        worker.handle(outbound(first)).await;
        assert_eq!(worker.deferred.len(), 1, "unindexed batch parked");
        assert!(
            received.lock().unwrap().is_empty(),
            "nothing forwarded while unresolved"
        );

        // The SessionStart hook lands; the next batch triggers the parked retry.
        started(dir.path(), "S1", Some("alpha"));
        let second = metrics_body("S1");
        qb.fetch_add(second.len(), Ordering::Relaxed);
        worker.handle(outbound(second)).await;

        assert!(worker.deferred.is_empty(), "parked batch disposed");
        assert_eq!(
            received.lock().unwrap().len(),
            2,
            "the parked batch AND the fresh batch both reached the filtered destination"
        );
        assert_eq!(
            qb.load(Ordering::Relaxed),
            0,
            "all bytes released at disposition"
        );
        server.abort();
    }

    #[tokio::test]
    async fn an_unrelated_session_append_does_not_burn_a_parked_body() {
        let (addr, received, server) = stub_collector().await;
        let dir = tempfile::tempdir().unwrap();
        let allow: std::collections::BTreeSet<String> =
            ["alpha".to_string(), "beta".to_string()].into();
        let target = ExportTarget {
            endpoint: format!("http://{addr}"),
            mode: ExportMode::Raw,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::Only(allow),
            accounts: hatel_core::AccountFilter::All,
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(2_000),
        };
        let qb = Arc::new(AtomicUsize::new(0));
        let mut worker = Worker::new(vec![target], dir.path().to_path_buf(), qb.clone());
        let reserve = |body: Vec<u8>| {
            qb.fetch_add(body.len(), Ordering::Relaxed);
            outbound(body)
        };

        // RACER's batch beats its SessionStart append — parked.
        worker.handle(reserve(metrics_body("RACER"))).await;
        assert_eq!(worker.deferred.len(), 1);

        // An UNRELATED session (OTHER) reaches the index first. Its batch forwards, but the
        // parked RACER body must STAY parked — an unrelated append must not burn its chance.
        started(dir.path(), "OTHER", Some("beta"));
        worker.handle(reserve(metrics_body("OTHER"))).await;
        assert_eq!(received.lock().unwrap().len(), 1, "OTHER forwarded");
        assert_eq!(
            worker.deferred.len(),
            1,
            "RACER still parked after an unrelated index advance"
        );
        assert_eq!(
            worker.tallies.destinations[&format!("http://{addr}")]
                .unknown_session
                .count(),
            0,
            "nothing dropped"
        );

        // RACER's own append lands — the next batch flushes the parked body.
        started(dir.path(), "RACER", Some("alpha"));
        worker.handle(reserve(metrics_body("OTHER"))).await;
        assert!(worker.deferred.is_empty(), "RACER disposed");
        assert_eq!(
            received.lock().unwrap().len(),
            3,
            "parked RACER and both OTHER batches all delivered"
        );
        assert_eq!(qb.load(Ordering::Relaxed), 0, "all bytes released");
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn an_idle_worker_purges_timed_out_parked_bodies_by_itself() {
        // No traffic after the park and no shutdown: the run loop's deadline arm alone must
        // wake, fail the body closed, and release its reserved bytes — parked bodies can never
        // hold the queue budget hostage on an idle stream. (Paused clock: sleeps auto-advance.)
        let dir = tempfile::tempdir().unwrap();
        let target = ExportTarget {
            endpoint: "http://127.0.0.1:9".to_string(), // never contacted
            mode: ExportMode::Raw,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::Only(["alpha".to_string()].into_iter().collect()),
            accounts: hatel_core::AccountFilter::All,
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(500),
        };
        let (exporter, handle) = Exporter::spawn(vec![target], dir.path().to_path_buf());
        exporter.enqueue(
            OtlpSignal::Metrics,
            Bytes::from(metrics_body("GHOST")),
            None,
            None,
        );
        assert!(
            exporter.routes[0].queued_bytes.load(Ordering::Relaxed) > 0,
            "bytes reserved on enqueue"
        );
        // Cross the deadline; then poll briefly for the worker's own wakeup to release.
        tokio::time::sleep(DEFER_TIMEOUT + Duration::from_secs(2)).await;
        let mut released = false;
        for _ in 0..50 {
            if exporter.routes[0].queued_bytes.load(Ordering::Relaxed) == 0 {
                released = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(released, "idle worker released the timed-out parked bytes");
        exporter.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
    }

    #[tokio::test]
    async fn the_handle_reports_what_its_drain_task_counted_after_it_is_given_up_on() {
        // The receiver reports the export tallies through the handle once the drain has finished
        // or been given up on, so a count only the drain task held would be lost with it.
        let dir = tempfile::tempdir().unwrap();
        let endpoint = "http://127.0.0.1:9".to_string(); // the discard port refuses at once
        let target = ExportTarget {
            endpoint: endpoint.clone(),
            mode: ExportMode::Raw,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::All,
            accounts: hatel_core::AccountFilter::All,
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(500),
        };
        let (exporter, handle) = Exporter::spawn(vec![target], dir.path().to_path_buf());
        for _ in 0..2 {
            exporter.enqueue(OtlpSignal::Metrics, Bytes::from_static(b"{}"), None, None);
        }
        let failures = &exporter.tallies.destinations[&endpoint].failed;
        for _ in 0..100 {
            if failures.count() == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(failures.count(), 2, "both deliveries failed");
        let forwarding = exporter.forwarding();
        let destination = &forwarding.destinations[0];
        assert_eq!((destination.delivered, destination.failed), (0, 2));
        // The cause differs by platform (a refused connection, or the request's own timeout where
        // the system retries a refused connection); what matters is that one follows the request.
        let last = destination.last_failure.as_deref().unwrap();
        let cause = last.split_once("/v1/metrics): ").map(|(_, cause)| cause);
        assert!(
            cause.is_some_and(|cause| !cause.is_empty()),
            "the cause beneath the request error is named: {last}"
        );
        handle.abort();
        exporter.note_tally(Tally::Stopping);
        assert_eq!(failures.tally(Tally::Stopping), None, "already reported");
    }

    #[tokio::test]
    async fn parked_batches_fail_closed_at_shutdown_when_never_indexed() {
        let dir = tempfile::tempdir().unwrap();
        // The endpoint is never contacted: an unresolved batch is dropped, not forwarded.
        let target = ExportTarget {
            endpoint: "http://127.0.0.1:9".to_string(),
            mode: ExportMode::Raw,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::Only(["alpha".to_string()].into_iter().collect()),
            accounts: hatel_core::AccountFilter::All,
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(500),
        };
        let qb = Arc::new(AtomicUsize::new(0));
        let mut worker = Worker::new(vec![target], dir.path().to_path_buf(), qb.clone());
        let body = metrics_body("GHOST");
        qb.fetch_add(body.len(), Ordering::Relaxed);
        worker.handle(outbound(body)).await;
        assert_eq!(worker.deferred.len(), 1, "parked while plausibly racing");

        // Shutdown pass: the session never appeared — fail closed, count it, release the bytes.
        worker.index.refresh();
        worker.retry_deferred(true).await;
        assert!(worker.deferred.is_empty(), "nothing stays parked");
        assert_eq!(
            worker.tallies.destinations["http://127.0.0.1:9"]
                .unknown_session
                .count(),
            1,
            "the drop is counted"
        );
        assert_eq!(qb.load(Ordering::Relaxed), 0, "bytes released");
    }

    // End-to-end: a real receiver→exporter→downstream hop. Spins a stub OTLP collector on a
    // loopback port, forwards an enriched metrics batch, and asserts the downstream received the
    // body with `project` injected (transform + queue + HTTP client all exercised together).
    #[tokio::test]
    async fn enriched_forward_injects_project_to_downstream() {
        use axum::Router;
        use axum::routing::post;
        use tokio::sync::oneshot;

        let dir = tempfile::tempdir().unwrap();
        started(dir.path(), "S1", Some("alpha"));

        // Stub downstream: hand the first received body back through a channel.
        let (tx, rx) = oneshot::channel::<Vec<u8>>();
        let tx = Arc::new(std::sync::Mutex::new(Some(tx)));
        let app = Router::new().route(
            "/v1/metrics",
            post(move |body: Bytes| {
                let tx = tx.clone();
                async move {
                    if let Some(tx) = tx.lock().unwrap().take() {
                        let _ = tx.send(body.to_vec());
                    }
                    axum::http::StatusCode::OK
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let target = ExportTarget {
            endpoint: format!("http://{addr}"),
            mode: ExportMode::Enriched,
            signals: [OtlpSignal::Metrics, OtlpSignal::Logs].into(),
            kinds: Default::default(),
            retry_attempts: 8,
            queue_days: 7,
            queue_bytes: 64 * 1024 * 1024,
            projects: hatel_core::ProjectFilter::All,
            accounts: hatel_core::AccountFilter::All,
            headers: std::collections::BTreeMap::new(),
            timeout_ms: Some(2_000),
        };
        let (exporter, handle) = Exporter::spawn(vec![target], dir.path().to_path_buf());

        let body = serde_json::to_vec(&serde_json::json!({
            "resourceMetrics": [{ "scopeMetrics": [{ "metrics": [{
                "name": "claude_code.token.usage",
                "sum": { "aggregationTemporality": 1, "dataPoints": [{
                    "attributes": [{ "key": "session.id", "value": { "stringValue": "S1" } }],
                    "asInt": "10"
                }]}
            }]}]}]
        }))
        .unwrap();
        exporter.enqueue(
            OtlpSignal::Metrics,
            Bytes::from(body),
            Some("application/json".to_string()),
            None,
        );

        let received = tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("downstream received a body within the timeout")
            .unwrap();
        exporter.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        server.abort();

        let v: serde_json::Value = serde_json::from_slice(&received).unwrap();
        let dp = &v["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0]["sum"]["dataPoints"][0];
        let project = dp["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == "project")
            .and_then(|a| a["value"]["stringValue"].as_str());
        assert_eq!(
            project,
            Some("alpha"),
            "downstream got the project-enriched body"
        );
    }
    #[tokio::test]
    async fn a_slow_destination_does_not_hold_another_destinations_queue() {
        let (fast, received, fast_server) = stub_collector().await;
        let slow_app = axum::Router::new().route(
            "/v1/metrics",
            axum::routing::post(|| async {
                std::future::pending::<()>().await;
                "{}"
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let slow = listener.local_addr().unwrap();
        let slow_server = tokio::spawn(async move {
            axum::serve(listener, slow_app).await.unwrap();
        });
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.toml");
        std::fs::write(&path,format!("[[export]]\nendpoint='http://{slow}'\nmode='raw'\ntimeout_ms=10000\nsignals=['metrics']\n[[export]]\nendpoint='http://{fast}'\nmode='raw'\nsignals=['metrics']\n")).unwrap();
        let config =
            hatel_core::ExportConfig::from_settings(&hatel_core::Settings::read(&path).unwrap())
                .unwrap();
        let (exporter, handle) = Exporter::spawn(config.targets, home.path().to_path_buf());
        exporter.enqueue(OtlpSignal::Metrics, Bytes::from_static(b"{}"), None, None);
        exporter.enqueue(OtlpSignal::Metrics, Bytes::from_static(b"{}"), None, None);
        exporter.enqueue(OtlpSignal::Logs, Bytes::from_static(b"{}"), None, None);
        tokio::time::timeout(Duration::from_secs(2), async {
            while received.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("fast destination drains independently");
        assert_eq!(exporter.routes[0].signals, [OtlpSignal::Metrics].into());
        assert_eq!(received.lock().unwrap().len(), 2);
        handle.abort();
        slow_server.abort();
        fast_server.abort();
    }

    #[tokio::test]
    async fn traces_reach_only_the_destinations_that_select_them_enriched_per_span() {
        let (traced, traced_received, traced_server) = stub_collector().await;
        let (untraced, untraced_received, untraced_server) = stub_collector().await;
        let home = tempfile::tempdir().unwrap();
        started(home.path(), "S1", Some("alpha"));
        let path = home.path().join("config.toml");
        std::fs::write(
            &path,
            format!(
                "[[export]]\nendpoint='http://{traced}'\nmode='enriched'\nsignals=['traces']\nprojects=['alpha']\n\
                 [[export]]\nendpoint='http://{untraced}'\nmode='raw'\nsignals=['metrics','logs']\n"
            ),
        )
        .unwrap();
        let config =
            hatel_core::ExportConfig::from_settings(&hatel_core::Settings::read(&path).unwrap())
                .unwrap();
        let (exporter, handle) = Exporter::spawn(config.targets, home.path().to_path_buf());
        assert!(exporter.forwards(OtlpSignal::Traces));
        let spans = serde_json::json!({"resourceSpans": [{"scopeSpans": [{"spans": [{
            "name": "claude_code.tool",
            "attributes": [{"key": "session.id", "value": {"stringValue": "S1"}}]
        }]}]}]});
        exporter.enqueue(
            OtlpSignal::Traces,
            Bytes::from(serde_json::to_vec(&spans).unwrap()),
            Some("application/json".into()),
            None,
        );
        tokio::time::timeout(Duration::from_secs(5), async {
            while traced_received.lock().unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the destination selecting traces received the batch");
        exporter.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(5), handle).await;
        traced_server.abort();
        untraced_server.abort();

        let received = traced_received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].0, "/v1/traces");
        let body: serde_json::Value = serde_json::from_slice(&received[0].1).unwrap();
        let attributes = &body["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["attributes"];
        assert!(
            attributes
                .as_array()
                .unwrap()
                .iter()
                .any(|a| a["key"] == "project" && a["value"]["stringValue"] == "alpha")
        );
        assert!(untraced_received.lock().unwrap().is_empty());
    }
}
