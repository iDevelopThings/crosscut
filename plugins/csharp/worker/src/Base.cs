using System.Collections.Concurrent;
using System.Collections.Immutable;
using System.Diagnostics;
using System.Reflection;
using System.Runtime.Loader;
using System.Text.RegularExpressions;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.Diagnostics;
using Microsoft.CodeAnalysis.MSBuild;

namespace Crosscut.CSharp.Worker;

/// A coverage gap as `$/crosscut/coverage` carries it (ADR 0005 §8): the reason is a
/// `GapReason` variant name, the path a server path.
sealed record Gap(string Reason, string? Path, string Detail)
{
    public const string OutsideProject = "outside_project";
    public const string NotSearched = "not_searched";
    public const string Other = "other";
}

/// `Consumer` loads `Reference`, which is the build output of the loaded project `Generator`.
sealed record AnalyzerProvider(ProjectId Generator, ProjectId Consumer, AnalyzerFileReference Reference);

sealed class BaseLoadException(string message) : Exception(message);

/// The analyzers a project's diagnostics run, and what failed to load among them.
sealed record ProjectAnalyzers(
    ImmutableArray<DiagnosticAnalyzer> Analyzers,
    ImmutableArray<Gap> Gaps);

/// The loaded base solution, never changed; every session forks it (ADR 0005 §5–6).
sealed partial class Base
{
    // The workspace owns the solution's services and its BuildHost; it lives as long as the base.
    readonly MSBuildWorkspace workspace;
    readonly ConcurrentDictionary<(ProjectId, string), Lazy<ProjectAnalyzers>> analyzers = new();
    readonly HostAnalyzers host;

    Base(MSBuildWorkspace workspace, Solution solution, ImmutableArray<Gap> failedProjects, HostAnalyzers host)
    {
        this.workspace = workspace;
        Solution = solution;
        FailedProjects = failedProjects;
        this.host = host;
        Directories = solution.Projects
            .Where(p => p.FilePath is not null)
            .Select(p => (Path.GetDirectoryName(Uris.Normal(p.FilePath!))!, p.Id))
            .ToImmutableArray();
        var outputs = solution.Projects
            .Where(p => p.OutputFilePath is not null)
            .GroupBy(p => Uris.Normal(p.OutputFilePath!), Uris.PathComparer)
            .Where(g => g.Count() == 1)
            .ToDictionary(g => g.Key, g => g.Single().Id, Uris.PathComparer);
        Providers = solution.Projects
            .SelectMany(consumer => consumer.AnalyzerReferences.OfType<AnalyzerFileReference>()
                .Select(r => (Reference: r, Generator: outputs.TryGetValue(Uris.Normal(r.FullPath), out var id) ? id : null))
                .Where(r => r.Generator is not null && r.Generator != consumer.Id)
                .Select(r => new AnalyzerProvider(r.Generator!, consumer.Id, r.Reference)))
            .ToImmutableArray();
        // Metadata references never change in a fork: projects never change.
        BuiltFiles = solution.Projects
            .Where(p => p.FilePath is not null)
            .SelectMany(p => p.MetadataReferences.OfType<PortableExecutableReference>()
                .Where(r => r.FilePath is not null)
                .Select(r => (File: Path.GetFileName(r.FilePath!), p.Id, Path: r.FilePath!)))
            .ToLookup(r => r.File, r => (r.Id, r.Path), StringComparer.OrdinalIgnoreCase);
    }

    public Solution Solution { get; }

    /// Each analyzer or generator file a project loads that is another loaded project's
    /// build output (a generator project referenced with `OutputItemType="Analyzer"`).
    public ImmutableArray<AnalyzerProvider> Providers { get; }

    /// Loads the analyzer image a session compiled from a generator project's source, in
    /// place of the one built into the base from the base's source.
    public static AnalyzerFileReference EmittedReference(AnalyzerFileReference original, byte[] image) =>
        new(ShadowCopies.Emitted(original.FullPath, image), ShadowCopies);

    /// Ends a session's use of an image <see cref="EmittedReference" /> loaded: the analyzers
    /// cached for references to it go, and its load context unloads with its last use.
    public void ReleaseEmitted(AnalyzerFileReference reference)
    {
        foreach (var key in analyzers.Keys.Where(k => k.Item2.Contains(reference.FullPath, StringComparison.OrdinalIgnoreCase)))
            analyzers.TryRemove(key, out _);
        ShadowCopies.Release(reference.FullPath);
    }

    /// The projects referencing each assembly file name as a built file, with its path.
    public ILookup<string, (ProjectId Project, string Path)> BuiltFiles { get; }

    /// Projects the solution names that did not load: a gap in every answer, since any of
    /// them could have held or changed its results.
    public ImmutableArray<Gap> FailedProjects { get; }

    /// Each loaded project's directory.
    public ImmutableArray<(string Directory, ProjectId Project)> Directories { get; }

    public static async Task<Base> LoadAsync(string path)
    {
        var clock = Stopwatch.StartNew();
        if (!File.Exists(path))
            throw new BaseLoadException($"the solution {path} does not exist");
        var workspace = MSBuildWorkspace.Create();
        var problems = new ConcurrentQueue<WorkspaceDiagnostic>();
        workspace.RegisterWorkspaceFailedHandler(e => problems.Enqueue(e.Diagnostic));
        var attempted = new ConcurrentDictionary<string, byte>(Uris.PathComparer);
        var progress = new Progress(p => attempted.TryAdd(Uris.Normal(p.FilePath), 0));
        Solution solution;
        try
        {
            var extension = Path.GetExtension(path);
            solution = extension.Equals(".sln", StringComparison.OrdinalIgnoreCase)
                || extension.Equals(".slnx", StringComparison.OrdinalIgnoreCase)
                || extension.Equals(".slnf", StringComparison.OrdinalIgnoreCase)
                ? await workspace.OpenSolutionAsync(path, progress: progress)
                : (await workspace.OpenProjectAsync(path, progress: progress)).Solution;
        }
        catch (Exception error)
        {
            workspace.Dispose();
            throw new BaseLoadException($"loading {path} failed: {error.Message}");
        }
        foreach (var problem in problems)
            Log.Write($"load {problem.Kind}: {problem.Message}");
        if (solution.ProjectIds.Count == 0)
        {
            workspace.Dispose();
            var messages = problems.Where(p => p.Kind == WorkspaceDiagnosticKind.Failure).Select(p => p.Message).ToList();
            throw new BaseLoadException(
                $"no project of {path} loaded" + (messages.Count > 0 ? ": " + string.Join("; ", messages) : ""));
        }
        // A project failed when the solution named it and it is absent, or when a load failure
        // names it: MSBuildWorkspace keeps an empty project for one it could not evaluate.
        var loaded = solution.Projects.Where(p => p.FilePath is not null)
            .Select(p => Uris.Normal(p.FilePath!)).ToHashSet(Uris.PathComparer);
        var failing = new HashSet<string>(attempted.Keys.Where(p => !loaded.Contains(p)), Uris.PathComparer);
        foreach (var problem in problems.Where(p => p.Kind == WorkspaceDiagnosticKind.Failure))
        {
            foreach (Match match in ProjectPath().Matches(problem.Message))
            {
                try
                {
                    failing.Add(Uris.Normal(match.Groups[1].Value));
                }
                catch (Exception)
                {
                    // Not a path after all.
                }
            }
        }
        var failed = failing.Order(Uris.PathComparer)
            .Select(p =>
            {
                var name = Path.GetFileName(p);
                var why = problems.Where(d => d.Message.Contains(name, Uris.PathComparison)).Select(d => d.Message).ToList();
                return new Gap(Gap.OutsideProject, p,
                    "the project did not load" + (why.Count > 0 ? ": " + string.Join("; ", why) : ""));
            })
            .Concat(Unreferenced(solution, failing, problems))
            .ToImmutableArray();
        solution = Unlocked(solution);
        var host = HostAnalyzers.Load(Path.GetDirectoryName(path)!);
        var linked = 0;
        try
        {
            (solution, linked) = LinkBuiltSiblings(solution, path);
        }
        catch (Exception error)
        {
            // Linking only widens what answers reach; a solution it cannot link loads as built.
            Log.Write($"linking built-file references failed, so none are linked: {error.Message}");
        }
        Log.Write($"loaded {solution.ProjectIds.Count} projects in {clock.Elapsed.TotalSeconds:F1} s; {failed.Length} failed; {linked} built-file references linked to their projects");
        var loadedBase = new Base(workspace, solution, failed, host);
        foreach (var link in loadedBase.Providers)
            Log.Write($"{solution.GetProject(link.Consumer)!.Name} loads {link.Reference.FullPath}, the build output of {solution.GetProject(link.Generator)!.Name}");
        return loadedBase;
    }

    /// Loads project analyzers and generators from shadow copies, so the files stay free for
    /// a build to overwrite while the worker runs: a game project's generator in the engine's
    /// build output, for one. Loaded from its path, an assembly stays locked until the process
    /// exits.
    static readonly ShadowCopyLoader ShadowCopies = new();

    /// The solution with each project's analyzer files loaded through <see cref="ShadowCopies" />.
    static Solution Unlocked(Solution solution)
    {
        foreach (var project in solution.Projects)
        {
            if (!project.AnalyzerReferences.Any(r => r is AnalyzerFileReference))
                continue;
            // An analyzer may depend on an assembly that another of its references holds.
            foreach (var file in project.AnalyzerReferences.OfType<AnalyzerFileReference>())
                ShadowCopies.AddDependencyLocation(file.FullPath);
            var references = project.AnalyzerReferences
                .Select(r => r is AnalyzerFileReference file ? new AnalyzerFileReference(file.FullPath, ShadowCopies) : r)
                .ToList();
            solution = solution.WithProjectAnalyzerReferences(project.Id, references);
        }
        return solution;
    }

    /// Replaces each reference to a sibling project's built file with a reference to that
    /// project (ADR 0005 §8): a project that compiles against another's output in the same
    /// checkout, as a GameEngine sample does against the editor's, then binds to its source,
    /// so references, definitions and renames reach it. A file counts as a sibling's when it
    /// lies beneath the directory holding the solution and every project (the checkout, for a
    /// solution at its root or in a folder of it) and is
    /// named for exactly one loaded project's assembly; a link that would close a cycle is not
    /// made. A package's file, outside the checkout, stays a built file.
    static (Solution Solution, int Linked) LinkBuiltSiblings(Solution solution, string solutionPath)
    {
        var directories = solution.Projects.Where(p => p.FilePath is not null)
            .Select(p => Path.GetDirectoryName(Uris.Normal(p.FilePath!))!)
            .Append(Path.GetDirectoryName(Uris.Normal(solutionPath))!)
            .ToList();
        var root = directories.Skip(1).Aggregate((string?)directories[0], CommonAncestor);
        if (root is null)
            return (solution, 0);
        var byAssembly = solution.Projects
            .GroupBy(p => p.AssemblyName, StringComparer.OrdinalIgnoreCase)
            .Where(g => g.Count() == 1)
            .ToDictionary(g => g.Key, g => g.Single().Id, StringComparer.OrdinalIgnoreCase);
        var linked = 0;
        foreach (var id in solution.ProjectIds.ToList())
        {
            var project = solution.GetProject(id)!;
            foreach (var reference in project.MetadataReferences.OfType<PortableExecutableReference>().ToList())
            {
                if (reference.FilePath is not { } file || !IsBeneath(Uris.Normal(file), root))
                    continue;
                if (!byAssembly.TryGetValue(Path.GetFileNameWithoutExtension(file), out var target) || target == id)
                    continue;
                // Linking id to target closes a cycle when target already depends on id.
                if (solution.GetProjectDependencyGraph().GetProjectsThatTransitivelyDependOnThisProject(id).Contains(target))
                    continue;
                solution = solution.RemoveMetadataReference(id, reference);
                // A project that also references the target as a project, or names two copies
                // of its file, is linked once.
                if (!solution.GetProject(id)!.ProjectReferences.Any(r => r.ProjectId == target))
                    solution = solution.AddProjectReference(id, new ProjectReference(target, reference.Properties.Aliases));
                Log.Write($"linked {project.Name}'s built file {file} to {solution.GetProject(target)!.Name}");
                linked++;
            }
        }
        return (solution, linked);
    }

    static string? CommonAncestor(string? a, string b)
    {
        if (a is null)
            return null;
        while (!IsBeneath(b, a))
        {
            a = Path.GetDirectoryName(a);
            if (a is null)
                return null;
        }
        return a;
    }

    static bool IsBeneath(string path, string directory) =>
        path.Equals(directory, Uris.PathComparison)
        || path.StartsWith(directory.TrimEnd(Path.DirectorySeparatorChar) + Path.DirectorySeparatorChar, Uris.PathComparison);

    /// The core library's file names: a project referencing none of them has no framework.
    static readonly string[] CoreLibraries = ["mscorlib.dll", "netstandard.dll", "System.Runtime.dll", "System.Private.CoreLib.dll"];

    /// A gap for each loaded project that references no core library: its design-time build
    /// failed before resolving references (a target ahead of `ResolveAssemblyReferences` that
    /// fails, say), so MSBuildWorkspace keeps its sources with no framework, and every
    /// answer about it would be built on errors such as CS0518. The load failures no project
    /// path names are the likely cause, so the gap carries them.
    static IEnumerable<Gap> Unreferenced(Solution solution, HashSet<string> failing, IEnumerable<WorkspaceDiagnostic> problems)
    {
        var unattributed = problems
            .Where(p => p.Kind == WorkspaceDiagnosticKind.Failure && !ProjectPath().IsMatch(p.Message))
            .Select(p => p.Message)
            .ToList();
        foreach (var project in solution.Projects)
        {
            if (project.FilePath is null || project.Language != LanguageNames.CSharp || failing.Contains(Uris.Normal(project.FilePath)))
                continue;
            var core = project.MetadataReferences.OfType<PortableExecutableReference>()
                .Any(r => r.FilePath is not null && CoreLibraries.Contains(Path.GetFileName(r.FilePath), StringComparer.OrdinalIgnoreCase));
            if (core)
                continue;
            Log.Write($"{project.Name} loaded without a framework reference");
            yield return new Gap(Gap.OutsideProject, Uris.Normal(project.FilePath),
                $"{project.Name} loaded without its framework references, so its design-time build failed and its types do not resolve"
                + (unattributed.Count > 0 ? ": " + string.Join("; ", unattributed) : ""));
        }
    }

    [GeneratedRegex(@"'([^']+\.[a-z]{1,3}proj)'", RegexOptions.IgnoreCase)]
    private static partial Regex ProjectPath();

    /// Realises every project's compilation and declaration diagnostics, four at a time,
    /// starting none while a request is in flight (ADR 0005 §5).
    public async Task WarmAsync(Worker worker)
    {
        var clock = Stopwatch.StartNew();
        using var warming = worker.Warming();
        using var slots = new SemaphoreSlim(4);
        var running = new List<Task>();
        foreach (var project in Solution.Projects)
        {
            await slots.WaitAsync();
            await worker.WhenIdle();
            running.Add(Task.Run(async () =>
            {
                Log.Write($"warming {project.Name}");
                try
                {
                    // Analyzers first: their load failures are reported once, to whoever
                    // listens when they load, and the compilation would load the generators.
                    var found = Analyzers(project);
                    var compilation = await project.GetCompilationAsync();
                    // Raw compiler diagnostics come before the project's suppressors, which the
                    // build and answers apply; running them here would analyze every project, so
                    // errors a loaded suppressor claims are counted apart instead.
                    var suppressible = found.Analyzers.OfType<DiagnosticSuppressor>()
                        .SelectMany(s => s.SupportedSuppressions)
                        .Select(s => s.SuppressedDiagnosticId)
                        .ToHashSet();
                    var raw = compilation?.GetDeclarationDiagnostics()
                        .Where(d => d.Severity == DiagnosticSeverity.Error).ToList() ?? [];
                    var errors = raw.Where(d => !suppressible.Contains(d.Id)).ToList();
                    var first = errors.Count > 0 ? $" (first: {errors[0]})" : "";
                    Log.Write($"warmed {project.Name}: {found.Analyzers.Length} analyzers, {found.Gaps.Length} load gaps, {errors.Count} declaration errors{first}, {raw.Count - errors.Count} a suppressor claims");
                }
                catch (Exception error)
                {
                    Log.Write($"warming {project.Name} failed: {error.Message}");
                }
                finally
                {
                    slots.Release();
                }
            }));
        }
        await Task.WhenAll(running);
        Log.Write($"warmed {running.Count} projects in {clock.Elapsed.TotalSeconds:F1} s");
    }

    /// The analyzers a project's diagnostics run: the compiler's own (so the project's
    /// suppressors reach compiler diagnostics, as in the build), the project's analyzers, and
    /// the SDK's code-style analyzers the project does not reference itself. Kept per project
    /// and set of analyzer references: a fork changes them only for a rebuilt generator
    /// project (<see cref="Providers" />).
    public ProjectAnalyzers Analyzers(Project project) =>
        analyzers.GetOrAdd((project.Id, string.Join('|', project.AnalyzerReferences.Select(r => r.FullPath ?? r.Display))),
            _ => new Lazy<ProjectAnalyzers>(() => Compute(project))).Value;

    ProjectAnalyzers Compute(Project project)
    {
        var own = ImmutableArray.CreateBuilder<DiagnosticAnalyzer>();
        var gaps = ImmutableArray.CreateBuilder<Gap>();
        var projectPath = project.FilePath is null ? null : Uris.Normal(project.FilePath);
        foreach (var reference in project.AnalyzerReferences)
        {
            if (reference is UnresolvedAnalyzerReference)
            {
                gaps.Add(new Gap(Gap.OutsideProject, projectPath,
                    $"{project.Name}: the analyzer {reference.FullPath ?? reference.Display} was not found"));
                continue;
            }
            var failures = new List<string>();
            void Failed(object? sender, AnalyzerLoadFailureEventArgs e) =>
                failures.Add(e.TypeName is null ? e.Message : $"{e.TypeName}: {e.Message}");
            var file = reference as AnalyzerFileReference;
            if (file is not null)
                file.AnalyzerLoadFailed += Failed;
            try
            {
                own.AddRange(reference.GetAnalyzers(LanguageNames.CSharp));
                _ = reference.GetGenerators(LanguageNames.CSharp);
            }
            catch (Exception error)
            {
                failures.Add(error.Message);
            }
            finally
            {
                if (file is not null)
                    file.AnalyzerLoadFailed -= Failed;
            }
            foreach (var failure in failures)
                gaps.Add(new Gap(Gap.OutsideProject, projectPath,
                    $"{project.Name}: an analyzer or generator in {reference.FullPath ?? reference.Display} did not load: {failure}"));
        }
        var names = own.Select(a => a.GetType().FullName).ToHashSet();
        var all = ImmutableArray.CreateBuilder<DiagnosticAnalyzer>();
        all.Add(host.Compiler);
        all.AddRange(own);
        all.AddRange(host.CodeStyle.Where(a => !names.Contains(a.GetType().FullName)));
        if (host.Gap is { } hostGap)
            gaps.Add(hostGap);
        return new ProjectAnalyzers(all.ToImmutable(), gaps.ToImmutable());
    }

    sealed class Progress(Action<ProjectLoadProgress> report) : IProgress<ProjectLoadProgress>
    {
        public void Report(ProjectLoadProgress value) => report(value);
    }
}

/// The analyzers the language server runs on every project besides the project's own: the
/// compiler's diagnostic analyzer and the code-style analyzers of the SDK the base's
/// `global.json` selects (gate A, "What the comparison found").
sealed class HostAnalyzers
{
    HostAnalyzers(DiagnosticAnalyzer compiler, ImmutableArray<DiagnosticAnalyzer> codeStyle, Gap? gap)
    {
        Compiler = compiler;
        CodeStyle = codeStyle;
        Gap = gap;
    }

    public DiagnosticAnalyzer Compiler { get; }

    public ImmutableArray<DiagnosticAnalyzer> CodeStyle { get; }

    /// Set when the code-style analyzers could not be loaded.
    public Gap? Gap { get; }

    public static HostAnalyzers Load(string directory)
    {
        var compiler = CompilerAnalyzer();
        try
        {
            var folder = Path.Combine(SdkDirectory(directory), "Sdks", "Microsoft.NET.Sdk", "codestyle", "cs");
            var loader = new Loader(folder);
            var failures = new List<string>();
            var found = ImmutableArray.CreateBuilder<DiagnosticAnalyzer>();
            foreach (var name in new[] { "Microsoft.CodeAnalysis.CodeStyle.dll", "Microsoft.CodeAnalysis.CSharp.CodeStyle.dll" })
            {
                var path = Path.Combine(folder, name);
                if (!File.Exists(path))
                {
                    failures.Add($"{path} does not exist");
                    continue;
                }
                var reference = new AnalyzerFileReference(path, loader);
                reference.AnalyzerLoadFailed += (_, e) => failures.Add($"{path}: {e.Message}");
                found.AddRange(reference.GetAnalyzers(LanguageNames.CSharp));
            }
            Log.Write($"{found.Count} code-style analyzers from {folder}");
            return new HostAnalyzers(compiler, found.ToImmutable(), failures.Count == 0 ? null
                : new Gap(Gap.Other, null, "the SDK's code-style analyzers did not load: " + string.Join("; ", failures)));
        }
        catch (Exception error)
        {
            return new HostAnalyzers(compiler, [], new Gap(Gap.Other, null,
                $"the SDK's code-style analyzers did not load: {error.Message}"));
        }
    }

    /// The compiler's diagnostic analyzer, which the language server runs so that a
    /// project's suppressors apply to compiler diagnostics document by document. Roslyn does
    /// not make it public; a Roslyn without it fails the load rather than answer otherwise.
    static DiagnosticAnalyzer CompilerAnalyzer()
    {
        var type = typeof(CSharpCompilation).Assembly.GetTypes()
            .SingleOrDefault(t => t.Name == "CSharpCompilerDiagnosticAnalyzer" && typeof(DiagnosticAnalyzer).IsAssignableFrom(t))
            ?? throw new BaseLoadException("this Roslyn has no CSharpCompilerDiagnosticAnalyzer");
        return (DiagnosticAnalyzer)Activator.CreateInstance(type, nonPublic: true)!;
    }

    /// The SDK `dotnet` selects in `directory`, which is the one MSBuildWorkspace's BuildHost
    /// loads the base with: the installation this process runs from, under `global.json`.
    static string SdkDirectory(string directory)
    {
        var root = Path.GetFullPath(Path.Combine(Path.GetDirectoryName(typeof(object).Assembly.Location)!, "..", "..", ".."));
        var dotnet = Path.Combine(root, OperatingSystem.IsWindows() ? "dotnet.exe" : "dotnet");
        var version = Run(dotnet, "--version", directory).Trim();
        var sdk = Path.Combine(root, "sdk", version);
        if (!Directory.Exists(sdk))
            throw new DirectoryNotFoundException($"the SDK {version} is not under {root}");
        return sdk;
    }

    static string Run(string program, string arguments, string directory)
    {
        var start = new ProcessStartInfo(program, arguments)
        {
            WorkingDirectory = directory,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            UseShellExecute = false,
        };
        using var process = Process.Start(start)!;
        var error = process.StandardError.ReadToEndAsync();
        var output = process.StandardOutput.ReadToEndAsync();
        if (!process.WaitForExit(TimeSpan.FromSeconds(30)))
        {
            process.Kill(entireProcessTree: true);
            throw new TimeoutException($"{program} {arguments} did not finish within 30 s");
        }
        if (process.ExitCode != 0)
            throw new InvalidOperationException($"{program} {arguments} exited with {process.ExitCode}: {error.Result.Trim()}");
        return output.Result;
    }

    /// Loads the code-style assemblies into their own context, resolving their dependencies
    /// from their folder and Roslyn from this process.
    sealed class Loader : IAnalyzerAssemblyLoader
    {
        readonly AssemblyLoadContext context;

        public Loader(string folder)
        {
            context = new AssemblyLoadContext("code-style analyzers");
            context.Resolving += (ctx, name) =>
            {
                var candidate = Path.Combine(folder, name.Name + ".dll");
                return File.Exists(candidate) ? ctx.LoadFromAssemblyPath(candidate) : null;
            };
        }

        public void AddDependencyLocation(string fullPath) { }

        public Assembly LoadFromPath(string fullPath) => context.LoadFromAssemblyPath(fullPath);
    }
}
