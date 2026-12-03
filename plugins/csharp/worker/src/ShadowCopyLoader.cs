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

    /// Writes an analyzer assembly a session compiled to a folder of its own and returns its
    /// path. The assembly's dependencies are those its original location holds.
    public string Emitted(string original, byte[] image)
    {
        var folder = Path.Combine(root, "emitted-" + Convert.ToHexString(System.Security.Cryptography.SHA256.HashData(image))[..16]);
        var path = Path.Combine(folder, Path.GetFileName(original));
        if (!File.Exists(path))
        {
            Directory.CreateDirectory(folder);
            File.WriteAllBytes(path, image);
        }
        AddDependencyLocation(original);
        return path;
    }

    public void AddDependencyLocation(string fullPath) =>
        dependencyFolders.TryAdd(Path.GetDirectoryName(Path.GetFullPath(fullPath))!, 0);

    public Assembly LoadFromPath(string fullPath) =>
        ContextOf(Path.GetDirectoryName(Path.GetFullPath(fullPath))!).LoadCopy(fullPath);

    Context ContextOf(string folder) => contexts.GetOrAdd(folder,
        f => new Context(this, f, Path.Combine(root, Interlocked.Increment(ref folders).ToString())));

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

    sealed class Context(ShadowCopyLoader loader, string folder, string copies) : AssemblyLoadContext($"analyzers in {folder}")
    {
        readonly object gate = new();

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
