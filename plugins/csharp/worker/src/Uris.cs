using System.Text;

namespace Crosscut.CSharp.Worker;

/// File paths as the client spells them, `file:` URIs and the generated-document URIs of
/// ADR 0005 §8.
static class Uris
{
    /// Paths compare as the file system does: without regard to case on Windows.
    public static readonly StringComparer PathComparer =
        OperatingSystem.IsWindows() ? StringComparer.OrdinalIgnoreCase : StringComparer.Ordinal;

    public static readonly StringComparison PathComparison =
        OperatingSystem.IsWindows() ? StringComparison.OrdinalIgnoreCase : StringComparison.Ordinal;

    public const string GeneratedScheme = "crosscut-generated";

    /// A `file:` URI encoded as the client encodes one (`crosscut_lsp::file_uri`).
    public static string FileUri(string path)
    {
        var text = path.Replace('\\', '/');
        var builder = new StringBuilder("file://");
        if (!text.StartsWith('/'))
            builder.Append('/');
        AppendEncoded(builder, text, keep: c => IsUnreserved(c) || c is '/' or ':');
        return builder.ToString();
    }

    /// The absolute path a `file:` URI names, or null for another scheme or a malformed one.
    public static string? FilePath(string uri)
    {
        var colon = uri.IndexOf(':');
        if (colon < 0 || !uri[..colon].Equals("file", StringComparison.OrdinalIgnoreCase))
            return null;
        var rest = uri[(colon + 1)..];
        if (!rest.StartsWith("//", StringComparison.Ordinal))
            return null;
        rest = rest[2..];
        var slash = rest.IndexOf('/');
        var authority = slash < 0 ? rest : rest[..slash];
        var path = Decode(slash < 0 ? "" : rest[slash..]);
        if (path is null)
            return null;
        if (authority.Length > 0 && !authority.Equals("localhost", StringComparison.OrdinalIgnoreCase))
            return Normal($@"\\{authority}{path.Replace('/', '\\')}");
        if (path.Length >= 3 && path[0] == '/' && char.IsAsciiLetter(path[1]) && path[2] == ':')
            path = path[1..];
        return Normal(path);
    }

    /// The full, normalized form of a path, so equal files compare equal.
    public static string Normal(string path) =>
        Path.GetFullPath(OperatingSystem.IsWindows() ? path.Replace('/', '\\') : path);

    /// `crosscut-generated:/<project>?generator=<type>&hint=<name>`: the project file's server
    /// path encoded as a `file:` URI's path is, then the generator's assembly-qualified type
    /// name and the hint name, each percent-encoded as a query component.
    public static string GeneratedUri(string projectPath, string generator, string hintName)
    {
        var builder = new StringBuilder(GeneratedScheme).Append(':');
        var text = projectPath.Replace('\\', '/');
        if (!text.StartsWith('/'))
            builder.Append('/');
        AppendEncoded(builder, text, keep: c => IsUnreserved(c) || c is '/' or ':');
        builder.Append("?generator=");
        AppendEncoded(builder, generator, keep: IsUnreserved);
        builder.Append("&hint=");
        AppendEncoded(builder, hintName, keep: IsUnreserved);
        return builder.ToString();
    }

    public readonly record struct Generated(string ProjectPath, string Generator, string HintName);

    /// The parts of a generated-document URI, or null if it is not one.
    public static Generated? ParseGenerated(string uri)
    {
        var prefix = GeneratedScheme + ":";
        if (!uri.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
            return null;
        var rest = uri[prefix.Length..];
        var question = rest.IndexOf('?');
        if (question < 0)
            return null;
        var path = Decode(rest[..question]);
        if (path is null)
            return null;
        if (path.Length >= 3 && path[0] == '/' && char.IsAsciiLetter(path[1]) && path[2] == ':')
            path = path[1..];
        string? generator = null, hint = null;
        foreach (var pair in rest[(question + 1)..].Split('&'))
        {
            var equals = pair.IndexOf('=');
            if (equals < 0)
                return null;
            var value = Decode(pair[(equals + 1)..]);
            switch (pair[..equals])
            {
                case "generator": generator = value; break;
                case "hint": hint = value; break;
            }
        }
        return generator is null || hint is null ? null : new Generated(Normal(path), generator, hint);
    }

    static bool IsUnreserved(char c) => char.IsAsciiLetterOrDigit(c) || c is '-' or '.' or '_' or '~';

    static void AppendEncoded(StringBuilder builder, string text, Func<char, bool> keep)
    {
        foreach (var b in Encoding.UTF8.GetBytes(text))
        {
            var c = (char)b;
            if (b < 0x80 && keep(c))
                builder.Append(c);
            else
                builder.Append('%').Append(b.ToString("X2"));
        }
    }

    static string? Decode(string text)
    {
        var bytes = new List<byte>(text.Length);
        for (var i = 0; i < text.Length; i++)
        {
            if (text[i] != '%')
            {
                var end = text.IndexOf('%', i);
                if (end < 0)
                    end = text.Length;
                bytes.AddRange(Encoding.UTF8.GetBytes(text[i..end]));
                i = end - 1;
                continue;
            }
            if (i + 2 >= text.Length || !byte.TryParse(text.AsSpan(i + 1, 2), System.Globalization.NumberStyles.HexNumber, null, out var b))
                return null;
            bytes.Add(b);
            i += 2;
        }
        try
        {
            return new UTF8Encoding(false, throwOnInvalidBytes: true).GetString(bytes.ToArray());
        }
        catch (DecoderFallbackException)
        {
            return null;
        }
    }
}
