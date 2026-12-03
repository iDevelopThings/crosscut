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
        await Open(a, "Many.cs", Sources.ManyCalls());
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
        Assert.Equal(Sources.ManyCallCount, places.Count(p => p.File == "Many.cs"));
    }

    /// Requests in flight never make another wait (ADR 0005 §1): OmniSharp's scheduler would
    /// queue requests beyond a concurrency limit, so none is set. Three slow requests are in
    /// flight while a definition is asked; any limit up to three would hold it back. (OmniSharp
    /// takes a limit of 1 as no limit.)
    [Fact]
    public async Task A_request_is_answered_while_three_slow_requests_are_in_flight()
    {
        await using var a = await shared.SessionAsync();
        await Open(a, "Many.cs", Sources.ManyCalls());
        Assert.Equal([("Overloads.cs", 2)], await Definition(a, "Caller.cs", 0, PickAt));
        var line = "    public static string Pick(long value) => \"long\";".IndexOf("Pick", StringComparison.Ordinal);
        var slow = Enumerable.Range(0, 3).Select(_ => a.RequestAsync("textDocument/references", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Overloads.cs")),
            ["position"] = Wire.Position(2, line),
            ["context"] = new JsonObject { ["includeDeclaration"] = false },
        }, TestContext.Current.CancellationToken)).ToList();
        var definition = await a.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
            ["position"] = Wire.Position(0, PickAt),
        }, TestContext.Current.CancellationToken);
        var pending = slow.Count(request => !request.IsCompleted);
        Assert.Equal([("Overloads.cs", 2)], Places(Wire.Locations(definition["result"])));
        foreach (var found in await Task.WhenAll(slow))
            Assert.Equal(Sources.ManyCallCount + 1, Wire.Locations(found["result"]).Count);
        Assert.True(pending == 3,
            $"only {pending} of the three references were still in flight when the definition was answered: it waited for them, or the search was too fast to tell");
    }

    /// A change the worker cannot apply leaves the fork as it was, and every later answer of
    /// that session says so rather than looking complete.
    [Fact]
    public async Task A_change_that_cannot_be_applied_is_a_gap_in_every_later_answer()
    {
        await using var a = await shared.SessionAsync();
        await using var b = await shared.SessionAsync();
        // A change to a file the session never opened has nothing to apply to.
        await a.NotifyAsync("textDocument/didChange", new JsonObject
        {
            ["textDocument"] = new JsonObject { ["uri"] = Base.Uri("Never.cs"), ["version"] = 2 },
            ["contentChanges"] = new JsonArray(new JsonObject { ["text"] = "internal static class Never { }\n" }),
        });
        foreach (var _ in Enumerable.Range(0, 2))
        {
            var response = await a.RequestAsync("textDocument/definition", new JsonObject
            {
                ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
                ["position"] = Wire.Position(0, PickAt),
            }, TestContext.Current.CancellationToken);
            Assert.Equal([("Overloads.cs", 2)], Places(Wire.Locations(response["result"])));
            var gap = Assert.Single((Coverage(a, response) ?? throw new Xunit.Sdk.XunitException("no coverage notification"))["gaps"]!.AsArray())!;
            Assert.Equal("other", (string?)gap["reason"]);
            Assert.Equal(Base.File("Never.cs"), (string?)gap["path"], ignoreCase: OperatingSystem.IsWindows());
        }
        // Another session's answers are its own.
        var clean = await b.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
            ["position"] = Wire.Position(0, PickAt),
        }, TestContext.Current.CancellationToken);
        Assert.Null(Coverage(b, clean));
    }

    /// LSP: a character past the end of its line means the line's end.
    [Fact]
    public async Task A_position_past_the_end_of_its_line_is_clamped()
    {
        await using var a = await shared.SessionAsync();
        await Open(a, "Caller.cs", Caller);
        // Replaces all of line 0, its end given as character 1000, with a blank line and the
        // call: the call moves to line 1.
        await a.NotifyAsync("textDocument/didChange", new JsonObject
        {
            ["textDocument"] = new JsonObject { ["uri"] = Base.Uri("Caller.cs"), ["version"] = 2 },
            ["contentChanges"] = new JsonArray(new JsonObject
            {
                ["range"] = new JsonObject { ["start"] = Wire.Position(0, 0), ["end"] = Wire.Position(0, 1000) },
                ["text"] = "\n" + Caller,
            }),
        });
        var moved = await a.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
            ["position"] = Wire.Position(1, PickAt),
        }, TestContext.Current.CancellationToken);
        Assert.Null(Coverage(a, moved));
        Assert.Equal([("Overloads.cs", 2)], Places(Wire.Locations(moved["result"])));
        // A request past the end of a line is answered there: after the call, nothing.
        var past = await a.RequestAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
            ["position"] = Wire.Position(1, 1000),
        }, TestContext.Current.CancellationToken);
        Assert.Null(past["error"]);
        Assert.Empty(Wire.Locations(past["result"]));
    }

    /// Positions and ranges count UTF-16 code units (ADR 0005 §7): a character outside the
    /// basic plane is two of them, one code point and four UTF-8 bytes. Five of them before
    /// `Pick` put a position counted any other way past the name.
    [Fact]
    public async Task Positions_and_ranges_count_utf16_code_units_after_a_non_bmp_character()
    {
        await using var a = await shared.SessionAsync();
        const string line = "/*\U0001F600\U0001F600\U0001F600\U0001F600\U0001F600*/ System.Console.WriteLine(Overloads.Pick(42) + Missing);";
        await Open(a, "Caller.cs", line);
        Assert.Equal([("Overloads.cs", 2)], await Definition(a, "Caller.cs", 0, line.IndexOf("Pick", StringComparison.Ordinal)));
        var result = await a.CallAsync("textDocument/diagnostic", new JsonObject
        {
            ["textDocument"] = Wire.Document(Base.Uri("Caller.cs")),
        });
        var missing = Assert.Single(result!["items"]!.AsArray(), d => (string?)d!["code"] == "CS0103")!;
        var start = line.IndexOf("Missing", StringComparison.Ordinal);
        Assert.Equal(start, (int)missing["range"]!["start"]!["character"]!);
        Assert.Equal(start + "Missing".Length, (int)missing["range"]!["end"]!["character"]!);
    }

    /// The worker's own choices in hover, implementations and call hierarchy, which the
    /// daemon's scenarios rely on: a parameter's hover says it is one; an abstract member is
    /// no implementation; a call through an interface is not a caller of the implementing
    /// member; a callee outside the solution's source is a gap naming it, not a call.
    [Fact]
    public async Task Calls_are_direct_and_callees_outside_the_source_are_a_gap()
    {
        await using var a = await shared.SessionAsync();
        string[] lines =
        [
            "interface IShape { double Area(); }",
            "abstract class Polygon : IShape { public abstract double Area(); }",
            "sealed class Circle : IShape { public double Area() => 3.0; }",
            "static class Report",
            "{",
            "    public static double Total(IShape shape) => shape.Area() + new Circle().Area() + System.Math.Abs(1.0);",
            "}",
        ];
        await Open(a, "Shapes.cs", string.Join("\n", lines) + "\n");
        Position At(int line, string text, int nth = 0)
        {
            var at = -1;
            for (var i = 0; i <= nth; i++)
                at = lines[line].IndexOf(text, at + 1, StringComparison.Ordinal);
            return new Position(line, at);
        }

        var hover = await a.CallAsync("textDocument/hover", Ask(At(5, "shape", 1)));
        Assert.StartsWith("```csharp\n(parameter) IShape shape\n```", (string?)hover!["contents"]!["value"]);

        Assert.Equal([("Shapes.cs", 2)], Places(Wire.Locations(await a.CallAsync("textDocument/implementation", Ask(At(0, "Area"))))));

        var circleArea = Assert.Single((await a.CallAsync("textDocument/prepareCallHierarchy", Ask(At(2, "Area"))))!.AsArray())!;
        var incoming = Assert.Single((await a.CallAsync("callHierarchy/incomingCalls", new JsonObject { ["item"] = circleArea.DeepClone() }))!.AsArray())!;
        Assert.Equal("Total", (string?)incoming["from"]!["name"]);
        var site = Assert.Single(incoming["fromRanges"]!.AsArray())!;
        Assert.Equal(At(5, "Area", 1), new Position((int)site["start"]!["line"]!, (int)site["start"]!["character"]!));

        var totalItem = Assert.Single((await a.CallAsync("textDocument/prepareCallHierarchy", Ask(At(5, "Total"))))!.AsArray())!;
        var outgoing = await a.RequestAsync("callHierarchy/outgoingCalls", new JsonObject { ["item"] = totalItem.DeepClone() },
            TestContext.Current.CancellationToken);
        Assert.Equal(
            [("Area", "Circle"), ("Area", "IShape"), ("Circle", "Circle")],
            outgoing["result"]!.AsArray().Select(call => ((string)call!["to"]!["name"]!, (string)call["to"]!["detail"]!)).Order().ToArray());
        var gap = Assert.Single(Coverage(a, outgoing)!["gaps"]!.AsArray())!;
        Assert.Contains("System.Math.Abs(double)", (string?)gap["detail"]);

        JsonObject Ask(Position at) => new()
        {
            ["textDocument"] = Wire.Document(Base.Uri("Shapes.cs")),
            ["position"] = Wire.Position(at.Line, at.Character),
        };
    }

    readonly record struct Position(int Line, int Character);

    /// The coverage notification for a response, or null if none was sent.
    internal static JsonNode? Coverage(LspClient client, JsonObject response)
    {
        var id = response["id"]!.GetValue<long>();
        return client.Received
            .Where(m => (string?)m["method"] == "$/crosscut/coverage" && m["params"]!["id"]!.GetValue<long>() == id)
            .Select(m => m["params"])
            .SingleOrDefault();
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
    public async Task References_name_a_project_using_the_searched_one_as_a_built_file_outside_the_checkout_as_not_searched()
    {
        // probe/ is the fixture, built; consumer/ references a copy of its Probe.dll kept
        // outside the checkout, as a package or another repository's output is. A copy beneath
        // the checkout is linked to the project (ADR 0005 §8), as the scenario
        // built_file_references_reach_the_project shows.
        var root = Scratch.Directory;
        var outside = Scratch.Directory;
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
                <Reference Include="Probe" HintPath="OUTSIDE" />
              </ItemGroup>
            </Project>
            """.Replace("OUTSIDE", Path.Combine(outside, "Probe.dll")));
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
            File.Copy(Path.Combine(probe, "bin", "Debug", "net8.0", "Probe.dll"), Path.Combine(outside, "Probe.dll"));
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
    public async Task A_loaded_projects_analyzer_and_built_file_outside_the_checkout_can_be_rebuilt()
    {
        // consumer/ takes a built file and an analyzer from outside its checkout, as a game
        // takes the engine's assemblies and Kiln.Generators.dll from the engine's build
        // output. Once the worker has loaded and analyzed it, that build overwrites both.
        var root = Scratch.Directory;
        var outside = Scratch.Directory;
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
                <Reference Include="Probe" HintPath="OUTSIDE\Probe.dll" />
                <Analyzer Include="OUTSIDE\Analyzers\Microsoft.CodeAnalysis.CodeStyle.dll" />
                <Analyzer Include="OUTSIDE\Analyzers\Microsoft.CodeAnalysis.CSharp.CodeStyle.dll" />
                <Analyzer Include="OUTSIDE\Generators\Crosscut.Fixture.Analyzers.dll" />
              </ItemGroup>
            </Project>
            """.Replace("OUTSIDE", outside));
        // Real analyzers, which the worker loads to run: the SDK's code-style assemblies, and
        // the fixture's generator, whose helper the consumer's code uses.
        Directory.CreateDirectory(Path.Combine(outside, "Generators"));
        Base.EmitAnalyzers(Path.Combine(outside, "Generators", "Crosscut.Fixture.Analyzers.dll"));
        var dotnet = Path.GetFullPath(Path.Combine(Path.GetDirectoryName(typeof(object).Assembly.Location)!, "..", "..", ".."));
        var codeStyle = Directory.GetDirectories(Path.Combine(dotnet, "sdk"))
            .Select(sdk => Path.Combine(sdk, "Sdks", "Microsoft.NET.Sdk", "codestyle", "cs"))
            .Last(Directory.Exists);
        File.WriteAllText(Path.Combine(consumer, "Consumer.cs"), "public static class Consumer { public static int Answer => GeneratedHelper.Answer; }\n");
        var built = Path.Combine(probe, "bin", "Debug", "net8.0", "Probe.dll");
        await Task.Run(() =>
        {
            Processes.Run("dotnet", ["build", Path.Combine(probe, "Probe.csproj"), "-c", "Debug"], root);
            Directory.CreateDirectory(Path.Combine(outside, "Analyzers"));
            File.Copy(built, Path.Combine(outside, "Probe.dll"));
            foreach (var file in Directory.GetFiles(codeStyle))
                File.Copy(file, Path.Combine(outside, "Analyzers", Path.GetFileName(file)));
            Processes.Run("dotnet", ["restore", Path.Combine(consumer, "Consumer.csproj")], root);
        }, TestContext.Current.CancellationToken);

        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        await client.InitializeAsync(root, Path.Combine(consumer, "Consumer.csproj"));
        // Diagnostics load the project's analyzers and compile it against the built file.
        var result = await client.CallAsync("textDocument/diagnostic", new JsonObject
        {
            ["textDocument"] = Wire.Document(Wire.FileUri(Path.Combine(consumer, "Consumer.cs"))),
        });
        Assert.Equal("full", (string?)result!["kind"]);
        // They loaded, from copies: no gap says an analyzer did not.
        var gaps = client.Received
            .Where(m => (string?)m["method"] == "$/crosscut/coverage")
            .SelectMany(m => m["params"]!["gaps"]!.AsArray())
            .Select(g => (string?)g!["detail"] ?? "");
        Assert.DoesNotContain(gaps, detail => detail.Contains("did not load", StringComparison.Ordinal));
        // The generator ran: its helper binds.
        Assert.DoesNotContain(result["items"]!.AsArray(), d => (string?)d!["code"] == "CS0103");
        foreach (var target in new[]
        {
            Path.Combine(outside, "Probe.dll"),
            Path.Combine(outside, "Analyzers", "Microsoft.CodeAnalysis.CodeStyle.dll"),
            Path.Combine(outside, "Analyzers", "Microsoft.CodeAnalysis.CSharp.CodeStyle.dll"),
            Path.Combine(outside, "Generators", "Crosscut.Fixture.Analyzers.dll"),
        })
        {
            // A rebuild writes each output in place.
            using var rewrite = new FileStream(target, FileMode.Open, FileAccess.Write, FileShare.None);
            rewrite.SetLength(0);
        }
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
        // unreferenced/ evaluates, but a target ahead of reference resolution fails (Kiln.Tests'
        // build-tool resolver, KI-5637), so it loads with no framework.
        var unreferenced = Path.Combine(root, "unreferenced");
        Directory.CreateDirectory(unreferenced);
        File.WriteAllText(Path.Combine(unreferenced, "Unreferenced.csproj"), """
            <Project Sdk="Microsoft.NET.Sdk">
              <PropertyGroup>
                <TargetFramework>net8.0</TargetFramework>
              </PropertyGroup>
              <Target Name="FailBeforeReferences" BeforeTargets="ResolveAssemblyReferences">
                <MSBuild Projects="Resolve.proj" Targets="Resolve" />
              </Target>
            </Project>
            """);
        File.WriteAllText(Path.Combine(unreferenced, "Resolve.proj"), """
            <Project>
              <Target Name="Resolve">
                <Exec Command="exit 1" />
              </Target>
            </Project>
            """);
        File.WriteAllText(Path.Combine(unreferenced, "Plain.cs"), "class Plain { object o; }\n");
        var solution = Path.Combine(root, "All.slnx");
        File.WriteAllText(solution, """
            <Solution>
              <Project Path="probe/Probe.csproj" />
              <Project Path="broken/Broken.csproj" />
              <Project Path="unreferenced/Unreferenced.csproj" />
            </Solution>
            """);
        await Task.Run(() => Processes.Run("dotnet", ["restore", Path.Combine(probe, "Probe.csproj")], root),
            TestContext.Current.CancellationToken);
        await Task.Run(() => Processes.Run("dotnet", ["restore", Path.Combine(unreferenced, "Unreferenced.csproj")], root),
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
        Assert.Contains(gaps, g => g is ("outside_project", "Unreferenced.csproj", _) && g.Item3.Contains("framework references"));
        Assert.DoesNotContain(gaps, g => g.Item2 == "Probe.csproj" && g.Item3.Contains("framework references"));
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

    /// ADR 0005 §5: after the load every project warms, at most four at once, and none starts
    /// while a request is in flight. The worker logs `warming <project>` as one starts,
    /// `warmed <project>: ...` as it ends and, while warming is under way, `requests idle`
    /// whenever the last request in flight ends.
    [Fact]
    public async Task Warming_covers_every_project_four_at_most_at_once_and_waits_for_requests_in_flight()
    {
        const int libraries = 8;
        var files = new Dictionary<string, string>
        {
            ["p/P.csproj"] = Solutions.Library,
            ["p/Overloads.cs"] = "internal static class Overloads\n{\n    public static string Pick(long value) => \"long\";\n}\n",
            ["p/Many.cs"] = Sources.ManyCalls(),
        };
        var projects = new List<string> { "p/P.csproj" };
        for (var i = 0; i < libraries; i++)
        {
            files[$"lib{i}/Lib{i}.csproj"] = Solutions.Library;
            files[$"lib{i}/Big.cs"] = Big(i);
            projects.Add($"lib{i}/Lib{i}.csproj");
        }
        var solution = await Task.Run(() => Solutions.Prepare(files, projects));
        var root = Path.GetDirectoryName(solution)!;
        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        await client.InitializeAsync(root, solution, waitForReady: false);
        // Asked at once, so it is in flight when the load ends, and slow.
        var line = "    public static string Pick(long value) => \"long\";".IndexOf("Pick", StringComparison.Ordinal);
        var references = await client.RequestAsync("textDocument/references", new JsonObject
        {
            ["textDocument"] = Wire.Document(Wire.FileUri(Path.Combine(root, "p", "Overloads.cs"))),
            ["position"] = Wire.Position(2, line),
            ["context"] = new JsonObject { ["includeDeclaration"] = false },
        }, TestContext.Current.CancellationToken);
        Assert.Equal(Sources.ManyCallCount, Wire.Locations(references["result"]).Count);
        var deadline = DateTime.UtcNow + TimeSpan.FromMinutes(2);
        while (!worker.Log.Contains($"warmed {libraries + 1} projects"))
        {
            Assert.True(DateTime.UtcNow < deadline, $"warming did not finish: {worker.Log}");
            await Task.Delay(100, TestContext.Current.CancellationToken);
        }

        var log = worker.Log.Split('\n').Select(l => l.TrimEnd('\r')).ToList();
        var loaded = log.FindIndex(l => l.Contains(" loaded "));
        var after = log.Skip(loaded + 1).Select(l => l.Length > 13 ? l[13..] : l).ToList();
        var idle = after.FindIndex(l => l == "requests idle");
        var starts = after.Select((l, i) => (l, i)).Where(x => x.l.StartsWith("warming ") && !x.l.Contains(" failed")).ToList();
        Assert.True(idle >= 0, "the request did not end while warming waited");
        Assert.Equal(libraries + 1, starts.Count);
        Assert.True(starts[0].i > idle, $"a project started warming while the request was in flight:\n{string.Join('\n', after)}");
        Assert.Equal(libraries + 1, after.Count(l => l.StartsWith("warmed ") && l.Contains(": ")));
        // At most four at once, and more than one.
        var running = 0;
        var most = 0;
        foreach (var entry in after)
        {
            if (entry.StartsWith("warming ") && !entry.Contains(" failed"))
                most = Math.Max(most, ++running);
            else if (entry.StartsWith("warmed ") && entry.Contains(": "))
                running--;
        }
        Assert.InRange(most, 2, 4);
    }

    /// A class with enough members that declaring them takes measurable time.
    static string Big(int library)
    {
        var big = new System.Text.StringBuilder($"namespace Lib{library};\n\npublic static class Big\n{{\n");
        for (var method = 0; method < 3000; method++)
            big.Append($"    public static int M{method}(int value) => value + {method};\n");
        return big.Append("}\n").ToString();
    }

    /// A linked file is a document of each project that compiles it; a position in it is read
    /// in the project whose directory holds it, whatever order the solution lists them in.
    [Fact]
    public async Task A_linked_file_is_read_in_the_project_whose_directory_holds_it()
    {
        // z/ holds Shared.cs; a/ links it. a/ comes first in the solution and by path.
        var solution = await Task.Run(() => Solutions.Prepare(new Dictionary<string, string>
        {
            ["z/Z.csproj"] = Solutions.Library,
            ["z/Shared.cs"] = "internal static class Shared\n{\n    public static string M() => Which.Name;\n}\n",
            ["z/Which.cs"] = "internal static class Which\n{\n    public const string Name = \"z\";\n}\n",
            ["a/A.csproj"] = """
                <Project Sdk="Microsoft.NET.Sdk">
                  <PropertyGroup>
                    <TargetFramework>net8.0</TargetFramework>
                  </PropertyGroup>
                  <ItemGroup>
                    <Compile Include="../z/Shared.cs" Link="Shared.cs" />
                  </ItemGroup>
                </Project>
                """,
            ["a/Which.cs"] = "internal static class Which\n{\n    public const string Name = \"a\";\n}\n",
        }, ["a/A.csproj", "z/Z.csproj"]));
        var root = Path.GetDirectoryName(solution)!;
        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        await client.InitializeAsync(root, solution);
        var result = await client.CallAsync("textDocument/definition", new JsonObject
        {
            ["textDocument"] = Wire.Document(Wire.FileUri(Path.Combine(root, "z", "Shared.cs"))),
            ["position"] = Wire.Position(2, "    public static string M() => ".Length),
        });
        var location = Assert.Single(Wire.Locations(result));
        Assert.EndsWith("/z/Which.cs", (string)location["uri"]!);
    }

    const string ShaderGenerator = """
        using Microsoft.CodeAnalysis;

        [Generator(LanguageNames.CSharp)]
        public sealed class ShaderGenerator : IIncrementalGenerator
        {
            public void Initialize(IncrementalGeneratorInitializationContext context)
            {
                var shaders = context.AdditionalTextsProvider.Combine(context.AnalyzerConfigOptionsProvider)
                    .Where(p => p.Right.GetOptions(p.Left).TryGetValue("build_metadata.AdditionalFiles.Shader", out var v) && v == "true")
                    .Select((p, _) => System.IO.Path.GetFileNameWithoutExtension(p.Left.Path));
                context.RegisterSourceOutput(shaders, (output, name) =>
                    output.AddSource(name + ".g.cs", "internal static class Shader_" + name + " { }\n"));
                var also = context.AdditionalTextsProvider
                    .SelectMany((text, cancel) => (text.GetText(cancel)?.ToString() ?? "").Split('\n'))
                    .Where(line => line.StartsWith("// also "))
                    .Select((line, _) => line.Substring("// also ".Length).Trim());
                context.RegisterSourceOutput(also, (output, name) =>
                    output.AddSource(name + ".g.cs", "internal static class " + name + " { }\n"));
            }
        }
        """;

    /// KI-6407: an additional file the view adds feeds the generators of each project holding
    /// one of its extension in its directory, with that sibling's per-file metadata; one no
    /// project takes is a gap in diagnostics and references.
    [Fact]
    public async Task An_added_additional_file_feeds_generators_with_its_siblings_metadata()
    {
        var solution = await Task.Run(() => Solutions.Prepare(new Dictionary<string, string>
        {
            ["p/P.csproj"] = """
                <Project Sdk="Microsoft.NET.Sdk">
                  <PropertyGroup>
                    <TargetFramework>net8.0</TargetFramework>
                  </PropertyGroup>
                  <ItemGroup>
                    <AdditionalFiles Include="Shaders/*.hlsl" Shader="true" />
                    <CompilerVisibleItemMetadata Include="AdditionalFiles" MetadataName="Shader" />
                    <Analyzer Include="Shaders.Generator.dll" />
                  </ItemGroup>
                </Project>
                """,
            ["p/Shaders/a.hlsl"] = "float4 main() : SV_Target { return 0; }\n",
            ["p/Caller.cs"] = "internal static class Caller\n{\n    static object[] M() => [typeof(Shader_a), typeof(Shader_b)];\n}\n",
            ["p/Uses.cs"] = "internal static class Uses\n{\n    static object M() => typeof(Edited);\n}\n",
        }, ["p/P.csproj"]));
        var root = Path.GetDirectoryName(solution)!;
        Base.EmitAnalyzers(Path.Combine(root, "p", "Shaders.Generator.dll"), ShaderGenerator);
        await using var worker = await WorkerProcess.StartAsync();
        await using var client = await worker.ConnectAsync();
        await client.InitializeAsync(root, solution);
        string Uri(string relative) => Wire.FileUri(Path.Combine(root, relative.Replace('/', Path.DirectorySeparatorChar)));
        async Task<(List<string> Codes, JsonNode? Coverage)> Diagnose(string file = "p/Caller.cs")
        {
            var response = await client.RequestAsync("textDocument/diagnostic", new JsonObject
            {
                ["textDocument"] = Wire.Document(Uri(file)),
            }, TestContext.Current.CancellationToken);
            var codes = response["result"]!["items"]!.AsArray().Select(d => (string)d!["code"]!).ToList();
            return (codes, WorkerTests.Coverage(client, response));
        }
        Task Open(string relative, string text) => client.NotifyAsync("textDocument/didOpen", new JsonObject
        {
            ["textDocument"] = new JsonObject { ["uri"] = Uri(relative), ["languageId"] = "plaintext", ["version"] = 1, ["text"] = text },
        });

        Assert.Contains("CS0246", (await Diagnose()).Codes);
        await Open("p/Shaders/b.hlsl", "float4 main() : SV_Target { return 1; }\n");
        var (codes, coverage) = await Diagnose();
        Assert.DoesNotContain("CS0246", codes);
        Assert.Null(coverage);

        // An edit keeps it; a file with no sibling of its extension in its directory is a gap.
        await client.NotifyAsync("textDocument/didChange", new JsonObject
        {
            ["textDocument"] = new JsonObject { ["uri"] = Uri("p/Shaders/b.hlsl"), ["version"] = 2 },
            ["contentChanges"] = new JsonArray(new JsonObject { ["text"] = "// edited\n" }),
        });
        await Open("p/Other/c.hlsl", "// nowhere\n");
        (codes, coverage) = await Diagnose();
        Assert.DoesNotContain("CS0246", codes);
        var gap = Assert.Single(coverage!["gaps"]!.AsArray())!;
        Assert.Equal("outside_project", (string?)gap["reason"]);
        Assert.EndsWith("c.hlsl", (string?)gap["path"]);
        var references = await client.RequestAsync("textDocument/references", new JsonObject
        {
            ["textDocument"] = Wire.Document(Uri("p/Caller.cs")),
            ["position"] = Wire.Position(2, "    static object[] ".Length),
            ["context"] = new JsonObject { ["includeDeclaration"] = true },
        }, TestContext.Current.CancellationToken);
        Assert.EndsWith("c.hlsl", (string?)Assert.Single(WorkerTests.Coverage(client, references)!["gaps"]!.AsArray())!["path"]);

        // Its removal takes the generated name away again.
        await client.NotifyAsync("textDocument/didClose", new JsonObject { ["textDocument"] = Wire.Document(Uri("p/Shaders/b.hlsl")) });
        Assert.Single((await Diagnose()).Codes, "CS0246");

        // A base additional file: an edit reaches the generator, its deletion removes it.
        Assert.Contains("CS0246", (await Diagnose("p/Uses.cs")).Codes);
        await Open("p/Shaders/a.hlsl", "// also Edited\n");
        Assert.DoesNotContain("CS0246", (await Diagnose("p/Uses.cs")).Codes);
        Assert.Single((await Diagnose()).Codes, "CS0246");
        await client.NotifyAsync("textDocument/didClose", new JsonObject { ["textDocument"] = Wire.Document(Uri("p/Shaders/a.hlsl")) });
        Assert.Contains("CS0246", (await Diagnose("p/Uses.cs")).Codes);
        await client.NotifyAsync("workspace/didChangeWatchedFiles", new JsonObject
        {
            ["changes"] = new JsonArray(new JsonObject { ["uri"] = Uri("p/Shaders/a.hlsl"), ["type"] = 3 }),
        });
        Assert.Equal(2, (await Diagnose()).Codes.Count(code => code == "CS0246"));
    }

    static string MarkerGenerator(string marker) => $$"""
        using Microsoft.CodeAnalysis;

        [Generator(LanguageNames.CSharp)]
        public sealed class MarkerGenerator : IIncrementalGenerator
        {
            public void Initialize(IncrementalGeneratorInitializationContext context) =>
                context.RegisterPostInitializationOutput(output =>
                    output.AddSource("Marker.g.cs", "internal static class {{marker}} { }\n"));
        }
        """;

    /// KI-8227: a generator project of the solution that a session edits provides its consumers'
    /// generators as compiled from the session's source, not as built into the base from the
    /// base's; closing the edit returns the base's.
    [Fact]
    public async Task An_edited_generator_project_changes_what_its_consumers_generate_in_that_session_only()
    {
        var host = Path.GetDirectoryName(typeof(Microsoft.CodeAnalysis.Compilation).Assembly.Location)!;
        var solution = await Task.Run(() => Solutions.Prepare(new Dictionary<string, string>
        {
            ["gen/Gen.csproj"] = $"""
                <Project Sdk="Microsoft.NET.Sdk">
                  <PropertyGroup>
                    <TargetFramework>net10.0</TargetFramework>
                  </PropertyGroup>
                  <ItemGroup>
                    <Reference Include="Microsoft.CodeAnalysis" HintPath="{Path.Combine(host, "Microsoft.CodeAnalysis.dll")}" />
                    <Reference Include="Microsoft.CodeAnalysis.CSharp" HintPath="{Path.Combine(host, "Microsoft.CodeAnalysis.CSharp.dll")}" />
                  </ItemGroup>
                </Project>
                """,
            ["gen/MarkerGenerator.cs"] = MarkerGenerator("Marker1"),
            ["p/P.csproj"] = """
                <Project Sdk="Microsoft.NET.Sdk">
                  <PropertyGroup>
                    <TargetFramework>net8.0</TargetFramework>
                  </PropertyGroup>
                  <ItemGroup>
                    <Analyzer Include="../gen/bin/Debug/net10.0/Gen.dll" />
                  </ItemGroup>
                </Project>
                """,
            ["p/Caller.cs"] = "internal static class Caller\n{\n    static object[] M() => [typeof(Marker1), typeof(Marker2)];\n}\n",
        }, ["gen/Gen.csproj", "p/P.csproj"]));
        var root = Path.GetDirectoryName(solution)!;
        string At(string relative) => Path.Combine(root, relative.Replace('/', Path.DirectorySeparatorChar));
        // What the base build of the generator's source produced.
        Directory.CreateDirectory(At("gen/bin/Debug/net10.0"));
        Base.EmitAnalyzers(At("gen/bin/Debug/net10.0/Gen.dll"), MarkerGenerator("Marker1"));
        await using var worker = await WorkerProcess.StartAsync();
        await using var edited = await worker.ConnectAsync();
        await using var other = await worker.ConnectAsync();
        await edited.InitializeAsync(root, solution);
        await other.InitializeAsync(root, solution);
        async Task<(string Message, JsonNode? Coverage)> Diagnose(LspClient client)
        {
            var response = await client.RequestAsync("textDocument/diagnostic", new JsonObject
            {
                ["textDocument"] = Wire.Document(Wire.FileUri(At("p/Caller.cs"))),
            }, TestContext.Current.CancellationToken);
            var item = Assert.Single(response["result"]!["items"]!.AsArray())!;
            Assert.Equal("CS0246", (string?)item["code"]);
            return ((string)item["message"]!, WorkerTests.Coverage(client, response));
        }

        // The base's generator makes Marker1 and not Marker2.
        Assert.Contains("Marker2", (await Diagnose(edited)).Message);
        var generator = Wire.FileUri(At("gen/MarkerGenerator.cs"));
        await edited.NotifyAsync("textDocument/didOpen", new JsonObject
        {
            ["textDocument"] = new JsonObject { ["uri"] = generator, ["languageId"] = "csharp", ["version"] = 1, ["text"] = MarkerGenerator("Marker2") },
        });
        // Now Marker2 exists and Marker1 does not.
        var (message, coverage) = await Diagnose(edited);
        Assert.Contains("Marker1", message);
        Assert.Null(coverage);

        // Another session, which edited nothing, still sees the base's.
        Assert.Contains("Marker2", (await Diagnose(other)).Message);

        // A generator that does not compile leaves the base's, and says so.
        await edited.NotifyAsync("textDocument/didChange", new JsonObject
        {
            ["textDocument"] = new JsonObject { ["uri"] = generator, ["version"] = 2 },
            ["contentChanges"] = new JsonArray(new JsonObject { ["text"] = "this does not compile" }),
        });
        (message, coverage) = await Diagnose(edited);
        Assert.Contains("Marker2", message);
        var gap = Assert.Single(coverage!["gaps"]!.AsArray())!;
        Assert.Equal("outside_project", (string?)gap["reason"]);
        Assert.Contains("does not compile", (string?)gap["detail"]);

        // Closing the edit returns the base's generator.
        await edited.NotifyAsync("textDocument/didClose", new JsonObject { ["textDocument"] = Wire.Document(generator) });
        (message, coverage) = await Diagnose(edited);
        Assert.Contains("Marker2", message);
        Assert.Null(coverage);

        // Each compiled image is a folder of the worker's temporary folder while a session loads it.
        string[] Emitted() => Directory.GetDirectories(Path.Combine(Path.GetTempPath(), "crosscut-analyzers"), $"{worker.Id}-*")
            .SelectMany(d => Directory.GetDirectories(d, "emitted-*")).ToArray();
        async Task NoneLeft()
        {
            var deadline = DateTime.UtcNow + TimeSpan.FromSeconds(30);
            while (Emitted().Length > 0 && DateTime.UtcNow < deadline)
                await Task.Delay(100, TestContext.Current.CancellationToken);
            Assert.True(Emitted().Length == 0, string.Join(", ", Emitted()));
        }
        // Ending the editing session drops what it loaded, but Roslyn's generator cache keeps the
        // image it last ran for the consumer until the consumer next runs other generators.
        await edited.DisposeAsync();

        // Many edits keep only the latest image, and closing the session drops it.
        await using (var churn = await worker.ConnectAsync())
        {
            await churn.InitializeAsync(root, solution);
            await churn.NotifyAsync("textDocument/didOpen", new JsonObject
            {
                ["textDocument"] = new JsonObject { ["uri"] = generator, ["languageId"] = "csharp", ["version"] = 1, ["text"] = MarkerGenerator("Marker3") },
            });
            for (var edit = 2; edit < 8; edit++)
            {
                await churn.NotifyAsync("textDocument/didChange", new JsonObject
                {
                    ["textDocument"] = new JsonObject { ["uri"] = generator, ["version"] = edit },
                    ["contentChanges"] = new JsonArray(new JsonObject { ["text"] = MarkerGenerator("Marker" + (edit + 2)) }),
                });
                await churn.RequestAsync("textDocument/diagnostic", new JsonObject
                {
                    ["textDocument"] = Wire.Document(Wire.FileUri(At("p/Caller.cs"))),
                }, TestContext.Current.CancellationToken);
            }
            // Six edits left at most the image in use and one being replaced.
            Assert.InRange(Emitted().Count(d => !d.Contains("copy")), 1, 2);
        }
        // The session's close and the next compilation of the consumer without it (a session
        // that edited nothing) leave no image, whatever the number of edits.
        await other.NotifyAsync("textDocument/didOpen", new JsonObject
        {
            ["textDocument"] = new JsonObject
            {
                ["uri"] = Wire.FileUri(At("p/Caller.cs")),
                ["languageId"] = "csharp",
                ["version"] = 1,
                ["text"] = "internal static class Caller\n{\n    static object[] M() => [typeof(Marker1), typeof(Marker2)];\n}\n// edited\n",
            },
        });
        await other.RequestAsync("textDocument/diagnostic", new JsonObject
        {
            ["textDocument"] = Wire.Document(Wire.FileUri(At("p/Caller.cs"))),
        }, TestContext.Current.CancellationToken);
        await NoneLeft();
    }
}
