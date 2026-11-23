namespace Demo
{
    // Valid C# that tree-sitter-c-sharp at e3971fc cannot parse, each fixed in the vendored
    // grammar (third_party/tree-sitter-c-sharp/PATCHES.md): the `allows ref struct`
    // anti-constraint (C# 13), assigning to a ref-returning call, compound assignment to a
    // call, assigning to a ref conditional, and a preprocessor directive between modifiers.
    public class Limits
    {
        void Provide<TSink>(ref TSink sink) where TSink : ISink, allows ref struct
        {
            sink.Take();
        }

        void Assign(World world, Entry entry)
        {
            world.Get<State>(entry.Id) = default;
            world.Slot(entry.Id) += 1;
            (entry.Live ? ref entry.A : ref entry.B) = 0;
        }

        int After() => Count();
    }

#if GENERATOR
    internal
#else
    public
#endif
        enum Kind { One }
}
