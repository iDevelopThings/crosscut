# A TypeScript project with a package and a JSON module

`baseline/` is a project whose `src/main.ts` imports a function from `src/math.ts`, a JSON module `src/data.json` (`resolveJsonModule`) and a declared package `greet`. Its `.gitignore` leaves out `node_modules/`, as a real project does; `node_modules/` beside `baseline/` is what an install would put in each checkout, a types-only package. It needs typescript-language-server on `PATH`.

`change/` is what a sibling worktree changes, left unstaged: `add` moves down a line in `src/math.ts`, and an added `src/extra.ts` calls it. `src/main.ts` is byte-identical in both, so the definition of `add` in it differs by a line, and the references of `add` gain `src/extra.ts` there alone.

`tsc -p .` passes in both. With `src/data.json` holding `{ "count": "two" }` it reports `TS2345` in `src/main.ts`; without `node_modules` it reports `TS2307` for `greet`.

Crosscut runs it in `apps/daemon/src/shipped_servers_tests.rs`, `apps/daemon/src/restart_tests.rs` (a killed server restarted, and a cancelled call) and through the Claude and Codex scripted sessions in `tests/fake-model/crosscut.test.ts`.
