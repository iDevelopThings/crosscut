using System.Net.Sockets;

namespace Crosscut.CSharp.Worker;

/// What every session of the process shares: the base load, warming, the count of requests
/// in flight that warming yields to, and the sessions themselves (ADR 0005 §5).
sealed class Worker
{
    readonly object gate = new();
    readonly List<Session> sessions = [];
    readonly CancellationTokenSource exiting = new();
    Task<Base>? load;
    string? solution;
    int inFlight;
    int warming;
    TaskCompletionSource idle = Completed();

    /// Cancelled when the process should stop serving: after a failed load.
    public CancellationToken Exiting => exiting.Token;

    public int ExitCode { get; private set; }

    public void Serve(TcpClient client)
    {
        var session = new Session(this, client);
        lock (gate)
            sessions.Add(session);
        _ = RunAsync(session);
    }

    async Task RunAsync(Session session)
    {
        try
        {
            await session.RunAsync();
        }
        catch (Exception error)
        {
            Log.Write($"session {session.Number} ended: {error.Message}");
        }
        finally
        {
            lock (gate)
                sessions.Remove(session);
            session.Dispose();
        }
    }

    /// The base load, started by the first session to name its solution. Later sessions name
    /// the same one: a process serves one base.
    public Task<Base> Load(string path)
    {
        lock (gate)
        {
            if (load is null)
            {
                solution = path;
                load = Task.Run(() => Base.LoadAsync(path));
                _ = AfterLoadAsync(load);
            }
            else if (!Uris.PathComparer.Equals(solution, path))
            {
                throw new ArgumentException($"this worker serves {solution}, not {path}");
            }
            return load;
        }
    }

    async Task AfterLoadAsync(Task<Base> loading)
    {
        Base loaded;
        try
        {
            loaded = await loading;
        }
        catch (Exception error)
        {
            await FailAsync(error is BaseLoadException ? error.Message : error.ToString());
            return;
        }
        await loaded.WarmAsync(this);
    }

    /// Sends `crosscut/failed` to every session, then ends the process (ADR 0005 §5).
    async Task FailAsync(string reason)
    {
        Log.Write($"load failed: {reason}");
        Session[] all;
        lock (gate)
            all = [.. sessions];
        await Task.WhenAll(all.Select(session => session.FailAsync(reason)));
        ExitCode = 1;
        exiting.Cancel();
    }

    public async Task CloseSessionsAsync()
    {
        Session[] all;
        lock (gate)
            all = [.. sessions];
        foreach (var session in all)
            session.Dispose();
        await Task.WhenAll(all.Select(session => session.Completion));
    }

    /// Counts a request in flight until the returned value is disposed.
    public IDisposable Request()
    {
        lock (gate)
        {
            if (inFlight++ == 0)
                idle = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        }
        return new Release(this);
    }

    /// Marks warming as under way until the returned value is disposed: while it is, the
    /// moment requests go idle is logged, so the log shows warming yield to them.
    public IDisposable Warming()
    {
        Interlocked.Increment(ref warming);
        return new Ended(() => Interlocked.Decrement(ref warming));
    }

    sealed class Ended(Action end) : IDisposable
    {
        public void Dispose() => end();
    }

    /// Completes when no request is in flight.
    public Task WhenIdle()
    {
        lock (gate)
            return idle.Task;
    }

    sealed class Release(Worker worker) : IDisposable
    {
        int released;

        public void Dispose()
        {
            if (Interlocked.Exchange(ref released, 1) != 0)
                return;
            lock (worker.gate)
            {
                if (--worker.inFlight == 0)
                {
                    if (Volatile.Read(ref worker.warming) > 0)
                        Log.Write("requests idle");
                    worker.idle.TrySetResult();
                }
            }
        }
    }

    static TaskCompletionSource Completed()
    {
        var source = new TaskCompletionSource();
        source.SetResult();
        return source;
    }
}
