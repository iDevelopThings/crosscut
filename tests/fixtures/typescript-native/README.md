# A TypeScript project on either side of TypeScript 7

`baseline/` is a project whose `src/main.ts` calls `add` from `src/math.ts`. Its `.gitignore` leaves out `node_modules/`, as a real project does.

`seven/` and `five/` each hold a `package.json` and `bun.lock` to lay over `baseline/`: TypeScript 7.0.2, whose native compiler serves `tsc --lsp`, and TypeScript 5.9.3, served by typescript-language-server. A checkout installs them itself with `bun install --frozen-lockfile`, so the scenario needs `bun` and `typescript-language-server` on `PATH`, and the packages in Bun's cache or the registry.

`no-compiler/` is an install of TypeScript 7.0.2 without its platform package, so without the native compiler: only `node_modules/typescript/package.json`.

`change/` is what a sibling worktree changes, left unstaged: `add` moves down a line in `src/math.ts`, and an added `src/extra.ts` calls it.

`aliased/` is Lathe's install laid over `baseline/`: TypeScript 6.0.3 under its plain name, kept for other tools, and 7.0.2 under the npm alias `typescript7`. The scenario also copies `five/` into its `vendor/ts5`, a 5.9.3 that typescript-language-server would not find by itself; TypeScript 6.0 declares `RegExp.escape` and 5.9 does not, which tells their tsservers apart.

`nested/` gives `src/ui` a `tsconfig.json` of its own, which extends the root's, declares the `$lib/*` paths alone, and which the root's excludes; `src/ui/app.ts` imports `$lib/format` through it.

`vendored-seven/` lays over `baseline/` and `five/` a TypeScript 7.0.2 installed by itself in `vendor/ts7` (its own `package.json` and `bun.lock`) and a `crosscut.toml` whose `[languages.typescript] typescript` names it.

`tsc -p .` passes in each, and `tsc -p src/ui` in `nested/` on 6.0.3 and on 7.0.2.

Crosscut runs them in `tests/scenarios/typescript/native_compiler_by_installed_version.json` and `installed_by_alias_or_setting.json`.
