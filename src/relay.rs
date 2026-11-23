//! The bridge's relay: newline-delimited JSON-RPC lines between the host and the daemon.
//!
//! The relay copies whole lines and reads only their JSON-RPC envelope: which requests the
//! daemon has not answered, the host's `initialize` handshake, and the workspaces the host
//! opened. That is enough to outlive the daemon. When it goes away (a newer build replaced
//! it, or `crosscut daemon stop`), the bridge reconnects, replays the handshake and opens
//! each root the host had open again, under IDs of its own whose answers it swallows, and
//! answers each request left unanswered with a `cancelled` error the host can retry.
//! Workspace IDs are durable, so the host's IDs keep working, and its workspaces stay
//! attached and watched (ADR 0002, sections 1 and 2).

use std::collections::{BTreeMap, BTreeSet};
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
/// The prefix of the IDs the bridge gives the `workspace_open` calls it replays. Their
/// answers never reach the host.
const REOPEN_ID: &str = "crosscut-bridge-open-";
/// The MCP tools whose calls the bridge follows, so the host's attachments outlive a daemon.
const OPEN_TOOL: &str = "workspace_open";
const RELEASE_TOOL: &str = "workspace_release";
/// How long a bridge whose daemon went away leaves for the client that replaced it to start
/// its successor, before starting one itself.
const SUCCESSOR_WAIT: Duration = Duration::from_secs(1);
/// How long a bridge keeps trying to reach a successor at all.
const RESUME_WAIT: Duration = Duration::from_secs(30);
/// How long the successor may take to answer the replayed handshake, and the opens after it.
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
    /// The host's `workspace_open` calls not yet answered: their `root`, by the ID's text.
    opening: BTreeMap<String, String>,
    /// The bridge's own `workspace_open` calls not yet answered: their `root`, by ID.
    reopening: BTreeMap<String, String>,
    /// The roots the host holds attachments to, by the `root` argument it opened them with.
    opened: BTreeMap<String, Opened>,
    upstream: Lines,
    downstream: Lines,
}

/// The attachments the host holds to one root.
///
/// An attachment is a lease of one connection (ADR 0002, "Attachments"), so those the host
/// was given end with the daemon that gave them. On each new connection the bridge opens the
/// root once more and holds that one attachment for all the host's earlier ones; releasing
/// the last of them releases it.
#[derive(Default)]
struct Opened {
    /// Attachments the current daemon gave the host.
    live: BTreeSet<String>,
    /// Attachments an earlier daemon gave the host, which the bridge stands in for.
    carried: BTreeSet<String>,
    /// The attachment the bridge holds for `carried` on the current connection.
    standing: Option<String>,
}

impl Opened {
    fn is_empty(&self) -> bool {
        self.live.is_empty() && self.carried.is_empty()
    }
}

impl Session {
    /// Notes the host's line and returns it as it goes to the daemon: unchanged, except that
    /// a release of an attachment the bridge stands in for releases the bridge's.
    fn sent(&mut self, line: Vec<u8>) -> Vec<u8> {
        let (mut batch, is_batch) = match serde_json::from_slice::<Value>(&line) {
            Ok(Value::Array(batch)) => (batch, true),
            Ok(message @ Value::Object(_)) => (vec![message], false),
            _ => return line,
        };
        let mut rewritten = false;
        for message in &mut batch {
            rewritten |= self.note(message);
        }
        if !rewritten {
            return line;
        }
        let message = if is_batch {
            Value::Array(batch)
        } else {
            batch.swap_remove(0)
        };
        format!("{message}\n").into_bytes()
    }

    /// Notes one message of the host's; returns whether it was rewritten.
    fn note(&mut self, message: &mut Value) -> bool {
        let (Some(method), Some(id)) = (
            message.get("method").and_then(Value::as_str),
            message.get("id"),
        ) else {
            if message.get("method").and_then(Value::as_str) == Some("notifications/initialized") {
                self.initialized = Some(message.clone());
            }
            return false;
        };
        let key = id.to_string();
        self.pending.insert(key.clone(), id.clone());
        match method {
            "initialize" => self.initialize = Some(message.clone()),
            "tools/call" => {
                let params = &message["params"];
                let argument = |name: &str| params["arguments"][name].as_str().map(str::to_owned);
                match params["name"].as_str() {
                    Some(OPEN_TOOL) => {
                        if let Some(root) = argument("root") {
                            self.opening.insert(key, root);
                        }
                    }
                    Some(RELEASE_TOOL) => {
                        if let Some(standing) = argument("attachment_id")
                            .and_then(|attachment| self.released(&attachment))
                        {
                            message["params"]["arguments"]["attachment_id"] = json!(standing);
                            return true;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        false
    }

    /// Forgets an attachment the host releases. Returns the bridge's own attachment to
    /// release instead, when the host released the last one an earlier daemon gave it.
    fn released(&mut self, attachment: &str) -> Option<String> {
        let (root, opened) = self.opened.iter_mut().find(|(_, opened)| {
            opened.live.contains(attachment) || opened.carried.contains(attachment)
        })?;
        let root = root.clone();
        let standing = if opened.live.remove(attachment) {
            None
        } else {
            opened.carried.remove(attachment);
            if opened.carried.is_empty() {
                opened.standing.take()
            } else {
                None
            }
        };
        if opened.is_empty() {
            self.opened.remove(&root);
        }
        standing
    }

    /// Notes the daemon's line; returns whether it goes to the host. Answers to the bridge's
    /// own calls do not.
    fn received(&mut self, line: &[u8]) -> bool {
        let mut forward = true;
        for message in messages(line) {
            if message.get("method").is_some() {
                continue;
            }
            let Some(id) = message.get("id") else {
                continue;
            };
            let key = id.to_string();
            if let Some(own) = id
                .as_str()
                .filter(|id| id.starts_with(REOPEN_ID) || *id == REPLAY_ID)
            {
                forward = false;
                if let Some(root) = self.reopening.remove(own) {
                    self.reopened(root, &message);
                }
                continue;
            }
            if let Some(root) = self.opening.remove(&key)
                && let Some(attachment) = attachment_of(&message)
            {
                self.opened.entry(root).or_default().live.insert(attachment);
            }
            self.pending.remove(&key);
        }
        forward
    }

    /// Notes the answer to the bridge's own open of `root`.
    fn reopened(&mut self, root: String, answer: &Value) {
        let Some(opened) = self.opened.get_mut(&root) else {
            return;
        };
        match attachment_of(answer) {
            Some(attachment) => opened.standing = Some(attachment),
            // The root no longer opens (its worktree was removed, say): the host's
            // attachments to it are gone, as any other attachment of an earlier daemon.
            None => {
                eprintln!("crosscut: could not open {root} again on the current daemon: {answer}");
                opened.carried.clear();
                if opened.is_empty() {
                    self.opened.remove(&root);
                }
            }
        }
    }

    /// The bridge's `workspace_open` calls for every root the host holds attachments to,
    /// on a new connection, where the host's attachments are all an earlier daemon's.
    fn reopen(&mut self) -> Vec<String> {
        self.reopening.clear();
        let mut calls = Vec::new();
        for (n, (root, opened)) in self.opened.iter_mut().enumerate() {
            let live = std::mem::take(&mut opened.live);
            opened.carried.extend(live);
            opened.standing = None;
            let id = format!("{REOPEN_ID}{n}");
            let call = json!({
                "jsonrpc": JSONRPC,
                "id": id,
                "method": "tools/call",
                "params": {"name": OPEN_TOOL, "arguments": {"root": root, "format": "json"}},
            });
            calls.push(format!("{call}\n"));
            self.reopening.insert(id, root.clone());
        }
        calls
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
        // An open whose answer was lost gave an attachment that ended with its connection.
        self.opening.clear();
        self.downstream = Lines::default();
    }
}

/// The attachment a successful `workspace_open` answer names: in its structured content
/// (json), or in its text (compact, where it is the line `attachment_id: att_…`).
fn attachment_of(answer: &Value) -> Option<String> {
    const LEN: usize = "att_".len() + 32;
    let result = answer.get("result")?;
    if result.get("isError").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if let Some(attachment) = result["structuredContent"]["attachment_id"].as_str() {
        return Some(attachment.to_owned());
    }
    result["content"]
        .as_array()?
        .iter()
        .filter_map(|block| block["text"].as_str())
        .flat_map(str::lines)
        .find_map(|line| {
            let id = line.strip_prefix("attachment_id: ")?.trim_end();
            (id.len() == LEN
                && id.starts_with("att_")
                && id[4..].bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| id.to_owned())
        })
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
                // Every line is noted before any is sent: a request the daemon never took,
                // because a write before it failed, is answered too.
                let lines: Vec<Vec<u8>> = session
                    .upstream
                    .push(&chunk)
                    .into_iter()
                    .map(|line| session.sent(line))
                    .collect();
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
                    if session.received(&line) && output.send(line).is_err() {
                        return Ended::Host;
                    }
                }
            }
        }
    }
}

/// Reaches the daemon that answers now, replays the host's handshake on it and opens again
/// each root the host holds attachments to.
pub async fn resume(state: &Path, session: &mut Session) -> Result<Connection, String> {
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
    let mut connection = (read, write);
    reattach(&mut connection, session).await?;
    Ok(connection)
}

/// Opens again each root the host holds attachments to, so the new daemon watches its
/// checkouts as the old one did, and waits for the answers. One still unanswered when the
/// wait ends is swallowed when it comes; the host's calls meanwhile work, as on any
/// registered workspace.
async fn reattach((read, write): &mut Connection, session: &mut Session) -> Result<(), String> {
    for call in session.reopen() {
        write
            .write_all(call.as_bytes())
            .await
            .map_err(|e| format!("opening the host's workspaces again failed: {e}"))?;
    }
    let waited = tokio::time::timeout(HANDSHAKE_WAIT, async {
        let mut line = String::new();
        while !session.reopening.is_empty() {
            line.clear();
            match read.read_line(&mut line).await {
                Ok(0) => return Err("the daemon closed the connection".to_owned()),
                Err(e) => return Err(e.to_string()),
                Ok(_) => {}
            }
            // Nothing of the host's is in flight on this connection yet.
            session.received(line.as_bytes());
        }
        Ok(())
    })
    .await;
    match waited {
        Ok(result) => {
            result.map_err(|e| format!("opening the host's workspaces again failed: {e}"))
        }
        Err(_) => {
            eprintln!(
                "crosscut: the daemon did not open the host's workspaces again within \
                 {HANDSHAKE_WAIT:?}"
            );
            Ok(())
        }
    }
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
                sent.push(session.sent(line));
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

    fn att(n: u8) -> String {
        format!("att_{}", format!("{n:x}").repeat(32))
    }

    /// A compact `workspace_open` answer (docs/mcp-tools.md's example, with `att_` in its
    /// paths) names its attachment by its `attachment_id` line, wherever that line comes.
    #[test]
    fn a_compact_answer_names_its_attachment_by_its_key_not_by_the_first_att_() {
        let attachment = "att_00000000000000000000000000003333";
        let fields = [
            format!("attachment_id: {attachment}"),
            "checkout_kind: linked_worktree".to_owned(),
            "repository_id: repo_00000000000000000000000000001111".to_owned(),
            "repository_kind: git".to_owned(),
            "root: F:\\work\\att_tools\\repo".to_owned(),
            "workspace_id: ws_00000000000000000000000000002222".to_owned(),
            "nested: 1  (cols: kind relative_root)\n  submodule vendor/att_lib".to_owned(),
        ];
        // As rendered, and with the root's line first.
        let mut root_first = fields.clone();
        root_first.swap(0, 4);
        for text in [fields.join("\n"), root_first.join("\n")] {
            let answer = json!({"jsonrpc": "2.0", "id": 1,
                "result": {"content": [{"type": "text", "text": text}]}});
            assert_eq!(
                attachment_of(&answer).as_deref(),
                Some(attachment),
                "{text}"
            );
        }
    }

    /// The host opens one root twice (compact answers) and another once (json), across two
    /// swaps: each root is opened once per new connection, and the host's releases end the
    /// bridge's attachment only with the last one it stands in for.
    #[test]
    fn the_host_s_attachments_are_reopened_once_per_root_and_released_with_the_last() {
        let mut session = Session::default();
        let open = |id: u32, root: &str| {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": {"name": "workspace_open", "arguments": {"root": root}}})
            .to_string()
            .into_bytes()
        };
        let release = |id: u32, attachment: &str| {
            json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": "workspace_release",
                "arguments": {"workspace_id": "ws_1", "attachment_id": attachment}}})
            .to_string()
            .into_bytes()
        };
        let compact = |id: Value, attachment: &str| {
            json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text",
                "text": format!("attachment_id: {attachment}\ncheckout_kind: main")}]}})
            .to_string()
        };
        let structured = |id: Value, attachment: &str| {
            json!({"jsonrpc": "2.0", "id": id, "result": {
                "content": [], "structuredContent": {"attachment_id": attachment}}})
            .to_string()
        };
        for (id, root, answer) in [
            (1, "F:\\a", compact(json!(1), &att(1))),
            (2, "F:\\a", compact(json!(2), &att(2))),
            (3, "F:\\b", structured(json!(3), &att(3))),
        ] {
            session.sent(open(id, root));
            assert!(session.received(answer.as_bytes()));
        }
        // A failed open holds nothing.
        session.sent(open(4, "F:\\gone"));
        let failed = json!({"jsonrpc": "2.0", "id": 4, "result": {"isError": true,
            "content": [{"type": "text", "text": "error: not_found"}]}});
        assert!(session.received(failed.to_string().as_bytes()));

        // The first swap: one open per root, under the bridge's IDs, answers swallowed.
        let calls = session.reopen();
        assert_eq!(calls.len(), 2);
        for (n, attachment) in [(0, att(10)), (1, att(11))] {
            let id = json!(format!("{REOPEN_ID}{n}"));
            assert!(!session.received(structured(id, &attachment).as_bytes()));
        }
        // A release of a live attachment of the current daemon goes through unchanged.
        session.sent(open(5, "F:\\b"));
        assert!(session.received(compact(json!(5), &att(5)).as_bytes()));
        let line = release(6, &att(5));
        assert_eq!(session.sent(line.clone()), line);

        // The second swap opens both roots again; the earlier standing attachments are gone.
        assert_eq!(session.reopen().len(), 2);
        for (n, attachment) in [(0, att(12)), (1, att(13))] {
            let id = json!(format!("{REOPEN_ID}{n}"));
            assert!(!session.received(structured(id, &attachment).as_bytes()));
        }
        // Releasing one of two attachments to a root keeps the bridge's.
        let line = release(7, &att(1));
        assert_eq!(session.sent(line.clone()), line);
        // Releasing the last releases the bridge's in its place.
        let sent: Value = serde_json::from_slice(&session.sent(release(8, &att(2)))).unwrap();
        assert_eq!(sent["params"]["arguments"]["attachment_id"], att(12));
        assert_eq!(sent["id"], 8);
        // Releasing it again is the daemon's to answer: nothing left to stand in for.
        let line = release(9, &att(2));
        assert_eq!(session.sent(line.clone()), line);
        assert_eq!(session.reopen().len(), 1, "only F:\\b is still held");
    }
}
