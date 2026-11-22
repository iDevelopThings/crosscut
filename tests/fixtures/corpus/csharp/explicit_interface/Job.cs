namespace Demo;

public interface IRun
{
    void Run();
}

public class Job : IRun
{
    void IRun.Run() { }

    public void Run() { }
}

public static class Use
{
    public static void Direct(Job job) => job.Run();

    public static void Through(IRun run) => run.Run();
}
