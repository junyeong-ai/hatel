//! Windowed aggregation over the ledger, and the report model every output format renders.
//!
//! A Kind declares its data — an allow-list of fields, which of them are numeric measures, and
//! which dimension and measure a report defaults to. A query asks a question of that data: over
//! what period, restricted how, grouped by which dimension, ranked by which measure. Keeping the
//! two apart is what lets one schema answer more than one question, and what keeps every output
//! format rendering the same computed answer rather than deriving its own.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde::Serialize;

use crate::cost::{self, CostRow};
use crate::registry::Registry;
use crate::schema::UnreadableKinds;
use crate::{Config, KindSpec, ts_epoch};

/// How many groups a report shows per Kind.
pub const TOP_N: usize = 5;

/// Maximum window, so `days * 86_400` can never overflow and an absurd value is
/// rejected rather than silently wrapping (~273 years is far beyond any real use).
const MAX_WINDOW_DAYS: i64 = 100_000;

/// The dimension the cost snapshot rolls up by, and the measure it ranks by. Cost rows are
/// per-session records of a project's spend, so the project is the only dimension they carry.
const COST_DIMENSION: &str = "project";
const COST_RANK: &str = "cost_usd";

/// The window a report covers when neither a window nor `since` is given.
pub const DEFAULT_WINDOW: &str = "30d";

/// Parse a `<n>d` window into seconds.
pub fn parse_window(spec: &str) -> Option<i64> {
    let days: i64 = spec.strip_suffix('d')?.parse().ok()?;
    if days <= 0 || days > MAX_WINDOW_DAYS {
        return None;
    }
    Some(days * 86_400)
}

/// The occurrence period a report or listing covers: from `since` (inclusive) to `until`
/// (exclusive, or open-ended), and the `<n>d` window that named it when one did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Period {
    pub window: Option<String>,
    pub since: i64,
    pub until: Option<i64>,
}

impl Period {
    /// Resolve a period from its arguments: a window (default [`DEFAULT_WINDOW`]) ending at
    /// `until`, or now when `until` is absent, or an explicit `since`, which no window may
    /// accompany. An instant is an RFC 3339 timestamp, or a date naming the midnight that starts it
    /// in `zone`. Without `until` the period stays open, so a record a producer timestamped
    /// slightly ahead of this clock still counts.
    pub fn resolve(
        window: Option<&str>,
        since: Option<&str>,
        until: Option<&str>,
        now: jiff::Timestamp,
        zone: &jiff::tz::TimeZone,
    ) -> Result<Period, String> {
        let until = until.map(|u| instant("until", u, zone)).transpose()?;
        let (window, since) = match (window, since) {
            (Some(_), Some(_)) => {
                return Err("give either a window or since, not both".into());
            }
            (None, Some(since)) => (None, instant("since", since, zone)?),
            (window, None) => {
                let window = window.unwrap_or(DEFAULT_WINDOW);
                let seconds = parse_window(window).ok_or_else(|| {
                    format!("invalid window {window:?} (expected e.g. 30d — days only)")
                })?;
                let end = until.unwrap_or_else(|| now.as_second());
                (Some(window.to_string()), end.saturating_sub(seconds))
            }
        };
        if until.is_some_and(|until| since >= until) {
            return Err("since must be earlier than until".into());
        }
        Ok(Period {
            window,
            since,
            until,
        })
    }
}

fn instant(name: &str, value: &str, zone: &jiff::tz::TimeZone) -> Result<i64, String> {
    if let Ok(timestamp) = value.parse::<jiff::Timestamp>() {
        return Ok(timestamp.as_second());
    }
    value
        .parse::<jiff::civil::Date>()
        .ok()
        .and_then(|date| date.to_zoned_datetime(zone.clone()).ok())
        .map(|zoned| zoned.timestamp().as_second())
        .ok_or_else(|| {
            format!(
                "invalid {name} {value:?} (expected an RFC 3339 timestamp or a YYYY-MM-DD date)"
            )
        })
}

/// One measure's summed value for a group.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Measure {
    pub name: String,
    pub sum: f64,
    pub valid_count: i64,
    /// Records without the field, serialized only when there are any.
    #[serde(skip_serializing_if = "is_zero")]
    pub missing_count: i64,
    /// Records whose value is not a finite number, serialized only when there are any.
    #[serde(skip_serializing_if = "is_zero")]
    pub invalid_count: i64,
    pub avg: Option<f64>,
    pub min: Option<f64>,
    pub max: Option<f64>,
    pub unit: Option<String>,
    /// The distribution of a duration measure's valid values, by [`QUANTILES`]; empty, and left
    /// out of JSON, for any other measure and where no value was valid.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub quantiles: Vec<Quantile>,
}

fn is_zero(count: &i64) -> bool {
    *count == 0
}

/// The quantiles a duration measure reports: its median and its tail.
pub const QUANTILES: [f64; 3] = [0.5, 0.9, 0.99];

/// One quantile of a measure's valid values, linearly interpolated between the closest ranks as
/// SQL's `percentile_cont` is.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Quantile {
    pub quantile: f64,
    pub value: f64,
}

/// One group's aggregate: its key, how many records it had, and the sum of each
/// declared measure (in `measures` order). The key is `None` for the records that carry no
/// value for the dimension at all — distinct from ones whose value is empty, which group under
/// the empty string — so a machine reader tells an absent field from any value by shape.
#[derive(Debug, Clone, Serialize)]
pub struct GroupAgg {
    pub key: Option<String>,
    pub count: i64,
    pub sums: Vec<Measure>,
}

/// One `field=value` restriction, carried as a pair rather than a `"field=value"` string — a
/// value may itself contain `=`, and a machine consumer should never have to re-split what the
/// CLI already parsed.
#[derive(Debug, Clone, Serialize)]
pub struct Filter {
    pub field: String,
    pub value: String,
}

/// One report query: the period's bounds plus every user restriction, carried as a unit
/// through all output formats so they cannot disagree on what is in scope.
#[derive(Debug, Clone, Copy)]
pub struct Query<'a> {
    /// Epoch-second lower bound. The caller resolves it once, so every Kind AND the cost
    /// section share one boundary.
    pub since: i64,
    /// Exclusive epoch-second upper bound; `None` leaves the period open.
    pub until: Option<i64>,
    /// Groups shown per Kind (0 = all).
    pub top_n: usize,
    /// Restrict to one project, by key or label (`project_selector` turns a path into its key).
    pub project: Option<&'a str>,
    /// Restrict to one registered Kind.
    pub kind: Option<&'a str>,
    /// A stored contract to answer under instead of the Kind's current one.
    pub contract: Option<&'a str>,
    /// Dimension to group by, overriding the Kind's declared default. Validated against that
    /// Kind's allow-list by the caller, so a dimension that reaches here is one the Kind records.
    pub group_by: Option<&'a str>,
    /// Measure to rank groups by, overriding the Kind's first declared measure. Validated
    /// against that Kind's measures by the caller.
    pub sort_by: Option<&'a str>,
    /// `(field, value)` exact-match restrictions — a record counts only when every pair
    /// matches. Values compare against the same rendering the group-key column shows, so
    /// what a report displays is exactly what can be filtered on.
    pub filters: &'a [(String, String)],
    /// The Kind whose record supplies each record's group key, validated against the Kind the
    /// query is scoped to by [`Relation::between`]. `group_by` then names a field of that Kind,
    /// and defaults to its declared `group_key`.
    pub relate: Option<Relation<'a>>,
}

/// A query's records grouped by a field of another Kind's record that shares their identity value,
/// as a request's cost by the branch its transcript response names. The related Kind is read without
/// the period, project and filters, which select the records counted and not the record that
/// describes each one: an identity names the same entity whenever its related record occurred.
#[derive(Debug, Clone, Copy)]
pub struct Relation<'a> {
    related: &'a crate::KindSpec,
    identity: &'a str,
}

impl<'a> Relation<'a> {
    /// Relate `kind`'s records to `related`'s, or say why the two name no shared entity. Each event
    /// Kind declaring the same identity field, with the same type and hashing, is the condition
    /// under which equal stored values name the same entity; anything else would join unrelated
    /// records or silently join none.
    pub fn between(kind: &crate::KindSpec, related: &'a crate::KindSpec) -> Result<Self, String> {
        if let Some(snapshot) = [kind, related]
            .into_iter()
            .find(|spec| spec.mode == crate::registry::KindMode::Snapshot)
        {
            return Err(format!(
                "{} is a snapshot Kind, whose identity names an entity per project rather than one \
                 record, so --relate joins event Kinds only",
                snapshot.name
            ));
        }
        let (Some(ours), Some(theirs)) = (&kind.identity, &related.identity) else {
            let unidentified = if kind.identity.is_none() {
                kind
            } else {
                related
            };
            return Err(format!(
                "{} declares no identity, so its records name no entity another Kind's records \
                 can share",
                unidentified.name
            ));
        };
        if ours != theirs {
            return Err(format!(
                "{} identifies its records by {ours:?} and {} by {theirs:?}, so no value names \
                 the same entity in both",
                kind.name, related.name
            ));
        }
        if kind.field_specs[ours].field_type != related.field_specs[theirs].field_type
            || kind.redact.contains(ours) != related.redact.contains(theirs)
        {
            return Err(format!(
                "{} and {} both identify records by {ours:?} but declare it with a different type \
                 or hashing, so equal stored values need not name the same entity",
                kind.name, related.name
            ));
        }
        Ok(Self {
            related,
            identity: theirs,
        })
    }

    /// The Kind whose record supplies the group key.
    pub fn kind(&self) -> &'a crate::KindSpec {
        self.related
    }

    /// The identity field both Kinds declare.
    pub fn identity(&self) -> &'a str {
        self.identity
    }
}

/// Whether this query applies a project restriction. Common metadata supplies attribution for
/// every Kind; a record without attribution cannot match a project restriction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProjectScope {
    Unrestricted,
    Applied,
}

/// One Kind's answer, self-describing: which dimension it was grouped by, which measure ranked
/// it (`None` — and so count — when the Kind declares no measures), what each group's count
/// counts (`identity`: distinct values of that field, else records), how the project scope
/// applied, how many groups existed before `top_n` cut them (`None` when the query failed), and
/// the oldest retained occurrence (`retained_since`). This timestamp does not establish
/// continuous collection; an empty period is an absence of records, not proof of inactivity.
#[derive(Debug, Clone, Serialize)]
pub struct KindSection {
    pub kind: String,
    pub description: Option<String>,
    pub mode: crate::registry::KindMode,
    pub group_by: String,
    pub sort_by: Option<String>,
    pub identity: Option<String>,
    pub project_scope: ProjectScope,
    pub retained_since: Option<String>,
    pub contract: String,
    pub contracts: Vec<crate::query::ContractCount>,
    /// The Kind the groups were read through (`--relate`), `None` when they group by the section's
    /// own records.
    pub relation: Option<RelationSection>,
    pub groups: Vec<GroupAgg>,
    pub group_count: Option<usize>,
    pub error: Option<String>,
}

/// What a related Kind contributed to a section. Each record takes its key from the earliest
/// readable related record sharing its identity, the rule an event identity follows within one
/// Kind. A record with no such record, or whose record lacks `group_by`, groups under the `null`
/// key, so the groups still add up to every record counted. The related Kind is read over every
/// retained record, so `contracts` counts all of them by resolution, and only `selected` and
/// `compatible` ones supply keys; a `retained_since` later than the period's start means the
/// records before it relate to none.
#[derive(Debug, Clone, Serialize)]
pub struct RelationSection {
    pub kind: String,
    pub description: Option<String>,
    pub identity: String,
    pub retained_since: Option<String>,
    pub contracts: Vec<crate::query::ContractCount>,
}

/// A whole report: the query that produced it and the answer to it. Computed once, rendered by
/// every format from this one value.
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    /// The `<n>d` window that named the period; `None` when `since` did.
    pub window: Option<String>,
    /// The instant the period starts. A section whose `retained_since` is later holds no retained
    /// record from the period's earlier part, which its totals alone do not show.
    pub since: String,
    /// The instant the period ends, exclusive; `None` when it is open.
    pub until: Option<String>,
    pub project: Option<String>,
    pub filters: Vec<Filter>,
    pub top_n: usize,
    pub kinds: Vec<KindSection>,
    /// The native-OTel cost snapshot, one row per session in the period, ranked by spend and cut
    /// at `top_n` like every other list; `top_n = 0` keeps the whole join table a caller relates
    /// to its own records by session.
    pub cost: Vec<CostRow>,
    /// The same sessions rolled up by project, as every format summarizes them.
    pub cost_groups: Vec<GroupAgg>,
    /// Sessions and projects before `top_n` cut them; `None` when no cost section was read.
    pub cost_session_count: Option<usize>,
    pub cost_group_count: Option<usize>,
    pub cost_error: Option<String>,
    pub cost_basis: &'static str,
    /// Kinds the ledger holds that this registry cannot read. A report answered over less than
    /// the store contains says so here, rather than presenting the part it could read as the
    /// whole.
    pub unreadable_kinds: Option<UnreadableKinds>,
    pub storage_error: Option<String>,
}

impl Report {
    pub fn build(reg: &Registry, cfg: &Config, window: Option<&str>, q: &Query) -> Report {
        let specs: Vec<&KindSpec> = reg
            .kinds()
            .filter(|s| q.kind.is_none_or(|k| s.name == k))
            .collect();
        let kinds = sections(&specs, cfg, q);
        let (cost, cost_error) = match q.kind {
            Some(_) => (None, None),
            None => match cost_rows(&cfg.state_dir, q) {
                Ok(rows) => (Some(rows), None),
                Err(error) => (None, Some(error.to_string())),
            },
        };
        let cost_session_count = cost.as_ref().map(Vec::len);
        let mut cost_groups = cost.as_deref().map(cost_by_project).unwrap_or_default();
        let cost_group_count = cost.as_ref().map(|_| cost_groups.len());
        truncate(&mut cost_groups, q.top_n);
        let mut cost = cost.unwrap_or_default();
        cost.sort_by(|a, b| {
            b.cost_usd
                .total_cmp(&a.cost_usd)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        truncate(&mut cost, q.top_n);
        let (unreadable_kinds, storage_error) = match UnreadableKinds::detect(reg, cfg) {
            Ok(found) => (found, None),
            Err(error) => (None, Some(error.to_string())),
        };
        Report {
            window: window.map(str::to_string),
            since: since_text(q),
            until: until_text(q),
            project: q.project.map(str::to_string),
            filters: filters(q),
            top_n: q.top_n,
            kinds,
            // The cost snapshot is not a Kind, so a Kind-scoped report leaves it out entirely
            // rather than showing spend the scope did not ask about.
            cost,
            cost_groups,
            cost_session_count,
            cost_group_count,
            cost_error,
            cost_basis: "session_lifetime_totals_selected_by_last_seen",
            unreadable_kinds,
            storage_error,
        }
    }

    pub fn failed(&self) -> bool {
        self.storage_error.is_some()
            || self.cost_error.is_some()
            || self.kinds.iter().any(|kind| kind.error.is_some())
    }
}

/// Every Kind's answer, in the order given. Each is a question of its own over its own connection
/// and snapshot, so they run at once, on as many threads as the host runs in parallel.
fn sections(specs: &[&KindSpec], cfg: &Config, q: &Query) -> Vec<KindSection> {
    let threads = std::thread::available_parallelism().map_or(1, usize::from);
    let next = AtomicUsize::new(0);
    let answer = || {
        std::iter::from_fn(|| {
            let i = next.fetch_add(1, Ordering::Relaxed);
            specs.get(i).map(|spec| (i, section(spec, cfg, q)))
        })
        .collect::<Vec<_>>()
    };
    let mut sections: Vec<_> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads.min(specs.len()))
            .map(|_| scope.spawn(answer))
            .collect();
        workers
            .into_iter()
            .flat_map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect()
    });
    sections.sort_by_key(|(i, _)| *i);
    sections.into_iter().map(|(_, section)| section).collect()
}

fn section(spec: &KindSpec, cfg: &Config, q: &Query) -> KindSection {
    let project_scope = match q.project {
        None => ProjectScope::Unrestricted,
        Some(_) => ProjectScope::Applied,
    };
    let group_by = q.group_by.unwrap_or(match &q.relate {
        Some(relation) => &relation.kind().group_key,
        None => &spec.group_key,
    });
    let sort_by = q.sort_by.or(spec.measures.first().map(String::as_str));
    let (groups, retained_since, contracts, relation, error) =
        match crate::query::section(cfg, spec, q) {
            Ok(result) => {
                let (groups, error) = match result.groups {
                    Ok(groups) => (Some(groups), None),
                    Err(error) => (None, Some(error.to_string())),
                };
                (
                    groups,
                    result.retained_since,
                    result.contracts,
                    result.relation,
                    error,
                )
            }
            Err(error) => (None, None, Vec::new(), None, Some(error.to_string())),
        };
    let group_count = groups.as_ref().map(|ranked| ranked.total);
    KindSection {
        kind: spec.name.clone(),
        description: spec.description.clone(),
        mode: spec.mode,
        group_by: group_by.to_string(),
        sort_by: sort_by.map(str::to_string),
        identity: spec.identity.clone(),
        project_scope,
        retained_since,
        contract: q.contract.unwrap_or(&spec.schema_id).into(),
        contracts,
        relation,
        groups: groups.map(|ranked| ranked.groups).unwrap_or_default(),
        group_count,
        error,
    }
}

/// The instant a query's period starts. A period starts no later than now, so a boundary outside
/// the representable range lies before its earliest instant and admits the records that instant
/// does.
fn since_text(q: &Query) -> String {
    jiff::Timestamp::from_second(q.since)
        .unwrap_or(jiff::Timestamp::MIN)
        .to_string()
}

fn until_text(q: &Query) -> Option<String> {
    q.until.map(|until| {
        jiff::Timestamp::from_second(until)
            .unwrap_or(jiff::Timestamp::MAX)
            .to_string()
    })
}

fn filters(q: &Query) -> Vec<Filter> {
    q.filters
        .iter()
        .map(|(field, value)| Filter {
            field: field.clone(),
            value: value.clone(),
        })
        .collect()
}

/// How many records a listing shows when no limit is given.
pub const RECORD_LIMIT: usize = 20;

/// One Kind's stored occurrences over a period, newest first: the answer to what happened, where
/// a report answers how much. Records are listed with the payload fields the answering definition
/// declares, only under the contracts it reads, and the rest are counted per resolution.
#[derive(Debug, Clone, Serialize)]
pub struct RecordList {
    pub kind: String,
    pub description: Option<String>,
    /// The stored contract the records are read under.
    pub contract: String,
    pub window: Option<String>,
    pub since: String,
    pub until: Option<String>,
    pub project: Option<String>,
    pub filters: Vec<Filter>,
    /// The cut the listing applied; 0 lists every record.
    pub limit: usize,
    /// Records matching before `limit` cut them; `None` when the store could not be read.
    pub total: Option<usize>,
    pub records: Vec<crate::Envelope>,
    pub retained_since: Option<String>,
    pub contracts: Vec<crate::query::ContractCount>,
    pub storage_error: Option<String>,
}

impl RecordList {
    pub fn build(
        cfg: &Config,
        spec: &crate::KindSpec,
        window: Option<&str>,
        q: &Query,
        limit: usize,
    ) -> RecordList {
        let (listed, storage_error) = match crate::query::records(cfg, spec, q, limit) {
            Ok(listed) => (Some(listed), None),
            Err(error) => (None, Some(error.to_string())),
        };
        RecordList {
            kind: spec.name.clone(),
            description: spec.description.clone(),
            contract: q.contract.unwrap_or(&spec.schema_id).into(),
            window: window.map(str::to_string),
            since: since_text(q),
            until: until_text(q),
            project: q.project.map(str::to_string),
            filters: filters(q),
            limit,
            total: listed.as_ref().map(|listed| listed.total),
            retained_since: listed.as_ref().and_then(|l| l.retained_since.clone()),
            contracts: listed
                .as_ref()
                .map(|l| l.contracts.clone())
                .unwrap_or_default(),
            records: listed.map(|l| l.records).unwrap_or_default(),
            storage_error,
        }
    }

    pub fn failed(&self) -> bool {
        self.storage_error.is_some()
    }
}

/// Cost snapshot rows last active within the period, optionally restricted to one project — so the
/// cost section honors the period and `--project` exactly as the Kind aggregation does.
fn cost_rows(state_dir: &std::path::Path, q: &Query) -> std::io::Result<Vec<CostRow>> {
    Ok(cost::read_snapshot(state_dir)?
        .into_iter()
        .filter(|r| {
            q.project
                .is_none_or(|p| r.project == p || r.project_key.as_deref() == Some(p))
        })
        .filter(|r| {
            ts_epoch(&r.ts).is_some_and(|t| t >= q.since && q.until.is_none_or(|until| t < until))
        })
        .collect())
}

/// Roll cost rows up by project, ranked by spend. The group count is sessions, and the measures
/// are the four totals a snapshot row carries — the same shape a Kind's groups take, so one
/// renderer serves both. A row whose project was never resolved keys on the empty string it
/// actually holds, so it can never merge with a real project however that project happens to be
/// named; naming it is the renderer's job.
pub fn cost_by_project(rows: &[CostRow]) -> Vec<GroupAgg> {
    let mut by_project: BTreeMap<&str, (i64, [f64; 4], [i64; 4])> = BTreeMap::new();
    let metrics = [
        "token.usage",
        "cost.usage",
        "active_time.total",
        "lines_of_code.count",
    ];
    for row in rows {
        let entry = by_project
            .entry(row.project_key.as_deref().unwrap_or(&row.project))
            .or_insert((0, [0.0; 4], [0; 4]));
        entry.0 += 1;
        for (i, value) in [
            row.tokens as f64,
            row.cost_usd,
            row.active_time_s,
            row.lines as f64,
        ]
        .into_iter()
        .enumerate()
        {
            if row
                .observed_metrics
                .as_ref()
                .is_some_and(|observed| observed.contains(metrics[i]))
            {
                entry.1[i] += value;
                entry.2[i] += 1;
            }
        }
    }
    let mut groups: Vec<GroupAgg> = by_project
        .into_iter()
        .map(|(key, (count, sums, observed))| GroupAgg {
            key: Some(key.to_string()),
            count,
            sums: ["tokens", COST_RANK, "active_time_s", "lines"]
                .iter()
                .zip(sums)
                .zip(observed)
                .map(|((name, sum), valid_count)| Measure {
                    name: name.to_string(),
                    sum,
                    valid_count,
                    missing_count: count - valid_count,
                    ..Default::default()
                })
                .collect(),
        })
        .collect();
    rank(&mut groups, Some(COST_RANK));
    groups
}

/// The dimension and rank measure the cost rollup uses, so a renderer describes it in the same
/// terms as a Kind section.
pub fn cost_axes() -> (&'static str, &'static str) {
    (COST_DIMENSION, COST_RANK)
}

/// Aggregate one Kind through the shared SQL engine without discarding query failures.
pub fn aggregate(
    reg: &Registry,
    cfg: &Config,
    kind: &str,
    q: &Query,
) -> crate::Result<Vec<GroupAgg>> {
    let Some(spec) = reg.kind(kind) else {
        return Err(crate::Error::UnknownKind(kind.into()));
    };
    crate::query::aggregate(cfg, spec, q)
}

/// The value a group is ranked by: its sum of `measure`, or its record count when the Kind
/// declares no measures. A renderer drawing magnitude reads it from here too, so a bar can never
/// describe a different quantity than the order it appears in.
pub fn rank_value(group: &GroupAgg, measure: Option<&str>) -> f64 {
    match measure {
        Some(m) => group
            .sums
            .iter()
            .find(|s| s.name == m)
            .map(|s| s.sum)
            .unwrap_or(0.0),
        None => group.count as f64,
    }
}

/// Order groups by `measure` descending, then by key so ties are stable, the records carrying
/// no value for the dimension after every named group.
fn rank(groups: &mut [GroupAgg], measure: Option<&str>) {
    groups.sort_by(|a, b| {
        rank_value(b, measure)
            .partial_cmp(&rank_value(a, measure))
            .unwrap_or(std::cmp::Ordering::Equal)
            .then_with(|| (a.key.is_none(), &a.key).cmp(&(b.key.is_none(), &b.key)))
    });
}

fn truncate<T>(items: &mut Vec<T>, top_n: usize) {
    if top_n > 0 {
        items.truncate(top_n);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_is_a_window_ending_at_until_or_an_explicit_start() {
        let now: jiff::Timestamp = "2026-11-15T06:00:00Z".parse().unwrap();
        let seoul = jiff::tz::TimeZone::get("Asia/Seoul").unwrap();
        let resolve = |window, since, until| Period::resolve(window, since, until, now, &seoul);
        let at = |instant: &str| instant.parse::<jiff::Timestamp>().unwrap().as_second();

        let rolling = resolve(None, None, None).unwrap();
        assert_eq!(rolling.window.as_deref(), Some("30d"));
        assert_eq!(rolling.since, now.as_second() - 30 * 86_400);
        assert_eq!(rolling.until, None);

        let ending = resolve(Some("14d"), None, Some("2026-11-01")).unwrap();
        assert_eq!(ending.until, Some(at("2026-10-31T15:00:00Z")));
        assert_eq!(ending.since, at("2026-10-31T15:00:00Z") - 14 * 86_400);

        let fixed = resolve(
            None,
            Some("2026-10-01T00:00:00Z"),
            Some("2026-10-15T00:00:00+09:00"),
        )
        .unwrap();
        assert_eq!(fixed.window, None);
        assert_eq!(fixed.since, at("2026-10-01T00:00:00Z"));
        assert_eq!(fixed.until, Some(at("2026-10-14T15:00:00Z")));

        for (window, since, until) in [
            (Some("7d"), Some("2026-10-01"), None),
            (None, Some("2026-10-15"), Some("2026-10-15")),
            (None, Some("yesterday"), None),
            (Some("7 days"), None, None),
        ] {
            assert!(
                resolve(window, since, until).is_err(),
                "{window:?} {since:?} {until:?}"
            );
        }
    }

    fn group(key: &str, count: i64, sums: &[(&str, f64)]) -> GroupAgg {
        GroupAgg {
            key: Some(key.to_string()),
            count,
            sums: sums
                .iter()
                .map(|(name, sum)| Measure {
                    name: name.to_string(),
                    sum: *sum,
                    ..Default::default()
                })
                .collect(),
        }
    }

    #[test]
    fn ranking_follows_the_named_measure_not_its_position() {
        // A Kind whose first measure counts work done and whose second counts what went wrong:
        // ranking by either must be possible, because the schema records the data while the
        // query asks the question.
        let mut groups = vec![
            group(
                "noisy",
                9,
                &[("evaluations", 12_000_000.0), ("violations", 0.0)],
            ),
            group(
                "real",
                3,
                &[("evaluations", 21_000.0), ("violations", 203.0)],
            ),
        ];
        rank(&mut groups, Some("evaluations"));
        assert_eq!(groups[0].key.as_deref(), Some("noisy"));
        rank(&mut groups, Some("violations"));
        assert_eq!(groups[0].key.as_deref(), Some("real"));
    }

    #[test]
    fn a_measureless_kind_ranks_by_record_count() {
        let mut groups = vec![group("few", 2, &[]), group("many", 40, &[])];
        rank(&mut groups, None);
        assert_eq!(groups[0].key.as_deref(), Some("many"));
    }

    #[test]
    fn cost_rolls_up_by_project_ranked_by_spend() {
        let row = |session: &str, project: &str, cost_usd: f64, tokens: i64| CostRow {
            session_id: session.to_string(),
            project: project.to_string(),
            tokens,
            cost_usd,
            active_time_s: 1.0,
            lines: 2,
            ts: "2026-01-01T00:00:00Z".to_string(),
            observed_metrics: Some(
                [
                    "token.usage",
                    "cost.usage",
                    "active_time.total",
                    "lines_of_code.count",
                ]
                .map(String::from)
                .into(),
            ),
            ..CostRow::default()
        };
        let groups = cost_by_project(&[
            row("s1", "alpha", 1.0, 10),
            row("s2", "beta", 5.0, 20),
            row("s3", "alpha", 9.0, 30),
            row("s4", "", 0.5, 1),
        ]);
        assert_eq!(groups[0].key.as_deref(), Some("alpha"));
        assert_eq!(groups[0].count, 2, "the group count is sessions");
        assert_eq!(groups[0].sums[0].sum, 40.0, "tokens summed across sessions");
        assert_eq!(groups[0].sums[1].sum, 10.0);
        assert_eq!(groups[1].key.as_deref(), Some("beta"));
        // A row whose project was never resolved keys on the empty string it holds, so a real
        // project can never absorb its spend — whatever that project is called.
        assert_eq!(groups[2].key.as_deref(), Some(""));
    }

    #[test]
    fn cost_summary_uses_explicit_observations_and_keeps_true_zero() {
        let rows = [
            CostRow {
                project: "repo".into(),
                cost_usd: 0.0,
                observed_metrics: Some(["cost.usage".into()].into()),
                ..Default::default()
            },
            CostRow {
                project: "repo".into(),
                cost_usd: 19.0,
                ..Default::default()
            },
        ];
        let groups = cost_by_project(&rows);
        let cost = &groups[0].sums[1];
        assert_eq!(
            (cost.sum, cost.valid_count, cost.missing_count),
            (0.0, 1, 1)
        );
        assert_eq!(groups[0].sums[0].valid_count, 0);
    }
}
