using System.Collections.Concurrent;
using System.Reflection;
using System.Runtime.Loader;
using Microsoft.CodeAnalysis;

namespace Crosscut.CSharp.Worker;

/// Loads analyzer and generator assemblies from copies, so the files a project names stay
/// free for a build to overwrite while the worker runs. An assembly loaded from its own path
/// stays locked until the process exits, which kept a game's engine build from replacing the
/// generator the game's projects name in the engine's output.
///
/// Each folder of analyzers gets its own load context and its own copy folder, beneath one
/// folder per worker process in the temporary directory. An assembly the process itself
/// holds (Roslyn, the runtime) resolves to the process's, so analyzer types are the host's.
/// A copy is taken once, when first loaded: a rebuilt analyzer takes effect when the worker
/// restarts. A dependency another analyzer reference names resolves from its
/// own folder's context, copied the same way.
///
/// Written against Roslyn 5.12.0, whose own non-locking loader is internal.
sealed class ShadowCopyLoader : IAnalyzerAssemblyLoader
{
    readonly string root;
    readonly ConcurrentDictionary<string, Context> contexts = new(Uris.PathComparer);
    readonly ConcurrentDictionary<string, byte> dependencyFolders = new(Uris.PathComparer);
    int folders;

    public ShadowCopyLoader()
    {
        var parent = Path.Combine(Path.GetTempPath(), "crosscut-analyzers");
        Directory.CreateDirectory(parent);
        // A folder another worker still loads from is locked and stays; the rest are left
        // over from workers that have exited.
        foreach (var stale in Directory.GetDirectories(parent))
        {
            try
            {
                Directory.Delete(stale, recursive: true);
            }
            catch (Exception)
            {
                // In use by a running worker.
            }
        }
        root = Path.Combine(parent, $"{Environment.ProcessId}-{Guid.NewGuid():N}");
        Directory.CreateDirectory(root);
    }

    // The images sessions compiled: what each folder holds and how many references to it are
    // alive. Held only while a session still loads the image.
    const string EmittedPrefix = "emitted-";
    readonly object emittedGate = new();
    readonly Dictionary<string, (string Folder, int References)> emittedByContent = new();
    readonly Dictionary<string, string> emittedContent = new(Uris.PathComparer);
    int emittedFolders;

    /// Writes an analyzer assembly a session compiled to a folder of its own and returns its
    /// path. The assembly's dependencies are those its original location holds. Each call is
    /// paired with a <see cref="Release" /> of the path; the same image shares one folder.
    public string Emitted(string original, byte[] image)
    {
        var name = Path.GetFileName(original);
        var content = Convert.ToHexString(System.Security.Cryptography.SHA256.HashData(image)) + "|" + name;
        string folder;
        lock (emittedGate)
        {
            if (emittedByContent.TryGetValue(content, out var held))
            {
                folder = held.Folder;
                emittedByContent[content] = (folder, held.References + 1);
            }
            else
            {
                folder = Path.Combine(root, EmittedPrefix + (++emittedFolders));
                Directory.CreateDirectory(folder);
                File.WriteAllBytes(Path.Combine(folder, name), image);
                emittedByContent[content] = (folder, 1);
                emittedContent[folder] = content;
            }
        }
        AddDependencyLocation(original);
        return Path.Combine(folder, name);
    }

    /// Ends one use of an image <see cref="Emitted" /> returned. When no use is left its
    /// load context is unloaded and its folders deleted, once the runtime lets go of the files.
    public void Release(string path)
    {
        var folder = Path.GetDirectoryName(path)!;
        lock (emittedGate)
        {
            if (!emittedContent.TryGetValue(folder, out var content))
                return;
            var held = emittedByContent[content];
            if (held.References > 1)
            {
                emittedByContent[content] = (folder, held.References - 1);
                return;
            }
            emittedByContent.Remove(content);
            emittedContent.Remove(folder);
        }
        var gone = new List<string> { folder };
        if (contexts.TryRemove(folder, out var context))
        {
            gone.Add(context.Copies);
            context.Unload();
        }
        _ = Task.Run(async () =>
        {
            // The files stay locked until the collected context is finalized.
            for (var attempt = 0; attempt < 40 && gone.Any(Directory.Exists); attempt++)
            {
                GC.Collect();
                GC.WaitForPendingFinalizers();
                foreach (var directory in gone)
                {
                    try
                    {
                        Directory.Delete(directory, recursive: true);
                    }
                    catch (Exception)
                    {
                        // Held for a moment longer, or already gone.
                    }
                }
                await Task.Delay(250).ConfigureAwait(false);
            }
        });
    }

    public void AddDependencyLocation(string fullPath) =>
        dependencyFolders.TryAdd(Path.GetDirectoryName(Path.GetFullPath(fullPath))!, 0);

    public Assembly LoadFromPath(string fullPath) =>
        ContextOf(Path.GetDirectoryName(Path.GetFullPath(fullPath))!).LoadCopy(fullPath);

    // A session's emitted image unloads when its last use ends; the base's analyzers stay
    // for the life of the worker.
    Context ContextOf(string folder)
    {
        var emitted = Path.GetFileName(folder).StartsWith(EmittedPrefix, StringComparison.Ordinal)
            && Uris.PathComparer.Equals(Path.GetDirectoryName(folder), root);
        return contexts.GetOrAdd(folder, f => new Context(this, f,
            Path.Combine(root, (emitted ? "emitted-copy-" : "") + Interlocked.Increment(ref folders)), emitted));
    }

    /// A dependency of an analyzer in `asking`, found in another folder a reference named.
    Assembly? FromDependencyFolders(string asking, AssemblyName name)
    {
        foreach (var folder in dependencyFolders.Keys)
        {
            if (Uris.PathComparer.Equals(folder, asking))
                continue;
            if (Context.Candidate(folder, name) is { } candidate && File.Exists(candidate))
                return ContextOf(folder).LoadCopy(candidate);
        }
        return null;
    }

    /// The assemblies the runtime itself provides, by simple name.
    static readonly HashSet<string> Platform =
        ((string?)AppContext.GetData("TRUSTED_PLATFORM_ASSEMBLIES") ?? "")
        .Split(Path.PathSeparator, StringSplitOptions.RemoveEmptyEntries)
        .Select(Path.GetFileNameWithoutExtension)
        .OfType<string>()
        .ToHashSet(StringComparer.OrdinalIgnoreCase);

    sealed class Context(ShadowCopyLoader loader, string folder, string copies, bool collectible)
        : AssemblyLoadContext($"analyzers in {folder}", collectible)
    {
        readonly object gate = new();

        public string Copies => copies;

        public Assembly LoadCopy(string path)
        {
            var relative = Path.GetRelativePath(folder, Path.GetFullPath(path));
            var copy = Path.Combine(copies, relative);
            lock (gate)
            {
                if (!File.Exists(copy))
                {
                    Directory.CreateDirectory(Path.GetDirectoryName(copy)!);
                    File.Copy(path, copy);
                }
            }
            return LoadFromAssemblyPath(copy);
        }

        public static string? Candidate(string folder, AssemblyName name)
        {
            if (name.Name is null)
                return null;
            var file = name.Name + ".dll";
            return string.IsNullOrEmpty(name.CultureName)
                ? Path.Combine(folder, file)
                : Path.Combine(folder, name.CultureName, file);
        }

        protected override Assembly? Load(AssemblyName name)
        {
            // The host's own assemblies and the runtime's resolve to the process's.
            if (name.Name is null
                || Platform.Contains(name.Name)
                || Default.Assemblies.Any(a => string.Equals(a.GetName().Name, name.Name, StringComparison.OrdinalIgnoreCase)))
                return null;
            var candidate = Candidate(folder, name)!;
            return File.Exists(candidate)
                ? LoadCopy(candidate)
                : loader.FromDependencyFolders(folder, name);
        }
    }
}
