---
name: crosscut
description: Find and read code with Crosscut instead of text search and whole-file reads. Use when looking for a definition, its callers or users, how code connects, what a change affects, or compiler diagnostics and renames.
---

# Using Crosscut

Call `workspace_open` with the absolute path of the checkout you are working in. In a Git worktree, open the worktree's own path, not the main checkout. Pass the `workspace_id` it returns to every other tool.

| To | Use |
|---|---|
| Find a definition by name | `graph_search_symbols` |
| See what a file defines | `graph_file_outline`, then `graph_symbol_source` for one definition |
| Follow callers and callees | `graph_neighbors`, `graph_trace_paths` |
| See what a change affects | `graph_change_impact` |
| Get compiler-backed answers | `semantic_definition`, `semantic_references`, `semantic_diagnostics` |
| Rename | `semantic_prepare_rename`, then `edit_apply` |

`graph_*` answers match edges by name, so confirm with `semantic_*` when it matters. Search text with `graph_search_text` or your own search for strings and log lines.

The plugin's gates deny a whole read of a long code file and a search for a known symbol, and answer with what Crosscut has. To read a whole file anyway, read it with offset 1 and limit its line count, or in a shell without a read tool run `Get-Content <file> -TotalCount <its line count>`. To run the search anyway, run it in the shell and end the command with `# not-symbol`.
