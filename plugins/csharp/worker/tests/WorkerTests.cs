using System.Text.Json.Nodes;
using Xunit;

namespace Crosscut.CSharp.Worker.Tests;

/// ADR 0005 §5–8 over the wire, on the overload fixture: `Caller.cs` calls `Overloads.Pick(42)`,
/// which binds to `Pick(long)` in the base and to `Pick(int)` where `IntegerOverload.cs` is
/// added. Every test here shares one worker process and opens its own sessions.
[Collection(nameof(SharedWorkerCollection))]
public sealed class WorkerTests(SharedWorker shared)
{
    const string Caller = "System.Console.WriteLine(Overloads.Pick(42));";
    const string IntegerOverload = "internal static partial class Overloads\n{\n    public static string Pick(int value) => \"int\";\n}\n";
    static readonly int PickAt = Caller.IndexOf("Pick", StringComparison.Ordinal);

    Base Base => shared.Base;

    [Fact]
    public async Task Two_sessions_on_one_process_answer_definition_from_their_own_forks()
    {
        await using var a = await shared.SessionAsync();
        await using var b = await shared.SessionAsync();
        await Open(b, "IntegerOverload.cs", IntegerOverload);

        // Concurrently, on one process: each answers from its own fork.
        var answers = await Task.WhenAll(Definition(a, "Caller.cs", 0, PickAt), Definition(b, "Caller.cs", 0, PickAt));
        Assert.Equal([("Overloads.cs", 2)], answers[0]);
        Assert.Equal([("IntegerOverload.cs", 2)], answers[1]);

        // Closing the added file returns B to the base; A never saw it.
        await b.NotifyAsync("textDocument/didClose", new JsonObject { ["textDocument"] = Wire.Document(Base.Uri("IntegerOverload.cs")) });
        Assert.Equal([("Overloads.cs", 2)], await Definition(b, "Caller.cs", 0, PickAt));
        Assert.Equal([("Overloads.cs", 2)], await Definition(a, "Caller.cs", 0, PickAt));
    }

    [Fact]
    public async Task An_added_file_joins_its_project_and_one_under_obj_or_outside_every_project_does_not()
    {
        await using var a = await shared.SessionAsync();
        await using var b = await shared.SessionAsync();
        const string uses = "System.Console.WriteLine(Added.Value);";
        // A file in a new directory beneath the project joins it, so Caller binds to it.
        await Open(a, "Nested/Deeper/Added.cs", "internal static class Added { public static int Value => 1; }\n");
        await Open(a, "Caller.cs", uses);
        Assert.DoesNotContain(await Diagnostics(a, "Caller.cs"), d => d.Code == "CS0103");
        // The other session has neither.
        await Open(b, "Caller.cs", uses);
        Assert.Contains(await Diagnostics(b, "Caller.cs"), d => d.Code == "CS0103");
        // Beneath the project's obj, a file joins nothing.
        await Open(b, "obj/Added.cs", "internal static class Added { public static int Value => 1; }\n");
        Assert.Contains(await Diagnostics(b, "Caller.cs"), d => d.Code == "CS0103");
    }

    [Fact]
    public async Task A_deleted_file_leaves_its_project_and_its_revert_restores_it()
    {
        await using var a = await shared.SessionAsync();
        await using var b = await shared.SessionAsync();
        await Watched(a, "Overloads.cs", 3);
        Assert.Contains(await Diagnostics(a, "Caller.cs"), d => d.Code == "CS0103");
        Assert.Empty(await Definition(a, "Caller.cs", 0, PickAt));
        Assert.DoesNotContain(await Diagnostics(b, "Caller.cs"), d => d.Code == "CS0103");
        Assert.Equal([("Overloads.cs", 2)], await Definition(b, "Caller.cs", 0, PickAt));

        // The client sends a creation when the view's file returns to its base bytes.
        await Watched(a, "Overloads.cs", 1);
        Assert.DoesNotContain(await Diagnostics(a, "Caller.cs"), d => d.Code == "CS0103");
        Assert.Equal([("Overloads.cs", 2)], await Definition(a, "Caller.cs", 0, PickAt));
    }

    [Fact]
    public async Task An_editorconfig_edit_creation_or_deletion_changes_that_sessions_diagnostics_only()
    {
        await using var a = await shared.SessionAsync();
        await using var b = await shared.SessionAsync();
        // CS0219 (assigned, never used) is an error in the base by its .editorconfig; CS0168
        // (declared, never used) keeps its default, a warning.
        const string unused = "internal static class Unused\n{\n    static void M()\n    {\n        int assigned = 1;\n        int declared;\n    }\n}\n";
        await Open(a, "Sub/Unused.cs", unused);
        await Open(b, "Sub/Unused.cs", unused);
        var expected = new[] { ("CS0168", 2), ("CS0219", 1) };
        Assert.Equal(expected, Severities(await Diagnostics(a, "Sub/Unused.cs")));
        Assert.Equal(expected, Severities(await Diagnostics(b, "Sub/Unused.cs")));

        // An edit of the base's .editorconfig.
        await Open(a, ".editorconfig", Base.EditorConfig.Replace("severity = error", "severity = none"));
        Assert.Equal([("CS0168", 2)], Severities(await Diagnostics(a, "Sub/Unused.cs")));
        Assert.Equal(expected, Severities(await Diagnostics(b, "Sub/Unused.cs")));
        await a.NotifyAsync("textDocument/didClose", new JsonObject { ["textDocument"] = Wire.Document(Base.Uri(".editorconfig")) });
        Assert.Equal(expected, Severities(await Diagnostics(a, "Sub/Unused.cs")));

        // Its deletion, then its return.
        await Watched(a, ".editorconfig", 3);
        Assert.Equal([("CS0168", 2), ("CS0219", 2)], Severities(await Diagnostics(a, "Sub/Unused.cs")));
        Assert.Equal(expected, Severities(await Diagnostics(b, "Sub/Unused.cs")));
        await Watched(a, ".editorconfig", 1);
        Assert.Equal(expected, Severities(await Diagnostics(a, "Sub/Unused.cs")));

        // A new .editorconfig in a directory inside the project, and a new .globalconfig.
        await Open(a, "Sub/.editorconfig", "[*.cs]\ndotnet_diagnostic.CS0219.severity = warning\n");
        await Open(a, "custom.globalconfig", "is_global = true\ndotnet_diagnostic.CS0168.severity = error\n");
        Assert.Equal([("CS0168", 1), ("CS0219", 2)], Severities(await Diagnostics(a, "Sub/Unused.cs")));
        Assert.Equal(expected, Severities(await Diagnostics(b, "Sub/Unused.cs")));
        // Their deletion: the client closes a file the base lacks.
        await a.NotifyAsync("textDocument/didClose", new JsonObject { ["textDocument"] = Wire.Document(Base.Uri("Sub/.editorconfig")) });
        await a.NotifyAsync("textDocument/didClose", new JsonObject { ["textDocument"] = Wire.Document(Base.Uri("custom.globalconfig")) });
        Assert.Equal(expected, Severities(await Diagnostics(a, "Sub/Unused.cs")));
    }

    [Fact]
    public async Task Diagnostics_apply_a_suppressor_and_the_host_analyzers()
    {
        await using var a = await shared.SessionAsync();
        // The fixture's suppressor removes CS0168 for `suppressed*`; the project does not
        // reference the SDK's code-style analyzers, so IDE0028 comes from the host's.
        await Open(a, "Suppressed.cs", """
            using System.Collections.Generic;

            internal static class Suppressed
            {
                static List<int> M()
                {
                    int suppressedValue;
                    int keptValue;
                    var list = new List<int>();
                    list.Add(1);
                    return list;
                }
            }
            """);
        var found = await Diagnostics(a, "Suppressed.cs");
        Assert.Equal([7], found.Where(d => d.Code == "CS0168").Select(d => d.Line));
        Assert.Contains(found, d => d.Code == "IDE0028" && d.Line == 8);
        // Hidden diagnostics are not reported: IDE0005 (an unnecessary using) would be hidden.
        Assert.DoesNotContain(found, d => d.Code == "IDE0005");
    }

    [Fact]
    public async Task Each_coverage_notification_names_its_request_and_precedes_its_response()
    {
        await using var a = await shared.SessionAsync();
        // Two files no project holds, asked about at once: each request's gap names its own
        // file, under its own id.
        string[] strays = ["obj/Stray.cs", "obj/Other.cs"];
        foreach (var stray in strays)
            await Open(a, stray, "internal static class Stray { }\n");
        var responses = await Task.WhenAll(strays.Select(stray => a.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri(stray)),
            ["position"] = Wire.Position(0, 25),
        }, TestContext.Current.CancellationToken)));
        var messages = a.Received.ToList();
        foreach (var (stray, response) in strays.Zip(responses))
        {
            var id = response["id"]!.GetValue<long>();
            var coverage = messages.FindIndex(m => (string?)m["method"] == "$/crosscut/coverage" && m["params"]!["id"]!.GetValue<long>() == id);
            var answer = messages.FindIndex(m => m["method"] is null && m["id"]?.GetValue<long>() == id);
            Assert.True(coverage >= 0, $"no coverage notification for the request about {stray}");
            Assert.True(coverage < answer, "the coverage notification followed the response");
            var gap = Assert.Single(messages[coverage]["params"]!["gaps"]!.AsArray())!;
            Assert.Equal("outside_project", (string?)gap["reason"]);
            Assert.Equal(Base.File(stray), (string?)gap["path"], ignoreCase: OperatingSystem.IsWindows());
            Assert.Empty(Wire.Locations(response["result"]));
        }

        // A request with nothing to report sends none.
        var clean = await a.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
            ["position"] = Wire.Position(0, PickAt),
        }, TestContext.Current.CancellationToken);
        var cleanId = clean["id"]!.GetValue<long>();
        Assert.DoesNotContain(a.Received, m => (string?)m["method"] == "$/crosscut/coverage" && m["params"]!["id"]!.GetValue<long>() == cleanId);
    }

    [Fact]
    public async Task A_generated_location_names_its_generator_and_hint_and_its_text_is_readable()
    {
        await using var a = await shared.SessionAsync();
        const string uses = "System.Console.WriteLine(GeneratedHelper.Answer);";
        await Open(a, "Caller.cs", uses);
        var result = (await a.CallAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
            ["position"] = Wire.Position(0, uses.IndexOf("Answer", StringComparison.Ordinal)),
        }));
        var location = Assert.Single(Wire.Locations(result));
        var uri = (string)location["uri"]!;
        var project = Wire.FileUri(Base.Project)["file://".Length..];
        Assert.Equal($"crosscut-generated:{project}?generator=Crosscut.Fixture.HelperGenerator%2C%20Crosscut.Fixture.Analyzers&hint=GeneratedHelper.g.cs", uri);
        var text = await a.CallAsync("crosscut/generatedText", new JsonObject { ["uri"] = uri });
        var line = (int)location["range"]!["start"]!["line"]!;
        Assert.Contains("public static int Answer => 42;", ((string)text!["text"]!).Split('\n')[line]);
    }

    [Fact]
    public async Task References_include_declarations_as_asked_and_follow_the_sessions_fork()
    {
        await using var a = await shared.SessionAsync();
        await using var b = await shared.SessionAsync();
        await Open(b, "Second.cs", "internal static class Second { static string M() => Overloads.Pick(1L); }\n");
        var at = Base.File("Overloads.cs");
        var line = "    public static string Pick(long value) => \"long\";".IndexOf("Pick", StringComparison.Ordinal);
        Assert.Equal([("Caller.cs", 0), ("Overloads.cs", 2)], await References(a, "Overloads.cs", 2, line, declarations: true));
        Assert.Equal([("Caller.cs", 0)], await References(a, "Overloads.cs", 2, line, declarations: false));
        Assert.Equal([("Caller.cs", 0), ("Overloads.cs", 2), ("Second.cs", 0)], await References(b, "Overloads.cs", 2, line, declarations: true));
    }

    /// A change and a request that arrive while a slow request runs neither wait for it nor
    /// cancel it: the slow one answers from its own fork, the others from theirs (ADR 0005 §5,
    /// §6). OmniSharp's default scheduling would hold the change until the references
    /// finished and cancel them with ContentModified.
    [Fact]
    public async Task An_edit_during_a_slow_references_request_neither_waits_for_it_nor_cancels_it()
    {
        await using var a = await shared.SessionAsync();
        // Enough references to Pick(long) that finding them takes a while.
        var many = new System.Text.StringBuilder("internal static class Many\n{\n");
        for (var method = 0; method < 2000; method++)
        {
            many.Append($"    static void M{method}()\n    {{\n");
            for (var call = 0; call < 20; call++)
                many.Append("        Overloads.Pick(1L);\n");
            many.Append("    }\n");
        }
        many.Append("}\n");
        await Open(a, "Many.cs", many.ToString());
        await Open(a, "Caller.cs", Caller);
        // Bound once, so what follows measures the search rather than the first compilation.
        Assert.Equal([("Overloads.cs", 2)], await Definition(a, "Caller.cs", 0, PickAt));

        var line = "    public static string Pick(long value) => \"long\";".IndexOf("Pick", StringComparison.Ordinal);
        var references = a.RequestAsync("textDocument/references", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Overloads.cs")),
            ["position"] = Wire.Position(2, line),
            ["context"] = new JsonObject { ["includeDeclaration"] = false },
        }, TestContext.Current.CancellationToken);
        // Caller now calls Pick on line 1 rather than line 0.
        var edit = a.NotifyAsync("textDocument/didChange", new JsonObject
        {
            ["textDocument"] = new JsonObject { ["uri"] = Base.Uri("Caller.cs"), ["version"] = 2 },
            ["contentChanges"] = new JsonArray(new JsonObject { ["text"] = "\n" + Caller }),
        });
        var definition = a.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
            ["position"] = Wire.Position(1, PickAt),
        }, TestContext.Current.CancellationToken);
        await edit;

        var defined = await definition;
        var referencesFirst = references.IsCompleted;
        Assert.Equal([("Overloads.cs", 2)], Places(Wire.Locations(defined["result"])));
        var found = await references;
        // ContentModified (-32801) or a cancellation would show here.
        Assert.Null(found["error"]);
        Assert.False(referencesFirst,
            "the definition was answered only after the references: it waited for them, or the search was too fast to tell");
        var places = Places(Wire.Locations(found["result"]));
        // From the fork as it stood when the request arrived: Caller's call on line 0.
        Assert.Contains(("Caller.cs", 0), places);
        Assert.Equal(40_000, places.Count(p => p.File == "Many.cs"));
    }

    async Task Open(LspClient client, string relative, string text) =>
        await client.NotifyAsync("textDocument/didOpen", new JsonObject
        {
            ["textDocument"] = new JsonObject
            {
                ["uri"] = Base.Uri(relative),
                ["languageId"] = relative.EndsWith(".cs") ? "csharp" : "editorconfig",
                ["version"] = 1,
                ["text"] = text,
            },
        });

    async Task Watched(LspClient client, string relative, int type) =>
        await client.NotifyAsync("workspace/didChangeWatchedFiles", new JsonObject
        {
            ["changes"] = new JsonArray(new JsonObject { ["uri"] = Base.Uri(relative), ["type"] = type }),
        });

    /// Each location as its file name and line.
    async Task<(string File, int Line)[]> Definition(LspClient client, string relative, int line, int character)
    {
        var result = await client.CallAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri(relative)),
            ["position"] = Wire.Position(line, character),
        });
        return Places(Wire.Locations(result));
    }

    async Task<(string File, int Line)[]> References(LspClient client, string relative, int line, int character, bool declarations)
    {
        var result = await client.CallAsync("textDocument/references", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri(relative)),
            ["position"] = Wire.Position(line, character),
            ["context"] = new JsonObject { ["includeDeclaration"] = declarations },
        });
        return Places(Wire.Locations(result));
    }

    static (string File, int Line)[] Places(List<JsonNode> locations) =>
        [.. locations.Select(l => (Uri.UnescapeDataString(((string)l["uri"]!).Split('/')[^1]), (int)l["range"]!["start"]!["line"]!)).Order()];

    internal sealed record Found(string Code, int Line, int Severity);

    async Task<List<Found>> Diagnostics(LspClient client, string relative)
    {
        var result = await client.CallAsync("textDocument/diagnostic", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri(relative)),
        });
        Assert.Equal("full", (string?)result!["kind"]);
        return [.. result["items"]!.AsArray().Select(d => new Found(
            (string)d!["code"]!, (int)d["range"]!["start"]!["line"]!, (int)d["severity"]!))];
    }

    /// The compiler's diagnostics as code and severity; the host's code-style analyzers add
    /// suggestions such as IDE0059 that these tests do not configure.
    static (string, int)[] Severities(List<Found> found) =>
        [.. found.Where(d => d.Code.StartsWith("CS", StringComparison.Ordinal)).Select(d => (d.Code, d.Severity)).Order()];
}

[CollectionDefinition(nameof(SharedWorkerCollection))]
public sealed class SharedWorkerCollection : ICollectionFixture<SharedWorker>;

/// Tests that need a worker process of their own.
public sealed class WorkerLifetimeTests
{
    [Fact]
    public async Task A_failed_load_sends_crosscut_failed_and_the_worker_exits()
    {
        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        var missing = Path.Combine(Scratch.Directory, "Missing.slnx");
        await client.InitializeAsync(Path.GetDirectoryName(missing)!, missing, waitForReady: false);
        var failed = await client.WaitForAsync(m => (string?)m["method"] == "crosscut/failed");
        Assert.Contains("does not exist", (string)failed["params"]!["reason"]!);
        await client.Closed.WaitAsync(TimeSpan.FromSeconds(30), TestContext.Current.CancellationToken);
        Assert.Equal(1, await worker.ExitedAsync(TimeSpan.FromSeconds(30)));
        Assert.DoesNotContain(client.Received, m => (string?)m["method"] == "crosscut/ready");
    }

    [Fact]
    public async Task References_name_a_project_using_the_searched_one_as_a_built_file_as_not_searched()
    {
        // probe/ is the fixture, built; consumer/ references a copy of its Probe.dll, as a
        // project does that takes another project's output through a third one's build. A
        // reference to the project's own output would load as a project reference.
        var root = Scratch.Directory;
        var probe = Path.Combine(root, "probe");
        Directory.CreateDirectory(probe);
        foreach (var file in Directory.GetFiles(Path.Combine(Repository.Root, "tests", "fixtures", "overload", "baseline")))
            File.Copy(file, Path.Combine(probe, Path.GetFileName(file)));
        var consumer = Path.Combine(root, "consumer");
        Directory.CreateDirectory(consumer);
        File.WriteAllText(Path.Combine(consumer, "Consumer.csproj"), """
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
              </PropertyGroup>
              <ItemGroup>
                <Reference Include="Probe" HintPath="../lib/Probe.dll" />
              </ItemGroup>
            </Project>
            """);
        File.WriteAllText(Path.Combine(consumer, "Consumer.cs"), "public static class Consumer { }\n");
        var solution = Path.Combine(root, "All.slnx");
        File.WriteAllText(solution, """
            <Solution>
              <Project Path="probe/Probe.csproj" />
              <Project Path="consumer/Consumer.csproj" />
            </Solution>
            """);
        await Task.Run(() =>
        {
            Processes.Run("dotnet", ["build", Path.Combine(probe, "Probe.csproj"), "-c", "Debug"], root);
            Directory.CreateDirectory(Path.Combine(root, "lib"));
            File.Copy(Path.Combine(probe, "bin", "Debug", "net8.0", "Probe.dll"), Path.Combine(root, "lib", "Probe.dll"));
            Processes.Run("dotnet", ["restore", solution], root);
        }, TestContext.Current.CancellationToken);

        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        await client.InitializeAsync(root, solution);
        var line = "    public static string Pick(long value) => \"long\";".IndexOf("Pick", StringComparison.Ordinal);
        var response = await client.RequestAsync("textDocument/references", new JsonObject
        {
            ["textDocument"] = Wire.Document(Wire.FileUri(Path.Combine(probe, "Overloads.cs"))),
            ["position"] = Wire.Position(2, line),
            ["context"] = new JsonObject { ["includeDeclaration"] = true },
        }, TestContext.Current.CancellationToken);
        Assert.Equal(2, Wire.Locations(response["result"]).Count);
        var id = response["id"]!.GetValue<long>();
        var coverage = client.Received.Single(m => (string?)m["method"] == "$/crosscut/coverage" && m["params"]!["id"]!.GetValue<long>() == id);
        var gap = Assert.Single(coverage["params"]!["gaps"]!.AsArray())!;
        Assert.Equal("not_searched", (string?)gap["reason"]);
        Assert.Equal(Path.Combine(consumer, "Consumer.csproj"), (string?)gap["path"], ignoreCase: OperatingSystem.IsWindows());
    }

    [Fact]
    public async Task A_project_or_analyzer_that_fails_to_load_is_a_gap_and_fails_nothing()
    {
        // probe/ is the fixture, referencing an analyzer file that is not an assembly; broken/
        // is a project file MSBuild cannot read.
        var root = Scratch.Directory;
        var probe = Path.Combine(root, "probe");
        Directory.CreateDirectory(probe);
        foreach (var file in Directory.GetFiles(Path.Combine(Repository.Root, "tests", "fixtures", "overload", "baseline")))
            File.Copy(file, Path.Combine(probe, Path.GetFileName(file)));
        File.WriteAllText(Path.Combine(root, "Bad.dll"), "not an assembly");
        File.WriteAllText(Path.Combine(probe, "Directory.Build.props"), """
            <Project>
              <ItemGroup>
                <Analyzer Include="../Bad.dll" />
              </ItemGroup>
            </Project>
            """);
        Directory.CreateDirectory(Path.Combine(root, "broken"));
        File.WriteAllText(Path.Combine(root, "broken", "Broken.csproj"), "<Project><this is not");
        var solution = Path.Combine(root, "All.slnx");
        File.WriteAllText(solution, """
            <Solution>
              <Project Path="probe/Probe.csproj" />
              <Project Path="broken/Broken.csproj" />
            </Solution>
            """);
        await Task.Run(() => Processes.Run("dotnet", ["restore", Path.Combine(probe, "Probe.csproj")], root),
            TestContext.Current.CancellationToken);

        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        await client.InitializeAsync(root, solution);
        var response = await client.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Wire.FileUri(Path.Combine(probe, "Caller.cs"))),
            ["position"] = Wire.Position(0, "System.Console.WriteLine(Overloads.".Length),
        }, TestContext.Current.CancellationToken);
        Assert.EndsWith("/Overloads.cs", (string)Assert.Single(Wire.Locations(response["result"]))["uri"]!);
        var id = response["id"]!.GetValue<long>();
        var coverage = client.Received.Single(m => (string?)m["method"] == "$/crosscut/coverage" && m["params"]!["id"]!.GetValue<long>() == id);
        var gaps = coverage["params"]!["gaps"]!.AsArray().Select(g => ((string)g!["reason"]!, Path.GetFileName((string)g["path"]!), (string)g["detail"]!)).ToList();
        Assert.Contains(gaps, g => g is ("outside_project", "Broken.csproj", _));
        Assert.Contains(gaps, g => g.Item1 == "outside_project" && g.Item2 == "Probe.csproj" && g.Item3.Contains("Bad.dll"));
        Assert.DoesNotContain(client.Received, m => (string?)m["method"] == "crosscut/failed");
    }

    [Fact]
    public async Task Messages_before_the_load_apply_in_order_and_requests_wait_for_it()
    {
        var prepared = await Task.Run(Base.Prepare);
        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        await client.InitializeAsync(prepared.Root, prepared.Project, waitForReady: false);
        // Sent at once, while the base loads: the open, then a definition that must see it.
        await client.NotifyAsync("textDocument/didOpen", new JsonObject
        {
            ["textDocument"] = new JsonObject
            {
                ["uri"] = prepared.Uri("IntegerOverload.cs"),
                ["languageId"] = "csharp",
                ["version"] = 1,
                ["text"] = "internal static partial class Overloads\n{\n    public static string Pick(int value) => \"int\";\n}\n",
            },
        });
        var definition = client.CallAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(prepared.Uri("Caller.cs")),
            ["position"] = Wire.Position(0, "System.Console.WriteLine(Overloads.".Length),
        });
        Assert.DoesNotContain(client.Received, m => (string?)m["method"] == "crosscut/ready");
        var location = Assert.Single(Wire.Locations(await definition));
        Assert.EndsWith("/IntegerOverload.cs", (string)location["uri"]!);
        await client.WaitForAsync(m => (string?)m["method"] == "crosscut/ready");
        // A session that connects after the load is told at once.
        await using var later = await worker.ConnectAsync();
        await later.InitializeAsync(prepared.Root, prepared.Project);
    }
}
