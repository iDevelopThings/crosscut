; Definitions and references for Go, in Crosscut's capture vocabulary
; (`StructuralRules::tags_query`). Bump `RULES_VERSION` in `src/lib.rs` when this changes;
; the daemon's structural tests hold the version to a hash of this file.

(package_clause (package_identifier) @name) @definition.module

(function_declaration name: (identifier) @name) @definition.function
(method_declaration name: (field_identifier) @name) @definition.method
(method_elem name: (field_identifier) @name) @definition.method

(type_spec name: (type_identifier) @name type: (interface_type)) @definition.interface
(type_spec
  name: (type_identifier) @name
  type: [
    (struct_type) (type_identifier) (qualified_type) (generic_type) (pointer_type)
    (slice_type) (array_type) (implicit_length_array_type) (map_type) (channel_type)
    (function_type) (parenthesized_type) (negated_type)
  ]) @definition.type
(type_alias name: (type_identifier) @name) @definition.type

(field_declaration name: (field_identifier) @name) @definition.field
; The blank identifier `_` declares nothing.
(source_file (const_declaration (const_spec name: (identifier) @name) @definition.constant)
  (#not-eq? @name "_"))
(source_file (var_declaration (var_spec name: (identifier) @name) @definition.variable)
  (#not-eq? @name "_"))
; `var ( ... )` groups its specs in a list; `const ( ... )` does not.
(source_file (var_declaration (var_spec_list (var_spec name: (identifier) @name) @definition.variable))
  (#not-eq? @name "_"))

; A method belongs to its receiver's type, which is declared outside it.
(method_declaration
  receiver: (parameter_list
    (parameter_declaration
      type: [
        (type_identifier) @name
        (pointer_type (type_identifier) @name)
        (generic_type type: (type_identifier) @name)
        (pointer_type (generic_type type: (type_identifier) @name))
      ]))) @reference.contains

; A field or method reached through a value or a pointer, such as `v.X`. A call's selector
; is a call, which takes the site.
(selector_expression field: (field_identifier) @name) @reference.member

(call_expression
  function: [
    (identifier) @name
    (selector_expression field: (field_identifier) @name)
    (parenthesized_expression (identifier) @name)
    (parenthesized_expression (selector_expression field: (field_identifier) @name))
  ]) @reference.calls

; An embedded field: the struct or interface takes the embedded type's members.
(field_declaration
  !name
  type: [
    (type_identifier) @name
    (qualified_type name: (type_identifier) @name)
    (pointer_type (type_identifier) @name)
    (pointer_type (qualified_type name: (type_identifier) @name))
    (generic_type type: (type_identifier) @name)
  ]) @reference.inherits

; An embedded interface: the interface takes its methods.
(interface_type
  (type_elem
    [
      (type_identifier) @name
      (qualified_type name: (type_identifier) @name)
      (generic_type type: (type_identifier) @name)
    ])) @reference.inherits

; Predeclared types name nothing in the workspace.
((type_identifier) @name @reference.references
  (#not-any-of? @name
    "any" "bool" "byte" "comparable" "complex64" "complex128" "error" "float32" "float64"
    "int" "int8" "int16" "int32" "int64" "rune" "string"
    "uint" "uint8" "uint16" "uint32" "uint64" "uintptr"))

(import_spec
  path: [
    (interpreted_string_literal (interpreted_string_literal_content) @name)
    (raw_string_literal (raw_string_literal_content) @name)
  ]) @reference.imports
