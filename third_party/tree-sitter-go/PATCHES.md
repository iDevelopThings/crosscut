# tree-sitter-go, patched for Crosscut

Upstream: https://github.com/tree-sitter/tree-sitter-go at tag `v0.25.0` (`1547678a`), the
published crate 0.25.0. MIT, see `LICENSE`.

Copied: the crate as Cargo packages it (`Cargo.toml`, `bindings/rust`, `grammar.js`, `queries`,
`src`, `tree-sitter.json`, `LICENSE`, `README.md`), plus `package.json` and `test/corpus` so the
grammar can be regenerated and tested here.

Version: `0.25.0+crosscut.N`. Bump `N` in `Cargo.toml` and in `GRAMMAR_VERSION`
(`plugins/go/src/lib.rs`) with every change to the generated sources, then update the hash in
`the_vendored_go_grammar_is_the_one_its_version_names`. The version keys stored facts.

## Patches

Both are open upstream pull requests, applied unchanged (their `grammar.js` and `test/corpus`
hunks); `src/` regenerated here. Drop a patch once a release carries it.

1. **A method's own type parameters (Go 1.27):** `func (s *Store) Query[T any](key string) T`.
   `method_declaration` gains an optional `type_parameters` field (a `type_parameter_list`),
   plus one conflict. Upstream: PR tree-sitter/tree-sitter-go#198. Corpus: `declarations.txt`,
   "Method declarations" (extended).
2. **`new` of an expression (Go 1.26):** `new("title")`, `new(int32(101))`. The first argument
   of `special_argument_list` is `choice(prec.dynamic(2, _type), _expression)`, preferring the
   type reading. Upstream: PR tree-sitter/tree-sitter-go#202 (issue #201). Corpus:
   `expressions.txt`, "Go 1.26 new with an expression argument".

Node names unchanged; `method_declaration` has a new optional field.

## Regenerate and test

```
npm install --no-save tree-sitter-cli@0.27.2
npx tree-sitter generate
npx tree-sitter test
```

Last run with 0.27.2: 68 of 68 corpus cases pass. (`generate` warns that `_type` is both a
supertype and inlined; upstream's grammar, not a patch.)

## Upstream PR

None to draft: both patches are upstream PRs already (#198, #202).
