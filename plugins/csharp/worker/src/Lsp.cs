using System.Runtime.CompilerServices;
using Microsoft.Extensions.Logging;
using Newtonsoft.Json;
using Newtonsoft.Json.Serialization;
using OmniSharp.Extensions.JsonRpc;
using OmniSharp.Extensions.LanguageServer.Protocol;
using OmniSharp.Extensions.LanguageServer.Protocol.Serialization;

namespace Crosscut.CSharp.Worker;

// The configuration that makes OmniSharp's language server serve ADR 0005 without a fork.
// README.md says why each piece is needed.

/// Every handler runs as a parallel request, so the scheduler never makes a message wait for
/// the requests in flight, nor cancels them with ContentModified: it does both only where
/// the process type switches from parallel to serial. Messages still start in arrival order,
/// which is what the session's fork chain relies on.
sealed class AlwaysParallel : IRequestProcessIdentifier
{
    public RequestProcessType Identify(IHandlerDescriptor descriptor) => RequestProcessType.Parallel;
}

/// Tells a request's handler its JSON-RPC id, so it can send `$/crosscut/coverage` for it,
/// and counts the requests in flight, which warming yields to. OmniSharp applies the inbound
/// strategy around the routing of each message, in the async flow that runs its handler.
sealed class RequestTracking(Worker worker) : IActivityTracingStrategy
{
    static readonly AsyncLocal<object?> current = new();

    /// The id of the request whose handler is running, as the client sent it.
    public static object? CurrentRequest => current.Value;

    public IDisposable? ApplyInbound(ITraceData data)
    {
        if (data is not OmniSharp.Extensions.JsonRpc.Server.Request request)
            return null;
        current.Value = request.Id;
        return worker.Request();
    }

    public void ApplyOutgoing(ITraceData data) { }
}

/// OmniSharp's serializer with URIs kept as spelled. Its own converter re-encodes a URI on
/// the way out: it lower-cases a drive letter and percent-encodes a generated-document
/// URI's `=` and `&`, which would break the grammar of ADR 0005 §8. This one writes the
/// string a URI was read from or made with, and reads keep the client's spelling.
sealed class Serializer : LspSerializer
{
    static readonly ConditionalWeakTable<DocumentUri, string> spellings = new();

    /// A URI that serializes as exactly `text`.
    public static DocumentUri Uri(string text)
    {
        var uri = DocumentUri.From(text);
        spellings.AddOrUpdate(uri, text);
        return uri;
    }

    /// The string `uri` was read from or made with.
    public static string Spelling(DocumentUri uri) =>
        spellings.TryGetValue(uri, out var text) ? text : uri.ToString();

    public Serializer() => KeepSpellings();

    /// Puts the converter in place. OmniSharp replaces the contract resolvers when it reads
    /// the client's capabilities, so the session calls this again after that.
    public void KeepSpellings()
    {
        if (Settings.ContractResolver is not Resolver)
            Settings.ContractResolver = new Resolver(Settings.ContractResolver!);
        if (JsonSerializer.ContractResolver is not Resolver)
            JsonSerializer.ContractResolver = new Resolver(JsonSerializer.ContractResolver);
    }

    /// `DocumentUri` names its converter with an attribute, which Newtonsoft prefers to the
    /// settings' converters, so the converter is replaced on the type's contract.
    sealed class Resolver(IContractResolver inner) : IContractResolver
    {
        static readonly UriConverter converter = new();

        public JsonContract ResolveContract(Type type)
        {
            var contract = inner.ResolveContract(type);
            if (type == typeof(DocumentUri))
                contract.Converter = converter;
            return contract;
        }
    }

    sealed class UriConverter : JsonConverter<DocumentUri?>
    {
        public override DocumentUri? ReadJson(
            JsonReader reader, Type objectType, DocumentUri? existingValue, bool hasExistingValue, JsonSerializer serializer)
        {
            if (reader.TokenType == JsonToken.Null)
                return null;
            if (reader.TokenType != JsonToken.String)
                throw new JsonSerializationException("a URI must be a string");
            try
            {
                return Uri((string)reader.Value!);
            }
            catch (ArgumentException error)
            {
                throw new JsonSerializationException($"not a URI: {reader.Value}", error);
            }
        }

        public override void WriteJson(JsonWriter writer, DocumentUri? value, JsonSerializer serializer)
        {
            if (value is null)
                writer.WriteNull();
            else
                writer.WriteValue(Spelling(value));
        }
    }
}

/// The connection's stream, reporting when the client has closed it. OmniSharp ends neither
/// a server nor its handlers when its input ends.
sealed class ConnectionStream(Stream inner) : Stream
{
    readonly TaskCompletionSource closed = new(TaskCreationOptions.RunContinuationsAsynchronously);
    readonly List<(string Marker, TaskCompletionSource Seen)> awaited = [];

    /// Completes when a read finds the end of the stream or fails.
    public Task Closed => closed.Task;

    /// Completes once a write after this call has contained `marker`. Messages are small and
    /// written whole, so a short marker is not split between writes.
    public Task Written(string marker)
    {
        var seen = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        lock (awaited)
            awaited.Add((marker, seen));
        return seen.Task;
    }

    void Saw(ReadOnlySpan<byte> bytes)
    {
        lock (awaited)
        {
            if (awaited.Count == 0)
                return;
            var text = System.Text.Encoding.UTF8.GetString(bytes);
            awaited.RemoveAll(entry =>
            {
                if (!text.Contains(entry.Marker, StringComparison.Ordinal))
                    return false;
                entry.Seen.TrySetResult();
                return true;
            });
        }
    }

    public override async ValueTask<int> ReadAsync(Memory<byte> buffer, CancellationToken cancellationToken = default)
    {
        try
        {
            var read = await inner.ReadAsync(buffer, cancellationToken).ConfigureAwait(false);
            if (read == 0 && buffer.Length > 0)
                closed.TrySetResult();
            return read;
        }
        catch (Exception) when (!cancellationToken.IsCancellationRequested)
        {
            closed.TrySetResult();
            throw;
        }
    }

    public override Task<int> ReadAsync(byte[] buffer, int offset, int count, CancellationToken cancellationToken) =>
        ReadAsync(buffer.AsMemory(offset, count), cancellationToken).AsTask();

    public override int Read(byte[] buffer, int offset, int count) =>
        ReadAsync(buffer.AsMemory(offset, count)).AsTask().GetAwaiter().GetResult();

    public override async ValueTask WriteAsync(ReadOnlyMemory<byte> buffer, CancellationToken cancellationToken = default)
    {
        await inner.WriteAsync(buffer, cancellationToken).ConfigureAwait(false);
        Saw(buffer.Span);
    }

    public override Task WriteAsync(byte[] buffer, int offset, int count, CancellationToken cancellationToken) =>
        WriteAsync(buffer.AsMemory(offset, count), cancellationToken).AsTask();

    public override void Write(byte[] buffer, int offset, int count)
    {
        inner.Write(buffer, offset, count);
        Saw(buffer.AsSpan(offset, count));
    }

    public override Task FlushAsync(CancellationToken cancellationToken) => inner.FlushAsync(cancellationToken);

    public override void Flush() => inner.Flush();

    public override bool CanRead => true;
    public override bool CanWrite => true;
    public override bool CanSeek => false;
    public override long Length => throw new NotSupportedException();
    public override long Position { get => throw new NotSupportedException(); set => throw new NotSupportedException(); }
    public override long Seek(long offset, SeekOrigin origin) => throw new NotSupportedException();
    public override void SetLength(long value) => throw new NotSupportedException();
}

/// OmniSharp's log, to the worker's stderr: warnings and worse, or everything when
/// `CROSSCUT_WORKER_TRACE` is set.
sealed class StderrLogging(int session) : ILoggerProvider
{
    static readonly LogLevel minimum =
        Environment.GetEnvironmentVariable("CROSSCUT_WORKER_TRACE") is { Length: > 0 } ? LogLevel.Trace : LogLevel.Warning;

    public ILogger CreateLogger(string categoryName) => new Logger(session, categoryName);

    public void Dispose() { }

    sealed class Logger(int session, string category) : ILogger
    {
        // OmniSharp disposes the scope without checking it for null.
        public IDisposable BeginScope<TState>(TState state) where TState : notnull => Scope.Instance;

        public bool IsEnabled(LogLevel logLevel) => logLevel >= minimum;

        public void Log<TState>(LogLevel logLevel, EventId eventId, TState state, Exception? exception,
            Func<TState, Exception?, string> formatter)
        {
            if (!IsEnabled(logLevel))
                return;
            var message = $"session {session}: {logLevel} {category}: {formatter(state, exception)}";
            Crosscut.CSharp.Worker.Log.Write(exception is null ? message : $"{message}: {exception}");
        }
    }

    sealed class Scope : IDisposable
    {
        public static readonly Scope Instance = new();

        public void Dispose() { }
    }
}
