; Code names in Markdown's inline grammar, parsed over each block's inline text and table
; cell. A code span holding a name, or a path of names joined by `.`, `::`, `->` or `#` with
; an optional `()` after it, names its last part, as a member access in code is matched by
; its member's name. A code span holding anything else, such as a command, a file path or an
; expression, names nothing.
;
; Tree-sitter unescapes a predicate's string twice (its query parser, then the Rust
; binding), so each backslash of the regex is written `\\` here.

((code_span) @name @reference.references
  (#name! @name "^`+ ?(?:[\\p{L}_][\\p{L}\\p{N}_]*(?:[.]|::|->|#))*([\\p{L}_][\\p{L}\\p{N}_]*)(?:[(][)])? ?`+$"))
