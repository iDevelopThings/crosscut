using Microsoft.CodeAnalysis;
using Microsoft.CodeAnalysis.Diagnostics;
using Microsoft.CodeAnalysis.CSharp;
using Microsoft.CodeAnalysis.FindSymbols;
using Microsoft.CodeAnalysis.Rename;
using Microsoft.CodeAnalysis.Text;
using OmniSharp.Extensions.JsonRpc;
using Lsp = OmniSharp.Extensions.LanguageServer.Protocol.Models;
using Location = Microsoft.CodeAnalysis.Location;
using Diagnostic = Microsoft.CodeAnalysis.Diagnostic;
using DiagnosticSeverity = Microsoft.CodeAnalysis.DiagnosticSeverity;

namespace Crosscut.CSharp.Worker;

/// The answers of ADR 0005 §7, each from one fork. Positions are UTF-16, as Roslyn's are.
static class Answers
{
    public static async Task<List<Lsp.Location>> Definition(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        var symbol = await SymbolAt(fork, path, position, gaps, cancel);
        var locations = new List<Lsp.Location>();
        if (symbol is null)
            return locations;
        var solution = fork.Solution;
        var definition = await SymbolFinder.FindSourceDefinitionAsync(symbol, solution, cancel) ?? symbol;
        foreach (var location in definition.Locations.Where(l => l.IsInSource))
        {
            if (await Location(solution, location, cancel) is { } found)
                locations.Add(found);
        }
        return locations;
    }

    public static async Task<List<Lsp.Location>> References(
        Fork fork, string path, Lsp.Position position, bool declarations, List<Gap> gaps, CancellationToken cancel)
    {
        Unplaced(fork, gaps);
        var symbol = await SymbolAt(fork, path, position, gaps, cancel);
        var locations = new List<Lsp.Location>();
        if (symbol is null)
            return locations;
        var solution = fork.Solution;
        // Every project's analyzer and generator failures: a generator that did not run could
        // have produced references anywhere.
        foreach (var project in solution.Projects)
            gaps.AddRange(fork.Base.Analyzers(project).Gaps);
        var found = await SymbolFinder.FindReferencesAsync(symbol, solution, cancel);
        var seen = new HashSet<(SyntaxTree, TextSpan)>();
        var places = new List<Location>();
        foreach (var referenced in found)
        {
            // Definitions and references alike, of the symbol asked and its cascaded ones, as
            // the language server answers.
            if (declarations)
            {
                foreach (var location in referenced.Definition.Locations.Where(l => l.IsInSource))
                {
                    if (seen.Add((location.SourceTree!, location.SourceSpan)))
                        places.Add(location);
                }
            }
            foreach (var reference in referenced.Locations)
            {
                var location = reference.Location;
                if (location.IsInSource && seen.Add((location.SourceTree!, location.SourceSpan)))
                    places.Add(location);
            }
            NotSearched(fork.Base, solution, referenced.Definition, gaps);
        }
        foreach (var place in places)
        {
            if (await Location(solution, place, cancel) is { } location)
                locations.Add(location);
        }
        return locations;
    }

    /// Renaming the symbol at `position` to `newName`, as Roslyn's renamer computes it over
    /// the fork's solution: the text edits of each source file it changes, keyed by `file:`
    /// URI, or null when nothing renameable is there. A name that is not a C# identifier, or a
    /// symbol declared outside the solution's source, is refused. The gaps are those of
    /// `References`: a project that did not load or that the search cannot reach may hold uses
    /// the rename would miss.
    public static async Task<Dictionary<string, List<Lsp.TextEdit>>?> Rename(
        Fork fork, string path, Lsp.Position position, string newName, List<Gap> gaps, CancellationToken cancel)
    {
        var symbol = await SymbolAt(fork, path, position, gaps, cancel);
        if (symbol is null)
            return null;
        var bare = newName.StartsWith('@') ? newName[1..] : newName;
        if (!SyntaxFacts.IsValidIdentifier(bare))
            throw new RpcErrorException(-32602, null!, $"{newName} is not a C# identifier");
        var solution = fork.Solution;
        var definition = await SymbolFinder.FindSourceDefinitionAsync(symbol, solution, cancel) ?? symbol;
        if (!definition.Locations.Any(location => location.IsInSource))
            throw new RpcErrorException(-32602, null!, $"{definition.ToDisplayString()} is not declared in the solution's source");
        foreach (var project in solution.Projects)
            gaps.AddRange(fork.Base.Analyzers(project).Gaps);
        NotSearched(fork.Base, solution, definition, gaps);
        var renamed = await Renamer.RenameSymbolAsync(solution, definition, new SymbolRenameOptions(), newName, cancel);
        var edits = new Dictionary<string, List<Lsp.TextEdit>>(StringComparer.Ordinal);
        // A linked file is a document of each project holding it: its edits once.
        var seen = new HashSet<string>(Uris.PathComparer);
        foreach (var project in renamed.GetChanges(solution).GetProjectChanges())
        {
            foreach (var id in project.GetChangedDocuments(onlyGetDocumentsWithTextChanges: true))
            {
                var before = solution.GetDocument(id)!;
                if (before.FilePath is not { Length: > 0 } file || !Path.IsPathRooted(file) || !seen.Add(Uris.Normal(file)))
                    continue;
                var text = await before.GetTextAsync(cancel);
                var changes = await renamed.GetDocument(id)!.GetTextChangesAsync(before, cancel);
                edits[Uris.FileUri(Uris.Normal(file))] = changes
                    .Select(change => new Lsp.TextEdit
                    {
                        Range = Range(text.Lines.GetLinePositionSpan(change.Span)),
                        NewText = change.NewText ?? "",
                    })
                    .ToList();
            }
        }
        return edits;
    }

    /// Diagnostics of every document at `path` (a linked file is in several projects): the
    /// compiler's with the project's suppressors applied, the project's analyzers, and the
    /// SDK's code-style analyzers the project lacks. Hidden severity is not reported.
    public static async Task<List<Lsp.Diagnostic>> Diagnostics(Fork fork, string path, List<Gap> gaps, CancellationToken cancel)
    {
        var solution = fork.Solution;
        gaps.AddRange(fork.Base.FailedProjects);
        Unplaced(fork, gaps);
        var documents = solution.GetDocumentIdsWithFilePath(path)
            .Select(solution.GetDocument).OfType<Document>().ToList();
        if (documents.Count == 0)
            gaps.Add(Outside(fork, path));
        var items = new List<Lsp.Diagnostic>();
        var seen = new HashSet<(string, TextSpan, string)>();
        foreach (var document in documents)
        {
            var project = document.Project;
            var analyzers = fork.Base.Analyzers(project);
            gaps.AddRange(analyzers.Gaps);
            var model = await document.GetSemanticModelAsync(cancel)
                ?? throw new InvalidOperationException($"{path} has no semantic model");
            var tree = model.SyntaxTree;
            var options = new CompilationWithAnalyzersOptions(project.AnalyzerOptions, onAnalyzerException: null,
                concurrentAnalysis: true, logAnalyzerExecutionTime: false, reportSuppressedDiagnostics: false);
            var analysis = model.Compilation.WithAnalyzers(analyzers.Analyzers, options);
            var syntax = await analysis.GetAnalyzerSyntaxDiagnosticsAsync(tree, cancel);
            var semantic = await analysis.GetAnalyzerSemanticDiagnosticsAsync(model, filterSpan: null, cancel);
            foreach (var diagnostic in syntax.Concat(semantic))
            {
                if (diagnostic.Severity == DiagnosticSeverity.Hidden || diagnostic.IsSuppressed
                    || diagnostic.Location.SourceTree != tree)
                {
                    continue;
                }
                var message = diagnostic.GetMessage();
                if (!seen.Add((diagnostic.Id, diagnostic.Location.SourceSpan, message)))
                    continue;
                items.Add(Diagnostic(diagnostic, message));
            }
        }
        return items;
    }

    public static async Task<string> GeneratedText(Fork fork, Uris.Generated generated, CancellationToken cancel)
    {
        var project = fork.Solution.Projects.FirstOrDefault(p =>
            p.FilePath is not null && Uris.PathComparer.Equals(Uris.Normal(p.FilePath), generated.ProjectPath))
            ?? throw new RpcErrorException(-32602, null!, $"no loaded project is {generated.ProjectPath}");
        foreach (var document in await project.GetSourceGeneratedDocumentsAsync(cancel))
        {
            if (document.HintName == generated.HintName && GeneratorName(document) == generated.Generator)
                return (await document.GetTextAsync(cancel)).ToString();
        }
        throw new RpcErrorException(-32602, null!,
            $"{generated.ProjectPath} has no generated document {generated.HintName} from {generated.Generator}");
    }

    /// What the symbol at `position` is: its declaration as one C# line in a fenced block,
    /// then its documentation comment's summary and returns, as markdown; the range is the
    /// token asked about. Null when no symbol is there.
    public static async Task<Lsp.Hover?> Hover(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        var found = await At(fork, path, position, gaps, cancel);
        if (found is not var (document, offset, symbol) || symbol is null)
            return null;
        var prefix = symbol.Kind switch
        {
            SymbolKind.Local => "(local variable) ",
            SymbolKind.Parameter => "(parameter) ",
            SymbolKind.RangeVariable => "(range variable) ",
            _ => "",
        };
        var markdown = $"```csharp\n{prefix}{symbol.ToDisplayString(Declaration)}\n```";
        if (Documentation(symbol, cancel) is { Length: > 0 } documentation)
            markdown += "\n\n" + documentation;
        var root = await document.GetSyntaxRootAsync(cancel);
        var text = await document.GetTextAsync(cancel);
        var token = root!.FindToken(offset);
        return new Lsp.Hover
        {
            Contents = new Lsp.MarkedStringsOrMarkupContent(new Lsp.MarkupContent
            {
                Kind = Lsp.MarkupKind.Markdown,
                Value = markdown,
            }),
            Range = Range(text.Lines.GetLinePositionSpan(token.Span)),
        };
    }

    /// A declaration as C# writes it, qualified by its containing types and namespaces.
    static readonly SymbolDisplayFormat Declaration = new(
        globalNamespaceStyle: SymbolDisplayGlobalNamespaceStyle.Omitted,
        typeQualificationStyle: SymbolDisplayTypeQualificationStyle.NameAndContainingTypesAndNamespaces,
        genericsOptions: SymbolDisplayGenericsOptions.IncludeTypeParameters
            | SymbolDisplayGenericsOptions.IncludeTypeConstraints
            | SymbolDisplayGenericsOptions.IncludeVariance,
        memberOptions: SymbolDisplayMemberOptions.IncludeAccessibility
            | SymbolDisplayMemberOptions.IncludeModifiers
            | SymbolDisplayMemberOptions.IncludeType
            | SymbolDisplayMemberOptions.IncludeParameters
            | SymbolDisplayMemberOptions.IncludeContainingType
            | SymbolDisplayMemberOptions.IncludeExplicitInterface
            | SymbolDisplayMemberOptions.IncludeConstantValue
            | SymbolDisplayMemberOptions.IncludeRef,
        delegateStyle: SymbolDisplayDelegateStyle.NameAndSignature,
        parameterOptions: SymbolDisplayParameterOptions.IncludeType
            | SymbolDisplayParameterOptions.IncludeName
            | SymbolDisplayParameterOptions.IncludeModifiers
            | SymbolDisplayParameterOptions.IncludeDefaultValue
            | SymbolDisplayParameterOptions.IncludeExtensionThis
            | SymbolDisplayParameterOptions.IncludeOptionalBrackets,
        propertyStyle: SymbolDisplayPropertyStyle.ShowReadWriteDescriptor,
        localOptions: SymbolDisplayLocalOptions.IncludeType
            | SymbolDisplayLocalOptions.IncludeConstantValue
            | SymbolDisplayLocalOptions.IncludeModifiers,
        kindOptions: SymbolDisplayKindOptions.IncludeTypeKeyword
            | SymbolDisplayKindOptions.IncludeNamespaceKeyword,
        miscellaneousOptions: SymbolDisplayMiscellaneousOptions.UseSpecialTypes
            | SymbolDisplayMiscellaneousOptions.EscapeKeywordIdentifiers
            | SymbolDisplayMiscellaneousOptions.IncludeNullableReferenceTypeModifier);

    /// The summary and returns of a symbol's documentation comment, as markdown: a `cref`
    /// becomes its name in code, and whitespace within a paragraph one space.
    static string Documentation(ISymbol symbol, CancellationToken cancel)
    {
        var xml = symbol.GetDocumentationCommentXml(expandIncludes: true, cancellationToken: cancel);
        if (string.IsNullOrWhiteSpace(xml))
            return "";
        System.Xml.Linq.XElement element;
        try
        {
            element = System.Xml.Linq.XElement.Parse(xml);
        }
        catch (System.Xml.XmlException)
        {
            return "";
        }
        string Prose(System.Xml.Linq.XElement? part)
        {
            if (part is null)
                return "";
            var text = string.Concat(part.Nodes().Select(node => node switch
            {
                System.Xml.Linq.XText plain => plain.Value,
                System.Xml.Linq.XElement { Name.LocalName: "see" or "seealso" } see =>
                    $"`{Referenced(see)}`",
                System.Xml.Linq.XElement { Name.LocalName: "paramref" or "typeparamref" } named => $"`{(string?)named.Attribute("name")}`",
                System.Xml.Linq.XElement { Name.LocalName: "c" } code => $"`{code.Value}`",
                System.Xml.Linq.XElement other => other.Value,
                _ => "",
            }));
            return System.Text.RegularExpressions.Regex.Replace(text, @"\s+", " ").Trim();
        }
        static string Referenced(System.Xml.Linq.XElement see) =>
            (string?)see.Attribute("cref") is { } cref ? cref[(cref.IndexOf(':') + 1)..]
            : (string?)see.Attribute("langword") ?? see.Value;
        var summary = Prose(element.Element("summary"));
        var returns = Prose(element.Element("returns"));
        return returns.Length == 0 ? summary : $"{summary}\n\nReturns: {returns}".Trim();
    }

    /// The implementations of the interface, abstract or virtual member or type at
    /// `position`: the types implementing an interface, the classes deriving from a class, and
    /// the members implementing an interface member or overriding a member, transitively.
    /// Abstract members are left out, since none of them is a body that runs. Gaps as for
    /// `References`.
    public static async Task<List<Lsp.Location>> Implementations(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        var symbol = await SymbolAt(fork, path, position, gaps, cancel);
        var locations = new List<Lsp.Location>();
        if (symbol is null)
            return locations;
        var solution = fork.Solution;
        foreach (var project in solution.Projects)
            gaps.AddRange(fork.Base.Analyzers(project).Gaps);
        var definition = (await SymbolFinder.FindSourceDefinitionAsync(symbol, solution, cancel) ?? symbol).OriginalDefinition;
        var found = new List<ISymbol>();
        switch (definition)
        {
            case INamedTypeSymbol { TypeKind: TypeKind.Interface } type:
                found.AddRange(await SymbolFinder.FindImplementationsAsync(type, solution, transitive: true, cancellationToken: cancel));
                break;
            case INamedTypeSymbol { TypeKind: TypeKind.Class, IsSealed: false } type:
                found.AddRange(await SymbolFinder.FindDerivedClassesAsync(type, solution, transitive: true, cancellationToken: cancel));
                break;
            case IMethodSymbol or IPropertySymbol or IEventSymbol when definition.ContainingType?.TypeKind == TypeKind.Interface:
                foreach (var implementation in await SymbolFinder.FindImplementationsAsync(definition, solution, cancellationToken: cancel))
                {
                    found.Add(implementation);
                    found.AddRange(await SymbolFinder.FindOverridesAsync(implementation, solution, cancellationToken: cancel));
                }
                break;
            case IMethodSymbol or IPropertySymbol or IEventSymbol when definition.IsAbstract || definition.IsVirtual || definition.IsOverride:
                found.AddRange(await SymbolFinder.FindOverridesAsync(definition, solution, cancellationToken: cancel));
                break;
        }
        NotSearched(fork.Base, solution, definition, gaps);
        var members = found
            .Where(s => s is INamedTypeSymbol || !s.IsAbstract)
            .Distinct(SymbolEqualityComparer.Default);
        foreach (var member in members)
        {
            foreach (var location in member!.Locations.Where(l => l.IsInSource))
            {
                if (await Location(solution, location, cancel) is { } place)
                    locations.Add(place);
            }
        }
        return locations;
    }

    /// The method, property or event at `position`, at its source declaration, as one call
    /// hierarchy item; none when the symbol there is not one or is declared outside the
    /// solution's source.
    public static async Task<List<Lsp.CallHierarchyItem>> PrepareCalls(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        var items = new List<Lsp.CallHierarchyItem>();
        if (await Callable(fork, path, position, gaps, cancel) is { } symbol
            && await Item(fork.Solution, symbol, cancel) is { } item)
        {
            items.Add(item);
        }
        return items;
    }

    /// The direct callers of the item, each with the places in it that name the item: a call
    /// through an interface or a base member the item implements or overrides is the caller
    /// of that member, not of this one. Gaps as for `References`.
    public static async Task<List<Lsp.CallHierarchyIncomingCall>> IncomingCalls(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        var calls = new List<Lsp.CallHierarchyIncomingCall>();
        if (await Callable(fork, path, position, gaps, cancel) is not { } symbol)
            return calls;
        var solution = fork.Solution;
        foreach (var project in solution.Projects)
            gaps.AddRange(fork.Base.Analyzers(project).Gaps);
        NotSearched(fork.Base, solution, symbol, gaps);
        foreach (var caller in await SymbolFinder.FindCallersAsync(symbol, solution, cancel))
        {
            if (!caller.IsDirect || await Item(solution, caller.CallingSymbol, cancel) is not { } from)
                continue;
            var ranges = new List<Lsp.Range>();
            foreach (var location in caller.Locations.Where(l => l.IsInSource))
            {
                if (await Location(solution, location, cancel) is { } place)
                    ranges.Add(place.Range);
            }
            calls.Add(new Lsp.CallHierarchyIncomingCall { From = from, FromRanges = new Lsp.Container<Lsp.Range>(ranges) });
        }
        return calls;
    }

    /// The methods and constructors the item's bodies call, each with the names that call
    /// it. A callee declared outside the solution's source has no item, so it is a gap that
    /// names it rather than a call.
    public static async Task<List<Lsp.CallHierarchyOutgoingCall>> OutgoingCalls(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        var calls = new List<Lsp.CallHierarchyOutgoingCall>();
        if (await Callable(fork, path, position, gaps, cancel) is not { } symbol)
            return calls;
        var solution = fork.Solution;
        var sites = new Dictionary<ISymbol, List<Location>>(SymbolEqualityComparer.Default);
        var order = new List<ISymbol>();
        foreach (var reference in symbol.DeclaringSyntaxReferences)
        {
            if (solution.GetDocument(reference.SyntaxTree) is not { } document)
                continue;
            var model = await document.GetSemanticModelAsync(cancel);
            var node = await reference.GetSyntaxAsync(cancel);
            foreach (var call in node.DescendantNodes())
            {
                var (target, name) = call switch
                {
                    Microsoft.CodeAnalysis.CSharp.Syntax.InvocationExpressionSyntax invocation =>
                        (model!.GetSymbolInfo(invocation, cancel).Symbol, NameOf(invocation.Expression)),
                    Microsoft.CodeAnalysis.CSharp.Syntax.ObjectCreationExpressionSyntax creation =>
                        (model!.GetSymbolInfo(creation, cancel).Symbol, (SyntaxNode)creation.Type),
                    Microsoft.CodeAnalysis.CSharp.Syntax.ImplicitObjectCreationExpressionSyntax creation =>
                        (model!.GetSymbolInfo(creation, cancel).Symbol, creation),
                    _ => (null, null),
                };
                if (target is not IMethodSymbol { MethodKind: not MethodKind.DelegateInvoke } method || name is null)
                    continue;
                var callee = (method.ReducedFrom ?? method).OriginalDefinition;
                if (!sites.TryGetValue(callee, out var places))
                {
                    sites[callee] = places = [];
                    order.Add(callee);
                }
                places.Add(name.GetLocation());
            }
        }
        var outside = new List<string>();
        foreach (var callee in order)
        {
            if (await Item(solution, callee, cancel) is not { } to)
            {
                outside.Add(callee.ToDisplayString());
                continue;
            }
            var ranges = new List<Lsp.Range>();
            foreach (var place in sites[callee])
            {
                if (await Location(solution, place, cancel) is { } location)
                    ranges.Add(location.Range);
            }
            calls.Add(new Lsp.CallHierarchyOutgoingCall { To = to, FromRanges = new Lsp.Container<Lsp.Range>(ranges) });
        }
        if (outside.Count > 0)
        {
            gaps.Add(new Gap(Gap.Other, path,
                $"calls to {outside.Count} methods declared outside the solution's source are not listed: {string.Join(", ", outside)}"));
        }
        return calls;
    }

    /// The name a call names its callee by: the member of `a.B()`, else the expression.
    static SyntaxNode NameOf(Microsoft.CodeAnalysis.CSharp.Syntax.ExpressionSyntax expression) => expression switch
    {
        Microsoft.CodeAnalysis.CSharp.Syntax.MemberAccessExpressionSyntax access => access.Name,
        Microsoft.CodeAnalysis.CSharp.Syntax.MemberBindingExpressionSyntax binding => binding.Name,
        _ => expression,
    };

    /// The method, property or event at `position`, at its source definition.
    static async Task<ISymbol?> Callable(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        var symbol = await SymbolAt(fork, path, position, gaps, cancel);
        if (symbol is null)
            return null;
        var definition = (await SymbolFinder.FindSourceDefinitionAsync(symbol, fork.Solution, cancel) ?? symbol).OriginalDefinition;
        return definition is IMethodSymbol or IPropertySymbol or IEventSymbol
            && definition.Locations.Any(location => location.IsInSource)
            ? definition
            : null;
    }

    /// A call hierarchy item: the symbol's name at its first source declaration, its whole
    /// declaration as the range, and its container as the detail. None for a symbol declared
    /// outside the solution's source.
    static async Task<Lsp.CallHierarchyItem?> Item(Solution solution, ISymbol symbol, CancellationToken cancel)
    {
        var name = symbol.Locations.FirstOrDefault(location => location.IsInSource);
        if (name is null || await Location(solution, name, cancel) is not { } selection)
            return null;
        var whole = symbol.DeclaringSyntaxReferences.FirstOrDefault(reference => reference.SyntaxTree == name.SourceTree);
        var range = whole is not null
            && await Location(solution, Microsoft.CodeAnalysis.Location.Create(whole.SyntaxTree, whole.Span), cancel) is { } declared
            ? declared.Range
            : selection.Range;
        return new Lsp.CallHierarchyItem
        {
            Name = symbol is IMethodSymbol { MethodKind: MethodKind.Constructor or MethodKind.StaticConstructor }
                ? symbol.ContainingType.Name
                : symbol.Name,
            Kind = symbol switch
            {
                IMethodSymbol { MethodKind: MethodKind.Constructor or MethodKind.StaticConstructor } => Lsp.SymbolKind.Constructor,
                IMethodSymbol { MethodKind: MethodKind.LocalFunction } => Lsp.SymbolKind.Function,
                IPropertySymbol => Lsp.SymbolKind.Property,
                IEventSymbol => Lsp.SymbolKind.Event,
                _ => Lsp.SymbolKind.Method,
            },
            Detail = symbol.ContainingType?.ToDisplayString(),
            Uri = selection.Uri,
            Range = range,
            SelectionRange = selection.Range,
        };
    }

    /// The document at `path` and the symbol at `position` in it. A file no loaded project
    /// holds is a gap, as is a project that did not load or whose analyzers or generators
    /// did not, since either could have changed the answer.
    static async Task<ISymbol?> SymbolAt(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel) =>
        await At(fork, path, position, gaps, cancel) is var (_, _, symbol) ? symbol : null;

    /// As `SymbolAt`, with the document and the offset; null when no loaded project holds the
    /// file.
    static async Task<(Document Document, int Offset, ISymbol? Symbol)?> At(
        Fork fork, string path, Lsp.Position position, List<Gap> gaps, CancellationToken cancel)
    {
        gaps.AddRange(fork.Base.FailedProjects);
        var document = Owner(fork.Solution, path);
        if (document is null)
        {
            gaps.Add(Outside(fork, path));
            return null;
        }
        gaps.AddRange(fork.Base.Analyzers(document.Project).Gaps);
        var text = await document.GetTextAsync(cancel);
        var offset = Offset(text, position);
        return (document, offset, await SymbolFinder.FindSymbolAtPositionAsync(document, offset, cancel));
    }

    /// The document at `path` a position is read in. A linked file is a document of several
    /// projects; the one answering is the project whose directory holds the file most
    /// deeply, as the file's own project, then the first by project path, so the choice never
    /// depends on the order the solution lists its projects.
    static Document? Owner(Solution solution, string path) =>
        solution.GetDocumentIdsWithFilePath(path)
            .Select(solution.GetDocument)
            .OfType<Document>()
            .OrderByDescending(document => Holds(document.Project, path))
            .ThenBy(document => document.Project.FilePath, StringComparer.Ordinal)
            .FirstOrDefault();

    /// The length of the project's directory if it holds `path`, else -1.
    static int Holds(Project project, string path)
    {
        var directory = Path.GetDirectoryName(project.FilePath);
        return directory is not null && path.StartsWith(directory + Path.DirectorySeparatorChar, Uris.PathComparison)
            ? directory.Length
            : -1;
    }

    const int UnplacedListed = 8;

    /// Additional files the view added that no project took, since none holds a file of
    /// their extension in their directory: a generator reading them would have changed the
    /// answer. The first few by path, then a count.
    static void Unplaced(Fork fork, List<Gap> gaps)
    {
        var files = fork.Outside
            .Where(p => !p.EndsWith(".cs", StringComparison.OrdinalIgnoreCase))
            .Order(StringComparer.Ordinal)
            .ToList();
        foreach (var file in files.Take(UnplacedListed))
        {
            gaps.Add(new Gap(Gap.OutsideProject, file,
                "an added additional file no project took: none holds a file of its extension in its directory, so no generator reads it"));
        }
        if (files.Count > UnplacedListed)
        {
            gaps.Add(new Gap(Gap.OutsideProject, null,
                $"{files.Count - UnplacedListed} more added additional files no project took"));
        }
    }

    static Gap Outside(Fork fork, string path) => new(Gap.OutsideProject, path,
        fork.Outside.Contains(path)
            ? "no loaded project contains the file"
            : "the file is not a document of any loaded project");

    /// Projects that reference the definition's assembly as a built file rather than as a
    /// project: the search does not reach them, as the compiler does not (ADR 0005 §8).
    static void NotSearched(Base loaded, Solution solution, ISymbol definition, List<Gap> gaps)
    {
        if (!VisibleOutsideItsAssembly(definition))
            return;
        var graph = solution.GetProjectDependencyGraph();
        foreach (var tree in definition.Locations.Where(l => l.IsInSource).Select(l => l.SourceTree!).Distinct())
        {
            var defining = solution.GetDocument(tree)?.Project;
            if (defining is null)
                continue;
            var dependents = graph.GetProjectsThatTransitivelyDependOnThisProject(defining.Id);
            foreach (var (id, built) in loaded.BuiltFiles[defining.AssemblyName + ".dll"])
            {
                var project = solution.GetProject(id);
                if (id == defining.Id || dependents.Contains(id) || project?.FilePath is null)
                    continue;
                gaps.Add(new Gap(Gap.NotSearched, Uris.Normal(project.FilePath),
                    $"{project.Name} references {defining.Name} as the built file {built}, not as a project, so the search did not reach it"));
            }
        }
    }

    static bool VisibleOutsideItsAssembly(ISymbol symbol)
    {
        if (symbol.Kind is SymbolKind.Local or SymbolKind.Parameter or SymbolKind.RangeVariable
            or SymbolKind.Label or SymbolKind.TypeParameter or SymbolKind.Preprocessing or SymbolKind.Discard)
        {
            return false;
        }
        for (var current = symbol; current is not null and not INamespaceSymbol; current = current.ContainingSymbol)
        {
            if (current.DeclaredAccessibility is Accessibility.Private)
                return false;
        }
        return true;
    }

    /// An LSP location: a `file:` URI, or a generated-document URI for generated code.
    static async Task<Lsp.Location?> Location(Solution solution, Location location, CancellationToken cancel)
    {
        var tree = location.SourceTree!;
        var span = location.GetLineSpan();
        string? uri;
        var id = solution.GetDocumentId(tree);
        var generated = id is null || solution.GetDocument(id) is not null ? null
            : await solution.GetSourceGeneratedDocumentAsync(id, cancel);
        if (generated is not null)
        {
            var project = generated.Project.FilePath;
            if (project is null)
                return null;
            uri = Uris.GeneratedUri(Uris.Normal(project), GeneratorName(generated), generated.HintName);
        }
        else if (tree.FilePath is { Length: > 0 } file && Path.IsPathRooted(file))
        {
            uri = Uris.FileUri(Uris.Normal(file));
        }
        else
        {
            return null;
        }
        return new Lsp.Location { Uri = Serializer.Uri(uri), Range = Range(span) };
    }

    /// The generator's assembly-qualified type name, `Type, Assembly`. Roslyn names a
    /// generated tree `<base>/<assembly>/<type>/<hint>` and makes nothing else about the
    /// generator public.
    static string GeneratorName(SourceGeneratedDocument document)
    {
        var path = document.FilePath ?? "";
        var hint = document.HintName.Replace('/', Path.DirectorySeparatorChar);
        var directory = path.EndsWith(hint, StringComparison.Ordinal) ? path[..^hint.Length].TrimEnd(Path.DirectorySeparatorChar, '/') : Path.GetDirectoryName(path) ?? "";
        var type = Path.GetFileName(directory);
        var assembly = Path.GetFileName(Path.GetDirectoryName(directory) ?? "");
        return $"{type}, {assembly}";
    }

    static Lsp.Diagnostic Diagnostic(Diagnostic diagnostic, string message)
    {
        var tags = new List<Lsp.DiagnosticTag>();
        if (diagnostic.Descriptor.CustomTags.Contains(WellKnownDiagnosticTags.Unnecessary))
            tags.Add(Lsp.DiagnosticTag.Unnecessary);
        if (diagnostic.Id is "CS0612" or "CS0618" or "CS0619")
            tags.Add(Lsp.DiagnosticTag.Deprecated);
        return new Lsp.Diagnostic
        {
            Range = Range(diagnostic.Location.GetLineSpan()),
            Severity = diagnostic.Severity switch
            {
                DiagnosticSeverity.Error => Lsp.DiagnosticSeverity.Error,
                DiagnosticSeverity.Warning => Lsp.DiagnosticSeverity.Warning,
                _ => Lsp.DiagnosticSeverity.Information,
            },
            Code = diagnostic.Id,
            Source = "csharp",
            Message = message,
            CodeDescription = diagnostic.Descriptor.HelpLinkUri is { Length: > 0 } help
                && System.Uri.TryCreate(help, UriKind.Absolute, out var href)
                ? new Lsp.CodeDescription { Href = href }
                : null,
            Tags = tags.Count > 0 ? new Lsp.Container<Lsp.DiagnosticTag>(tags) : null,
        };
    }

    static Lsp.Range Range(LinePositionSpan span) => new(
        span.Start.Line, span.Start.Character, span.End.Line, span.End.Character);

    static Lsp.Range Range(FileLinePositionSpan span) => new(
        span.StartLinePosition.Line, span.StartLinePosition.Character,
        span.EndLinePosition.Line, span.EndLinePosition.Character);

    /// The offset of an LSP position in `text`. As LSP says, a character past the end of its
    /// line means the line's end; a line past the last means the end of the text.
    public static int Offset(SourceText text, Lsp.Position position)
    {
        var line = Math.Max(position.Line, 0);
        if (line >= text.Lines.Count)
            return text.Length;
        var span = text.Lines[line].Span;
        return span.Start + Math.Clamp(position.Character, 0, span.Length);
    }
}
