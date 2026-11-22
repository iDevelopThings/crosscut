namespace Demo;

public class Printer
{
    public void Run() { }
}

public class Runner
{
    public void Run() { }
}

public static class Use
{
    public static void Go(Printer printer) => printer.Run();
}
