namespace Demo;

public interface IShape
{
    double Area();
}

public class Circle : IShape
{
    public double Area() => 3.14;
}

public class Square : IShape
{
    public double Area() => 1.0;
}

public static class Use
{
    public static double Measure(IShape shape) => shape.Area();
}
