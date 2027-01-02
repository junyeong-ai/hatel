//! Codex's session files, recorded as `codex.response`, `codex.tool` and `codex.skill`.
//!
//! Codex writes every thread to a JSON Lines file of its own under its home: a session's main
//! conversation, and each subagent's and review's. A file only grows, and one left idle for a week
//! is compressed. The receiver reads what the files gained since it last looked, so nothing is
//! wired into Codex, and what ran while no receiver did is recorded by the next one. Every record
//! is keyed by the ids Codex gave what it records, so reading a line again adds nothing.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime};

use hatel_core::config::Retention;
use hatel_core::jsonl::{self, FileId};
use hatel_core::model::source_record_id;
use hatel_core::sink::{LedgerId, WRITE_BATCH};
use hatel_core::{
    Config, Envelope, Payload, ProjectRef, Registry, SqliteSink, make_envelope, resolve_project,
    resolve_removed_project,
};
use ruzstd::decoding::{FrameDecoder, StreamingDecoder};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::throttle::Throttle;

const RESPONSE: &str = "codex.response";
const TOOL: &str = "codex.tool";
const SKILL: &str = "codex.skill";
const KINDS: [&str; 3] = [RESPONSE, TOOL, SKILL];
const SOURCE: &str = "codex.session";
/// How often the session files are looked at.
const SCAN_INTERVAL: Duration = Duration::from_secs(60);
/// The state file naming how far the session files have been read.
const READ_THROUGH: &str = "codex_sessions.json";

/// The session files under a Codex home, plain and compressed, archived sessions' included.
fn session_files(home: &Path) -> std::io::Result<Vec<(PathBuf, std::fs::Metadata)>> {
    let mut files = Vec::new();
    let mut directories = vec![home.join("sessions")];
    // Codex creates it when the first session is archived.
    directories.extend(Some(home.join("archived_sessions")).filter(|dir| dir.is_dir()));
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            // Codex renames a file to its compressed form at any time; the next look finds it there.
            let metadata = match entry.metadata() {
                Ok(metadata) => metadata,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let path = entry.path();
            if metadata.is_dir() {
                directories.push(path);
            } else if path
                .extension()
                .is_some_and(|e| e == "jsonl" || is_zstd(&path))
            {
                files.push((path, metadata));
            }
        }
    }
    Ok(files)
}

fn is_zstd(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "zst")
}

/// Every file changed before `through` under `home` has been read to its end for the records of
/// `kinds`, into `ledger`. A build that records other Kinds, or a receiver writing another ledger,
/// reads the files from their start again.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadThrough {
    home: PathBuf,
    kinds: Vec<String>,
    ledger: Option<LedgerId>,
    through: SystemTime,
}

impl ReadThrough {
    fn load(cfg: &Config, home: &Path) -> Option<SystemTime> {
        let text = std::fs::read(cfg.state_dir.join(READ_THROUGH)).ok()?;
        serde_json::from_slice::<Self>(&text)
            .ok()
            .filter(|read| {
                read.home == home && read.kinds == KINDS && read.ledger == LedgerId::of(cfg)
            })
            .map(|read| read.through)
    }

    fn save(&self, cfg: &Config) -> std::io::Result<()> {
        let path = cfg.state_dir.join(READ_THROUGH);
        let staged = path.with_extension("tmp");
        std::fs::write(&staged, serde_json::to_vec(self)?)?;
        std::fs::rename(staged, path)
    }
}

/// When a session file last changed to hold nothing the ledger still keeps.
fn oldest_kept(retention: &Retention) -> SystemTime {
    let cutoff = KINDS
        .map(|kind| retention.cutoff_for(kind))
        .into_iter()
        .min();
    let seconds = cutoff.and_then(|cutoff| cutoff.try_into().ok());
    SystemTime::UNIX_EPOCH + Duration::from_secs(seconds.unwrap_or(0))
}

/// What a receiver has read of the sessions under a Codex home.
pub struct Coverage {
    /// Every change before this has been read; `None` before the first complete reading.
    pub through: Option<SystemTime>,
    /// The session files changed since.
    pub unread: usize,
}

impl Coverage {
    pub fn of(cfg: &Config, home: &Path) -> std::io::Result<Self> {
        let through = ReadThrough::load(cfg, home);
        let oldest = oldest_kept(&cfg.retention(hatel_core::now_epoch()));
        let unread = through.map_or(oldest, |t| t.max(oldest));
        let mut count = 0;
        for (_, metadata) in session_files(home)? {
            count += usize::from(metadata.modified()? >= unread);
        }
        Ok(Self {
            through,
            unread: count,
        })
    }

    /// Whether a running receiver would have read what is unread.
    pub fn overdue(&self) -> bool {
        self.unread > 0
            && self
                .through
                .and_then(|through| through.elapsed().ok())
                .is_none_or(|elapsed| elapsed > SCAN_INTERVAL * 5)
    }
}

/// How far one file has been read, and the thread its first line names.
struct Progress {
    file: FileId,
    len: u64,
    modified: SystemTime,
    offset: u64,
    thread: Option<Thread>,
}

pub struct Sessions {
    cfg: Arc<Config>,
    registry: Arc<Registry>,
    home: PathBuf,
    read_through: Option<SystemTime>,
    /// The files this process has read. One missing here was last changed before `read_through`.
    files: BTreeMap<PathBuf, Progress>,
    failures: Throttle,
    /// The latest record this build cannot read. While there is one `read_through` stays, so
    /// `doctor` reports the gap and a build that can read it starts there.
    unreadable: Option<String>,
}

impl Sessions {
    pub fn new(cfg: Arc<Config>, registry: Arc<Registry>, home: PathBuf) -> Self {
        Self {
            read_through: ReadThrough::load(&cfg, &home),
            cfg,
            registry,
            home,
            files: BTreeMap::new(),
            failures: Throttle::default(),
            unreadable: None,
        }
    }

    /// Look at the session files every [`SCAN_INTERVAL`] until `stop` is sent or dropped.
    pub fn run(mut self, stop: &Receiver<()>) {
        loop {
            if let Err(e) = self.scan(stop)
                && let Some(count) = self.failures.occur(Instant::now())
            {
                eprintln!("hatel: reading Codex sessions failed: {e} ({count} so far)");
            }
            if stop.recv_timeout(SCAN_INTERVAL) != Err(RecvTimeoutError::Timeout) {
                return;
            }
        }
    }

    /// Record what the files gained. A file that cannot be read or recorded is tried again by the
    /// next scan and does not keep the others from being read; `read_through` moves only once
    /// every record in them has been.
    fn scan(&mut self, stop: &Receiver<()>) -> Result<(), String> {
        let started = SystemTime::now();
        let retention = self.cfg.retention(hatel_core::now_epoch());
        let oldest = oldest_kept(&retention);
        self.files.retain(|_, read| read.modified >= oldest);
        let unread = self.read_through.map_or(oldest, |t| t.max(oldest));
        let files = session_files(&self.home)
            .map_err(|e| format!("{}: {e}", self.home.join("sessions").display()))?;
        let mut sink = None;
        let mut failure = None;
        for (path, metadata) in files {
            if stop.try_recv() != Err(std::sync::mpsc::TryRecvError::Empty) {
                return Ok(());
            }
            let modified = metadata.modified().map_err(|e| e.to_string())?;
            let current = match self.files.get(&path) {
                Some(read) => read.len == metadata.len() && read.modified == modified,
                None => modified < unread,
            };
            if current {
                continue;
            }
            let sink =
                sink.get_or_insert_with(|| hatel_core::build_sink(&self.cfg, &self.registry));
            if let Err(e) = self.read(&path, sink, &retention) {
                failure = Some(e.to_string());
            }
        }
        if let Some(failure) = failure.or_else(|| self.unreadable.clone()) {
            return Err(failure);
        }
        self.read_through = Some(started);
        let read = ReadThrough {
            home: self.home.clone(),
            kinds: KINDS.map(String::from).into(),
            ledger: LedgerId::of(&self.cfg),
            through: started,
        };
        read.save(&self.cfg)
            .map_err(|e| format!("{READ_THROUGH}: {e}"))
    }

    fn read(
        &mut self,
        path: &Path,
        sink: &mut SqliteSink,
        retention: &Retention,
    ) -> hatel_core::Result<()> {
        let io = |e: std::io::Error| hatel_core::Error::Io(format!("{}: {e}", path.display()));
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io(e)),
        };
        let metadata = file.metadata().map_err(io)?;
        let identity = FileId::of(&metadata);
        let previous = self
            .files
            .remove(path)
            .filter(|p| p.file == identity && p.offset <= metadata.len() && !is_zstd(path));
        let (start, mut thread) = previous.map_or((0, None), |p| (p.offset, p.thread));
        let reader: Box<dyn BufRead> = if is_zstd(path) {
            Box::new(BufReader::new(Frames {
                source: Some(BufReader::new(file)),
                frame: None,
            }))
        } else {
            file.seek(SeekFrom::Start(start)).map_err(io)?;
            Box::new(BufReader::new(file))
        };
        let mut batch: Vec<Envelope> = Vec::new();
        let offset = jsonl::complete_lines(path, reader, start, |line, _| {
            match entries(line, &mut thread, &self.registry) {
                Ok(records) => batch.extend(records.into_iter().filter(|env| {
                    hatel_core::ts_epoch(&env.ts) >= Some(retention.cutoff_for(&env.kind))
                })),
                Err(e) => {
                    let path = path.display();
                    self.unreadable = Some(format!("{path}: a record this build cannot read: {e}"));
                }
            }
            if batch.len() >= WRITE_BATCH {
                sink.write_new(&batch)?;
                batch.clear();
            }
            Ok(())
        })?;
        if !batch.is_empty() {
            sink.write_new(&batch)?;
        }
        self.files.insert(
            path.to_path_buf(),
            Progress {
                file: identity,
                len: metadata.len(),
                modified: metadata.modified().map_err(io)?,
                offset,
                thread,
            },
        );
        Ok(())
    }
}

/// A compressed session file's text: its zstd frames one after another.
struct Frames {
    source: Option<BufReader<File>>,
    frame: Option<StreamingDecoder<BufReader<File>, FrameDecoder>>,
}

impl Read for Frames {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if let Some(frame) = &mut self.frame {
                let read = frame.read(buf)?;
                if read > 0 {
                    return Ok(read);
                }
                self.source = self.frame.take().map(StreamingDecoder::into_inner);
            }
            let Some(mut source) = self.source.take() else {
                return Ok(0);
            };
            if source.fill_buf()?.is_empty() {
                return Ok(0);
            }
            self.frame = Some(StreamingDecoder::new(source).map_err(std::io::Error::other)?);
        }
    }
}

/// What every record of one file shares, from the line that opens it.
struct Thread {
    id: String,
    session_id: String,
    agent: Option<String>,
    branch: Option<String>,
    project: Option<ProjectRef>,
}

impl From<SessionMeta> for Thread {
    fn from(meta: SessionMeta) -> Self {
        let project = resolve_project(&meta.cwd).or_else(|| {
            let removed = meta.git.is_some() && !Path::new(&meta.cwd).exists();
            removed.then(|| resolve_removed_project(&meta.cwd))?
        });
        Self {
            session_id: meta.session_id.unwrap_or_else(|| meta.id.clone()),
            id: meta.id,
            agent: agent(&meta.source),
            branch: meta.git.and_then(|git| git.branch),
            project,
        }
    }
}

impl Thread {
    /// The fields every Kind names a thread by.
    fn fields(&self) -> Payload {
        let label = self.project.as_ref().map_or("", |p| p.label.as_str());
        let mut fields = Payload::from([
            ("session_id".into(), self.session_id.clone().into()),
            ("project".into(), label.into()),
        ]);
        if self.id != self.session_id {
            fields.insert("agent_id".into(), self.id.clone().into());
        }
        fields
    }

    fn response(
        &self,
        occurred: String,
        id: &str,
        turn: String,
        mut fields: Payload,
        registry: &Registry,
    ) -> hatel_core::Result<Envelope> {
        fields.insert("response_id".into(), id.into());
        if let Some(branch) = &self.branch {
            fields.insert("branch".into(), branch.clone().into());
        }
        self.record(RESPONSE, occurred, &[id], turn, fields, registry)
    }

    /// The records of an item that is a tool call which ran: the call, and each skill it loaded.
    fn call(&self, completed: Completed, registry: &Registry) -> hatel_core::Result<Vec<Envelope>> {
        let Completed { item, .. } = &completed;
        let name = match (item.name.as_str(), &item.server, &item.tool) {
            ("McpToolCall", Some(server), Some(tool)) => Some(format!("mcp__{server}__{tool}")),
            ("DynamicToolCall" | "CollabAgentToolCall", _, tool) => tool.clone(),
            ("Extension", ..) => item.kind.clone(),
            (
                "CommandExecution" | "FileChange" | "WebSearch" | "ImageView" | "ImageGeneration",
                ..,
            ) => Some(item.name.clone()),
            _ => None,
        };
        let status = item.status.as_deref();
        let (Some(name), true) = (name, completed.thread_id == self.id) else {
            return Ok(Vec::new());
        };
        if status == Some("declined") {
            return Ok(Vec::new());
        }
        let mut fields = self.fields();
        fields.insert("tool_name".into(), name.into());
        fields.insert("tool_use_id".into(), item.id.clone().into());
        let elapsed = completed.completed_at_ms - completed.started_at_ms;
        fields.insert("duration_ms".into(), elapsed.into());
        match status {
            Some("completed") => fields.insert("ok".into(), 1.into()),
            Some("failed") => fields.insert("ok".into(), 0.into()),
            _ => None,
        };
        let occurred = jiff::Timestamp::from_millisecond(completed.completed_at_ms)
            .map_err(|e| hatel_core::Error::InvalidPayload(e.to_string()))?
            .to_string();
        let id = [self.id.as_str(), item.id.as_str()];
        let turn = &completed.turn_id;
        let mut records =
            vec![self.record(TOOL, occurred.clone(), &id, turn.clone(), fields, registry)?];
        for skill in item.skills_read() {
            records.push(self.skill(occurred.clone(), turn, &skill, "implicit", registry)?);
        }
        Ok(records)
    }

    /// The record of a turn loading `skill`. It is keyed by the turn, so loading one again in the
    /// turn adds nothing, and neither does a forked thread's copy of the turn.
    fn skill(
        &self,
        occurred: String,
        turn: &str,
        skill: &str,
        invocation: &str,
        registry: &Registry,
    ) -> hatel_core::Result<Envelope> {
        let mut fields = self.fields();
        fields.insert("skill".into(), skill.into());
        fields.insert("invocation".into(), invocation.into());
        let id = [turn, skill];
        self.record(SKILL, occurred, &id, turn.into(), fields, registry)
    }

    fn record(
        &self,
        kind: &str,
        occurred: String,
        id: &[&str],
        turn: String,
        fields: Payload,
        registry: &Registry,
    ) -> hatel_core::Result<Envelope> {
        if hatel_core::ts_epoch(&occurred).is_none() {
            let error = format!("{occurred:?} is not a time");
            return Err(hatel_core::Error::InvalidPayload(error));
        }
        let mut env = make_envelope(kind, fields, registry, true)?;
        env.ts = occurred;
        env.metadata.source = Some(SOURCE.into());
        env.metadata.correlation_id = Some(turn);
        env.metadata.record_id = Some(source_record_id(kind, id));
        env.metadata.project = self.project.clone();
        Ok(env)
    }
}

/// The role of the agent a thread belongs to: a spawned agent's declared role, or how Codex started
/// one that declares none. `None` for a conversation, whichever client opened it.
fn agent(source: &Value) -> Option<String> {
    let started = source.get("subagent").or_else(|| source.get("internal"))?;
    let (how, detail) = match started {
        Value::String(how) => return Some(how.clone()),
        started => started.as_object()?.iter().next()?,
    };
    let role = match detail {
        Value::String(role) => Some(role.as_str()),
        detail => detail.get("agent_role").and_then(Value::as_str),
    };
    Some(role.unwrap_or(how).to_string())
}

/// The skill whose instructions `path` holds, by the directory it names.
fn skill_at(path: &Path) -> Option<String> {
    let directory = path.parent().filter(|_| path.ends_with("SKILL.md"))?;
    Some(directory.file_name()?.to_str()?.to_string())
}

/// The records `line` holds: `thread` is set from the line that opens the file. A forked thread's
/// file repeats the calls of the thread it came from, which that thread's own file records.
fn entries(
    line: &[u8],
    thread: &mut Option<Thread>,
    registry: &Registry,
) -> Result<Vec<Envelope>, String> {
    fn parse<T: DeserializeOwned>(line: &[u8]) -> Result<T, String> {
        serde_json::from_slice(line).map_err(|e| e.to_string())
    }
    let head: Head = match serde_json::from_slice(line) {
        // What Codex was writing when it was killed: no build can read it.
        Err(e) if !e.is_data() => return Ok(Vec::new()),
        head => head.map_err(|e| e.to_string())?,
    };
    let kind = (head.name.as_str(), head.payload.name.as_deref());
    if kind.0 == "session_meta" {
        if thread.is_none() {
            *thread = Some(parse::<Line<SessionMeta>>(line)?.payload.into());
        }
        return Ok(Vec::new());
    }
    let thread = || thread.as_ref().ok_or("no session_meta precedes it");
    match kind {
        ("token_usage_record", _) => {
            let Line { timestamp, payload } = parse::<Line<UsageRecord>>(line)?;
            let thread = thread()?;
            if payload.thread_id != thread.id {
                return Ok(Vec::new());
            }
            let mut fields = thread.fields();
            fields.extend(payload.usage.fields());
            if let Some(model) = payload.model {
                fields.insert("model".into(), model.into());
            }
            if let Some(agent) = &thread.agent {
                fields.insert("agent".into(), agent.clone().into());
            }
            let id = &payload.response_id;
            thread
                .response(timestamp, id, payload.turn_id, fields, registry)
                .map(|record| vec![record])
        }
        ("event_msg", Some("raw_response_completed")) => {
            let Line { timestamp, payload } = parse::<Line<ReviewerResponse>>(line)?;
            let Some(usage) = payload.token_usage else {
                return Ok(Vec::new());
            };
            let thread = thread()?;
            let mut fields = thread.fields();
            fields.extend(usage.fields());
            fields.insert("model".into(), payload.guardian.model.into());
            fields.insert("agent".into(), "guardian".into());
            let turn = payload.guardian.parent_turn_id;
            thread
                .response(timestamp, &payload.response_id, turn, fields, registry)
                .map(|record| vec![record])
        }
        ("event_msg", Some("item_completed")) => {
            let Line { payload, .. } = parse::<Line<Completed>>(line)?;
            thread()?.call(payload, registry)
        }
        ("response_item", Some("message")) => {
            let Some(metadata) = parse::<Line<Message>>(line)?.payload.metadata else {
                return Ok(Vec::new());
            };
            let kinds = metadata.content_item_kinds.unwrap_or_default();
            if !kinds.iter().any(|kind| kind == SELECTED_SKILL) {
                return Ok(Vec::new());
            }
            let turn = metadata.turn_id.ok_or("a selected skill names no turn")?;
            let Line { timestamp, payload } = parse::<Line<Contents>>(line)?;
            let thread = thread()?;
            let selected = kinds.iter().zip(&payload.content);
            selected
                .filter(|(kind, _)| *kind == SELECTED_SKILL)
                .map(|(_, content)| {
                    let skill = content.selected_skill().ok_or_else(|| {
                        let error = "a selected skill's instructions have an unknown form";
                        hatel_core::Error::InvalidPayload(error.into())
                    })?;
                    thread.skill(timestamp.clone(), &turn, &skill, "explicit", registry)
                })
                .collect()
        }
        _ => Ok(Vec::new()),
    }
    .map_err(|e| e.to_string())
}

// The parts of Codex's session lines a record is made of. Every other field is content or
// bookkeeping and is never read into one.

#[derive(Deserialize)]
struct Line<T> {
    timestamp: String,
    payload: T,
}

/// What a line is: its own type, and its payload's where that has one.
#[derive(Deserialize)]
struct Head {
    #[serde(rename = "type")]
    name: String,
    payload: PayloadHead,
}

#[derive(Deserialize)]
struct PayloadHead {
    #[serde(rename = "type")]
    name: Option<String>,
}

#[derive(Deserialize)]
struct SessionMeta {
    id: String,
    session_id: Option<String>,
    cwd: String,
    #[serde(default)]
    source: Value,
    git: Option<Git>,
}

#[derive(Deserialize)]
struct Git {
    branch: Option<String>,
}

#[derive(Deserialize)]
struct Usage {
    input_tokens: u64,
    cached_input_tokens: u64,
    #[serde(default)]
    cache_write_input_tokens: u64,
    output_tokens: u64,
    reasoning_output_tokens: u64,
}

impl Usage {
    fn fields(&self) -> Payload {
        [
            ("input_tokens", self.input_tokens),
            ("cached_input_tokens", self.cached_input_tokens),
            ("cache_write_input_tokens", self.cache_write_input_tokens),
            ("output_tokens", self.output_tokens),
            ("reasoning_output_tokens", self.reasoning_output_tokens),
        ]
        .map(|(name, count)| (name.to_string(), count.into()))
        .into()
    }
}

#[derive(Deserialize)]
struct UsageRecord {
    thread_id: String,
    turn_id: String,
    response_id: String,
    model: Option<String>,
    usage: Usage,
}

/// A response of the automatic approval reviewer, written to the file of the thread it reviewed.
#[derive(Deserialize)]
struct ReviewerResponse {
    response_id: String,
    guardian: Reviewer,
    token_usage: Option<Usage>,
}

#[derive(Deserialize)]
struct Reviewer {
    parent_turn_id: String,
    model: String,
}

#[derive(Deserialize)]
struct Completed {
    thread_id: String,
    turn_id: String,
    item: Item,
    started_at_ms: i64,
    completed_at_ms: i64,
}

#[derive(Deserialize)]
struct Item {
    #[serde(rename = "type")]
    name: String,
    id: String,
    kind: Option<String>,
    server: Option<String>,
    tool: Option<String>,
    status: Option<String>,
    cwd: Option<String>,
    #[serde(default)]
    parsed_cmd: Vec<Parsed>,
}

impl Item {
    /// The skills whose instructions the command read.
    fn skills_read(&self) -> impl Iterator<Item = String> {
        let cwd = self.cwd.as_deref().and_then(|cwd| {
            let cwd = reqwest::Url::parse(cwd).ok()?;
            cwd.to_file_path().ok()
        });
        let cwd = cwd.unwrap_or_default();
        let read = self.parsed_cmd.iter().filter(|part| part.name == "read");
        read.filter_map(move |part| skill_at(&cwd.join(part.path.as_ref()?)))
    }
}

/// One part of a command as Codex parsed it, and the file a `read` part reads.
#[derive(Deserialize)]
struct Parsed {
    #[serde(rename = "type")]
    name: String,
    path: Option<PathBuf>,
}

/// The classification Codex gives a message's part that holds the instructions of a skill the
/// prompt named.
const SELECTED_SKILL: &str = "skills.selected_skill_instructions";

#[derive(Deserialize)]
struct Message {
    #[serde(rename = "internal_chat_message_metadata_passthrough")]
    metadata: Option<MessageMetadata>,
}

#[derive(Deserialize)]
struct MessageMetadata {
    turn_id: Option<String>,
    /// What each part of the message's content is, in its order.
    content_item_kinds: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct Contents {
    content: Vec<Content>,
}

#[derive(Deserialize)]
struct Content {
    #[serde(default)]
    text: String,
}

impl Content {
    /// The skill a part classified as [`SELECTED_SKILL`] holds. One that comes from no `SKILL.md`
    /// is known by its declared name alone.
    fn selected_skill(&self) -> Option<String> {
        let (name, rest) = self
            .text
            .strip_prefix("<skill>\n<name>")?
            .split_once("</name>\n<path>")?;
        let (path, _) = rest.split_once("</path>")?;
        Some(skill_at(Path::new(path)).unwrap_or_else(|| name.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hatel_core::Settings;
    use ruzstd::encoding::{CompressionLevel, compress_to_vec};
    use serde_json::json;

    struct Fixture {
        cfg: Arc<Config>,
        registry: Arc<Registry>,
        home: PathBuf,
        dir: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let home = dir.path().join("codex");
            std::fs::create_dir_all(home.join("sessions/2026/12/01")).unwrap();
            let mut cfg = Config::from_settings(&Settings::default()).0;
            cfg.state_dir = dir.path().join("state");
            std::fs::create_dir(&cfg.state_dir).unwrap();
            Self {
                cfg: Arc::new(cfg),
                registry: Arc::new(hatel_core::schema::load_core().unwrap()),
                home,
                dir,
            }
        }

        fn sessions(&self) -> Sessions {
            Sessions::new(self.cfg.clone(), self.registry.clone(), self.home.clone())
        }

        fn session_file(&self, name: &str) -> PathBuf {
            self.home.join("sessions/2026/12/01").join(name)
        }

        /// The stored payloads of `kind`, each with its `id`, in the order of those.
        fn stored(&self, kind: &str, id: &str) -> Vec<(String, Value)> {
            let conn = rusqlite::Connection::open(self.cfg.database()).unwrap();
            let mut rows = conn
                .prepare("SELECT payload FROM envelopes WHERE kind = ?1")
                .unwrap();
            let mut stored: Vec<_> = rows
                .query_map([kind], |row| row.get::<_, String>(0))
                .unwrap()
                .map(|payload| serde_json::from_str::<Value>(&payload.unwrap()).unwrap())
                .map(|payload| (payload[id].as_str().unwrap().to_string(), payload))
                .collect();
            stored.sort_by(|a, b| a.0.cmp(&b.0));
            stored
        }
    }

    fn scan(sessions: &mut Sessions) {
        let (_running, stop) = std::sync::mpsc::channel();
        sessions.scan(&stop).unwrap();
    }

    fn line(kind: &str, payload: Value) -> String {
        let now = jiff::Timestamp::now().to_string();
        json!({"timestamp": now, "type": kind, "payload": payload}).to_string() + "\n"
    }

    fn meta(cwd: &Path, source: Value) -> String {
        line(
            "session_meta",
            json!({"id": "thread", "session_id": "session", "cwd": cwd, "source": source,
                "git": {"branch": "feat/x"}}),
        )
    }

    fn usage(thread: &str, response: &str) -> String {
        line(
            "token_usage_record",
            json!({"thread_id": thread, "turn_id": "turn", "response_id": response,
                "model": "gpt-6.2-sol", "usage": {"input_tokens": 100, "cached_input_tokens": 80,
                "output_tokens": 9, "reasoning_output_tokens": 4}}),
        )
    }

    fn completed(thread: &str, mut item: Value) -> String {
        let end = jiff::Timestamp::now().as_millisecond();
        item["command"] = "secret".into();
        line(
            "event_msg",
            json!({"type": "item_completed", "thread_id": thread, "turn_id": "turn", "item": item,
                "started_at_ms": end - 250, "completed_at_ms": end}),
        )
    }

    #[test]
    fn a_thread_records_its_own_responses_and_the_calls_that_ran() {
        let fixture = Fixture::new();
        let repo = fixture.dir.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let removed = repo.join(".worktrees/landed");
        let spawned = json!({"subagent": {"thread_spawn": {"agent_role": "reviewer"}}});
        let command = |id: &str, status: &str| json!({"type": "CommandExecution", "id": id, "status": status});
        let text = [
            meta(&removed, spawned),
            usage("parent", "inherited"),
            completed("parent", command("inherited", "completed")),
            line(
                "response_item",
                json!({"role": "user", "content": "secret"}),
            ),
            usage("thread", "own"),
            line(
                "event_msg",
                json!({"type": "raw_response_completed", "response_id": "approval",
                    "guardian": {"parent_turn_id": "turn", "model": "codex-auto-review"},
                    "token_usage": {"input_tokens": 5, "cached_input_tokens": 0,
                    "output_tokens": 1, "reasoning_output_tokens": 0}}),
            ),
            completed("thread", command("ran", "completed")),
            completed("thread", command("broke", "failed")),
            completed("thread", command("refused", "declined")),
            completed(
                "thread",
                json!({"type": "McpToolCall", "id": "mcp", "server": "docs", "tool": "search",
                    "status": "completed"}),
            ),
            completed("thread", json!({"type": "WebSearch", "id": "web"})),
            completed("thread", json!({"type": "AgentMessage", "id": "message"})),
        ];
        std::fs::write(fixture.session_file("a.jsonl"), text.concat()).unwrap();
        scan(&mut fixture.sessions());

        let label = resolve_project(&repo.to_string_lossy()).unwrap().label;
        assert_eq!(
            fixture.stored(RESPONSE, "response_id"),
            [
                (
                    "approval".to_string(),
                    json!({"session_id": "session", "agent_id": "thread", "agent": "guardian",
                        "response_id": "approval", "project": label, "branch": "feat/x",
                        "model": "codex-auto-review", "input_tokens": 5, "cached_input_tokens": 0,
                        "cache_write_input_tokens": 0, "output_tokens": 1,
                        "reasoning_output_tokens": 0})
                ),
                (
                    "own".to_string(),
                    json!({"session_id": "session", "agent_id": "thread", "agent": "reviewer",
                        "response_id": "own", "project": label, "branch": "feat/x",
                        "model": "gpt-6.2-sol", "input_tokens": 100, "cached_input_tokens": 80,
                        "cache_write_input_tokens": 0, "output_tokens": 9,
                        "reasoning_output_tokens": 4})
                ),
            ]
        );
        let call = |id: &str, name: &str, ok: Option<i64>| {
            let mut call = json!({"session_id": "session", "agent_id": "thread", "project": label,
                "tool_use_id": id, "tool_name": name, "duration_ms": 250});
            if let Some(ok) = ok {
                call["ok"] = ok.into();
            }
            (id.to_string(), call)
        };
        assert_eq!(
            fixture.stored(TOOL, "tool_use_id"),
            [
                call("broke", "CommandExecution", Some(0)),
                call("mcp", "mcp__docs__search", Some(1)),
                call("ran", "CommandExecution", Some(1)),
                call("web", "WebSearch", None),
            ]
        );
    }

    #[test]
    fn a_turn_records_each_skill_it_loaded_once() {
        let fixture = Fixture::new();
        let cwd = reqwest::Url::from_directory_path(fixture.dir.path().join("skills/lint"));
        let read = |thread: &str, status: &str, kind: &str, path: &str| {
            completed(
                thread,
                json!({"type": "CommandExecution", "id": path, "status": status,
                    "cwd": cwd.as_ref().unwrap().as_str(),
                    "parsed_cmd": [{"type": kind, "path": path}]}),
            )
        };
        let selected = |text: &str| {
            line(
                "response_item",
                json!({"type": "message", "role": "user",
                    "content": [{"type": "input_text", "text": "$release <skill>"},
                        {"type": "input_text", "text": text}],
                    "internal_chat_message_metadata_passthrough": {"turn_id": "turn",
                        "content_item_kinds": ["user.text", SELECTED_SKILL]}}),
            )
        };
        let release = "<skill>\n<name>release</name>\n<path>/r/release/SKILL.md</path>\nsecret";
        let text = [
            meta(fixture.dir.path(), json!("cli")),
            read("parent", "completed", "read", "../inherited/SKILL.md"),
            selected(release),
            read("thread", "completed", "read", "../release/SKILL.md"),
            read("thread", "failed", "read", "SKILL.md"),
            read("thread", "completed", "read", "SKILL.md"),
            read("thread", "declined", "read", "../refused/SKILL.md"),
            read("thread", "completed", "search", "../searched/SKILL.md"),
            read("thread", "completed", "read", "../release/notes.md"),
        ];
        std::fs::write(fixture.session_file("a.jsonl"), text.concat()).unwrap();
        scan(&mut fixture.sessions());
        let skill = |name: &str, invocation: &str| {
            let fields = json!({"session_id": "session", "agent_id": "thread", "project": "",
                "skill": name, "invocation": invocation});
            (name.to_string(), fields)
        };
        assert_eq!(
            fixture.stored(SKILL, "skill"),
            [skill("lint", "implicit"), skill("release", "explicit")]
        );

        let reshaped = text.concat() + &selected("<skill name=\"release\">");
        std::fs::write(fixture.session_file("a.jsonl"), reshaped).unwrap();
        let (_running, stop) = std::sync::mpsc::channel();
        assert!(fixture.sessions().scan(&stop).is_err());
    }

    /// Codex appends to a file while it is read, compresses it later and moves an archived
    /// session's. None of that may lose a response or count one twice.
    #[test]
    fn a_growing_moved_or_compressed_file_is_recorded_once() {
        let fixture = Fixture::new();
        let ids = |fixture: &Fixture| {
            let stored = fixture.stored(RESPONSE, "response_id");
            stored.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
        };
        let plain = fixture.session_file("a.jsonl");
        let (first, second) = (usage("thread", "1"), usage("thread", "2"));
        let start = meta(fixture.dir.path(), json!("cli")) + &first;
        std::fs::write(&plain, start.clone() + &second[..20]).unwrap();
        let mut sessions = fixture.sessions();
        scan(&mut sessions);
        assert_eq!(ids(&fixture), ["1"]);
        std::fs::write(&plain, start.clone() + &second).unwrap();
        scan(&mut sessions);
        assert_eq!(ids(&fixture), ["1", "2"]);

        let whole = start + &second + &usage("thread", "3");
        std::fs::remove_file(&plain).unwrap();
        let archived = fixture.home.join("archived_sessions");
        std::fs::create_dir(&archived).unwrap();
        let (head, tail) = whole.split_at(whole.len() / 2);
        let frame = |text: &str| compress_to_vec(text.as_bytes(), CompressionLevel::Fastest);
        std::fs::write(
            archived.join("a.jsonl.zst"),
            [frame(head), frame(tail)].concat(),
        )
        .unwrap();
        assert_eq!(Coverage::of(&fixture.cfg, &fixture.home).unwrap().unread, 1);
        scan(&mut fixture.sessions());
        assert_eq!(ids(&fixture), ["1", "2", "3"]);
    }

    #[test]
    fn a_new_ledger_is_given_the_sessions_an_earlier_one_was() {
        let fixture = Fixture::new();
        let text = meta(&fixture.home, json!("cli")) + &usage("thread", "resp_1");
        std::fs::write(fixture.session_file("rollout.jsonl"), text).unwrap();
        scan(&mut fixture.sessions());
        assert!(
            Coverage::of(&fixture.cfg, &fixture.home)
                .unwrap()
                .through
                .is_some()
        );

        std::fs::rename(fixture.cfg.database(), fixture.dir.path().join("aside.db")).unwrap();
        assert!(Coverage::of(&fixture.cfg, &fixture.home).unwrap().overdue());
        scan(&mut fixture.sessions());
        assert_eq!(fixture.stored(RESPONSE, "response_id").len(), 1);
    }

    #[test]
    fn a_record_this_build_cannot_read_keeps_its_file_unread() {
        let fixture = Fixture::new();
        let cut = &usage("thread", "cut")[..40];
        let path = fixture.session_file("a.jsonl");
        let text = meta(fixture.dir.path(), json!("cli")) + cut + "\n" + &usage("thread", "1");
        std::fs::write(&path, &text).unwrap();
        scan(&mut fixture.sessions());
        let coverage = || Coverage::of(&fixture.cfg, &fixture.home).unwrap();
        assert_eq!(coverage().unread, 0);

        let state = fixture.cfg.state_dir.join(READ_THROUGH);
        let fewer = std::fs::read_to_string(&state)
            .unwrap()
            .replace(SKILL, TOOL);
        std::fs::write(&state, fewer).unwrap();
        assert_eq!(coverage().unread, 1);

        let reshaped = usage("thread", "2").replace("response_id", "renamed");
        std::fs::write(&path, text + &reshaped + &usage("thread", "3")).unwrap();
        let mut sessions = fixture.sessions();
        let (_running, stop) = std::sync::mpsc::channel();
        assert!(sessions.scan(&stop).is_err() && sessions.scan(&stop).is_err());
        assert_eq!(coverage().unread, 1);
        assert_eq!(fixture.stored(RESPONSE, "response_id").len(), 2);
    }

    #[test]
    fn only_a_spawned_thread_names_an_agent() {
        for (source, expected) in [
            (json!("cli"), None),
            (json!({"custom": "chatgpt"}), None),
            (json!({"subagent": "review"}), Some("review")),
            (json!({"subagent": {"other": "guardian"}}), Some("guardian")),
            (
                json!({"subagent": {"thread_spawn": {"depth": 1}}}),
                Some("thread_spawn"),
            ),
            (
                json!({"internal": "memory_consolidation"}),
                Some("memory_consolidation"),
            ),
        ] {
            assert_eq!(agent(&source).as_deref(), expected, "{source}");
        }
    }
}
