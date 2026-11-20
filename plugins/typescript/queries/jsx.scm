; What TSX adds to `tags.scm`, in the same vocabulary. Bump `RULES_VERSION` in `src/lib.rs`
; when this changes.

; A component used in markup. A lowercase name is an intrinsic element, not a symbol.
((jsx_opening_element name: (identifier) @name) @reference.references (#match? @name "^[^\\p{Ll}]"))
((jsx_self_closing_element name: (identifier) @name) @reference.references (#match? @name "^[^\\p{Ll}]"))
(jsx_opening_element name: (member_expression property: (property_identifier) @name)) @reference.references
(jsx_self_closing_element name: (member_expression property: (property_identifier) @name)) @reference.references
(jsx_opening_element name: (member_expression object: (identifier) @name)) @reference.references
(jsx_self_closing_element name: (member_expression object: (identifier) @name)) @reference.references
