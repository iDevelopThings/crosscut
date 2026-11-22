//! JSON-RPC over `Content-Length` framing, as language servers speak it.
//!
//! One [`Connection`] per session. A reader thread reads the server's messages: responses go to
//! the request waiting for them, server requests and notifications to the session's
//! [`Incoming`] handler, whose answers are written back at once. A writer thread owns the
//! output stream, so no caller blocks on a server that is slow to read. Both threads end when
//! either stream ends.

use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;

use crosscut_contracts::resource::{Interruption, RequestContext};
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

/// The largest message the client accepts. A server answering a huge workspace query can
/// exceed ordinary sizes, but a length beyond this is a corrupt stream.
const MAX_MESSAGE: usize = 256 << 20;

/// JSON-RPC's code for a method the receiver does not implement.
pub(crate) const METHOD_NOT_FOUND: i64 = -32601;

/// JSON-RPC's code for a failure inside the receiver.
pub(crate) const INTERNAL_ERROR: i64 = -32603;

/// The LSP codes for a request the server dropped, not refused: it was cancelled, or the
/// document changed under it, or the server is not yet initialized.
pub(crate) const NOT_ANSWERED: [i64; 3] = [-32800, -32801, -32002];

/// An error the server or the client returns for a request.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

/// Why a request produced no result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CallError {
    Interrupted(Interruption),
    /// The connection ended. Carries the reason it ended.
    Closed(String),
    Server(RpcError),
}

/// What the session does with messages the server starts.
pub(crate) trait Incoming: Send + Sync {
    fn request(&self, method: &str, params: Value) -> Result<Value, RpcError>;
    fn notification(&self, method: &str, params: Value);
    /// A notification the server sends about a request of the client's, naming it by the
    /// `id` in its params, before the response. Its params join that request's reply while
    /// it is in flight; one for a request not in flight is ignored.
    fn correlated(&self) -> Option<&str> {
        None
    }
}

/// A response with the correlated notifications that preceded it.
pub(crate) struct Reply {
    pub result: Value,
    pub notes: Vec<Value>,
}

/// A request in flight.
struct Waiter {
    reply: oneshot::Sender<Result<Reply, CallError>>,
    notes: Vec<Value>,
}

type Pending = Arc<Mutex<HashMap<i64, Waiter>>>;

/// Takes a request out of the pending table however its caller stops waiting, so what
/// arrives for it later, its correlated notifications included, is ignored.
struct InFlight<'a> {
    pending: &'a Pending,
    id: i64,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        self.pending.lock().unwrap().remove(&self.id);
    }
}

pub(crate) struct Connection {
    outgoing: mpsc::Sender<Vec<u8>>,
    pending: Pending,
    next_id: AtomicI64,
    closed: watch::Receiver<Option<String>>,
}

impl Connection {
    /// Starts the reader and writer threads. `label` names them and appears in close reasons.
    pub(crate) fn start(
        label: &str,
        input: Box<dyn Read + Send>,
        output: Box<dyn Write + Send>,
        incoming: Arc<dyn Incoming>,
    ) -> io::Result<Arc<Self>> {
        let (outgoing, frames) = mpsc::channel::<Vec<u8>>();
        let pending: Pending = Arc::default();
        let (closed_tx, closed) = watch::channel(None);
        let closed_tx = Arc::new(closed_tx);
        let connection = Arc::new(Self {
            outgoing: outgoing.clone(),
            pending: pending.clone(),
            next_id: AtomicI64::new(1),
            closed,
        });

        let close = {
            let pending = pending.clone();
            let closed_tx = closed_tx.clone();
            move |reason: String| {
                closed_tx.send_if_modified(|current| {
                    if current.is_some() {
                        return false;
                    }
                    *current = Some(reason.clone());
                    true
                });
                let waiting: Vec<_> = pending.lock().unwrap().drain().collect();
                for (_, waiter) in waiting {
                    let _ = waiter.reply.send(Err(CallError::Closed(reason.clone())));
                }
            }
        };

        let writer_close = close.clone();
        thread::Builder::new()
            .name(format!("{label} writer"))
            .spawn(move || {
                let mut output = output;
                for frame in frames {
                    if let Err(error) = output.write_all(&frame).and_then(|()| output.flush()) {
                        writer_close(format!("writing to the server failed: {error}"));
                        return;
                    }
                }
            })?;

        thread::Builder::new()
            .name(format!("{label} reader"))
            .spawn(move || {
                let mut input = BufReader::new(input);
                let reason = loop {
                    let message = match read_message(&mut input) {
                        Ok(Some(message)) => message,
                        Ok(None) => break "the server closed its output".to_owned(),
                        Err(error) => break format!("reading from the server failed: {error}"),
                    };
                    dispatch(message, &pending, &outgoing, incoming.as_ref());
                };
                close(reason);
            })?;

        Ok(connection)
    }

    /// Sends a request and waits for its result, or for the request to be interrupted, when
    /// the server is told to cancel it with `$/cancelRequest`.
    pub(crate) async fn request(
        &self,
        cx: &RequestContext,
        method: &str,
        params: Value,
    ) -> Result<Value, CallError> {
        self.request_noted(cx, method, params)
            .await
            .map(|reply| reply.result)
    }

    /// [`request`](Self::request), with the correlated notifications that preceded the
    /// response. A request that fails, is interrupted or is abandoned keeps none.
    pub(crate) async fn request_noted(
        &self,
        cx: &RequestContext,
        method: &str,
        params: Value,
    ) -> Result<Reply, CallError> {
        if let Some(why) = cx.interruption() {
            return Err(CallError::Interrupted(why));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(
            id,
            Waiter {
                reply: tx,
                notes: Vec::new(),
            },
        );
        let _in_flight = InFlight {
            pending: &self.pending,
            id,
        };
        if let Some(reason) = self.closed.borrow().clone() {
            return Err(CallError::Closed(reason));
        }
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        let interrupted = interruption(cx);
        tokio::pin!(interrupted);
        tokio::select! {
            result = rx => result.unwrap_or_else(|_| Err(CallError::Closed("the connection ended".into()))),
            why = &mut interrupted => {
                self.pending.lock().unwrap().remove(&id);
                self.notify("$/cancelRequest", json!({"id": id}));
                Err(CallError::Interrupted(why))
            }
        }
    }

    pub(crate) fn notify(&self, method: &str, params: Value) {
        self.send(&json!({"jsonrpc": "2.0", "method": method, "params": params}));
    }

    /// The reason the connection ended, once it has.
    pub(crate) fn closed_reason(&self) -> Option<String> {
        self.closed.borrow().clone()
    }

    /// Resolves with the reason once the connection ends.
    pub(crate) async fn closed(&self) -> String {
        let mut closed = self.closed.clone();
        match closed.wait_for(Option::is_some).await {
            Ok(reason) => reason.clone().unwrap_or_default(),
            Err(_) => "the connection ended".into(),
        }
    }

    fn send(&self, message: &Value) {
        let _ = self.outgoing.send(frame(message));
    }
}

/// Resolves when the request is cancelled or its deadline passes.
pub(crate) async fn interruption(cx: &RequestContext) -> Interruption {
    let deadline = async {
        match cx.deadline {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        () = cx.cancel.cancelled() => Interruption::Cancelled,
        () = deadline => cx.interruption().unwrap_or(Interruption::DeadlineExceeded),
    }
}

fn dispatch(
    message: Value,
    pending: &Pending,
    outgoing: &mpsc::Sender<Vec<u8>>,
    incoming: &dyn Incoming,
) {
    let method = message.get("method").and_then(Value::as_str);
    let id = message.get("id").cloned();
    match (method, id) {
        (None, Some(id)) => {
            let Some(id) = id.as_i64() else { return };
            let Some(waiter) = pending.lock().unwrap().remove(&id) else {
                // A response to a request the client has given up on.
                return;
            };
            let result = match message.get("error") {
                // A failed request's notes are dropped with it.
                Some(error) => Err(CallError::Server(RpcError {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or_default()
                        .to_owned(),
                })),
                None => Ok(Reply {
                    result: message.get("result").cloned().unwrap_or(Value::Null),
                    notes: waiter.notes,
                }),
            };
            let _ = waiter.reply.send(result);
        }
        (Some(method), Some(id)) => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            let reply = match incoming.request(method, params) {
                Ok(result) => json!({"jsonrpc": "2.0", "id": id, "result": result}),
                Err(error) => json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": error.code, "message": error.message},
                }),
            };
            let _ = outgoing.send(frame(&reply));
        }
        (Some(method), None) => {
            let params = message.get("params").cloned().unwrap_or(Value::Null);
            if incoming.correlated() == Some(method) {
                // The reader handles messages in arrival order, so a note the server sent
                // before its response is attached before the response is delivered.
                if let Some(id) = params.get("id").and_then(Value::as_i64)
                    && let Some(waiter) = pending.lock().unwrap().get_mut(&id)
                {
                    waiter.notes.push(params);
                }
                return;
            }
            incoming.notification(method, params);
        }
        (None, None) => {}
    }
}

/// One message with its header.
pub fn frame(message: &Value) -> Vec<u8> {
    let body = serde_json::to_vec(message).expect("a JSON value always serializes");
    let mut out = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(&body);
    out
}

/// Reads one message. `Ok(None)` at a clean end of stream between messages.
pub fn read_message(input: &mut impl BufRead) -> io::Result<Option<Value>> {
    let mut length = None;
    let mut line = String::new();
    let mut first = true;
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            if first {
                return Ok(None);
            }
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the stream ended inside a header",
            ));
        }
        first = false;
        let header = line.trim_end_matches(['\r', '\n']);
        if header.is_empty() {
            break;
        }
        if let Some((name, value)) = header.split_once(':')
            && name.trim().eq_ignore_ascii_case("content-length")
        {
            length =
                Some(value.trim().parse::<usize>().map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "a bad Content-Length")
                })?);
        }
    }
    let length =
        length.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "no Content-Length"))?;
    if length > MAX_MESSAGE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("a message of {length} bytes"),
        ));
    }
    let mut body = vec![0; length];
    input.read_exact(&mut body)?;
    serde_json::from_slice(&body)
        .map(Some)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_with_non_ascii_bodies_and_extra_headers() {
        let message = json!({"jsonrpc": "2.0", "method": "x", "params": {"text": "é😀"}});
        let mut bytes = b"Content-Type: application/vscode-jsonrpc; charset=utf-8\r\n".to_vec();
        bytes.extend(frame(&message));
        bytes.extend(frame(&json!({"n": 2})));
        let mut input = io::Cursor::new(bytes);
        assert_eq!(read_message(&mut input).unwrap(), Some(message));
        assert_eq!(read_message(&mut input).unwrap(), Some(json!({"n": 2})));
        assert_eq!(read_message(&mut input).unwrap(), None);
    }

    #[test]
    fn a_truncated_body_or_missing_length_is_an_error() {
        let mut short = io::Cursor::new(b"Content-Length: 10\r\n\r\n{}".to_vec());
        assert!(read_message(&mut short).is_err());
        let mut none = io::Cursor::new(b"X: 1\r\n\r\n{}".to_vec());
        assert!(read_message(&mut none).is_err());
    }
}
