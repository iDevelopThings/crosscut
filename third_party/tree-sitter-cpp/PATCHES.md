# tree-sitter-cpp, patched for Crosscut

Upstream: https://github.com/tree-sitter/tree-sitter-cpp at `c009222808634c1014f82438d4883753516a2c24`
(main, after the 0.23.4 release; it carries `a0d1092d`, "additional modules support", without
which `export` and `import` are errors). MIT, see `LICENSE`.

Copied: the crate as Cargo packages it (`Cargo.toml`, `bindings/rust`, `grammar.js`, `queries`,
`src`, `tree-sitter.json`, `LICENSE`, `README.md`), plus `package.json` and `test/corpus` so the
grammar can be regenerated and tested here.

Version: `0.23.4+crosscut.N`. Bump `N` in `Cargo.toml` and in `GRAMMAR_VERSION`
(`plugins/cpp/src/lib.rs`) with every change to the generated sources, then update the hash in
`the_vendored_cpp_grammar_is_the_one_its_version_names`. The version keys stored facts.

## Patches

All in `grammar.js`, with the conflicts each needs; none is filed upstream. Corpus:
`test/corpus/crosscut.txt`, one case each.

1. **A braced default argument:** `void Begin(Callback done = {});`. `default_value` of
   `optional_parameter_declaration` may be an `initializer_list`.
2. **Attributes and specifiers before `friend`:** `[[nodiscard]] friend constexpr bool
   operator==(...)`. `friend_declaration` starts with any `_declaration_modifiers`.
3. **`if consteval`,** and `if !consteval`. The `if_statement` then has no `condition`.
4. **Pointer-to-member access:** `(this->*closed)()`, `a.*b`. `.*` and `->*` are binary
   operators, no longer a `field_expression`'s; the upstream case "Pointers in qualified
   identifiers and field expressions" (`declarations.txt`) is updated for it.
5. **Pointers to members:** `T S::* M;` (new node `member_pointer_declarator`) and
   `R (C::*)(A)` (new node `abstract_member_pointer_declarator`).
6. **`Box::~Box() = default;` outside the class** is a `function_definition`, not an assignment
   to a call: `default_method_clause` has a dynamic precedence.
7. **A macro that opens a named block:** `TEST_CASE("adds two", "[math]") { ... }` is a
   `macro_block` (new node) with `name`, `arguments` and `body`. Its first argument is a string,
   which no declaration has. Inside a block only the words Catch2 and doctest use (`SECTION`,
   `SUBCASE`, `GIVEN`, ...) are one, since any name there forks the parser at every identifier.

## Regenerate and test

```
npm install --no-save tree-sitter-cli@0.27.2 tree-sitter-c@0.24
npx tree-sitter generate
npx tree-sitter test
```

Last run with 0.27.2: 206 of 206 corpus cases pass.
