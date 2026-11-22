# Graph corpus

`apps/daemon/src/corpus_tests.rs` runs every case here through the real graph operations and compares each answer with its recording. Milestone 3's provider decision reads the known misses.

Each case is `<language>/<case>/`: its sources, committed as a fresh checkout, and `case.json`:

- `about`: what the case shows.
- `steps`: run in order. A step's `edit` replaces text in a file, unstaged, before its queries. Its fields are `outline` (by path), `search` (by exact name), `neighbors` (by `in|out <selector>`), `traces` (by `<selector> -> <selector> <max depth> <max paths>`) and `coverage`. A selector is `path#qualified.name`, with `@line` where several definitions share the name. A selector that no longer names a definition reuses the handle an earlier step found, so a deleted declaration's old handle is asked about.
- `misses`: by field name (`step <n> <field> <key>`), the `reason` Tree-sitter's answer is wrong and the answer it gives (`tree_sitter`).

Every field is a list of lines and records the correct answer. A field passes when the answer equals it. A known miss passes while the answer equals its `tree_sitter` lines, and fails once the answer is correct, so its miss must be removed. Any other answer fails, naming the case and the field.

## Lines

- Outline: `def <Kind> <qualified> at <line:col> lines <first>-<last> in <container>`.
- Search: `<Kind> <symbol>`, sorted.
- Neighbors: `<from> -<Kind>-> <to> (<candidates>[, resolved]) at <start>-<end>`, sorted. A symbol is `qualified@path:line`; an unresolved target is `?name`. The range is the site's, as `line:col`.
- Traces: one `a > b > c` line per path, shortest first.
- Coverage: `files <n> indexed <n> parse_errors <n>`.
- Then a `gap <Reason> <path>` line per coverage gap. An error is one `error <Kind>` line, and a selector that names nothing is `error NoDefinition`.

## Judging

- A name-matched edge with one candidate that is the declaration the compiler resolves passes; confidence `Inferred` is the contract for such an edge. Extra candidates, a missing edge or the wrong kind is a miss.
- A call to a type with no declared constructor targets the type.
- A symbol's qualified name is judged in the outline. Search and edge lines show the provider's spelling, so a wrong qualified name is one miss, not one per edge.
- An implicit implementation (Go, or a C# or TypeScript method matching an interface member) has its site at the implementing declaration's name.
- A reference to a declaration outside the view is unresolved.
