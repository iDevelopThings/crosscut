namespace Demo;

public struct Vec
{
    public double X;

    public double Length() => X;
}

public static class Use
{
    public static double ByValue(Vec v) => v.Length() + v.X;

    public static void ByRef(ref Vec v) { v.X = 2; }

    public static double ByIn(in Vec v) => v.Length();
}
