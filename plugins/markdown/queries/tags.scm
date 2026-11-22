; Headings of Markdown's block grammar, in Crosscut's capture vocabulary
; (`StructuralRules::tags_query`). A heading's body is its section: the heading through the
; end of its section, sections nesting by level, so a heading's containers are the headings
; above it. Bump `RULES_VERSION` in `src/lib.rs` when this changes; the daemon's structural
; tests hold the version to a hash of this file and of `inline.scm`.
;
; Only ATX headings (`## Title`) are captured: the grammar gives a setext heading (a title
; underlined with `===` or `---`) no section of its own, so its text stays in the section
; before it.

(section (atx_heading heading_content: (inline) @name)) @definition.heading
