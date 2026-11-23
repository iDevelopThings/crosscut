; Definitions and references for C#, in Crosscut's capture vocabulary
; (`StructuralRules::tags_query`). Bump `RULES_VERSION` in `src/lib.rs` when this changes;
; the daemon's structural tests hold the version to a hash of this file.

(namespace_declaration name: [(identifier) (qualified_name)] @name) @definition.namespace
; A file-scoped namespace holds the rest of the file, but the grammar ends it at its `;`, so
; its body runs from its declaration to the end of the file: what follows it nests inside it,
; and the `using` directives above it stay outside.
((compilation_unit
  (file_scoped_namespace_declaration name: [(identifier) (qualified_name)] @name) @_from) @definition.namespace
  (#body-from! @_from))

(class_declaration name: (identifier) @name) @definition.type
(struct_declaration name: (identifier) @name) @definition.type
(record_declaration name: (identifier) @name) @definition.type
(enum_declaration name: (identifier) @name) @definition.type
(delegate_declaration name: (identifier) @name) @definition.type
(interface_declaration name: (identifier) @name) @definition.interface
; `using Alias = Target;` names a type or namespace in this file.
(using_directive name: (identifier) @name) @definition.type

(method_declaration name: (identifier) @name) @definition.method
(constructor_declaration name: (identifier) @name) @definition.method
(destructor_declaration name: (identifier) @name) @definition.method
(operator_declaration operator: _ @name) @definition.method
; A conversion has no name but its direction; its type stays a reference.
(conversion_operator_declaration ["implicit" "explicit"] @name) @definition.method
(local_function_statement name: (identifier) @name) @definition.function
(property_declaration name: (identifier) @name) @definition.property
(event_declaration name: (identifier) @name) @definition.property
(event_field_declaration (variable_declaration (variable_declarator name: (identifier) @name))) @definition.property
; An indexer has no name of its own; it is `this[...]`.
(indexer_declaration "this" @name) @definition.property
(field_declaration (variable_declaration (variable_declarator name: (identifier) @name))) @definition.field
(enum_member_declaration name: (identifier) @name) @definition.constant
; A positional record's parameters are its properties.
(record_declaration (parameter_list (parameter name: (identifier) @name) @definition.property))

(invocation_expression
  function: [
    (identifier) @name
    (generic_name (identifier) @name)
    (member_access_expression name: (identifier) @name)
    (member_access_expression name: (generic_name (identifier) @name))
  ]) @reference.calls
(object_creation_expression
  type: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
  ]) @reference.calls

; C# does not say in the syntax whether a base is a class or an interface; an interface base
; of a class or struct is an implementation (`StructuralRules::tags_query`).
(base_list
  [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
    (primary_constructor_base_type type: (identifier) @name)
    (primary_constructor_base_type type: (generic_name (identifier) @name))
  ]) @reference.inherits

; A member implemented for one interface only, such as `void IFoo.Run()`.
(explicit_interface_specifier [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
  ]) @reference.implements

; Every `type:` field in the grammar is a type position: declarations, parameters, casts,
; `typeof`, patterns, and the element of a nullable, array or pointer type.
(_ type: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
  ]) @reference.references
(method_declaration returns: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
  ]) @reference.references
; `o as T` and `o is T` name their type in `right:`.
([(as_expression right: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
  ]) (is_expression right: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
  ])] @reference.references)
; `o is Thing` and `is not Thing` parse as a constant, which may be a type or a value. The
; grammar takes `o is Thing || rest` as the constant `Thing || rest`, so its left is the name.
(constant_pattern [
    (identifier) @name
    (member_access_expression name: (identifier) @name)
    (binary_expression left: (identifier) @name)
  ]) @reference.references
(type_argument_list [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
  ]) @reference.references
(attribute name: [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
  ]) @reference.references
; The receiver of a static call or member, such as `Math` in `Math.Max(a, b)`. The syntax
; cannot tell a type from a local, so only a name in the type-naming convention is taken,
; and so is each inner name of a chain, such as `IO` and `File` in `System.IO.File.Exists`.
((member_access_expression expression: (identifier) @name) @reference.references
  (#match? @name "^\\p{Lu}"))
((member_access_expression expression: (member_access_expression name: (identifier) @name)) @reference.references
  (#match? @name "^\\p{Lu}"))

; A member reached through a value, `this`, `ref` or `in`, such as `v.X`. A call's member is
; a call, and a static receiver a reference, which take the site.
(member_access_expression name: (identifier) @name) @reference.member
; A bare name in the member-naming convention, such as `X` in `Length() => X`, may be a member
; of the enclosing type. A local or parameter of that spelling matches no member, or the
; wrong one as a name-matched candidate.
((identifier) @name @reference.member
  (#match? @name "^[\\p{Lu}_]"))

(using_directive
  !name
  [(identifier) (qualified_name)] @name) @reference.imports
(using_directive
  name: (identifier)
  [
    (identifier) @name
    (generic_name (identifier) @name)
    (qualified_name name: (identifier) @name)
    (qualified_name name: (generic_name (identifier) @name))
  ]) @reference.references
