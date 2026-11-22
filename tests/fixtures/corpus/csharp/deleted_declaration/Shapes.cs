namespace Demo;

public class Circle
{
    public double Radius;

    public double Area() => 3.14 * Square(Radius);

    static double Square(double x) => x * x;
}

public static class Program
{
    public static double Total() => new Circle().Area();
}
