using System.Diagnostics;
using System.Net;
using System.Net.Sockets;
using System.Text;
using System.Text.Json.Nodes;
using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.CSharp;
using Xunit;

namespace Crosscut.CSharp.Worker.Tests;

/// The overload fixture (tests/fixtures/overload/baseline) copied to a scratch base, with what
/// the tests need around it: a root `.editorconfig` raising CS0219 to an error, and an
/// analyzer assembly every project of the base references through `Directory.Build.props`,
/// holding a suppressor of CS0168 for variables named `suppressed*` and a generator adding
/// `GeneratedHelper`. The base is restored, as a prepared base is (ADR 0005 §4).
sealed class Base
{
    public const string EditorConfig = "root = true\n\n[*.cs]\ndotnet_diagnostic.CS0219.severity = error\n";

    Base(string root) => Root = root;

    public string Root { get; }

    public string Project => Path.Combine(Root, "Probe.csproj");

    public string File(string relative) => Path.Combine(Root, relative.Replace('/', Path.DirectorySeparatorChar));

    public string Uri(string relative) => Wire.FileUri(File(relative));

    public static Base Prepare()
    {
        var root = Path.Combine(Scratch.Directory, "base");
        Directory.CreateDirectory(root);
        var fixture = Path.Combine(Repository.Root, "tests", "fixtures", "overload", "baseline");
        foreach (var file in Directory.GetFiles(fixture))
            System.IO.File.Copy(file, Path.Combine(root, Path.GetFileName(file)));
        System.IO.File.WriteAllText(Path.Combine(root, ".editorconfig"), EditorConfig);
        var analyzers = Path.Combine(root, "analyzers");
        Directory.CreateDirectory(analyzers);
        EmitAnalyzers(Path.Combine(analyzers, "Crosscut.Fixture.Analyzers.dll"));
        System.IO.File.WriteAllText(Path.Combine(root, "Directory.Build.props"), """
            <Project>
              <ItemGroup>
                <Analyzer Include="$(MSBuildThisFileDirectory)analyzers/Crosscut.Fixture.Analyzers.dll" />
              </ItemGroup>
            </Project>
            """);
        Processes.Run("dotnet", ["restore", Path.Combine(root, "Probe.csproj")], root);
        return new Base(root);
    }

    const string AnalyzerSource = """
        using System.Collections.Immutable;
        using Microsoft.CodeAnalysis;
        using Microsoft.CodeAnalysis.Diagnostics;

        namespace Crosscut.Fixture;

        [DiagnosticAnalyzer(LanguageNames.CSharp)]
        public sealed class UnusedSuppressor : DiagnosticSuppressor
        {
            static readonly SuppressionDescriptor Rule =
                new("XFX0001", "CS0168", "Variables named suppressed* are meant to be unused.");

            public override ImmutableArray<SuppressionDescriptor> SupportedSuppressions => ImmutableArray.Create(Rule);

            public override void ReportSuppressions(SuppressionAnalysisContext context)
            {
                foreach (var diagnostic in context.ReportedDiagnostics)
                {
                    var tree = diagnostic.Location.SourceTree;
                    if (tree is null)
                        continue;
                    var token = tree.GetRoot(context.CancellationToken).FindToken(diagnostic.Location.SourceSpan.Start);
                    if (token.ValueText.StartsWith("suppressed"))
                        context.ReportSuppression(Suppression.Create(Rule, diagnostic));
                }
            }
        }

        [Generator(LanguageNames.CSharp)]
        public sealed class HelperGenerator : IIncrementalGenerator
        {
            public void Initialize(IncrementalGeneratorInitializationContext context) =>
                context.RegisterPostInitializationOutput(output => output.AddSource("GeneratedHelper.g.cs",
                    "internal static class GeneratedHelper\n{\n    public static int Answer => 42;\n}\n"));
        }
        """;

    /// Compiles the fixture's analyzers against this process's Roslyn and runtime, which are
    /// the worker's.
    internal static void EmitAnalyzers(string path, string source = AnalyzerSource)
    {
        var references = ((string)AppContext.GetData("TRUSTED_PLATFORM_ASSEMBLIES")!)
            .Split(Path.PathSeparator)
            .Where(p => p.EndsWith(".dll", StringComparison.OrdinalIgnoreCase))
            .Select(p => MetadataReference.CreateFromFile(p));
        var compilation = CSharpCompilation.Create("Crosscut.Fixture.Analyzers",
            [CSharpSyntaxTree.ParseText(source)], references,
            new CSharpCompilationOptions(OutputKind.DynamicallyLinkedLibrary));
        var result = compilation.Emit(path);
        if (!result.Success)
            throw new InvalidOperationException("the fixture's analyzers do not compile: "
                + string.Join("\n", result.Diagnostics.Where(d => d.Severity == DiagnosticSeverity.Error)));
    }
}

/// The worker running as its own process on a loopback port.
sealed class WorkerProcess : IAsyncDisposable
{
    readonly Process process;
    readonly StringBuilder log = new();

    WorkerProcess(Process process, int port)
    {
        this.process = process;
        Port = port;
    }

    public int Port { get; }

    public int Id => process.Id;

    public string Log
    {
        get
        {
            lock (log)
                return log.ToString();
        }
    }

    public static async Task<WorkerProcess> StartAsync()
    {
        var port = FreePort();
        var start = new ProcessStartInfo("dotnet")
        {
            RedirectStandardError = true,
            RedirectStandardOutput = true,
            UseShellExecute = false,
        };
        start.ArgumentList.Add("exec");
        start.ArgumentList.Add(Repository.WorkerAssembly);
        start.ArgumentList.Add("--port");
        start.ArgumentList.Add(port.ToString());
        var process = Process.Start(start)!;
        var worker = new WorkerProcess(process, port);
        process.ErrorDataReceived += (_, e) =>
        {
            if (e.Data is not null)
                lock (worker.log)
                    worker.log.AppendLine(e.Data);
        };
        process.OutputDataReceived += (_, e) => { };
        process.BeginErrorReadLine();
        process.BeginOutputReadLine();
        // Ready to accept once it logs that it listens.
        var deadline = DateTime.UtcNow + TimeSpan.FromSeconds(30);
        while (!worker.Log.Contains("listening on"))
        {
            if (process.HasExited)
                throw new InvalidOperationException($"the worker exited with {process.ExitCode}: {worker.Log}");
            if (DateTime.UtcNow > deadline)
                throw new TimeoutException($"the worker did not listen: {worker.Log}");
            await Task.Delay(50);
        }
        return worker;
    }

    public Task<LspClient> ConnectAsync() => LspClient.ConnectAsync(Port);

    /// The exit code, once the process exits by itself.
    public async Task<int> ExitedAsync(TimeSpan patience)
    {
        await process.WaitForExitAsync().WaitAsync(patience);
        return process.ExitCode;
    }

    static int FreePort()
    {
        var listener = new TcpListener(IPAddress.Loopback, 0);
        listener.Start();
        var port = ((IPEndPoint)listener.LocalEndpoint).Port;
        listener.Stop();
        return port;
    }

    public async ValueTask DisposeAsync()
    {
        // For a failing run: CROSSCUT_WORKER_LOG names a file to append the worker's log to.
        if (Environment.GetEnvironmentVariable("CROSSCUT_WORKER_LOG") is { Length: > 0 } file)
            System.IO.File.AppendAllText(file, $"--- worker {Id}{Environment.NewLine}{Log}");
        if (!process.HasExited)
        {
            process.Kill(entireProcessTree: true);
            await process.WaitForExitAsync();
        }
        process.Dispose();
    }
}

/// One worker process over one prepared base, shared by the tests of a collection: each test
/// opens its own sessions, so they are forks of one base in one process, as the views of
/// worktrees on one tree are.
public sealed class SharedWorker : IAsyncLifetime
{
    internal Base Base { get; private set; } = null!;

    internal WorkerProcess Worker { get; private set; } = null!;

    public async ValueTask InitializeAsync()
    {
        Base = await Task.Run(Base.Prepare);
        Worker = await WorkerProcess.StartAsync();
    }

    public async ValueTask DisposeAsync() => await Worker.DisposeAsync();

    /// A new session, initialized and ready.
    internal async Task<LspClient> SessionAsync()
    {
        var client = await Worker.ConnectAsync();
        await client.InitializeAsync(Base.Root, Base.Project);
        return client;
    }
}

static class Repository
{
    /// The checkout this test assembly was built from.
    public static readonly string Root = Find();

    static string Find()
    {
        for (var directory = new DirectoryInfo(AppContext.BaseDirectory); directory is not null; directory = directory.Parent)
        {
            if (System.IO.File.Exists(Path.Combine(directory.FullName, "plan.md"))
                && Directory.Exists(Path.Combine(directory.FullName, "tests", "fixtures", "overload")))
                return directory.FullName;
        }
        throw new DirectoryNotFoundException("the test assembly is not inside a Crosscut checkout");
    }

#if DEBUG
    const string Configuration = "Debug";
#else
    const string Configuration = "Release";
#endif

    public static string WorkerAssembly => Path.Combine(Root, "plugins", "csharp", "worker", "src", "bin",
        Configuration, "net10.0", "crosscut-csharp-worker.dll");
}

/// Scratch directories for the tests: beneath the first of `CROSSCUT_TEST_ROOTS`, as the Rust
/// tests use them, or the temporary directory.
static class Scratch
{
    static readonly string parent = Init();

    static string Init()
    {
        var roots = Environment.GetEnvironmentVariable("CROSSCUT_TEST_ROOTS");
        var root = string.IsNullOrWhiteSpace(roots)
            ? Path.GetTempPath()
            : roots.Split(';', StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries)[0];
        var parent = Path.Combine(root, "crosscut-csharp-worker-" + Guid.NewGuid().ToString("N"));
        System.IO.Directory.CreateDirectory(parent);
        AppDomain.CurrentDomain.ProcessExit += (_, _) =>
        {
            try
            {
                System.IO.Directory.Delete(parent, recursive: true);
            }
            catch (Exception)
            {
                // A worker's BuildHost may still hold a file; the directory is scratch.
            }
        };
        return parent;
    }

    public static string Directory => System.IO.Directory.CreateDirectory(Path.Combine(parent, Guid.NewGuid().ToString("N")[..8])).FullName;
}

/// Sources the tests generate.
static class Sources
{
    /// A class calling `Overloads.Pick(1L)` 40,000 times, so that finding the references to
    /// `Pick(long)` takes seconds.
    public static string ManyCalls()
    {
        var many = new StringBuilder("internal static class Many\n{\n");
        for (var method = 0; method < 2000; method++)
        {
            many.Append($"    static void M{method}()\n    {{\n");
            for (var call = 0; call < 20; call++)
                many.Append("        Overloads.Pick(1L);\n");
            many.Append("    }\n");
        }
        return many.Append("}\n").ToString();
    }

    public const int ManyCallCount = 40_000;
}

/// A solution written to a fresh scratch directory: the files given, a solution `All.slnx`
/// listing the projects in the order given, restored.
static class Solutions
{
    public static string Prepare(IReadOnlyDictionary<string, string> files, IEnumerable<string> projects)
    {
        var root = Scratch.Directory;
        foreach (var (relative, text) in files)
        {
            var path = Path.Combine(root, relative.Replace('/', Path.DirectorySeparatorChar));
            System.IO.Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            System.IO.File.WriteAllText(path, text);
        }
        var solution = Path.Combine(root, "All.slnx");
        System.IO.File.WriteAllText(solution,
            "<Solution>\n" + string.Concat(projects.Select(p => $"  <Project Path=\"{p}\" />\n")) + "</Solution>\n");
        Processes.Run("dotnet", ["restore", solution], root);
        return solution;
    }

    public const string Library = """
        <Project Sdk="Microsoft.NET.Sdk">
          <PropertyGroup>
            <TargetFramework>net8.0</TargetFramework>
          </PropertyGroup>
        </Project>
        """;
}

static class Processes
{
    public static void Run(string program, string[] arguments, string directory)
    {
        var start = new ProcessStartInfo(program)
        {
            WorkingDirectory = directory,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            UseShellExecute = false,
        };
        foreach (var argument in arguments)
            start.ArgumentList.Add(argument);
        using var process = Process.Start(start)!;
        var error = process.StandardError.ReadToEndAsync();
        var output = process.StandardOutput.ReadToEnd();
        process.WaitForExit();
        if (process.ExitCode != 0)
            throw new InvalidOperationException($"{program} {string.Join(' ', arguments)} exited with {process.ExitCode}: {output}{error.Result}");
    }
}

/// Wire values as the Crosscut client sends them.
static class Wire
{
    /// The locations of a definition or references result, in any form LSP allows: null, one
    /// location, or an array of them, as `crosscut_lsp` reads them.
    public static List<JsonNode> Locations(JsonNode? result) => result switch
    {
        null => [],
        JsonArray items => [.. items.Select(item => item!)],
        _ => [result],
    };

    /// `crosscut_lsp::file_uri`.
    public static string FileUri(string path)
    {
        var text = path.Replace('\\', '/');
        var builder = new StringBuilder("file://");
        if (!text.StartsWith('/'))
            builder.Append('/');
        foreach (var b in Encoding.UTF8.GetBytes(text))
        {
            var c = (char)b;
            if (b < 0x80 && (char.IsAsciiLetterOrDigit(c) || c is '/' or '-' or '.' or '_' or '~' or ':'))
                builder.Append(c);
            else
                builder.Append('%').Append(b.ToString("X2"));
        }
        return builder.ToString();
    }

    public static JsonObject Position(int line, int character) =>
        new() { ["line"] = line, ["character"] = character };

    public static JsonObject Document(string uri) => new() { ["uri"] = uri };
}
