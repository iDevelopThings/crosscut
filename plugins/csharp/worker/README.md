# The C# worker

`crosscut-csharp-worker` is Crosscut's language server for C# ([ADR 0005](../../../docs/decisions/0005-csharp-worker.md)).
One process loads one base solution with `Microsoft.CodeAnalysis.Workspaces.MSBuild` and serves
every session that connects; each session works on its own fork of the base `Solution`.

- `src/`: the worker. `Base.cs` loads and warms the base, `Session.cs` holds one connection and
  its fork (overlay rules of ADR 0005 §6), `Answers.cs` answers from a fork (§7), `Uris.cs`
  spells paths and URIs, `Lsp.cs` configures the protocol layer.
- `tests/`: xUnit v3 tests that start the built worker and speak LSP to it over TCP, on a copy
  of `tests/fixtures/overload/baseline`.

Build and test (`scripts/check.ps1` does the same in Release and requires every case to pass):

```powershell
dotnet build plugins/csharp/worker/CSharpWorker.slnx -c Release
dotnet exec plugins/csharp/worker/tests/bin/Release/net10.0/Crosscut.CSharp.Worker.Tests.dll -reporter verbose
```

`CROSSCUT_TEST_ROOTS` (first entry) places the tests' scratch directories; `CROSSCUT_WORKER_LOG`
names a file the tests append each worker's stderr to; `CROSSCUT_WORKER_TRACE=1` makes the
worker log OmniSharp's trace.

## Wire contract

**Launch.** `crosscut-csharp-worker --port <n> [--log-directory <dir>]` listens on `127.0.0.1:<n>` and logs
`listening on 127.0.0.1:<n>` to stderr; with `--log-directory` every log line is also appended to `<dir>/worker.log`, so load warnings (`load Warning: ...`) and each project's `warmed ...: <n> declaration errors, <m> a suppressor claims` (errors whose code a loaded `DiagnosticSuppressor` supports are counted apart, since warming does not run suppressors) outlive the process. Each connection is one LSP session
(`ListeningDaemon(LoopbackTcp)`). Exit codes: 2 bad arguments, 3 port taken, 1 after a failed
base load.

**initialize.** `initializationOptions: {"solution": "<path>"}`, absolute or relative to
`rootUri`; `.sln`, `.slnx` and `.slnf` open as solutions, anything else as a project. A session
naming a different solution than the process serves gets InvalidParams (-32602). The result has
`positionEncoding: "utf-16"`, incremental `textDocumentSync` with open/close, and definition,
references, rename, hover, implementation and call hierarchy providers. `textDocument/diagnostic` (identifier `crosscut-csharp`, selector
`{language: "csharp"}`, inter-file dependencies) is registered dynamically when the client
advertises `textDocument.diagnostic.dynamicRegistration`, statically otherwise.

**Readiness.** `crosscut/ready` (no params) once the base has loaded, after `initialized` and the
dynamic registrations. A failed load sends `crosscut/failed {"reason": string}` to every
session; the connections then close and the process exits 1. Messages that arrive before the
load apply in order once it completes; requests wait for it.

**Overlay.** `didOpen`/`didChange`/`didClose` of `*.cs`, `.editorconfig` and `*.globalconfig`;
the path decides, not the language id. `workspace/didChangeWatchedFiles` type 3 deletes a base
file from the session's fork, type 1 restores it, type 2 is ignored (the base never changes).
The worker registers no file watchers. A new `.cs` file joins the deepest project containing it,
unless it is beneath that project's `bin` or `obj`; a new analyzer configuration file applies to
the projects at or beneath its directory and, for an `.editorconfig`, the projects whose
directory contains it.

**Positions** count UTF-16 code units. A character past the end of its line means the line's
end, and a line past the last means the end of the text, as LSP says. A position in a linked
file is read in the project whose directory holds the file (the deepest, then the first by
project path), not in whichever project the solution lists first.

**Locations.** Definition answers `Location | Location[]` (one location is sent bare, as LSP
allows); references and implementations answer `Location[]`. File URIs are spelled as
`crosscut_lsp::file_uri` spells them.

**Hover** is markdown: the symbol's declaration in a `csharp` fence (a local, parameter or range
variable prefixed as one), then its documentation comment's `summary` and `returns`, with `cref`,
`paramref` and `c` as code; the range is the token asked about. **Implementations** are the
types implementing an interface, the classes deriving from a class, and the members implementing
an interface member or overriding a member, transitively, without abstract members.
**Call hierarchy** prepares the method, property or event at the position at its source
definition; incoming calls are its direct callers (a call through an interface or base member it
implements is that member's), each with the names that call it; outgoing calls are the methods and
constructors its bodies invoke, by the name invoked. A callee declared outside the solution's
source has no item and is an `other` gap naming it. Incoming and outgoing calls re-read the
item's symbol at its `uri` and `selectionRange` start, so `data` is not used.

**`$/crosscut/coverage`**, sent before the response to the request it describes, only when there
is a gap:

```json
{"id": 7, "gaps": [{"reason": "outside_project", "path": "F:\\repo\\obj\\Stray.cs", "detail": "..."}]}
```

`id` is the request's id as the client sent it. `path` is an absolute file-system path, or null.
Reasons, as Crosscut's `GapReason`:

- `outside_project`: a project that did not load (path: its project file); an analyzer or
  generator that did not load (path: the project file, detail names the file); a file no loaded
  project holds (path: the file).
- `not_searched`: a project that references the searched symbol's assembly as a built file
  rather than as a project (path: that project file). MSBuildWorkspace turns a reference to a
  loaded project's own output into a project reference, so only copies elsewhere produce this.
- `other` with a null path: the SDK's code-style analyzers did not load (diagnostics only).
- `other` with a file's path: a change the session sent for that file could not be applied
  (a `didChange` of a file it never opened, say). The fork stays as it was, and every later
  answer of that session reports the gap.

**Generated documents.** A location in generated code has the URI
`crosscut-generated:/<project file path>?generator=<Type, Assembly>&hint=<hint name>`. The path
is encoded as a file URI's path (`:` and `/` kept); generator and hint keep only unreserved
characters (`,` is `%2C`, a space `%20`). The generator is its type's full name and its
assembly's simple name. `crosscut/generatedText {"uri": ...}` answers `{"text": string}` from
the session's fork; an unknown project or document is InvalidParams.

## The protocol layer: OmniSharp, configured

The worker uses `OmniSharp.Extensions.LanguageServer` 0.19.11 from NuGet, unmodified: no source
file is patched. What it sets, and what it leaves unset on purpose, is in `Lsp.cs` and
`Session.cs`; each line below names the test that fails when it is changed.

1. **Every handler is a parallel request** (`AlwaysParallel`, `WithRequestProcessIdentifier`).
   OmniSharp's scheduler holds a message until the requests in flight finish, and cancels them
   with ContentModified, only where the process type switches from parallel to serial, as it
   does for every text synchronization notification by default. Handlers still start in arrival
   order, which the session's fork chain needs. Test:
   `An_edit_during_a_slow_references_request_neither_waits_for_it_nor_cancels_it`. With
   OmniSharp's defaults the references request answers with an error; with the default
   identifier and ContentModified off, the definition waits for the references.
2. **ContentModified support is left at its default.** Cancelling with ContentModified happens
   only at a switch from parallel to serial, which item 1 removes, so the setting has no effect
   and is not set. The test of item 1 is the one that would show it acting.
3. **No concurrency limit is set.** A limit of n makes the scheduler merge parallel requests n at
   a time, so a message waits behind n requests in flight. (OmniSharp takes a limit of 1 as no
   limit.) Test: `A_request_is_answered_while_three_slow_requests_are_in_flight`, red with a
   limit of 2 or 3; a larger limit would need more requests in flight to show. The process's
   CPU is bounded instead by the server environment the project configures in its
   `crosscut.toml`, if it sets one (for example `DOTNET_PROCESSOR_COUNT`, ADR 0005 §9); the
   worker assumes no such variable is set.
4. **The request id reaches its handler** (`RequestTracking`, `WithActivityTracingStrategy`).
   OmniSharp applies the inbound tracing strategy around the routing of each request, in the
   handler's async flow; the strategy puts the id in an `AsyncLocal` and counts the request in
   flight for warming to yield to. The coverage notification goes through the same output queue
   as the response, before it. Tests:
   `Each_coverage_notification_names_its_request_and_precedes_its_response` (without the
   strategy no coverage is sent) and
   `Warming_covers_every_project_four_at_most_at_once_and_waits_for_requests_in_flight`.
5. **URIs keep their spelling** (`Serializer`, `WithSerializer`). OmniSharp's own URI converter
   lower-cases a drive letter and percent-encodes the `=` and `&` of a generated URI's query.
   The worker's converter writes the string a URI was made with. OmniSharp replaces the
   serializer's contract resolvers when it reads the client's capabilities, so the session puts
   the converter back in `OnInitialize`. Test:
   `A_generated_location_names_its_generator_and_hint_and_its_text_is_readable`.
6. **A closed connection ends the session** (`ConnectionStream`). OmniSharp ends neither its
   server nor its handlers when its input ends; the stream reports end of input. No test covers
   it. The request time limit is a day rather than infinite, since OmniSharp takes an infinite
   span as zero.

## Warming

After the load the worker warms every project, at most four at once, and starts none while a
request is in flight (ADR 0005 §5). Its log shows it: `warming <project>` as one starts,
`warmed <project>: ...` as it ends, `warmed <n> projects in <s> s` at the end and, while warming
is under way, `requests idle` whenever the last request in flight ends.
