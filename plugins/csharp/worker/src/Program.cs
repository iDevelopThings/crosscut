// Crosscut's C# worker (ADR 0005). One process per base solution: it listens on a loopback
// port, and every connection is one language-server session holding its own fork of the
// base. Usage: crosscut-csharp-worker --port <port> [--log-directory <directory>]

using System.Net;
using System.Net.Sockets;

namespace Crosscut.CSharp.Worker;

static class Program
{
    static async Task<int> Main(string[] args)
    {
        int? port = null;
        for (var i = 0; i < args.Length; i++)
        {
            if (args[i] == "--port" && i + 1 < args.Length && int.TryParse(args[i + 1], out var value))
                port = value;
            else if (args[i] == "--log-directory" && i + 1 < args.Length)
                Log.To(Path.Combine(args[++i], "worker.log"));
        }
        if (port is null)
        {
            Console.Error.WriteLine("usage: crosscut-csharp-worker --port <port> [--log-directory <directory>]");
            return 2;
        }
        var listener = new TcpListener(IPAddress.Loopback, port.Value);
        try
        {
            listener.Start();
        }
        catch (SocketException error)
        {
            // The client starts the worker again on a fresh port.
            Console.Error.WriteLine($"cannot listen on 127.0.0.1:{port}: {error.Message}");
            return 3;
        }
        Log.Write($"listening on 127.0.0.1:{port}");
        var worker = new Worker();
        try
        {
            while (true)
            {
                TcpClient client;
                try
                {
                    client = await listener.AcceptTcpClientAsync(worker.Exiting);
                }
                catch (OperationCanceledException)
                {
                    break;
                }
                client.NoDelay = true;
                worker.Serve(client);
            }
        }
        finally
        {
            listener.Stop();
        }
        await worker.CloseSessionsAsync();
        return worker.ExitCode;
    }
}

static class Log
{
    static readonly object gate = new();
    static StreamWriter? file;

    /// Also appends every line to `path`, so a load's warnings outlive the process.
    public static void To(string path)
    {
        lock (gate)
        {
            Directory.CreateDirectory(Path.GetDirectoryName(path)!);
            file = new StreamWriter(path, append: true) { AutoFlush = true };
        }
    }

    public static void Write(string message)
    {
        lock (gate)
        {
            var line = $"{DateTime.Now:HH:mm:ss.fff} {message}";
            Console.Error.WriteLine(line);
            file?.WriteLine(line);
        }
    }
}
