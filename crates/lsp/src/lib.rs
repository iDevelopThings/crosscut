//! Language-server client shared by the language plugins.
//!
//! A plugin describes its server with [`LspServer`]: how to launch it, how views map onto
//! processes or sessions, what to answer when the server asks, when a view is ready, and how
//! the view's overlay is shown to it. The generic worker built on this description,
//! [`LspWorker`], owns framing, request correlation, server-initiated requests, readiness, cancellation,
//! UTF-16 position translation through [`LineIndex`](crosscut_contracts::source::LineIndex),
//! and path translation through [`PathMap`](crosscut_contracts::semantic::PathMap). Nothing in
//! this crate names a language; every difference between servers is a value a plugin returns.
//!
//! Rules every server gets from the worker, whatever the plugin says:
//!
//! - The client advertises `workspace/didChangeWatchedFiles` with dynamic registration and
//!   watches no directory itself. Change reaches the server from the view's revisions: as
//!   edits of the documents it has open, and as watched-file events, for the patterns the
//!   server registered, for every other changed file. A server that honours the capability
//!   starts no watcher of its own; one that does not keeps its own, which the plugin's gate
//!   measures.
//! - `workspace/applyEdit` is refused. Every source mutation goes through the edit service.
//! - A view reading a base checkout opens each of its differences from the base that the
//!   plugin gives a language identifier as a document, at the same relative path beneath the
//!   checkout root, including files the base lacks. A difference the plugin gives none, such
//!   as a README or an image, is not sent. A file the server reads from disk but cannot take
//!   as a document must be among the project's semantic inputs: a project file among its
//!   files, a data module or embedded file among its `read_from_disk` patterns. A view that
//!   changes one then reads its own checkout.
//! - Opening a view opens at least one of its documents, the project anchor when the plugin
//!   recognizes it, because some servers start loading only when a document opens.
//! - A server that holds only the files it is shown, as one serving a checkout no project file
//!   describes, is shown every file of the view [`OpenEvery`] names, up to its limit, kept in
//!   step with each revision. Past the limit, an answer that searches the project says how
//!   many files were not searched, and a rename is refused.

mod jsonrpc;
mod markup;
mod session;
pub mod settings;
mod text;
mod uri;
mod view;
mod worker;

use std::path::PathBuf;
use std::time::Duration;

pub use jsonrpc::{frame, read_message};
pub use uri::{file_uri, uri_path};
pub use worker::{LspWorker, WorkerConfig};

use crosscut_contracts::evidence::CoverageGap;
use crosscut_contracts::plugin::LanguageId;
use crosscut_contracts::semantic::{PathMap, ViewSpec, WorkerPolicy};
use crosscut_contracts::source::{PositionEncoding, WorkspacePath};
use serde_json::Value;

/// One piece of a command-line argument. Arguments are lists of pieces so a value the worker
/// learns at launch, such as the port it chose, can sit inside a larger argument.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ArgPart {
    Text(String),
    /// A loopback TCP port the worker reserved for a listening server.
    Port,
    /// A directory the worker created for this process's logs.
    LogDirectory,
    /// The directory the server is pointed at: the view's root for a process per view, or
    /// the base checkout's root.
    ServerRoot,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Arg(pub Vec<ArgPart>);

impl Arg {
    pub fn text(value: &str) -> Self {
        Self(vec![ArgPart::Text(value.to_owned())])
    }
}

/// Where a server's program is found. A plugin never names an absolute path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Program {
    /// A program the operating system finds on `PATH`, by name.
    OnPath(String),
    /// A program shipped beside the daemon, at this path beneath the daemon's directory,
    /// resolved by [`ProcessHost::bundled_program`](crosscut_contracts::resource::ProcessHost::bundled_program).
    Bundled(PathBuf),
    /// A program the checkout installs for itself, as a package manager installs a project's
    /// own compiler, at this relative path beneath the directory the server is pointed at
    /// ([`ArgPart::ServerRoot`]). Absent, the view is unavailable, naming it.
    InServerRoot(PathBuf),
}

/// The Crosscut extensions to the language-server protocol a server implements
/// (ADR 0005 §8).
/// A server that implements none, as every third-party server, gets all `false`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Extensions {
    /// `$/crosscut/coverage` before a response, whose gaps join that answer's coverage.
    pub coverage: bool,
    /// `crosscut-generated:` locations, and `crosscut/generatedText` for their text.
    pub generated_documents: bool,
    /// `crosscut/failed` when a load fails, which fails the worker's views.
    pub failure: bool,
}

/// How to start a server process. A view's `server` block of `crosscut.toml` adds arguments
/// and environment when the process starts ([`settings`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Launch {
    pub program: Program,
    pub args: Vec<Arg>,
    pub environment: Vec<(String, String)>,
    /// Private commit the process tree reaches before it loads anything, claimed at start.
    pub expected_bytes: u64,
    /// The most threads the server should schedule work on, passed through its own setting
    /// (an environment variable or argument above). Recorded so reports can show it.
    pub threads: Option<u32>,
}

/// How a server reads a file's leading byte-order mark, which decides what the first line's
/// positions count and what a document is sent as.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ByteOrderMark {
    /// Not part of the text, for a server that drops it when it reads a file: documents are
    /// sent without it, and the first line's columns start after it.
    Stripped,
    /// A character of the first line, for a server that maps positions over a file's bytes
    /// as it reads them: documents are sent with it, and the first line's columns count it.
    Counted,
}

/// How a listening server is reached. Named pipes are not offered: a synchronous pipe handle
/// serializes reads and writes, so a client would need overlapped I/O, and no server needs it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Listen {
    /// The launch arguments contain [`ArgPart::Port`].
    LoopbackTcp,
}

/// How views map onto server processes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Sessions {
    /// One process per view, spoken to over its standard streams. The worker's policy then
    /// allows one view.
    ProcessPerView,
    /// One listening process per worker and one connection, a full LSP session, per view.
    /// Sessions share whatever the server shares across them.
    ListeningDaemon(Listen),
}

/// When a view's answers stop being partial.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ReadyWhen {
    /// After the server sends this notification. A server that sends it once per load batch
    /// is ready again after each; a progress report beginning in between marks it reloading.
    Notification(String),
    /// When a work-done progress whose title starts with this text ends.
    ProgressEnds(String),
    /// When the initialize response arrives, for a server that reports no loading.
    Initialized,
}

/// How diagnostics are obtained. In every mode except `PushUnversioned` a file's diagnostics
/// belong to the document version the view's revision opened, and are reported as of that
/// revision only. A result
/// the worker cannot show is current is reported with partial coverage, never as a complete
/// empty list.
///
/// For [`DiagnosticScope::Project`](crosscut_contracts::semantic::DiagnosticScope) in the push
/// modes the worker reports what the server has published for the view's documents, with
/// partial coverage: a server that publishes only what changed cannot show that a file it did
/// not publish is clean.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Diagnostics {
    /// `textDocument/diagnostic`, with dynamic registration answered by the client.
    Pull,
    /// `textDocument/publishDiagnostics` carrying the document version, which the server
    /// sends after every change, empty lists included. Current once the server has published
    /// for the opened version.
    PushAfterChange,
    /// `textDocument/publishDiagnostics`, which the server sends while it answers the plugin's
    /// [`diagnostics_requests`](LspServer::diagnostics_requests), and only for files whose
    /// diagnostics changed. The worker sends the requests when diagnostics are asked for, so
    /// nothing is analysed until then, and once they have answered takes the server's last
    /// publication for the file as current, or no diagnostics when it has published none.
    /// For a server that diagnoses on a command without being told the document is saved,
    /// since a save would tell it the text is on disk.
    PublishedBeforeAnswer,
    /// The answers of the plugin's [`diagnostics_requests`](LspServer::diagnostics_requests)
    /// are the diagnostics, decoded by
    /// [`diagnostics_in_answer`](LspServer::diagnostics_in_answer), and describe the last
    /// change the server was sent. Publications are ignored.
    InAnswer,
    /// `textDocument/publishDiagnostics` without a version, which the server sends only when a
    /// file's diagnostics change. Nothing ties a publication to a document version: one that
    /// arrives after a change can still carry diagnostics computed before it, and silence
    /// cannot tell a clean file from one not yet checked. The worker waits `settle` after the
    /// document's last change and reports what was last published, always with partial
    /// coverage, never as current or as a complete empty list.
    PushUnversioned { settle: Duration },
}

/// How the server is told that a view lacks a file its base checkout has.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DeletedFile {
    /// A `workspace/didChangeWatchedFiles` deletion of the base path. Only for a server that
    /// honours it without looking at the disk.
    WatchedFileDeleted,
    /// An open document with no text.
    EmptyDocument,
    /// An open document keeping only the base file's lines that match this regular
    /// expression, for a language in which an empty file is an error (a package clause).
    KeepLinesMatching(String),
}

/// A message the worker sends after `initialized`, for a server that must be told what to load.
#[derive(Clone, Debug, PartialEq)]
pub struct Notification {
    pub method: String,
    pub params: Value,
}

/// The files a view opens as documents so the server loads them all: for a server that holds
/// only what it is shown, such as one serving a checkout that no project file describes, whose
/// searches otherwise miss every file nothing opened. The view's files whose name ends with
/// one of `extensions` (compared without case), in path order, up to `limit`, are kept open
/// at the view's revision: a file added to the view opens and a removed one closes. When the
/// view holds more, references, implementations and incoming calls carry a
/// [`GapReason::LimitReached`](crosscut_contracts::evidence::GapReason) gap naming how many
/// files were left out, and a rename is `Unavailable`, ending with `advice`, since it would
/// leave those files on the old name. A plugin counts the documents in its server's claim.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OpenEvery {
    pub extensions: Vec<String>,
    pub limit: usize,
    /// What lets the server load a view past the limit itself, ending the reason a rename
    /// past it is refused with.
    pub advice: String,
}

/// A request the worker sends for a plugin, such as a command that asks for diagnostics.
#[derive(Clone, Debug, PartialEq)]
pub struct Request {
    pub method: String,
    pub params: Value,
}

/// A file a rename moves, as paths on the server.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MovedFile {
    pub from: PathBuf,
    pub to: PathBuf,
}

/// What the worker knows about a view when it asks the plugin for per-view values.
pub struct ViewContext<'a> {
    pub spec: &'a ViewSpec,
    /// Rooted at the directory the server reads: the view's root or the base checkout's.
    /// Plugins build every server path with it.
    pub paths: &'a PathMap,
}

/// A plugin's description of one language server. All of it is data or pure functions of the
/// view, so the generic worker treats every server alike.
pub trait LspServer: Send + Sync {
    fn language(&self) -> LanguageId;

    fn launch(&self) -> Launch;

    fn sessions(&self) -> Sessions;

    fn policy(&self) -> WorkerPolicy;

    /// The encoding the client asks for. A server that cannot negotiate uses UTF-16, so a
    /// plugin returns `Utf8` only for a server that accepts it.
    fn position_encoding(&self) -> PositionEncoding;

    /// How the server reads a file's leading byte-order mark.
    fn byte_order_mark(&self) -> ByteOrderMark {
        ByteOrderMark::Stripped
    }

    /// The `initializationOptions` of a view's session.
    fn initialization_options(&self, view: &ViewContext<'_>) -> Value;

    /// Sent after `initialized`, in order.
    fn after_initialized(&self, view: &ViewContext<'_>) -> Vec<Notification>;

    /// The answer to one `workspace/configuration` item for a view's session. `None` answers
    /// `null`.
    fn configuration(&self, view: &ViewContext<'_>, section: &str) -> Option<Value>;

    fn ready_when(&self) -> ReadyWhen;

    fn diagnostics(&self) -> Diagnostics;

    /// The requests that ask for one file's diagnostics, sent in order, for
    /// [`Diagnostics::PublishedBeforeAnswer`] and [`Diagnostics::InAnswer`]. The file is open
    /// as a document at the view's text when they are sent. `ViewContext::paths` gives its
    /// path on the server.
    fn diagnostics_requests(&self, _view: &ViewContext<'_>, _file: &WorkspacePath) -> Vec<Request> {
        Vec::new()
    }

    /// The diagnostics in one answer to a [`diagnostics_requests`](Self::diagnostics_requests)
    /// request, as `textDocument/publishDiagnostics` items, for [`Diagnostics::InAnswer`].
    fn diagnostics_in_answer(&self, _answer: &Value) -> Vec<Value> {
        Vec::new()
    }

    /// What the server needs from the view's checkout that it lacks, such as packages a
    /// project declares but the checkout has not installed. Asked as each answer is made, since
    /// such trees are outside the revision; each gap joins the answer's coverage.
    fn missing_from_checkout(&self, _view: &ViewContext<'_>) -> Vec<CoverageGap> {
        Vec::new()
    }

    /// A request asking whether a rename at `position` (a protocol position) of `file` also
    /// moves a file, for a server whose `textDocument/rename` answer leaves that out. It is
    /// sent before the rename, with the file open at the view's text. `None`, the default,
    /// for a server whose answer names every file operation itself.
    fn file_moved_by_rename_request(
        &self,
        _view: &ViewContext<'_>,
        _file: &WorkspacePath,
        _position: &Value,
    ) -> Option<Request> {
        None
    }

    /// The file the answer to a [`file_moved_by_rename_request`](Self::file_moved_by_rename_request)
    /// says a rename to `new_name` moves, as server paths, or `None` if it moves none.
    fn file_moved_by_rename(&self, _answer: &Value, _new_name: &str) -> Option<MovedFile> {
        None
    }

    /// Whether `name` may be a rename's new name, checked before the rename is sent, for a
    /// server that accepts any name and would answer edits that write invalid code. `moves` is
    /// the file the rename moves, if any, whose new name it then is. An `Err` is the caller's
    /// argument, refused with its reason. The default accepts every name.
    fn check_new_name(&self, _name: &str, _moves: Option<&MovedFile>) -> Result<(), String> {
        Ok(())
    }

    fn deleted_file(&self) -> DeletedFile;

    /// The files every view keeps open, for a server that loads only what it is shown.
    /// `None`, the default, opens only what requests and the overlay need.
    fn open_every(&self) -> Option<OpenEvery> {
        None
    }

    /// The LSP language identifier the server takes this file as a document with, or `None`
    /// for a file it does not take as one, which is then never sent. `settings` is the view's
    /// table of the plugin's settings, for a plugin whose documents the repository configures.
    fn language_id(
        &self,
        settings: &crosscut_contracts::settings::SettingValue,
        path: &WorkspacePath,
    ) -> Option<String>;

    /// Whether the server can read a view from a base checkout. A server that puts a file
    /// opened as a document, but absent from disk, outside its project (as a miscellaneous
    /// file) cannot, since a view's added files would be missing from its answers; the worker
    /// then refuses a base checkout.
    fn accepts_base_checkout(&self) -> bool;

    /// The Crosscut extensions the server implements.
    fn extensions(&self) -> Extensions;

    /// How long a shutdown request may take before the process tree is ended.
    fn shutdown_grace(&self) -> Duration {
        Duration::from_secs(5)
    }
}

/// Checks that a description is consistent with itself, so a plugin mistake fails its own
/// tests instead of a worker at run time.
pub fn validate(server: &dyn LspServer) -> Result<(), String> {
    let launch = server.launch();
    let parts = || launch.args.iter().flat_map(|arg| arg.0.iter());
    let has = |wanted: &ArgPart| parts().any(|part| part == wanted);
    let policy = server.policy();
    match server.sessions() {
        Sessions::ProcessPerView => {
            if policy.max_views != 1 {
                return Err(format!(
                    "a process per view allows one view, not {}",
                    policy.max_views
                ));
            }
            if has(&ArgPart::Port) {
                return Err(
                    "a process per view is spoken to over its streams, not a listener".into(),
                );
            }
        }
        Sessions::ListeningDaemon(Listen::LoopbackTcp) if !has(&ArgPart::Port) => {
            return Err("a TCP daemon needs the port among its arguments".into());
        }
        Sessions::ListeningDaemon(_) => {}
    }
    if policy.max_views == 0 || policy.max_concurrent_requests == 0 {
        return Err("a worker must accept at least one view and one request".into());
    }
    if let ReadyWhen::Notification(method) | ReadyWhen::ProgressEnds(method) = server.ready_when()
        && method.is_empty()
    {
        return Err("a readiness signal needs a name".into());
    }
    if let Program::Bundled(path) | Program::InServerRoot(path) = &launch.program
        && !path.is_relative()
    {
        return Err(format!(
            "{} is a path relative to where the program is installed",
            path.display()
        ));
    }
    if launch.expected_bytes == 0 {
        return Err("a server process is never free; give its expected commit".into());
    }
    if let Some(every) = server.open_every()
        && (every.limit == 0
            || every.extensions.is_empty()
            || every.extensions.iter().any(|e| !e.starts_with('.')))
    {
        return Err(
            "opening every file needs a limit and extensions, each beginning with a dot".into(),
        );
    }
    if let Diagnostics::PushUnversioned { settle } = server.diagnostics()
        && settle.is_zero()
    {
        return Err("unversioned diagnostics need a settling time".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crosscut_contracts::semantic::WorkerPolicy;

    #[derive(Clone)]
    struct Described {
        sessions: Sessions,
        args: Vec<Arg>,
        max_views: u32,
        max_concurrent_requests: u32,
        ready: ReadyWhen,
        expected_bytes: u64,
        diagnostics: Diagnostics,
    }

    fn per_view() -> Described {
        Described {
            sessions: Sessions::ProcessPerView,
            args: vec![],
            max_views: 1,
            max_concurrent_requests: 1,
            ready: ReadyWhen::Initialized,
            expected_bytes: 1,
            diagnostics: Diagnostics::PushAfterChange,
        }
    }

    fn daemon() -> Described {
        Described {
            sessions: Sessions::ListeningDaemon(Listen::LoopbackTcp),
            args: vec![port_arg()],
            max_views: 8,
            ..per_view()
        }
    }

    impl LspServer for Described {
        fn language(&self) -> LanguageId {
            LanguageId("toy".into())
        }
        fn launch(&self) -> Launch {
            Launch {
                program: Program::OnPath("toy-server".into()),
                args: self.args.clone(),
                environment: Vec::new(),
                expected_bytes: self.expected_bytes,
                threads: None,
            }
        }
        fn sessions(&self) -> Sessions {
            self.sessions
        }
        fn policy(&self) -> WorkerPolicy {
            WorkerPolicy {
                max_views: self.max_views,
                max_concurrent_requests: self.max_concurrent_requests,
                idle_stop: None,
            }
        }
        fn position_encoding(&self) -> PositionEncoding {
            PositionEncoding::Utf16
        }
        fn initialization_options(&self, _: &ViewContext<'_>) -> Value {
            Value::Null
        }
        fn after_initialized(&self, _: &ViewContext<'_>) -> Vec<Notification> {
            Vec::new()
        }
        fn configuration(&self, _: &ViewContext<'_>, _: &str) -> Option<Value> {
            None
        }
        fn ready_when(&self) -> ReadyWhen {
            self.ready.clone()
        }
        fn diagnostics(&self) -> Diagnostics {
            self.diagnostics.clone()
        }
        fn deleted_file(&self) -> DeletedFile {
            DeletedFile::EmptyDocument
        }
        fn language_id(
            &self,
            _: &crosscut_contracts::settings::SettingValue,
            _: &WorkspacePath,
        ) -> Option<String> {
            Some("toy".into())
        }
        fn accepts_base_checkout(&self) -> bool {
            true
        }
        fn extensions(&self) -> Extensions {
            Extensions::default()
        }
    }

    fn port_arg() -> Arg {
        Arg(vec![
            ArgPart::Text("-listen=127.0.0.1:".into()),
            ArgPart::Port,
        ])
    }

    #[test]
    fn validate_accepts_both_session_shapes_and_rejects_each_inconsistency() {
        assert_eq!(validate(&per_view()), Ok(()));
        assert_eq!(validate(&daemon()), Ok(()));
        let progress = Described {
            ready: ReadyWhen::ProgressEnds("Loading".into()),
            ..daemon()
        };
        assert_eq!(validate(&progress), Ok(()));

        let bad = [
            (
                "many views per process",
                Described {
                    max_views: 2,
                    ..per_view()
                },
            ),
            (
                "a listener per view",
                Described {
                    args: vec![port_arg()],
                    ..per_view()
                },
            ),
            (
                "a daemon without its port",
                Described {
                    args: vec![Arg::text("serve")],
                    ..daemon()
                },
            ),
            (
                "no views",
                Described {
                    max_views: 0,
                    ..daemon()
                },
            ),
            (
                "no requests",
                Described {
                    max_concurrent_requests: 0,
                    ..daemon()
                },
            ),
            (
                "an unnamed notification",
                Described {
                    ready: ReadyWhen::Notification(String::new()),
                    ..daemon()
                },
            ),
            (
                "an unnamed progress",
                Described {
                    ready: ReadyWhen::ProgressEnds(String::new()),
                    ..daemon()
                },
            ),
            (
                "a free process",
                Described {
                    expected_bytes: 0,
                    ..daemon()
                },
            ),
            (
                "unversioned diagnostics with no settling time",
                Described {
                    diagnostics: Diagnostics::PushUnversioned {
                        settle: Duration::ZERO,
                    },
                    ..daemon()
                },
            ),
        ];
        for (case, description) in bad {
            assert!(validate(&description).is_err(), "accepted {case}");
        }
    }
}
