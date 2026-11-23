# A TypeScript project on either side of TypeScript 7

`baseline/` is a project whose `src/main.ts` calls `add` from `src/math.ts`. Its `.gitignore` leaves out `node_modules/`, as a real project does.

`seven/` and `five/` each hold a `package.json` and `bun.lock` to lay over `baseline/`: TypeScript 7.0.2, whose native compiler serves `tsc --lsp`, and TypeScript 5.9.3, served by typescript-language-server. A checkout installs them itself with `bun install --frozen-lockfile`, so the scenario needs `bun` and `typescript-language-server` on `PATH`, and the packages in Bun's cache or the registry.

`no-compiler/` is an install of TypeScript 7.0.2 without its platform package, so without the native compiler: only `node_modules/typescript/package.json`.

`change/` is what a sibling worktree changes, left unstaged: `add` moves down a line in `src/math.ts`, and an added `src/extra.ts` calls it.

`tsc -p .` passes in all three.

Crosscut runs it in `tests/scenarios/typescript/native_compiler_by_installed_version.json`.
