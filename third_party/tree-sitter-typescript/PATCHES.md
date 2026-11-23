# tree-sitter-typescript, patched for Crosscut

Upstream: https://github.com/tree-sitter/tree-sitter-typescript at tag `v0.23.2` (`f975a621`),
the published crate 0.23.2. MIT, see `LICENSE`.

Copied: the crate as Cargo packages it (`Cargo.toml`, `bindings/rust`, `common`,
`typescript/{grammar.js,src}`, `tsx/{grammar.js,src}`, `queries`, `tree-sitter.json`,
`LICENSE`, `README.md`), plus `package.json` and `test/corpus` so the grammars can be
regenerated and tested here.

Version: `0.23.2+crosscut.N`. Bump `N` in `Cargo.toml` and in `GRAMMAR_VERSION`
(`plugins/typescript/src/lib.rs`) with every change to the generated sources, then update the
hash in `the_vendored_typescript_grammar_is_the_one_its_version_names`. The version keys stored
facts.

## Patches

All in `common/define-grammar.js` (both dialects); corpus cases in `test/corpus`.

1. **`typeof import(...)` as a call's first type argument:**
   `importOriginal<typeof import("./x")>()`. Two `precedences` pairs move to `conflicts`, so GLR
   keeps the type reading. Upstream: PR tree-sitter/tree-sitter-typescript#383 (issue #367),
   applied unchanged except one expected tree (patch 3 corrects it). Corpus: `types.txt`,
   "Typeof import as the first type argument", "Bare import as the first type argument".
2. **Type arguments on a tagged template:** ``surql<[Row[]]>`select …` ``. A hidden
   `_typed_template_call` alternative of `call_expression`. A tagged template with type
   arguments, which was a `binary_expression` when it parsed at all, is now a `call_expression`
   with `type_arguments`. Upstream: PR tree-sitter/tree-sitter-typescript#382, applied
   unchanged. Corpus: `expressions.txt`, "Generic tagged templates" and the case after it.
3. **An operator before a call with type arguments:** `await f<T>()` was `(await f)<T>()`, and
   `!f<T>()`, `typeof f<T>()`, `a + f<T>()` likewise took the operator into the callee, so
   the call's function was not `f`. A hidden `_typed_call` alternative of `call_expression`
   (callee a `primary_expression`, type arguments required, dynamic precedence 3) outranks
   that reading. `new_expression` with type arguments gets dynamic precedence 4, so
   `new C<T>()` stays a `new_expression`, not `new (C<T>())`. Two conflicts declared. This
   corrects PR #383's expected tree for `await f<typeof import('m')>()`. Upstream: none filed.
   Corpus: `expressions.txt`, "Operators before a call with type arguments".

Node names and fields unchanged.

## Regenerate and test

`define-grammar.js` requires `tree-sitter-javascript/grammar`; use the version the upstream
lock file pins (0.23.1):

```
npm install --no-save --ignore-scripts tree-sitter-javascript@0.23.1 tree-sitter-cli@0.27.2
cd typescript; npx tree-sitter generate; cd ..
cd tsx; npx tree-sitter generate; cd ..
npx tree-sitter test
```

`tree-sitter test` at the root tests the `typescript` dialect; for `tsx`, copy `test` into
`tsx/` and run it there. Regenerating the unpatched tag with 0.27.2 gives the same grammar
(`grammar.json` and `node-types.json` differ only in metadata the newer CLI writes). Last run:
typescript 124 of 124, tsx 57 of 57.

## Draft upstream PR (patch 3)

Title: fix: bind a prefix or binary operator around a call with type arguments

> An operator in front of a call with type arguments is taken into the callee:
>
> ```ts
> await f<T>();     // (call_expression (await_expression (identifier)) (type_arguments …) (arguments))
> !f<T>(a);         // (call_expression (unary_expression (identifier)) …)
> a + f<T>();       // (call_expression (binary_expression …) …)
> ```
>
> tsc reads each as the operator applied to the call. Without type arguments the static
> `call` precedence settles it, but with type arguments the declared conflicts
> (`call_expression` / `instantiation_expression` / `binary_expression` / `await_expression`, …)
> keep both readings alive and the wrong one survives.
>
> Fix: a hidden `_typed_call` alternative of `call_expression` whose callee is a
> `primary_expression` and whose type arguments are required, with dynamic precedence 3 (above
> the existing call's). A callee that is a primary expression cannot absorb the operator, so
> the operator binds to the whole call. `new_expression` with type arguments gets dynamic
> precedence 4 so `new C<T>()` stays a `new_expression`. Node names and fields are unchanged.
>
> The Vitest idiom `...await importOriginal<typeof import("m")>()` now gives a call whose
> function is `importOriginal`. Builds on #382 and #383 (this corrects #383's expected tree for
> `await f<typeof import('m')>()`). `tree-sitter test` passes for both dialects.
