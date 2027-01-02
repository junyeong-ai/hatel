//! What a running receiver says about itself, and how `doctor` asks. A receiver keeps the binary
//! it started from, and the configuration it read then, so after an upgrade or an edit to
//! `config.toml` the receiver answering on the port is not necessarily configured like the process
//! diagnosing it; the only way to know is to ask the process. The answer is an HTTP
//! `GET /healthz` on the OTLP port — the address Claude Code already pushes to — carrying the
//! build and the store as JSON, so a shell can read it the same way
//! (`curl localhost:4318/healthz`).

use std::collections::BTreeMap;
use std::io::{Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hatel_core::{Config, Settings};
use serde::{Deserialize, Serialize};

pub const IDENTITY_PATH: &str = "/healthz";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
/// The whole exchange after connecting — a server that trickles bytes is cut off here, not
/// granted this much per read.
const ANSWER_DEADLINE: Duration = Duration::from_secs(2);
/// Enough for any identity answer; a foreign server's page is cut here rather than read whole.
const MAX_ANSWER_BYTES: usize = 64 * 1024;

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Identity {
    /// The configuration file the receiver resolved when it started. Absent where the platform has
    /// no configuration directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<PathBuf>,
    pub service: String,
    /// The store the receiver writes, as it resolved its configuration when it started.
    pub storage: Store,
    pub version: String,
    pub capabilities: Capabilities,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage_error: Option<String>,
    /// What native forwarding has done since the receiver started. Absent where no destination
    /// takes native signals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forwarding: Option<Forwarding>,
}

/// Native forwarding since the receiver started. Forwarding does not retry, so a failed or dropped
/// batch never reached its destination.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Forwarding {
    pub destinations: Vec<ForwardingDestination>,
    /// Batches dropped because a destination's queue was full.
    pub dropped_queue_full: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ForwardingDestination {
    pub endpoint: String,
    pub delivered: u64,
    pub failed: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_failure: Option<String>,
    /// Absent from a receiver of a build that does not count them.
    #[serde(default)]
    pub withheld: Withheld,
}

/// Batches a destination's filters kept from it, by what each batch's records name.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Withheld {
    /// A project the destination does not take, or work outside any repository.
    pub project: u64,
    /// A Claude account the destination does not take, or no account.
    pub account: u64,
    /// A session whose start no hook reported, so its project is not known.
    pub unknown_session: u64,
}

#[derive(Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct Capabilities {
    pub local_decode_protocol: String,
    pub local_metric_types: Vec<String>,
    pub forward_signals: Vec<String>,
    pub durable_local_records: bool,
}

/// The settings that decide which records a store holds: where it is, how long it keeps them and
/// whose Codex sessions it takes. Two processes that differ in any read and write different data.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Store {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_home: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub kind_retention_days: BTreeMap<String, i64>,
    pub retention_days: i64,
    pub state_dir: PathBuf,
}

impl Store {
    pub fn of(cfg: &Config) -> Self {
        Self {
            codex_home: cfg.codex_home.clone(),
            kind_retention_days: cfg.kind_retention_days.clone(),
            retention_days: cfg.retention_days,
            state_dir: cfg.state_dir.clone(),
        }
    }
}

impl Identity {
    /// This build, serving `cfg`.
    pub fn of(cfg: &Config) -> Self {
        Self {
            config: Settings::path(),
            service: "hatel".to_string(),
            storage: Store::of(cfg),
            version: env!("CARGO_PKG_VERSION").to_string(),
            cost_error: None,
            storage_error: hatel_core::sink::write_readiness(&cfg.database())
                .err()
                .map(|e| e.to_string()),
            forwarding: None,
            capabilities: Capabilities {
                local_decode_protocol: "http/json".into(),
                local_metric_types: vec!["sum".into(), "gauge".into()],
                forward_signals: hatel_core::OtlpSignal::ALL
                    .iter()
                    .map(|signal| signal.as_str().to_string())
                    .collect(),
                durable_local_records: true,
            },
        }
    }
}

/// What answered at an authority (`host:port`).
#[derive(Debug, PartialEq, Eq)]
pub enum Probe {
    /// A hatel receiver, and what it says about itself.
    Receiver(Box<Identity>),
    /// Something accepted the connection but did not identify as a hatel receiver.
    Foreign,
    /// No connection, and why.
    Unreachable(String),
}

pub fn probe(authority: &str) -> Probe {
    let mut stream = match connect(authority) {
        Ok(s) => s,
        Err(e) => return Probe::Unreachable(e),
    };
    let request =
        format!("GET {IDENTITY_PATH} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n\r\n");
    let started = Instant::now();
    let _ = stream.set_write_timeout(Some(ANSWER_DEADLINE));
    if let Err(e) = stream.write_all(request.as_bytes()) {
        return Probe::Unreachable(e.to_string());
    }
    // Whatever arrived by the deadline is judged: a server that ignores `Connection: close`, or
    // trickles bytes, gets no longer than a silent one.
    let mut answer = Vec::new();
    let mut chunk = [0u8; 4096];
    while answer.len() < MAX_ANSWER_BYTES {
        let Some(left) = ANSWER_DEADLINE.checked_sub(started.elapsed()) else {
            break;
        };
        let _ = stream.set_read_timeout(Some(left));
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => answer.extend_from_slice(&chunk[..n]),
        }
    }
    identify(&answer)
}

fn connect(authority: &str) -> Result<TcpStream, String> {
    let addrs = authority.to_socket_addrs().map_err(|e| e.to_string())?;
    let mut last = format!("{authority} resolves to no address");
    for addr in addrs {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(s) => return Ok(s),
            Err(e) => last = e.to_string(),
        }
    }
    Err(last)
}

/// Judge an HTTP/1.1 answer: a 200 whose body is an [`Identity`] naming this service is a
/// receiver; anything else is foreign. Only the status line and the body are read, and the body
/// is taken as it lies after the headers — the receiver sends it whole with a `Content-Length`
/// and closes, so a chunked answer (a proxy in front of one) reads as foreign.
fn identify(answer: &[u8]) -> Probe {
    let text = String::from_utf8_lossy(answer);
    let Some((head, body)) = text.split_once("\r\n\r\n") else {
        return Probe::Foreign;
    };
    let status = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    if status != Some(200) {
        return Probe::Foreign;
    }
    match serde_json::from_str::<Identity>(body.trim()) {
        Ok(id) if id.service == "hatel" => Probe::Receiver(Box::new(id)),
        _ => Probe::Foreign,
    }
}

/// The parsed host and port used by the receiver probe, without credentials, path or query.
pub fn authority(endpoint: &str) -> Option<String> {
    let url = reqwest::Url::parse(endpoint).ok()?;
    Some(format!(
        "{}:{}",
        url.host_str()?,
        url.port_or_known_default()?
    ))
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;

    use super::*;

    /// A one-shot server answering `response` to whatever arrives, on a port of the OS's choice.
    fn server(response: &'static str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let _ = s.write_all(response.as_bytes());
        });
        authority
    }

    #[test]
    fn a_receiver_answers_its_build() {
        let identity = Identity {
            config: None,
            service: "hatel".to_string(),
            storage: Store {
                codex_home: None,
                kind_retention_days: BTreeMap::new(),
                retention_days: 90,
                state_dir: "/state".into(),
            },
            version: "9.9.9".to_string(),
            capabilities: Capabilities::default(),
            cost_error: None,
            storage_error: None,
            forwarding: None,
        };
        let body = serde_json::to_string(&identity).unwrap();
        let authority = server(Box::leak(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .into_boxed_str(),
        ));
        assert_eq!(probe(&authority), Probe::Receiver(Box::new(identity)));
    }

    #[test]
    fn a_server_that_is_not_a_receiver_is_foreign() {
        for response in [
            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
            "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}",
            "HTTP/1.1 200 OK\r\nContent-Length: 40\r\n\r\n{\"service\":\"other\",\"version\":\"1.0.0\"}",
            "not http at all",
        ] {
            assert_eq!(probe(&server(response)), Probe::Foreign, "{response:?}");
        }
    }

    #[test]
    fn a_server_that_trickles_is_cut_off_at_the_deadline() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.read(&mut [0u8; 1024]);
            for byte in b"HTTP/1.1 200 OK\r\n".iter().cycle() {
                if s.write_all(&[*byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });
        let started = Instant::now();
        assert_eq!(probe(&authority), Probe::Foreign);
        assert!(started.elapsed() < ANSWER_DEADLINE + Duration::from_secs(1));
    }

    #[test]
    fn a_closed_port_is_unreachable() {
        // Port 0 is never listened on. A port freed by dropping a listener is not closed for
        // long: the other tests bind ephemeral ports concurrently and can be handed it.
        assert!(matches!(probe("127.0.0.1:0"), Probe::Unreachable(_)));
    }

    #[test]
    fn an_endpoint_reduces_to_its_authority() {
        for (endpoint, expected) in [
            ("http://127.0.0.1:4318", "127.0.0.1:4318"),
            ("http://localhost:4318/", "localhost:4318"),
            ("http://[::1]:4318/v1/metrics", "[::1]:4318"),
            ("http://localhost?source=telemetry", "localhost:80"),
            ("http://LOCALHOST:4318/v1/logs", "localhost:4318"),
        ] {
            assert_eq!(authority(endpoint).as_deref(), Some(expected));
        }
        assert_eq!(authority("127.0.0.1:4318"), None);
    }
}
