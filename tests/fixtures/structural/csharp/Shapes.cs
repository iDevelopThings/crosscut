using System;
using System.Collections.Generic;
using Names = System.Collections.Generic.List<string>;

namespace Demo.Shapes
{
    // Größe: a comment that is not ASCII.
    public interface IShape
    {
        double Area();
    }

    public delegate void Changed(IShape shape);

    public enum Kind { Circle, Square = 2 }

    public record Point(double X, double Y);

    public class Circle : Base<Circle>, IShape
    {
        private readonly double radius, diameter;
        public string Ñame { get; set; }

        public Circle(double radius)
        {
            this.radius = radius;
            Log("created");
        }

        public double Area()
        {
            double Square(double v) => v * v;
            var list = new List<IShape>();
            List<Point> points = Helpers.Make<Point>();
            return Math.PI * Square(radius);
        }

        private static void Log(string text) => Console.WriteLine(text);
    }

    [Serializable]
    public struct Pair
    {
        public int Left;
        public Point? Origin;
        public Point[] Corners;
        public event Changed Moved;
        public event Changed Resized { add { } remove { } }
        public int this[int at] => (int)typeof(Circle).Name.Length;
        public static Pair operator +(Pair a, Pair b) => (Pair)Helpers.Combine(a, b);
    }

    public class Owner
    {
        ~Owner() { }
    }

    public class Money : IComparable
    {
        public static implicit operator Money(decimal d) => new Money();

        int IComparable.CompareTo(object o)
        {
            if (o is Gadget || o is not Widget) return Ñame.Length;
            var other = o as Money;
            return System.IO.File.Exists(other.ToString()) ? 0 : 1;
        }
    }
}
