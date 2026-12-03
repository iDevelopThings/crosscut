using System.Collections.Concurrent;
using System.Collections.Immutable;
using System.Net.Sockets;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.Diagnostics;
using Microsoft.CodeAnalysis.Text;
using Microsoft.Extensions.Logging;
using Newtonsoft.Json.Linq;
using OmniSharp.Extensions.JsonRpc;
using OmniSharp.Extensions.LanguageServer.Protocol;
using OmniSharp.Extensions.LanguageServer.Protocol.Document;
using OmniSharp.Extensions.LanguageServer.Protocol.Models;
using OmniSharp.Extensions.LanguageServer.Protocol.Server;
using OmniSharp.Extensions.LanguageServer.Protocol.Server.Capabilities;
using OmniSharp.Extensions.LanguageServer.Server;
using TextDocument = Microsoft.CodeAnalysis.TextDocument;
using Diagnostic = OmniSharp.Extensions.LanguageServer.Protocol.Models.Diagnostic;

namespace Crosscut.CSharp.Worker;

/// A session's view of the base: the base solution with the session's overlay applied.
/// `Skipped` holds a gap for each change the session sent that could not be applied: every
/// later answer reports them, since none reflects those changes.
///
/// `Rebuilt` holds a gap for each generator project the session edited whose source does not
/// compile: its consumers then run the generators built into the base.
sealed record Fork(Base Base, Solution Solution, ImmutableHashSet<string> Outside, ImmutableList<Gap> Skipped, ImmutableList<Gap> Rebuilt);

/// One connection: a language-server session holding a fork of the base (ADR 0005 §6).
///
/// Messages are taken in the order they arrive: OmniSharp starts each handler in arrival
/// order on its reader, and every handler here only appends a step to the fork chain or
/// captures its tail before its first await. A change derives the next fork from the
/// previous one; a request answers from the fork as it stood when the request arrived.
/// Before the base has loaded the chain waits on the load, so changes apply in order once it
/// has and requests wait for it.
sealed class Session : IDisposable
{
    static int sessions;
    readonly Worker worker;
    readonly TcpClient client;
    readonly ConnectionStream stream;
    readonly Serializer serializer = new();
    readonly CancellationTokenSource ended = new();
    readonly object gate = new();
    readonly TaskCompletionSource completion = new(TaskCreationOptions.RunContinuationsAsynchronously);
    LanguageServer? server;
    Task<Fork>? tail;
    int disposed;

    // The overlay, read and written only by steps of the chain, which run one at a time.
    readonly Dictionary<string, SourceText> open = new(Uris.PathComparer);
    readonly HashSet<string> deleted = new(Uris.PathComparer);
    readonly Dictionary<string, ImmutableArray<DocumentId>> added = new(Uris.PathComparer);

    public Session(Worker worker, TcpClient client)
    {
        Number = Interlocked.Increment(ref sessions);
        this.worker = worker;
        this.client = client;
        stream = new ConnectionStream(client.GetStream());
    }

    public int Number { get; }

    /// Completes when the session has ended.
    public Task Completion => completion.Task;

    public async Task RunAsync()
    {
        Log.Write($"session {Number} connected");
        try
        {
            server = LanguageServer.Create(Configure);
            var started = server.Initialize(ended.Token);
            await Task.WhenAny(stream.Closed, server.WaitForExit, Task.Delay(Timeout.Infinite, ended.Token)).ConfigureAwait(false);
            if (started.IsFaulted)
                Log.Write($"session {Number}: did not start: {started.Exception!.GetBaseException().Message}");
        }
        finally
        {
            Log.Write($"session {Number} closed");
            Dispose();
            completion.TrySetResult();
        }
    }

    public void Dispose()
    {
        if (Interlocked.Exchange(ref disposed, 1) != 0)
            return;
        server?.Dispose();
        // The chain holds the last fork, and with it the last compiled image.
        lock (gate)
            tail = null;
        foreach (var generator in compiled.Keys.ToArray())
            Forget(generator);
        client.Dispose();
        // Last: cancelling can run the end of RunAsync, which reports the session ended.
        ended.Cancel();
    }

    /// Sends `crosscut/failed` and waits until it is written or the client has gone.
    /// OmniSharp holds notifications sent before `initialized` until it arrives.
    public async Task FailAsync(string reason)
    {
        if (server is null)
            return;
        var written = stream.Written("crosscut/failed");
        server.SendNotification("crosscut/failed", new JObject { ["reason"] = reason });
        await Task.WhenAny(written, stream.Closed, Task.Delay(TimeSpan.FromSeconds(10))).ConfigureAwait(false);
    }

    void Configure(LanguageServerOptions options)
    {
        var all = new TextDocumentSelector(
            new TextDocumentFilter { Pattern = "**/*.cs" },
            new TextDocumentFilter { Pattern = "**/.editorconfig" },
            new TextDocumentFilter { Pattern = "**/*.globalconfig" });
        options
            .ConfigureLogging(logging => logging.AddProvider(new StderrLogging(Number)).SetMinimumLevel(LogLevel.Trace))
            .WithInput(stream)
            .WithOutput(stream)
            .WithSerializer(serializer)
            .WithRequestProcessIdentifier(new AlwaysParallel())
            .WithActivityTracingStrategy(new RequestTracking(worker))
            // No time limit: the client cancels. OmniSharp takes an infinite span as zero.
            .WithMaximumRequestTimeout(TimeSpan.FromDays(1))
            .WithServerInfo(new ServerInfo
            {
                Name = "crosscut-csharp-worker",
                Version = typeof(Session).Assembly.GetName().Version?.ToString(),
            })
            .OnInitialize(Initialize)
            .OnInitialized((_, _, result, _) =>
            {
                result.Capabilities.PositionEncoding = PositionEncodingKind.UTF16;
                return Task.CompletedTask;
            })
            .OnStarted(StartedAsync)
            .OnTextDocumentSync(TextDocumentSyncKind.Incremental,
                uri => new TextDocumentAttributes(uri, "csharp"),
                (parameters, _) => Opened(parameters),
                (parameters, _) => Closed(parameters),
                (parameters, _) => Changed(parameters),
                (_, _) => Task.CompletedTask,
                (_, _) => new TextDocumentSyncRegistrationOptions(TextDocumentSyncKind.Incremental)
                {
                    // The daemon sends only the documents a fork carries, additional files of
                    // configured extensions among them.
                    DocumentSelector = new TextDocumentSelector(new TextDocumentFilter { Pattern = "**/*" }),
                    Save = new SaveOptions { IncludeText = false },
                })
            .OnNotification<DidChangeWatchedFilesParams>("workspace/didChangeWatchedFiles", WatchedFilesChanged)
            .OnDefinition((request, cancel) =>
                {
                    var path = PathOf(request.TextDocument.Uri);
                    return Answer<LocationOrLocationLinks?>(
                        async (fork, gaps, token) => new LocationOrLocationLinks(
                            (await Answers.Definition(fork, path, request.Position, gaps, token))
                            .Select(location => new LocationOrLocationLink(location))),
                        cancel);
                },
                (_, _) => new DefinitionRegistrationOptions { DocumentSelector = all })
            .OnReferences((request, cancel) =>
                {
                    var path = PathOf(request.TextDocument.Uri);
                    var declarations = request.Context?.IncludeDeclaration ?? true;
                    return Answer<LocationContainer?>(
                        async (fork, gaps, token) => new LocationContainer(
                            await Answers.References(fork, path, request.Position, declarations, gaps, token)),
                        cancel);
                },
                (_, _) => new ReferenceRegistrationOptions { DocumentSelector = all })
            .OnHover((request, cancel) =>
                {
                    var path = PathOf(request.TextDocument.Uri);
                    return Answer<Hover?>(
                        (fork, gaps, token) => Answers.Hover(fork, path, request.Position, gaps, token),
                        cancel);
                },
                (_, _) => new HoverRegistrationOptions { DocumentSelector = all })
            .OnImplementation((request, cancel) =>
                {
                    var path = PathOf(request.TextDocument.Uri);
                    return Answer<LocationOrLocationLinks?>(
                        async (fork, gaps, token) => new LocationOrLocationLinks(
                            (await Answers.Implementations(fork, path, request.Position, gaps, token))
                            .Select(location => new LocationOrLocationLink(location))),
                        cancel);
                },
                (_, _) => new ImplementationRegistrationOptions { DocumentSelector = all })
            .OnCallHierarchy(
                (request, _, cancel) =>
                {
                    var path = PathOf(request.TextDocument.Uri);
                    return Answer<Container<CallHierarchyItem>?>(
                        async (fork, gaps, token) => new Container<CallHierarchyItem>(
                            await Answers.PrepareCalls(fork, path, request.Position, gaps, token)),
                        cancel);
                },
                (request, _, cancel) =>
                {
                    var path = PathOf(request.Item.Uri);
                    return Answer<Container<CallHierarchyIncomingCall>?>(
                        async (fork, gaps, token) => new Container<CallHierarchyIncomingCall>(
                            await Answers.IncomingCalls(fork, path, request.Item.SelectionRange.Start, gaps, token)),
                        cancel);
                },
                (request, _, cancel) =>
                {
                    var path = PathOf(request.Item.Uri);
                    return Answer<Container<CallHierarchyOutgoingCall>?>(
                        async (fork, gaps, token) => new Container<CallHierarchyOutgoingCall>(
                            await Answers.OutgoingCalls(fork, path, request.Item.SelectionRange.Start, gaps, token)),
                        cancel);
                },
                (_, _) => new CallHierarchyRegistrationOptions { DocumentSelector = all })
            .OnRename((request, cancel) =>
                {
                    var path = PathOf(request.TextDocument.Uri);
                    return Answer<WorkspaceEdit?>(
                        async (fork, gaps, token) =>
                            await Answers.Rename(fork, path, request.Position, request.NewName, gaps, token) is { } edits
                                ? new WorkspaceEdit
                                {
                                    Changes = edits.ToDictionary(
                                        pair => Serializer.Uri(pair.Key),
                                        pair => (IEnumerable<TextEdit>)pair.Value),
                                }
                                : null,
                        cancel);
                },
                (_, _) => new RenameRegistrationOptions { DocumentSelector = all, PrepareProvider = false })
            .OnDocumentDiagnostic((request, cancel) =>
                {
                    var path = PathOf(request.TextDocument.Uri);
                    return Answer<RelatedDocumentDiagnosticReport>(
                        async (fork, gaps, token) => new RelatedFullDocumentDiagnosticReport
                        {
                            Items = new Container<Diagnostic>(await Answers.Diagnostics(fork, path, gaps, token)),
                        },
                        cancel);
                },
                (_, _) => new DiagnosticsRegistrationOptions
                {
                    DocumentSelector = TextDocumentSelector.ForLanguage("csharp"),
                    Identifier = "crosscut-csharp",
                    InterFileDependencies = true,
                    WorkspaceDiagnostics = false,
                })
            .OnJsonRequest("crosscut/generatedText", (parameters, cancel) =>
                {
                    var uri = parameters?["uri"]?.Value<string>()
                        ?? throw new RpcErrorException(-32602, null!, "crosscut/generatedText needs a uri");
                    var generated = Uris.ParseGenerated(uri)
                        ?? throw new RpcErrorException(-32602, null!, $"not a generated-document URI: {uri}");
                    return Answer<JToken>(
                        async (fork, _, token) => new JObject { ["text"] = await Answers.GeneratedText(fork, generated, token) },
                        cancel);
                });
    }

    /// Reads the solution the session names and starts the base load, or joins it.
    Task Initialize(ILanguageServer _, InitializeParams parameters, CancellationToken cancel)
    {
        // OmniSharp has just reset the serializer for the client's capabilities.
        serializer.KeepSpellings();
        var root = parameters.RootUri is { } rootUri ? Uris.FilePath(Serializer.Spelling(rootUri)) : null;
        string? solution = null;
        if (parameters.InitializationOptions is JObject options && options["solution"] is JValue { Type: JTokenType.String } named)
        {
            var path = named.Value<string>()!;
            solution = Path.IsPathRooted(path) ? Uris.Normal(path)
                : root is not null ? Uris.Normal(Path.Combine(root, path))
                : null;
        }
        if (solution is null)
            throw new RpcErrorException(-32602, null!, "initializationOptions.solution must name the solution, absolute or relative to rootUri");
        Task<Base> load;
        try
        {
            load = worker.Load(solution);
        }
        catch (ArgumentException error)
        {
            throw new RpcErrorException(-32602, null!, error.Message);
        }
        lock (gate)
            tail = Start(load);
        return Task.CompletedTask;
    }

    static async Task<Fork> Start(Task<Base> load)
    {
        var loaded = await load.ConfigureAwait(false);
        return new Fork(loaded, loaded.Solution, ImmutableHashSet.Create<string>(Uris.PathComparer), [], []);
    }

    /// After `initialized`, once OmniSharp has sent the dynamic registrations: reports
    /// readiness when the base has loaded. A failed load is reported by the worker instead.
    async Task StartedAsync(ILanguageServer languageServer, CancellationToken cancel)
    {
        Task<Fork>? first;
        lock (gate)
            first = tail;
        if (first is null)
            return;
        try
        {
            await first.ConfigureAwait(false);
        }
        catch (Exception)
        {
            return;
        }
        languageServer.SendNotification("crosscut/ready");
    }

    /// Appends a change to `path` to the chain. Called in arrival order.
    void Change(string path, Func<Fork, Task<Fork>> step)
    {
        lock (gate)
        {
            if (tail is not null)
                tail = Chain(tail, path, step);
        }
    }

    /// Applies one change. One that fails leaves the fork as it was and becomes a gap in every
    /// later answer, rather than leaving them to look complete.
    async Task<Fork> Chain(Task<Fork> previous, string path, Func<Fork, Task<Fork>> step)
    {
        var fork = await previous.ConfigureAwait(false);
        try
        {
            return await step(fork).ConfigureAwait(false);
        }
        catch (Exception error)
        {
            Log.Write($"session {Number}: a change to {path} failed and was skipped: {error}");
            return fork with
            {
                Skipped = fork.Skipped.Add(new Gap(Gap.Other, path,
                    $"a change to the file could not be applied, so this session's answers do not reflect it: {error.Message}")),
            };
        }
    }

    /// Runs an answer from the fork as of the request's arrival, and sends its coverage
    /// gaps, if any, before the response (ADR 0005 §8). Called in arrival order.
    Task<T> Answer<T>(Func<Fork, List<Gap>, CancellationToken, Task<T>> answer, CancellationToken cancel)
    {
        Task<Fork> fork;
        lock (gate)
            fork = tail ?? throw new RpcErrorException(-32002, null!, "the session is not initialized");
        var id = RequestTracking.CurrentRequest;
        return Task.Run(async () =>
        {
            var gaps = new List<Gap>();
            var current = await fork.ConfigureAwait(false);
            var result = await answer(current, gaps, cancel).ConfigureAwait(false);
            gaps.AddRange(current.Skipped);
            gaps.AddRange(current.Rebuilt);
            if (gaps.Count > 0 && id is not null)
            {
                server!.SendNotification("$/crosscut/coverage", new JObject
                {
                    ["id"] = JToken.FromObject(id),
                    ["gaps"] = new JArray(gaps.Distinct().Select(gap => new JObject
                    {
                        ["reason"] = gap.Reason,
                        ["path"] = gap.Path is null ? JValue.CreateNull() : new JValue(gap.Path),
                        ["detail"] = gap.Detail,
                    })),
                });
            }
            return result;
        }, cancel);
    }

    Task Opened(DidOpenTextDocumentParams parameters)
    {
        var path = PathOf(parameters.TextDocument.Uri);
        var text = SourceText.From(parameters.TextDocument.Text);
        Change(path, fork =>
        {
            open[path] = text;
            return Reconcile(fork, path);
        });
        return Task.CompletedTask;
    }

    Task Changed(DidChangeTextDocumentParams parameters)
    {
        var path = PathOf(parameters.TextDocument.Uri);
        var changes = parameters.ContentChanges.ToList();
        Change(path, fork =>
        {
            if (!open.TryGetValue(path, out var text))
                throw new InvalidOperationException($"{path} changed but is not open");
            foreach (var change in changes)
            {
                if (change.Range is { } range)
                {
                    var start = Answers.Offset(text, range.Start);
                    var end = Answers.Offset(text, range.End);
                    text = text.WithChanges(new TextChange(TextSpan.FromBounds(start, end), change.Text));
                }
                else
                {
                    text = SourceText.From(change.Text);
                }
            }
            open[path] = text;
            return Reconcile(fork, path);
        });
        return Task.CompletedTask;
    }

    Task Closed(DidCloseTextDocumentParams parameters)
    {
        var path = PathOf(parameters.TextDocument.Uri);
        Change(path, fork =>
        {
            open.Remove(path);
            return Reconcile(fork, path);
        });
        return Task.CompletedTask;
    }

    /// A deletion removes a base file's documents without reading the disk; a creation of a
    /// base path restores them. Changes to base files cannot happen: the base is fixed.
    /// Taken as a plain notification so that OmniSharp registers no file watchers for it.
    void WatchedFilesChanged(DidChangeWatchedFilesParams parameters)
    {
        foreach (var change in parameters.Changes)
        {
            var path = Uris.FilePath(Serializer.Spelling(change.Uri));
            if (path is null || change.Type is not (FileChangeType.Created or FileChangeType.Deleted))
                continue;
            var deletion = change.Type == FileChangeType.Deleted;
            Change(path, fork =>
            {
                if (deletion)
                    deleted.Add(path);
                else
                    deleted.Remove(path);
                return Reconcile(fork, path);
            });
        }
    }

    static string PathOf(DocumentUri uri)
    {
        var text = Serializer.Spelling(uri);
        return Uris.FilePath(text) ?? throw new RpcErrorException(-32602, null!, $"not a file URI: {text}");
    }

    // The overlay rules of ADR 0005 §6. Each brings one path of the fork in line with the
    // overlay: its open text, its deletion, or the base.

    async Task<Fork> Reconcile(Fork fork, string path)
    {
        var next = await ReconcileDocuments(fork, path).ConfigureAwait(false);
        return fork.Base.Providers.IsEmpty ? next : await RefreshGenerators(next).ConfigureAwait(false);
    }

    // The generator projects the session has compiled, by project: the project version the
    // image is of and its reference per consumer's original, or none when it did not compile.
    // Read and written only by steps of the chain.
    readonly ConcurrentDictionary<ProjectId, (VersionStamp Version, Dictionary<string, AnalyzerFileReference>? References, Gap? Failure)> compiled = new();
    Base? emittedFrom;

    // An image the session no longer uses: its loaded copy is released, and unloads with the
    // last session that holds it.
    void Forget(ProjectId generator)
    {
        if (compiled.TryRemove(generator, out var old))
            Release(old.References);
    }

    void Release(Dictionary<string, AnalyzerFileReference>? references)
    {
        if (references is null || emittedFrom is not { } loaded)
            return;
        foreach (var reference in references.Values)
            loaded.ReleaseEmitted(reference);
    }

    /// A generator project the session edited provides its consumers' generators and
    /// analyzers as compiled from the session's source, not as built into the base from the
    /// base's: the consumers in the fork load the image the fork's own compilation emits
    /// (ADR 0005 §6).
    async Task<Fork> RefreshGenerators(Fork fork)
    {
        var solution = fork.Solution;
        emittedFrom = fork.Base;
        var changes = solution.GetChanges(fork.Base.Solution);
        var edited = changes.GetProjectChanges()
            .Where(c => c.GetAddedDocuments().Any() || c.GetRemovedDocuments().Any()
                || c.GetChangedDocuments(onlyGetDocumentsWithTextChanges: true).Any())
            .Select(c => c.ProjectId)
            .ToHashSet();
        var gaps = ImmutableList.CreateBuilder<Gap>();
        foreach (var generatorId in fork.Base.Providers.Select(p => p.Generator).Distinct())
        {
            if (!edited.Contains(generatorId) || solution.GetProject(generatorId) is not { } generator)
            {
                Forget(generatorId);
                continue;
            }
            var version = await generator.GetDependentVersionAsync().ConfigureAwait(false);
            if (compiled.TryGetValue(generatorId, out var known) && known.Version == version)
            {
                if (known.Failure is not null)
                    gaps.Add(known.Failure);
                continue;
            }
            var path = generator.FilePath is null ? null : Uris.Normal(generator.FilePath);
            var references = new Dictionary<string, AnalyzerFileReference>(Uris.PathComparer);
            Gap? failure = null;
            try
            {
                var compilation = await generator.GetCompilationAsync().ConfigureAwait(false)
                    ?? throw new InvalidOperationException("the project has no compilation");
                using var image = new MemoryStream();
                var result = compilation.Emit(image);
                Log.Write($"session {Number}: compiled {generator.Name} for its consumers: {(result.Success ? "ok" : "failed")}");
                if (result.Success)
                {
                    foreach (var link in fork.Base.Providers.Where(p => p.Generator == generatorId))
                        references[link.Reference.FullPath] = Base.EmittedReference(link.Reference, image.ToArray());
                }
                else
                {
                    var first = result.Diagnostics.FirstOrDefault(d => d.Severity == Microsoft.CodeAnalysis.DiagnosticSeverity.Error);
                    failure = new Gap(Gap.OutsideProject, path,
                        $"{generator.Name} does not compile in this session, so the generators and analyzers built from it run as built into the base: {first}");
                }
            }
            catch (Exception error)
            {
                failure = new Gap(Gap.OutsideProject, path,
                    $"{generator.Name} could not be compiled in this session, so the generators and analyzers built from it run as built into the base: {error.Message}");
            }
            compiled.TryGetValue(generatorId, out var superseded);
            compiled[generatorId] = (version, failure is null ? references : null, failure);
            Release(superseded.References);
            if (failure is not null)
                gaps.Add(failure);
        }
        // Each consumer takes its base references, with those of an edited generator replaced.
        foreach (var consumerId in fork.Base.Providers.Select(p => p.Consumer).Distinct())
        {
            var original = fork.Base.Solution.GetProject(consumerId)!;
            var wanted = original.AnalyzerReferences
                .Select(r => r is AnalyzerFileReference file && fork.Base.Providers.FirstOrDefault(p => p.Consumer == consumerId && p.Reference == file) is { } link
                    && compiled.TryGetValue(link.Generator, out var image) && image.References?.TryGetValue(file.FullPath, out var emitted) == true
                    ? emitted
                    : r)
                .ToList();
            var current = solution.GetProject(consumerId)!.AnalyzerReferences;
            if (!current.SequenceEqual(wanted))
                solution = solution.WithProjectAnalyzerReferences(consumerId, wanted);
        }
        return fork with { Solution = solution, Rebuilt = gaps.ToImmutable() };
    }

    async Task<Fork> ReconcileDocuments(Fork fork, string path)
    {
        var baseSolution = fork.Base.Solution;
        var solution = fork.Solution;
        var outside = fork.Outside.Remove(path);
        open.TryGetValue(path, out var target);
        var baseIds = baseSolution.GetDocumentIdsWithFilePath(path);
        if (baseIds.Length > 0)
        {
            var present = target is not null || !deleted.Contains(path);
            foreach (var id in baseIds)
            {
                var original = TextDocumentOf(baseSolution, id)!;
                var current = TextDocumentOf(solution, id);
                if (!present)
                {
                    if (current is not null)
                        solution = Remove(solution, original, id);
                    continue;
                }
                if (target is null && current is not null
                    && await current.GetTextVersionAsync().ConfigureAwait(false) == await original.GetTextVersionAsync().ConfigureAwait(false))
                {
                    continue;
                }
                var text = target ?? await original.GetTextAsync().ConfigureAwait(false);
                solution = current is not null ? WithText(solution, original, id, text) : Add(solution, original, id, text);
            }
            return fork with { Solution = solution, Outside = outside };
        }
        added.Remove(path, out var previous);
        if (target is null)
        {
            foreach (var id in previous.IsDefault ? [] : previous)
                solution = RemoveAdded(solution, id);
            return fork with { Solution = solution, Outside = outside };
        }
        if (!previous.IsDefault)
        {
            foreach (var id in previous)
                solution = WithAddedText(solution, id, path, target);
            added[path] = previous;
            return fork with { Solution = solution, Outside = outside };
        }
        var name = Path.GetFileName(path);
        var ids = ImmutableArray.CreateBuilder<DocumentId>();
        if (IsAnalyzerConfig(path))
        {
            foreach (var project in ConfigProjects(fork.Base, path))
            {
                var id = DocumentId.CreateNewId(project, name);
                solution = solution.AddAnalyzerConfigDocument(id, name, target, filePath: path);
                ids.Add(id);
            }
        }
        else if (path.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
        {
            foreach (var (project, directory) in DeepestProjects(fork.Base, path))
            {
                var id = DocumentId.CreateNewId(project, name);
                var folders = Path.GetRelativePath(directory, Path.GetDirectoryName(path)!)
                    .Split(Path.DirectorySeparatorChar, StringSplitOptions.RemoveEmptyEntries)
                    .Where(f => f != ".");
                solution = solution.AddDocument(id, name, target, folders, path);
                ids.Add(id);
            }
            if (ids.Count == 0)
                outside = outside.Add(path);
        }
        else
        {
            // An additional file a generator reads, of an extension the repository configures
            // (the daemon sends no other): taken by each project holding one of the extension
            // in the same directory, with that sibling's per-file metadata.
            foreach (var sibling in AdditionalSiblings(fork.Base.Solution, path))
            {
                var project = sibling.Project;
                var id = DocumentId.CreateNewId(project.Id, name);
                solution = solution.AddAdditionalDocument(id, name, target, sibling.Folders, path);
                ids.Add(id);
                if (await SectionOf(project, sibling.FilePath!).ConfigureAwait(false) is { } metadata)
                {
                    var config = DocumentId.CreateNewId(project.Id, name + ".globalconfig");
                    var text = $"is_global = true\n\n[{path.Replace('\\', '/')}]\n{metadata}";
                    solution = solution.AddAnalyzerConfigDocument(config, name + ".globalconfig",
                        SourceText.From(text), filePath: path + ".crosscut.globalconfig");
                    ids.Add(config);
                }
            }
            if (ids.Count == 0)
                outside = outside.Add(path);
        }
        if (ids.Count > 0)
            added[path] = ids.ToImmutable();
        return fork with { Solution = solution, Outside = outside };
    }

    /// For each project, the first (by path) additional document in `path`'s directory with
    /// its extension.
    static IEnumerable<TextDocument> AdditionalSiblings(Solution solution, string path)
    {
        var directory = Path.GetDirectoryName(path);
        var extension = Path.GetExtension(path);
        return solution.Projects
            .Select(project => project.AdditionalDocuments
                .Where(d => d.FilePath is { } file
                    && Uris.PathComparer.Equals(Path.GetDirectoryName(file), directory)
                    && Path.GetExtension(file).Equals(extension, StringComparison.OrdinalIgnoreCase))
                .OrderBy(d => d.FilePath, StringComparer.Ordinal)
                .FirstOrDefault())
            .OfType<TextDocument>();
    }

    /// The body of the section for `file` in the project's analyzer configuration: the
    /// `build_metadata` MSBuild writes for an additional file into its generated
    /// `.editorconfig`, or null when no section names it.
    static async Task<string?> SectionOf(Project project, string file)
    {
        var wanted = file.Replace('\\', '/');
        foreach (var config in project.AnalyzerConfigDocuments)
        {
            var text = await config.GetTextAsync().ConfigureAwait(false);
            var body = new System.Text.StringBuilder();
            var inside = false;
            foreach (var line in text.Lines)
            {
                var content = line.ToString().Trim();
                if (content.StartsWith('[') && content.EndsWith(']'))
                {
                    if (inside)
                        break;
                    inside = content[1..^1].Replace('\\', '/').Equals(wanted, Uris.PathComparison);
                    continue;
                }
                if (inside && content.Length > 0)
                    body.Append(content).Append('\n');
            }
            if (inside)
                return body.ToString();
        }
        return null;
    }

    /// Removes a document the session added: source, additional, or analyzer configuration.
    static Solution RemoveAdded(Solution solution, DocumentId id) =>
        solution.GetDocument(id) is not null ? solution.RemoveDocument(id)
        : solution.GetAdditionalDocument(id) is not null ? solution.RemoveAdditionalDocument(id)
        : solution.RemoveAnalyzerConfigDocument(id);

    /// Gives a document the session added at `path` its new text. The metadata configuration
    /// added beside an additional file has its own path and keeps its text.
    static Solution WithAddedText(Solution solution, DocumentId id, string path, SourceText text)
    {
        if (solution.GetDocument(id) is not null)
            return solution.WithDocumentText(id, text, PreservationMode.PreserveIdentity);
        if (solution.GetAdditionalDocument(id) is not null)
            return solution.WithAdditionalDocumentText(id, text, PreservationMode.PreserveIdentity);
        return Uris.PathComparer.Equals(solution.GetAnalyzerConfigDocument(id)?.FilePath, path)
            ? solution.WithAnalyzerConfigDocumentText(id, text)
            : solution;
    }

    static TextDocument? TextDocumentOf(Solution solution, DocumentId id) =>
        solution.GetDocument(id) ?? solution.GetAdditionalDocument(id) ?? solution.GetAnalyzerConfigDocument(id);

    static bool IsAnalyzerConfig(string path) =>
        Path.GetFileName(path).Equals(".editorconfig", StringComparison.OrdinalIgnoreCase)
        || path.EndsWith(".globalconfig", StringComparison.OrdinalIgnoreCase);

    /// The projects whose directory is the deepest containing `path`, unless the path is
    /// beneath that project's `bin` or `obj`.
    static IEnumerable<(ProjectId, string)> DeepestProjects(Base loaded, string path)
    {
        var containing = loaded.Directories.Where(d => Beneath(path, d.Directory)).ToList();
        if (containing.Count == 0)
            return [];
        var deepest = containing.Max(d => d.Directory.Length);
        return containing.Where(d => d.Directory.Length == deepest)
            .Where(d =>
            {
                var first = Path.GetRelativePath(d.Directory, path).Split(Path.DirectorySeparatorChar)[0];
                return !first.Equals("bin", StringComparison.OrdinalIgnoreCase)
                    && !first.Equals("obj", StringComparison.OrdinalIgnoreCase);
            })
            .Select(d => (d.Project, d.Directory));
    }

    /// The projects an analyzer configuration file created at `path` applies to: every
    /// project at or beneath its directory and, for an `.editorconfig`, the projects whose
    /// directory contains it, since it configures their files beneath it.
    static IEnumerable<ProjectId> ConfigProjects(Base loaded, string path)
    {
        var directory = Path.GetDirectoryName(path)!;
        var editorconfig = Path.GetFileName(path).Equals(".editorconfig", StringComparison.OrdinalIgnoreCase);
        return loaded.Directories
            .Where(d => Uris.PathComparer.Equals(d.Directory, directory) || Beneath(d.Directory, directory)
                || (editorconfig && Beneath(directory, d.Directory)))
            .Select(d => d.Project);
    }

    static bool Beneath(string path, string directory) =>
        path.Length > directory.Length
        && path.StartsWith(directory, Uris.PathComparison)
        && (path[directory.Length] == Path.DirectorySeparatorChar || directory.EndsWith(Path.DirectorySeparatorChar));

    static Solution WithText(Solution solution, TextDocument original, DocumentId id, SourceText text) => original switch
    {
        Document => solution.WithDocumentText(id, text, PreservationMode.PreserveIdentity),
        AnalyzerConfigDocument => solution.WithAnalyzerConfigDocumentText(id, text),
        _ => solution.WithAdditionalDocumentText(id, text, PreservationMode.PreserveIdentity),
    };

    static Solution Remove(Solution solution, TextDocument original, DocumentId id) => original switch
    {
        Document => solution.RemoveDocument(id),
        AnalyzerConfigDocument => solution.RemoveAnalyzerConfigDocument(id),
        _ => solution.RemoveAdditionalDocument(id),
    };

    /// Restores a base document the session had removed, with `text`.
    static Solution Add(Solution solution, TextDocument original, DocumentId id, SourceText text)
    {
        var loader = TextLoader.From(TextAndVersion.Create(text, VersionStamp.Create(), original.FilePath));
        var info = DocumentInfo.Create(id, original.Name, original.Folders,
            original is Document document ? document.SourceCodeKind : SourceCodeKind.Regular,
            loader, original.FilePath);
        return original switch
        {
            Document => solution.AddDocument(info),
            AnalyzerConfigDocument => solution.AddAnalyzerConfigDocuments([info]),
            _ => solution.AddAdditionalDocument(info),
        };
    }
}
