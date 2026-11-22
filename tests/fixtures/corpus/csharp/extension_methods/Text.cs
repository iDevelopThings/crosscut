namespace Demo;

public static class Text
{
    public static string Shout(this string s) => s + "!";
}

public class Bell
{
    public string Shout() => "ding";
}

public static class Use
{
    public static string Greet(string name) => name.Shout();

    public static string Plain(string name) => Text.Shout(name);
}
