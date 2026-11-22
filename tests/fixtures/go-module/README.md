# A Go module with two packages

`baseline/` is a module, `example.com/fixture`, with a library package `shapes` and a command `app` that calls it and embeds `app/greeting.txt`. It needs Go 1.22 or later and gopls on `PATH`.

`change/` is what a sibling worktree changes, left unstaged: `Unit` moves from `shapes/shapes.go` to an added `shapes/unit.go`, and an added `app/report.go` calls `Scale` from the other package. `app/main.go` is byte-identical in both, so the definition of `shapes.Unit` in it is `shapes/shapes.go` in the baseline and `shapes/unit.go` in the changed worktree, and the references of `Scale` gain `app/report.go` there alone.

Crosscut runs it in `apps/daemon/src/restart_tests.rs` (a killed gopls restarted at each view's current revision) and the scenarios in `tests/scenarios/go` (two worktrees at once in one gopls daemon, a signature change after the view opened, `go.mod` and `greeting.txt` edits that move a view to its own checkout, and a rename across packages), and through the Claude and Codex scripted sessions in `tests/fake-model/crosscut.test.ts`.
