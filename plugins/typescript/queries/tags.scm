; Definitions and references for TypeScript and TSX, in Crosscut's capture vocabulary
; (`StructuralRules::tags_query`). Bump `RULES_VERSION` in `src/lib.rs` when this changes;
; the daemon's structural tests hold the version to a hash of this file.

(function_declaration name: (identifier) @name) @definition.function
(generator_function_declaration name: (identifier) @name) @definition.function
(function_signature name: (identifier) @name) @definition.function
(variable_declarator
  name: (identifier) @name
  value: [(arrow_function) (function_expression) (generator_function)]) @definition.function

(class_declaration name: (type_identifier) @name) @definition.type
(abstract_class_declaration name: (type_identifier) @name) @definition.type
(type_alias_declaration name: (type_identifier) @name) @definition.type
(enum_declaration name: (identifier) @name) @definition.type
(interface_declaration name: (type_identifier) @name) @definition.interface
(internal_module name: [(identifier) (nested_identifier) (string)] @name) @definition.namespace
(module name: [(identifier) (nested_identifier)] @name) @definition.namespace
(module name: (string (string_fragment) @name)) @definition.namespace
; A type parameter is declared where it is listed, not referenced.
(type_parameter name: (type_identifier) @name) @definition.type_parameter

(method_definition name: [(property_identifier) (private_property_identifier)] @name) @definition.method
(method_signature name: [(property_identifier) (private_property_identifier)] @name) @definition.method
(abstract_method_signature name: [(property_identifier) (private_property_identifier)] @name) @definition.method
(public_field_definition name: [(property_identifier) (private_property_identifier)] @name) @definition.field
(property_signature name: [(property_identifier) (private_property_identifier)] @name) @definition.property
; `constructor(private size: number)` declares a field.
([(required_parameter (accessibility_modifier) pattern: (identifier) @name)
  (optional_parameter (accessibility_modifier) pattern: (identifier) @name)] @definition.field)
(enum_body name: (property_identifier) @name @definition.constant)
(enum_assignment name: (property_identifier) @name) @definition.constant

; A module-level `const`, `let` or `var` that is not a function, which the patterns above
; already took: of definitions at one name, the first pattern's is kept.
(program (lexical_declaration (variable_declarator name: (identifier) @name) @definition.variable))
(program (lexical_declaration (variable_declarator name: [
    (object_pattern (shorthand_property_identifier_pattern) @name)
    (object_pattern (pair_pattern value: (identifier) @name))
    (array_pattern (identifier) @name)
  ]) @definition.variable))
(program (export_statement declaration: (lexical_declaration (variable_declarator name: [
    (object_pattern (shorthand_property_identifier_pattern) @name)
    (object_pattern (pair_pattern value: (identifier) @name))
    (array_pattern (identifier) @name)
  ]) @definition.variable)))
(program (variable_declaration (variable_declarator name: (identifier) @name) @definition.variable))
(program (export_statement declaration: (lexical_declaration (variable_declarator name: (identifier) @name) @definition.variable)))
(program (export_statement declaration: (variable_declaration (variable_declarator name: (identifier) @name) @definition.variable)))

(call_expression
  function: [
    (identifier) @name
    (member_expression property: [(property_identifier) (private_property_identifier)] @name)
  ]) @reference.calls
(new_expression
  constructor: [
    (identifier) @name
    (member_expression property: (property_identifier) @name)
  ]) @reference.calls

; A field or method reached through a value or `this`, such as `v.x`. A call's member is a
; call, which takes the site.
(member_expression property: [(property_identifier) (private_property_identifier)] @name) @reference.member

(extends_clause
  value: [
    (identifier) @name
    (member_expression property: (property_identifier) @name)
  ]) @reference.inherits
(implements_clause
  [
    (type_identifier) @name
    (generic_type name: (type_identifier) @name)
    (nested_type_identifier name: (type_identifier) @name)
  ]) @reference.implements
(extends_type_clause
  type: [
    (type_identifier) @name
    (generic_type name: (type_identifier) @name)
    (nested_type_identifier name: (type_identifier) @name)
  ]) @reference.inherits

(type_identifier) @name @reference.references

(import_statement source: (string (string_fragment) @name)) @reference.imports
; A re-export depends on its module as an import does.
(export_statement source: (string (string_fragment) @name)) @reference.imports
(export_specifier name: (identifier) @name) @reference.references
; An imported name refers to what the other module exports under it.
(import_specifier name: (identifier) @name) @reference.references
(import_clause (identifier) @name) @reference.references
