using System.Collections.Concurrent;
using System.Net.Sockets;
using System.Text;
using System.Text.Json.Nodes;

namespace Crosscut.CSharp.Worker.Tests;

/// A language-server client written against the wire alone: Content-Length frames of JSON.
/// It records every message it receives in arrival order, so a test can assert ordering, and
/// answers the server's own requests (`client/registerCapability`) with null.
sealed class LspClient : IAsyncDisposable
{
    static readonly TimeSpan Patience = TimeSpan.FromSeconds(120);
    readonly TcpClient tcp;
    readonly NetworkStream stream;
    readonly SemaphoreSlim writing = new(1, 1);
    readonly ConcurrentDictionary<long, TaskCompletionSource<JsonObject>> pending = new();
    readonly List<JsonObject> received = [];
    readonly Task reader;
    readonly TaskCompletionSource closed = new(TaskCreationOptions.RunContinuationsAsynchronously);
    TaskCompletionSource arrived = new(TaskCreationOptions.RunContinuationsAsynchronously);
    long nextId;

    LspClient(TcpClient tcp)
    {
        this.tcp = tcp;
        stream = tcp.GetStream();
        reader = Task.Run(ReadAsync);
    }

    /// Completes when the server closes the connection.
    public Task Closed => closed.Task;

    public static async Task<LspClient> ConnectAsync(int port)
    {
        var tcp = new TcpClient { NoDelay = true };
        await tcp.ConnectAsync("127.0.0.1", port);
        return new LspClient(tcp);
    }

    /// Every message received so far, in arrival order.
    public IReadOnlyList<JsonObject> Received
    {
        get
        {
            lock (received)
                return [.. received];
        }
    }

    /// Initializes a session for `solution` and waits for `crosscut/ready` unless told not to.
    public async Task<JsonObject> InitializeAsync(string root, string solution, bool waitForReady = true)
    {
        var response = await RequestAsync("initialize", new JsonObject
        {
            ["processId"] = Environment.ProcessId,
            ["rootUri"] = Wire.FileUri(root),
            ["initializationOptions"] = new JsonObject { ["solution"] = solution },
            ["capabilities"] = new JsonObject
            {
                ["textDocument"] = new JsonObject
                {
                    ["diagnostic"] = new JsonObject { ["dynamicRegistration"] = true },
                },
                ["workspace"] = new JsonObject
                {
                    ["didChangeWatchedFiles"] = new JsonObject { ["dynamicRegistration"] = true },
                },
            },
        });
        await NotifyAsync("initialized", new JsonObject());
        if (waitForReady)
            await WaitForAsync(m => (string?)m["method"] == "crosscut/ready");
        return response;
    }

    /// The whole response message: `result` or `error`.
    public async Task<JsonObject> RequestAsync(string method, JsonNode? parameters, CancellationToken cancel = default)
    {
        var id = Interlocked.Increment(ref nextId);
        var answer = new TaskCompletionSource<JsonObject>(TaskCreationOptions.RunContinuationsAsynchronously);
        pending[id] = answer;
        await SendAsync(new JsonObject { ["jsonrpc"] = "2.0", ["id"] = id, ["method"] = method, ["params"] = parameters });
        return await answer.Task.WaitAsync(Patience, cancel);
    }

    /// The `result` of a request that must succeed.
    public async Task<JsonNode?> CallAsync(string method, JsonNode? parameters)
    {
        var response = await RequestAsync(method, parameters);
        if (response["error"] is { } error)
            throw new InvalidOperationException($"{method} failed: {error.ToJsonString()}");
        return response["result"];
    }

    public Task NotifyAsync(string method, JsonNode? parameters) =>
        SendAsync(new JsonObject { ["jsonrpc"] = "2.0", ["method"] = method, ["params"] = parameters });

    /// The first received message, past or future, that matches.
    public async Task<JsonObject> WaitForAsync(Func<JsonObject, bool> match)
    {
        var deadline = DateTime.UtcNow + Patience;
        while (true)
        {
            Task next;
            lock (received)
            {
                if (received.FirstOrDefault(match) is { } found)
                    return found;
                next = arrived.Task;
            }
            var left = deadline - DateTime.UtcNow;
            if (left <= TimeSpan.Zero)
                throw new TimeoutException("no matching message arrived");
            await Task.WhenAny(next, closed.Task, Task.Delay(left));
            if (closed.Task.IsCompleted)
            {
                lock (received)
                {
                    if (received.FirstOrDefault(match) is { } found)
                        return found;
                }
                throw new InvalidOperationException("the connection closed before a matching message arrived");
            }
        }
    }

    async Task SendAsync(JsonObject message)
    {
        var body = Encoding.UTF8.GetBytes(message.ToJsonString());
        var header = Encoding.ASCII.GetBytes($"Content-Length: {body.Length}\r\n\r\n");
        await writing.WaitAsync();
        try
        {
            await stream.WriteAsync(header);
            await stream.WriteAsync(body);
            await stream.FlushAsync();
        }
        finally
        {
            writing.Release();
        }
    }

    async Task ReadAsync()
    {
        try
        {
            while (true)
            {
                var length = await ReadHeaderAsync();
                if (length is null)
                    break;
                var body = new byte[length.Value];
                await stream.ReadExactlyAsync(body);
                var message = JsonNode.Parse(body)!.AsObject();
                TaskCompletionSource signal;
                lock (received)
                {
                    received.Add(message);
                    signal = arrived;
                    arrived = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
                }
                signal.SetResult();
                if (message["method"] is not null && message["id"] is { } requestId)
                {
                    await SendAsync(new JsonObject { ["jsonrpc"] = "2.0", ["id"] = requestId.DeepClone(), ["result"] = null });
                }
                else if (message["method"] is null && message["id"] is { } id
                    && pending.TryRemove(id.GetValue<long>(), out var answer))
                {
                    answer.SetResult(message);
                }
            }
        }
        catch (Exception)
        {
            // The connection ended.
        }
        finally
        {
            closed.TrySetResult();
            foreach (var answer in pending.Values)
                answer.TrySetException(new IOException("the connection closed"));
        }
    }

    async Task<int?> ReadHeaderAsync()
    {
        int? length = null;
        var line = new StringBuilder();
        var one = new byte[1];
        while (true)
        {
            if (await stream.ReadAsync(one) == 0)
                return null;
            if (one[0] != '\n')
            {
                if (one[0] != '\r')
                    line.Append((char)one[0]);
                continue;
            }
            if (line.Length == 0)
                return length ?? throw new InvalidDataException("a frame without Content-Length");
            var text = line.ToString();
            if (text.StartsWith("Content-Length:", StringComparison.OrdinalIgnoreCase))
                length = int.Parse(text["Content-Length:".Length..].Trim());
            line.Clear();
        }
    }

    public async ValueTask DisposeAsync()
    {
        tcp.Dispose();
        await reader;
    }
}
