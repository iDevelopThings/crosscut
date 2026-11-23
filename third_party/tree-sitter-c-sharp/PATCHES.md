# tree-sitter-c-sharp, patched for Crosscut

Upstream: https://github.com/tree-sitter/tree-sitter-c-sharp at `e3971fcb53bf5573a7e0d4ff6db46d2a77a4bf71`
(main, after the 0.24.0 release; it carries `f4b0f08`, "allow `with`, `partial` and `required` as
identifiers", which 0.24.0 lacks). MIT, see `LICENSE`.

Copied: the crate as Cargo packages it (`Cargo.toml`, `bindings/rust`, `grammar.js`, `queries`,
`src`, `tree-sitter.json`, `LICENSE`, `README.md`), plus `package.json` and `test/corpus` so the
grammar can be regenerated and tested here.

Version: `0.24.0+crosscut.N`. Bump `N` in `Cargo.toml` and in `GRAMMAR_VERSION`
(`plugins/csharp/src/lib.rs`) with every change to the generated sources, then update the hash in
`the_vendored_csharp_grammar_is_the_one_its_version_names`. The version keys stored facts, so a
grammar change under an old version would keep serving facts the old grammar produced.

## Patches

All in `grammar.js`; corpus cases in `test/corpus`. Node names and fields are unchanged; two
productions gain new children (below).

1. **`allows ref struct` anti-constraint (C# 13).** `type_parameter_constraint` accepts
   `seq('allows', 'ref', 'struct')`, and `allows` joins `_reserved_identifier` so it still names
   a type or variable (`where T : allows`, `int allows`). Upstream: none filed.
   Corpus: `type-methods.txt`, "Method with the allows ref struct anti-constraint".
2. **Assignment to a call returning by reference.** `assignment_expression`'s `left` is
   `choice(lvalue_expression, invocation_expression, parenthesized_expression)`. Covers
   `Unsafe.As<A, B>(ref x) = v`, `w.Get<T>(e.Id) = v`, `F(a.b) = v`, and compound assignment
   `a.At(i + 1) += 0`. Before, only a call whose arguments were plain names parsed, by accident,
   as another construct. `left` can now be an `invocation_expression`.
   Upstream: issue tree-sitter/tree-sitter-c-sharp#484.
   Corpus: `expressions.txt`, "Assignment to a call returning by reference".
3. **Assignment to a ref conditional.** Same change: `(c ? ref a : ref b) = v`, whose left is a
   `parenthesized_expression` holding a `conditional_expression`. Upstream: none filed.
   Corpus: `expressions.txt`, "Assignment to a ref conditional".
4. **A preprocessor directive between modifiers.** A new `preproc_if_in_modifiers` (from the
   existing `preprocIf` helper, content `modifier`, precedence -2 so an empty `#if` block still
   reads as a top-level one), aliased to `preproc_if`. Every `repeat($.modifier)` is now
   `repeat($._declaration_modifier)`, which is `choice(modifier, preproc_if)`. Two conflicts
   (`_declaration_modifier` with `preproc_if_in_modifiers` and `preproc_else_in_modifiers`) let
   GLR tell a directive inside a declaration's modifiers from one around whole declarations. A
   declaration's node now starts at such a directive and holds it as a `preproc_if` child.
   No scanner change. Upstream: none filed.
   Corpus: `preprocessor.txt`, "Directives between the modifiers of a declaration".

## Regenerate and test

With Node and the CLI version upstream uses (`package.json`: `tree-sitter-cli` 0.27.2):

```
npm install --no-save tree-sitter-cli@0.27.2
npx tree-sitter generate
npx tree-sitter test
```

Regenerating the unpatched upstream commit with 0.27.2 reproduces its `src/` byte for byte.
Last run: 215 of 215 corpus cases pass.

## Draft upstream PR

Title: fix: parse `allows ref struct`, assignment to ref-returning calls and ref conditionals,
and directives between modifiers

> Four valid C# constructs that produce ERROR nodes today, each with a corpus case:
>
> - `where T : ISink, allows ref struct` (C# 13). `type_parameter_constraint` accepts
>   `allows ref struct`; `allows` is added to `_reserved_identifier`, so `where T : allows` and
>   `int allows` still parse.
> - Assignment to a call returning by reference (fixes #484): `Unsafe.As<A, B>(ref x) = v;`,
>   `world.Get<T>(e.Id) = v;`, `list.At(i + 1) += 1;`. The left of an `assignment_expression`
>   may be an `invocation_expression`. Calls whose arguments are plain names happened to parse
>   before; any other argument failed.
> - Assignment to a parenthesized ref conditional: `(c ? ref a : ref b) = v;`. The left may be
>   a `parenthesized_expression`.
> - A directive choosing between modifiers:
>   ```cs
>   #if GENERATOR
>       internal
>   #else
>       public
>   #endif
>       enum Kind { One }
>   ```
>   `preproc_if_in_modifiers` (from `preprocIf`, aliased to `preproc_if`) may stand wherever a
>   `modifier` repeats, with two declared conflicts so GLR separates it from a directive around
>   whole declarations. No scanner change.
>
> `tree-sitter test` passes (215 cases). Node names are unchanged; `assignment_expression.left`
> gains `invocation_expression` and `parenthesized_expression`, and declarations may hold a
> `preproc_if` among their modifiers.
