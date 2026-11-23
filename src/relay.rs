//! The bridge's relay: newline-delimited JSON-RPC lines between the host and the daemon.
//!
//! The relay copies whole lines and reads only their JSON-RPC envelope: which requests the
//! daemon has not answered, and the host's `initialize` handshake. That is enough to outlive
//! the daemon. When it goes away (a newer build replaced it, or `crosscut daemon stop`), the
//! bridge reconnects, replays the handshake under an ID of its own and swallows its answer,
//! and answers each request left unanswered with a `cancelled` error the host can retry.
//! Workspace IDs are durable, so the host's IDs keep working (ADR 0002, sections 1 and 2).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::{Duration, Instant};

use crosscut_protocol::Mode;
use crosscut_protocol::rpc::JSONRPC;
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc::Receiver;

use crate::connect::{self, Connection, Failure, Reach};

/// The ID the bridge gives the `initialize` it replays, so its answer is told apart.
const REPLAY_ID: &str = "crosscut-bridge-resume";
/// How long a bridge whose daemon went away leaves for the client that replaced it to start
/// its successor, before starting one itself.
const SUCCESSOR_WAIT: Duration = Duration::from_secs(1);
/// How long a bridge keeps trying to reach a successor at all.
const RESUME_WAIT: Duration = Duration::from_secs(30);
/// How long the successor may take to answer the replayed handshake.
const HANDSHAKE_WAIT: Duration = Duration::from_secs(10);

pub const RESUMED: &str = "The Crosscut daemon stopped while this call ran (a newer build \
    replaced it, or it was stopped). The bridge reconnected to the current daemon; call it again.";
pub const LOST: &str = "The Crosscut daemon stopped while this call ran and no daemon could be \
    reached again:";

pub enum Ended {
    /// The host closed stdin, or stdout is gone.
    Host,
    /// The daemon closed the connection or failed.
    Daemon,
}

/// What the relay knows of the host's MCP session.
#[derive(Default)]
pub struct Session {
    /// The host's `initialize` request, replayed on a new connection.
    initialize: Option<Value>,
    /// The host's `notifications/initialized`, replayed after the answer to `initialize`.
    initialized: Option<Value>,
    /// Requests sent to the daemon and not yet answered, by their ID's JSON text.
    pending: BTreeMap<String, Value>,
    upstream: Lines,
    downstream: Lines,
}

impl Session {
    fn sent(&mut self, line: &[u8]) {
        for message in messages(line) {
            let (Some(method), Some(id)) = (
                message.get("method").and_then(Value::as_str),
                message.get("id"),
            ) else {
                if message.get("method").and_then(Value::as_str)
                    == Some("notifications/initialized")
                {
                    self.initialized = Some(message.clone());
                }
                continue;
            };
            if method == "initialize" {
                self.initialize = Some(message.clone());
            }
            self.pending.insert(id.to_string(), id.clone());
        }
    }

    fn received(&mut self, line: &[u8]) {
        for message in messages(line) {
            if message.get("method").is_none()
                && let Some(id) = message.get("id")
            {
                self.pending.remove(&id.to_string());
            }
        }
    }

    /// Answers every request the daemon left unanswered, and forgets the daemon's partial line.
    /// A partial host line is kept: its rest completes it for the next connection.
    pub fn fail_pending(&mut self, output: &std::sync::mpsc::Sender<Vec<u8>>, message: &str) {
        for (_, id) in std::mem::take(&mut self.pending) {
            let error = json!({
                "jsonrpc": JSONRPC,
                "id": id,
                "error": {"code": -32000, "message": message, "data": {"code": "cancelled"}},
            });
            let _ = output.send(format!("{error}\n").into_bytes());
        }
        self.downstream = Lines::default();
    }
}

/// The JSON-RPC messages of one line: an object, or each object of a batch.
fn messages(line: &[u8]) -> Vec<Value> {
    match serde_json::from_slice::<Value>(line) {
        Ok(Value::Array(batch)) => batch,
        Ok(message @ Value::Object(_)) => vec![message],
        _ => Vec::new(),
    }
}

/// Bytes split into whole lines, each with its newline.
#[derive(Default)]
struct Lines {
    partial: Vec<u8>,
}

impl Lines {
    fn push(&mut self, bytes: &[u8]) -> Vec<Vec<u8>> {
        self.partial.extend_from_slice(bytes);
        let mut lines = Vec::new();
        while let Some(end) = self.partial.iter().position(|&b| b == b'\n') {
            lines.push(self.partial.drain(..=end).collect());
        }
        lines
    }
}

/// Copies whole lines both ways until one side ends.
pub async fn run<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    read: &mut R,
    write: &mut W,
    chunks: &mut Receiver<Vec<u8>>,
    output: &std::sync::mpsc::Sender<Vec<u8>>,
    session: &mut Session,
) -> Ended {
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        tokio::select! {
            chunk = chunks.recv() => {
                let Some(chunk) = chunk else { return Ended::Host };
                let lines = session.upstream.push(&chunk);
                // Every line is noted before any is sent: a request the daemon never took,
                // because a write before it failed, is answered too.
                for line in &lines {
                    session.sent(line);
                }
                for line in lines {
                    if write.write_all(&line).await.is_err() {
                        return Ended::Daemon;
                    }
                }
            }
            read = read.read(&mut buffer) => {
                let n = match read {
                    Ok(0) | Err(_) => return Ended::Daemon,
                    Ok(n) => n,
                };
                for line in session.downstream.push(&buffer[..n]) {
                    session.received(&line);
                    if output.send(line).is_err() {
                        return Ended::Host;
                    }
                }
            }
        }
    }
}

/// Reaches the daemon that answers now and replays the host's handshake on it.
pub async fn resume(state: &Path, session: &Session) -> Result<Connection, String> {
    let begun = Instant::now();
    let (mut read, mut write) = loop {
        // The client that replaced the daemon starts its successor; this one starts it only
        // when none did, so a bridge of an older install does not bring its build back.
        let reach = Reach {
            start: begun.elapsed() >= SUCCESSOR_WAIT,
            replace_other_build: false,
        };
        match connect::open(state, Mode::Mcp, reach).await {
            Ok(connection) => break connection,
            Err(Failure::NotRunning | Failure::Gone(_)) if begun.elapsed() < RESUME_WAIT => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => return Err(e.to_string()),
        }
    };
    if let Some(initialize) = &session.initialize {
        let mut replay = initialize.clone();
        replay["id"] = json!(REPLAY_ID);
        write
            .write_all(format!("{replay}\n").as_bytes())
            .await
            .map_err(|e| format!("replaying the handshake failed: {e}"))?;
        let answer = tokio::time::timeout(HANDSHAKE_WAIT, async {
            let mut line = String::new();
            loop {
                line.clear();
                match read.read_line(&mut line).await {
                    Ok(0) => return Err("the daemon closed the connection".to_owned()),
                    Err(e) => return Err(e.to_string()),
                    Ok(_) => {}
                }
                let message: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if message.get("id") == Some(&json!(REPLAY_ID)) {
                    return Ok(message);
                }
            }
        })
        .await
        .map_err(|_| format!("the daemon did not answer the handshake within {HANDSHAKE_WAIT:?}"))?
        .map_err(|e| format!("replaying the handshake failed: {e}"))?;
        if let Some(error) = answer.get("error") {
            return Err(format!(
                "the daemon refused the replayed handshake: {error}"
            ));
        }
        if let Some(initialized) = &session.initialized {
            write
                .write_all(format!("{initialized}\n").as_bytes())
                .await
                .map_err(|e| format!("replaying the handshake failed: {e}"))?;
        }
    }
    Ok((read, write))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_session_tracks_unanswered_requests_and_the_handshake_across_split_lines() {
        let mut session = Session::default();
        let init = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let mut sent = Vec::new();
        for chunk in [&init[..10], &init[10..], b"\n{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n{\"jsonrpc\":\"2.0\",\"id\":\"a\",\"method\":\"tools/call\"}\n"] {
            for line in session.upstream.push(chunk) {
                session.sent(&line);
                sent.push(line);
            }
        }
        assert_eq!(sent.len(), 3);
        assert!(session.initialize.is_some() && session.initialized.is_some());
        assert_eq!(session.pending.len(), 2);
        for line in session.downstream.push(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{}}\n{\"jsonrpc\":\"2.0\",\"id\":\"a\"",
        ) {
            session.received(&line);
        }
        // The call's answer was cut off by the daemon going away: it is still owed.
        let (output, answers) = std::sync::mpsc::channel();
        session.fail_pending(&output, RESUMED);
        let answer: Value = serde_json::from_slice(&answers.try_recv().unwrap()).unwrap();
        assert_eq!(answer["id"], "a");
        assert_eq!(answer["error"]["data"]["code"], "cancelled");
        assert!(answers.try_recv().is_err());
    }

    /// A daemon that takes nothing: every write fails, as on a pipe whose server is gone.
    struct Gone;

    impl AsyncWrite for Gone {
        fn poll_write(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &[u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(Err(std::io::ErrorKind::BrokenPipe.into()))
        }

        fn poll_flush(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn poll_shutdown(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<std::io::Result<()>> {
            std::task::Poll::Ready(Ok(()))
        }
    }

    /// Two requests arrive in one chunk just as the daemon goes: the first write fails, and
    /// both are still answered, so the host waits for neither.
    #[tokio::test]
    async fn every_request_of_a_chunk_the_daemon_never_took_is_answered() {
        let mut session = Session::default();
        // A daemon side that never sends anything, so only the write can end the relay.
        let (_daemon, mut read) = tokio::io::duplex(64);
        let (input, mut chunks) = tokio::sync::mpsc::channel(1);
        input
            .send(
                b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/call\"}\n\
                  {\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/call\"}\n"
                    .to_vec(),
            )
            .await
            .unwrap();
        let (output, answers) = std::sync::mpsc::channel();
        let ended = run(&mut read, &mut Gone, &mut chunks, &output, &mut session).await;
        assert!(matches!(ended, Ended::Daemon));
        session.fail_pending(&output, RESUMED);
        let mut ids: Vec<Value> = answers
            .try_iter()
            .map(|line| serde_json::from_slice::<Value>(&line).unwrap()["id"].clone())
            .collect();
        ids.sort_by_key(Value::to_string);
        assert_eq!(ids, [json!(1), json!(2)]);
    }

    /// A host line half read when the daemon goes is the host's: its rest completes it on the
    /// next connection.
    #[test]
    fn a_host_line_split_across_a_reconnect_arrives_whole() {
        let mut session = Session::default();
        let line = b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/call\"}\n";
        assert!(session.upstream.push(&line[..20]).is_empty());
        let (output, _answers) = std::sync::mpsc::channel();
        session.fail_pending(&output, RESUMED);
        assert_eq!(session.upstream.push(&line[20..]), [line.to_vec()]);
    }
}
