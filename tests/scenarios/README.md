# Scenarios

`apps/daemon/src/scenario_tests.rs` plays every `<language>/<name>.json` here through `crosscut_protocol::dispatch` on the daemon's real parts, with the real language server, as a client makes its calls. One daemon per language plays all of that language's scenarios at once; `mixed/` holds scenarios of checkouts of several languages, played on one daemon composing all three plugins (only the C# views are observed by `placement`; the others through `semantic.workers`). This is how behaviour through the daemon is proven ([AGENTS.md](../../AGENTS.md#write-tests-as-scenarios)): a new behaviour is a new scenario or step, not a new Rust test.

A scenario is an object, every key checked so a misspelt one fails:

- `about`: what it proves, and which plan or ADR clause.
- `own_daemon`: `true` for a daemon of its own, when its steps would disturb the shared one.
- `servers`: `false` for a daemon of its own whose plugin starts no server, so where each view is placed is observed without running one. A call whose view needs a worker then fails `unavailable`, naming the test double that "starts no server".
- `checkouts`: by name, each a directory of the scenario's own, whose absolute root is captured as `$<name>_root`. `repository` lists directories of `tests/fixtures` to copy in (each a name for the checkout's root, or `[from, to]` for a directory beneath it), then `files` adds files and everything is committed. `worktree_of` names a repository to add this worktree to; its `files` are left unstaged. `copy` lists unstaged `[from, to]` copies from `tests/fixtures`, such as an installed `node_modules`.
- `steps`: run in order. A step may hold several of these keys, done in this order:
  - `open`: a checkout's name. Opens it as a workspace and captures its ID as `$<name>`.
  - `write` (path to text), `replace` (a list of `path`, `replace`, `with`) and `delete` (a list of paths): edits, by path from the scenario's directory, so `b/go.mod`. A `replace` or `delete` that is not a list fails the scenario rather than doing nothing.
  - `copy`: a list of `[from, to]` copies from `tests/fixtures` to a path from the scenario's directory, as a checkout's `copy`.
  - `run`: `command` (a list) run `in` a checkout, which must succeed.
  - `call`: a wire method, with `params`. It is retried while its answer has a `backend_loading` gap. `expect` is matched against the answer; `error` instead against the typed error's `data`. `capture` stores values of the answer by JSON pointer, as `{"plan": "/plan_id"}` for `$plan`.
  - `known_bug`: beside `expect`, a defect the daemon still has, naming its follow-up in `plan.md`. `expect` stays the correct answer. The step passes while the answer does not match it and fails once it does, so the marker goes with the fix.
  - `together`: a list of calls, each an object with the keys of a `call` step (`call`, `params`, `expect`, `error`, `known_bug`, `capture`, `about`), issued at once, each on a thread of its own. Every one must be answered and match.
  - `placement`: `of` a captured workspace, what the daemon made of its last view:
    - `shared`: whether it is on the shared base (`false`: its own checkout);
    - `key_as` and `key_not_as`: a checkout's name or a list of them, whose views' sharing keys this one's equals or differs from each;
    - `inputs_as` and `inputs_not_as`: the same, for the input fingerprint;
    - `anchor`: the path of the file that defines its project, or `null`;
    - `inputs_changed`: whether a file in which it differs from its base is one of its project's inputs;
    - `settings`: matched against the plugin's table of its `crosscut.toml`, as JSON;
    - `started`: how many workers were started under its sharing key, restarts included.
  - `files`: path to the exact text it must now hold.
  - `bases`: `name` of a file, `contains` and `lacks` lists of texts: every file of that name beneath the daemon's base checkouts, of which there must be one, holds each of `contains` and none of `lacks`. On the shared daemon that is every scenario's base.
  - `nothing_staged`: checkout names, beneath which no edit application has left a staged file.

A text is a string or a list of strings joined as they are, so a file can be written one line per entry with its line endings. A string that is exactly `$name`, other than `$any`, is the captured value.

## Matching

- An object matches when each of its keys matches the answer's; the answer may have more. A key the answer lacks is `null`.
- A list matches a list of the same length, item by item.
- `{"$unordered": [...]}` matches a list holding a match for each item, in any order.
- `{"$select": pattern, "$are": [...]}` matches a list whose items matching `pattern` are, in any order, those of `$are`: `"$are": []` says none do.
- `{"$in": [...]}` matches any one of its values.
- `{"$contains": text}` matches a string holding `text`, or holding each text of a list.
- `{"$starts": text}` matches a string beginning with `text`.
- `{"$above": n}` matches a whole number greater than `n`, each written as a number or a decimal string, as a revision's `sequence` is.
- `"$any"` matches anything, and `"$$text"` the string `$text`.

Positions and ranges are written out as numbers. Work them out apart from the service, as a client would, not by recording an answer.
