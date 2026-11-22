namespace Demo
{
    // `required`, `with` and `partial` are keywords only in some places; here they name
    // locals, which the published grammar 0.24.0 could not parse.
    public class ContextualNames
    {
        public int Count(int[] values)
        {
            var required = new List<int>();
            required.Add(values[0]);
            var with = Build(required);
            var partial = 0;
            if (values[0] is > 0 and < 255) partial++;
            return with + partial;
        }

        static int Build(List<int> items) => items.Count;
    }
}
