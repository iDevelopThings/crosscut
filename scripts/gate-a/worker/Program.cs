// Gate A worker (ADR 0003 §5): loads one base solution with MSBuildWorkspace, warms every
// compilation, then forks the immutable Solution once per simulated worktree with edits applied
// as document text, and answers references and diagnostics in each fork. Every fork stays alive
// until the end, so the private memory measured after each one is what a worker serving all of
// them at once would hold.
//
// Usage: GateA <plan.json> <out-dir> [--load-only] [--idle]
// --idle waits 60 s after warming and exits, for measuring CPU while idle.
// Writes <out-dir>/worker.json and, per fork, the edited files under <out-dir>/forks/<n>/.

using System.Collections.Immutable;
using System.Diagnostics;
using System.Runtime.CompilerServices;
using System.Text.Json;
using System.Text.Json.Nodes;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.CSharp.Syntax;
using Microsoft.CodeAnalysis.Diagnostics;
using Microsoft.CodeAnalysis.FindSymbols;
using Microsoft.CodeAnalysis.MSBuild;
using Microsoft.CodeAnalysis.Text;

static class Program
{
    static int Main(string[] args)
    {
        var plan = JsonNode.Parse(File.ReadAllText(args[0]))!.AsObject();
        // MSBuildWorkspace runs design-time builds in its BuildHost process, which locates the SDK
        // the checkout's global.json selects, as the build and the language server do.
        return Run(plan, args[1], args.Contains("--load-only") || args.Contains("--idle"), args.Contains("--idle"))
            .GetAwaiter().GetResult();
    }

    [MethodImpl(MethodImplOptions.NoInlining)]
    static async Task<int> Run(JsonObject plan, string outDir, bool loadOnly, bool idle)
    {
        Directory.CreateDirectory(outDir);
        var root = Path.GetFullPath((string)plan["root"]!);
        var result = new JsonObject
        {
            ["roslyn"] = typeof(Compilation).Assembly.GetName().Version!.ToString(),
            ["pid"] = Environment.ProcessId,
        };
        var clock = Stopwatch.StartNew();

        using var workspace = MSBuildWorkspace.Create();
        var loadProblems = new JsonArray();
        workspace.RegisterWorkspaceFailedHandler(e =>
            loadProblems.Add($"{e.Diagnostic.Kind}: {e.Diagnostic.Message}"));
        var solution = await workspace.OpenSolutionAsync(Path.Combine(root, (string)plan["solution"]!));
        result["load_s"] = Seconds(clock);
        result["projects"] = solution.ProjectIds.Count;
        result["documents"] = solution.Projects.Sum(p => p.DocumentIds.Count);
        result["load_problems"] = loadProblems;
        result["after_load"] = Memory();

        // Warm: realise every compilation of the base, so forks start from built state.
        clock.Restart();
        var warm = new ConcurrentList<string>();
        await Parallel.ForEachAsync(solution.Projects, new ParallelOptions { MaxDegreeOfParallelism = 4 },
            async (project, cancel) =>
            {
                var compilation = await project.GetCompilationAsync(cancel);
                // Declaration diagnostics bind every member signature, as a references search would.
                // An error a project's suppressor may suppress is settled by Answer's suppression pass;
                // only the others mean the load differs from the build.
                var suppressible = Suppressible(project);
                var errors = compilation!.GetDeclarationDiagnostics(cancel)
                    .Where(d => d.Severity == DiagnosticSeverity.Error && !suppressible.Contains(d.Id)).ToList();
                if (errors.Count > 0)
                    warm.Add($"{project.Name}: {errors.Count} declaration errors, first {errors[0]}");
            });
        result["warm_s"] = Seconds(clock);
        result["warm_problems"] = new JsonArray(warm.Items.Select(s => (JsonNode)s!).ToArray());
        result["after_warm"] = Memory();
        // Written now as well, so a failure answering still leaves the load on record.
        Write(outDir, result);
        Console.Error.WriteLine($"loaded {result["projects"]} projects, {result["documents"]} documents; " +
            $"{loadProblems.Count} load problems, {warm.Items.Count} warm problems");
        if (idle)
            await Task.Delay(TimeSpan.FromSeconds(60));
        if (loadOnly)
            return 0;

        var probes = plan["probes"]!.AsArray();
        clock.Restart();
        var diagnose = plan["diagnose"]!.AsArray()
            .SelectMany(f => solution.GetDocumentIdsWithFilePath(Path.GetFullPath(Path.Combine(root, (string)f!))))
            .ToImmutableArray();
        result["base"] = await Answer(solution, root, probes, diagnose);
        result["base_s"] = Seconds(clock);
        result["after_base_queries"] = Memory();

        var forks = new JsonArray();
        var alive = new List<Solution> { solution };
        var editsPerFork = (int)plan["edits_per_fork"]!;
        var tiers = plan["forks"]!.AsArray();
        for (var f = 0; f < tiers.Count; f++)
        {
            var tier = tiers[f]!.AsObject();
            clock.Restart();
            var (fork, edited, edits) = Fork(solution, tier, f + 1, editsPerFork, root, outDir);
            var forkTime = Seconds(clock);
            clock.Restart();
            // The diagnosed files are answered in every fork too: unchanged in all but the fork whose
            // edit breaks them, which shows each fork sees only its own edits.
            var answers = await Answer(fork, root, probes, edited.AddRange(diagnose.Except(edited)));
            alive.Add(fork);
            forks.Add(new JsonObject
            {
                ["fork"] = f + 1,
                ["tier"] = (string)tier["tier"]!,
                ["edits"] = edits,
                ["fork_s"] = forkTime,
                ["answer_s"] = Seconds(clock),
                ["answers"] = answers,
                ["after"] = Memory(),
            });
            Console.Error.WriteLine($"fork {f + 1} ({tier["tier"]}): {forks[^1]!["after"]!["private_mib"]} MiB private");
        }
        result["forks"] = forks;
        // The base answered again after every fork: forking left it as it was.
        result["base_again"] = await Answer(solution, root, probes, diagnose);
        GC.KeepAlive(alive);
        Write(outDir, result);
        return 0;
    }

    /// The fork's solution, its edited documents and a description of each edit. Each edit adds a
    /// member to the first class, struct or record of a document in one of the tier's projects,
    /// referring to StableId so that a references search sees the edit. A tier's `break`, when it
    /// has one, is one of its edits: a text replacement that changes an API other projects use.
    static (Solution, ImmutableArray<DocumentId>, JsonArray) Fork(
        Solution solution, JsonObject tier, int fork, int count, string root, string outDir)
    {
        var names = tier["projects"]!.AsArray().Select(n => (string)n!).ToList();
        var candidates = solution.Projects
            .Where(p => names.Contains(p.Name))
            .OrderBy(p => names.IndexOf(p.Name))
            .SelectMany(p => p.Documents
                .Where(d => d.FilePath is not null && !d.FilePath.Contains($"{Path.DirectorySeparatorChar}obj{Path.DirectorySeparatorChar}"))
                .OrderBy(d => d.FilePath, StringComparer.Ordinal))
            .ToList();
        if (candidates.Count == 0)
            throw new InvalidOperationException($"fork {fork}: no documents in {string.Join(", ", names)}");
        var edits = new JsonArray();
        var edited = ImmutableArray.CreateBuilder<DocumentId>();
        var seen = new HashSet<string>(StringComparer.OrdinalIgnoreCase);
        var forkDir = Path.Combine(outDir, "forks", fork.ToString());
        var breaking = tier["break"]?.AsObject();
        var added = breaking is null ? count : count - 1;
        for (var step = 0; edits.Count < added && step < candidates.Count * 2; step++)
        {
            var document = candidates[(fork * 7919 + step * 104729) % candidates.Count];
            // One document can belong to several projects (a linked file); edit it once, everywhere.
            if (!seen.Add(document.FilePath!))
                continue;
            var text = document.GetTextAsync().Result;
            var tree = document.GetSyntaxTreeAsync().Result!;
            var type = tree.GetRoot().DescendantNodes()
                .OfType<TypeDeclarationSyntax>()
                .FirstOrDefault(t => t is ClassDeclarationSyntax or StructDeclarationSyntax or RecordDeclarationSyntax
                    && !t.OpenBraceToken.IsMissing && t.OpenBraceToken.Span.Length > 0);
            if (type is null)
                continue;
            var n = edits.Count + 1;
            var member = $"\n    internal static int GateAFork{fork}Edit{n}() => typeof(global::Kiln.Foundation.StableId).Name.Length + {n};\n";
            var at = type.CloseBraceToken.SpanStart;
            var newText = text.WithChanges(new TextChange(new TextSpan(at, 0), member));
            foreach (var id in solution.GetDocumentIdsWithFilePath(document.FilePath))
            {
                solution = solution.WithDocumentText(id, newText, PreservationMode.PreserveIdentity);
                edited.Add(id);
            }
            var relative = Relative(root, document.FilePath!);
            var file = Path.Combine(forkDir, relative);
            Directory.CreateDirectory(Path.GetDirectoryName(file)!);
            File.WriteAllText(file, newText.ToString(), text.Encoding ?? new System.Text.UTF8Encoding(false));
            edits.Add(new JsonObject { ["file"] = relative, ["project"] = document.Project.Name, ["offset"] = at });
        }
        if (breaking is not null)
        {
            var path = Path.GetFullPath(Path.Combine(root, (string)breaking["file"]!));
            var ids = solution.GetDocumentIdsWithFilePath(path);
            var document = solution.GetDocument(ids.First())!;
            var text = document.GetTextAsync().Result;
            var find = (string)breaking["find"]!;
            var at = text.ToString().IndexOf(find, StringComparison.Ordinal);
            if (at < 0)
                throw new InvalidOperationException($"fork {fork}: '{find}' is not in {path}");
            var newText = text.WithChanges(new TextChange(new TextSpan(at, find.Length), (string)breaking["replace"]!));
            foreach (var id in ids)
            {
                solution = solution.WithDocumentText(id, newText, PreservationMode.PreserveIdentity);
                edited.Add(id);
            }
            var relative = Relative(root, path);
            var file = Path.Combine(forkDir, relative);
            Directory.CreateDirectory(Path.GetDirectoryName(file)!);
            File.WriteAllText(file, newText.ToString(), text.Encoding ?? new System.Text.UTF8Encoding(false));
            edits.Add(new JsonObject { ["file"] = relative, ["project"] = document.Project.Name, ["offset"] = at, ["breaks"] = true });
        }
        if (edits.Count < count)
            throw new InvalidOperationException($"fork {fork}: only {edits.Count} editable documents");
        return (solution, edited.ToImmutable(), edits);
    }

    /// References for each probe, and diagnostics for each edited document.
    static async Task<JsonObject> Answer(
        Solution solution, string root, JsonArray probes, ImmutableArray<DocumentId> edited)
    {
        var references = new JsonObject();
        foreach (var probe in probes)
        {
            var file = Path.GetFullPath(Path.Combine(root, (string)probe!["file"]!));
            var document = solution.GetDocument(solution.GetDocumentIdsWithFilePath(file).First())!;
            var text = (await document.GetTextAsync()).ToString();
            var find = (string)probe["find"]!;
            var position = text.IndexOf(find, StringComparison.Ordinal) + find.IndexOf((string)probe["at"]!, StringComparison.Ordinal);
            var symbol = await SymbolFinder.FindSymbolAtPositionAsync(document, position);
            var clock = Stopwatch.StartNew();
            var found = await SymbolFinder.FindReferencesAsync(symbol!, solution);
            var seconds = Seconds(clock);
            var locations = new SortedSet<string>(StringComparer.Ordinal);
            foreach (var referenced in found)
            {
                // The server answers for the symbol asked and its cascaded ones; list definitions
                // and references alike, as includeDeclaration does.
                foreach (var location in referenced.Definition.Locations.Where(l => l.IsInSource))
                    locations.Add(Place(root, location));
                foreach (var location in referenced.Locations)
                    locations.Add(Place(root, location.Location));
            }
            references[(string)probe["name"]!] = new JsonObject
            {
                ["symbol"] = symbol!.ToDisplayString(),
                ["seconds"] = seconds,
                ["count"] = locations.Count,
                ["locations"] = new JsonArray(locations.Select(l => (JsonNode)l!).ToArray()),
            };
        }
        var diagnostics = new JsonObject();
        foreach (var group in edited.GroupBy(id => solution.GetDocument(id)!.FilePath!, StringComparer.OrdinalIgnoreCase))
        {
            var found = new SortedSet<string>(StringComparer.Ordinal);
            foreach (var id in group)
            {
                var document = solution.GetDocument(id)!;
                var model = (await document.GetSemanticModelAsync())!;
                foreach (var d in await Unsuppressed(document.Project, model))
                    Add(found, root, d);
                var own = document.Project.AnalyzerReferences
                    .SelectMany(r => r.GetAnalyzers(LanguageNames.CSharp))
                    .ToList();
                // The language server runs the IDE code-style analyzers on every project, as host
                // analyzers, besides those the project references; a project that references them
                // itself (EnforceCodeStyleInBuild) is not given a second copy.
                var names = own.Select(a => a.GetType().FullName).ToHashSet();
                var analyzers = own.Concat(HostAnalyzers(root).Where(a => !names.Contains(a.GetType().FullName)))
                    .ToImmutableArray();
                if (analyzers.Length > 0)
                {
                    var with = model.Compilation.WithAnalyzers(analyzers, document.Project.AnalyzerOptions);
                    foreach (var d in await with.GetAnalyzerSyntaxDiagnosticsAsync(model.SyntaxTree, CancellationToken.None))
                        Add(found, root, d);
                    foreach (var d in await with.GetAnalyzerSemanticDiagnosticsAsync(model, null, CancellationToken.None))
                        Add(found, root, d);
                }
            }
            diagnostics[Relative(root, group.Key)] = new JsonArray(found.Select(s => (JsonNode)s!).ToArray());
        }
        return new JsonObject { ["references"] = references, ["diagnostics"] = diagnostics };
    }

    /// The diagnostic IDs the project's own suppressors (such as a generator's) can suppress.
    static HashSet<string> Suppressible(Project project) =>
        project.AnalyzerReferences.SelectMany(r => r.GetAnalyzers(LanguageNames.CSharp))
            .OfType<DiagnosticSuppressor>()
            .SelectMany(s => s.SupportedSuppressions.Select(d => d.SuppressedDiagnosticId))
            .ToHashSet();

    /// The document's compiler diagnostics that the project's suppressors leave, as the build and
    /// the language server report them. Suppressors run through the analyzer driver over the whole
    /// compilation, so that pass is made only when a diagnostic is one a suppressor supports.
    static async Task<IEnumerable<Diagnostic>> Unsuppressed(Project project, SemanticModel model)
    {
        var compiler = model.GetDiagnostics();
        var suppressible = Suppressible(project);
        if (!compiler.Any(d => suppressible.Contains(d.Id)))
            return compiler;
        var suppressors = project.AnalyzerReferences.SelectMany(r => r.GetAnalyzers(LanguageNames.CSharp))
            .OfType<DiagnosticSuppressor>().Cast<DiagnosticAnalyzer>().ToImmutableArray();
        // The driver leaves suppressed diagnostics out of what it reports.
        var all = await model.Compilation.WithAnalyzers(suppressors, project.AnalyzerOptions).GetAllDiagnosticsAsync();
        var kept = all.Where(d => d.Location.SourceTree == model.SyntaxTree)
            .Select(d => (d.Id, d.Location.SourceSpan)).ToHashSet();
        return compiler.Where(d => !suppressible.Contains(d.Id) || kept.Contains((d.Id, d.Location.SourceSpan)));
    }

    static ImmutableArray<DiagnosticAnalyzer>? hostAnalyzers;

    /// The SDK's code-style analyzers: the SDK the checkout's global.json names, under the dotnet
    /// installation this process runs from. They are the analyzers the language server builds in.
    static ImmutableArray<DiagnosticAnalyzer> HostAnalyzers(string root)
    {
        if (hostAnalyzers is { } cached)
            return cached;
        var version = (string)JsonNode.Parse(File.ReadAllText(Path.Combine(root, "global.json")))!["sdk"]!["version"]!;
        var dotnet = Path.GetFullPath(Path.Combine(Path.GetDirectoryName(typeof(object).Assembly.Location)!, "..", "..", ".."));
        var folder = Path.Combine(dotnet, "sdk", version, "Sdks", "Microsoft.NET.Sdk", "codestyle", "cs");
        var loader = new AnalyzerAssemblyLoader();
        hostAnalyzers = new[] { "Microsoft.CodeAnalysis.CodeStyle.dll", "Microsoft.CodeAnalysis.CSharp.CodeStyle.dll" }
            .Select(name => Path.Combine(folder, name))
            .SelectMany(path => new AnalyzerFileReference(path, loader).GetAnalyzers(LanguageNames.CSharp))
            .ToImmutableArray();
        Console.Error.WriteLine($"{hostAnalyzers.Value.Length} host analyzers from {folder}");
        return hostAnalyzers.Value;
    }

    sealed class AnalyzerAssemblyLoader : IAnalyzerAssemblyLoader
    {
        public void AddDependencyLocation(string fullPath) { }
        public System.Reflection.Assembly LoadFromPath(string fullPath) =>
            System.Reflection.Assembly.LoadFrom(fullPath);
    }

    static void Add(SortedSet<string> found, string root, Diagnostic d)
    {
        // Hidden diagnostics are code-fix hints no client shows.
        if (d.Severity == DiagnosticSeverity.Hidden || !d.Location.IsInSource)
            return;
        var span = d.Location.GetLineSpan();
        found.Add($"{d.Id} {span.StartLinePosition.Line}:{span.StartLinePosition.Character}");
    }

    static string Place(string root, Location location)
    {
        var span = location.GetLineSpan();
        return $"{Relative(root, span.Path)}:{span.StartLinePosition.Line}:{span.StartLinePosition.Character}";
    }

    static string Relative(string root, string path) =>
        Path.GetRelativePath(root, path).Replace('\\', '/');

    static JsonObject Memory()
    {
        GC.Collect(2, GCCollectionMode.Forced, blocking: true, compacting: true);
        GC.WaitForPendingFinalizers();
        GC.Collect(2, GCCollectionMode.Forced, blocking: true, compacting: true);
        using var process = Process.GetCurrentProcess();
        return new JsonObject
        {
            ["private_mib"] = Math.Round(process.PrivateMemorySize64 / 1048576.0, 1),
            ["working_set_mib"] = Math.Round(process.WorkingSet64 / 1048576.0, 1),
            ["managed_mib"] = Math.Round(GC.GetTotalMemory(false) / 1048576.0, 1),
        };
    }

    static double Seconds(Stopwatch clock) => Math.Round(clock.Elapsed.TotalSeconds, 3);

    static void Write(string outDir, JsonObject result) =>
        File.WriteAllText(Path.Combine(outDir, "worker.json"),
            result.ToJsonString(new JsonSerializerOptions { WriteIndented = true }));

    sealed class ConcurrentList<T>
    {
        readonly List<T> items = new();
        public void Add(T item) { lock (items) items.Add(item); }
        public IReadOnlyList<T> Items { get { lock (items) return items.ToList(); } }
    }
}
