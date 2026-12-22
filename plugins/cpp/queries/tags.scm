; Definitions and references for C++ and C, in Crosscut's capture vocabulary
; (`StructuralRules::tags_query`). Bump `RULES_VERSION` in `src/lib.rs` when this changes;
; the daemon's structural tests hold the version to a hash of this file.
;
; Of patterns capturing one name, the first in this file is kept, so specific ones come first.

; ---- Modules and namespaces ----

; A partition is named as its importers write it, `:Shapes`.
(module_declaration partition: (module_partition) @name) @definition.module
(module_declaration "export" name: (module_name) @name !partition) @definition.module
; An implementation unit belongs to the module its interface defines.
(module_declaration name: (module_name) @name !partition) @declaration.module

(import_declaration name: (module_name) @name) @reference.imports
(import_declaration partition: (module_partition) @name) @reference.imports
(import_declaration header: (string_literal (string_content) @name)) @reference.imports
((import_declaration header: (system_lib_string) @name) @reference.imports
  (#name! @name "<(.*)>"))
(preproc_include path: (string_literal (string_content) @name)) @reference.imports
((preproc_include path: (system_lib_string) @name) @reference.imports
  (#name! @name "<(.*)>"))

(namespace_definition name: (namespace_identifier) @name) @definition.namespace
; `namespace a::b` is `b`, held by `a`.
((namespace_definition name: (nested_namespace_specifier) @name) @definition.namespace
  (#name! @name "(\\w+)\\s*$"))
(namespace_definition
  name: (nested_namespace_specifier . (namespace_identifier) @name
    [(namespace_identifier) (nested_namespace_specifier)])) @reference.contains
(namespace_definition
  name: (nested_namespace_specifier
    (nested_namespace_specifier . (namespace_identifier) @name
      [(namespace_identifier) (nested_namespace_specifier)]))) @reference.contains
(namespace_definition
  name: (nested_namespace_specifier
    (nested_namespace_specifier
      (nested_namespace_specifier . (namespace_identifier) @name
        [(namespace_identifier) (nested_namespace_specifier)])))) @reference.contains

(namespace_alias_definition name: (namespace_identifier) @name
  [(namespace_identifier) (nested_namespace_specifier)] @type .) @definition.namespace

; ---- Types ----

(class_specifier
  name: [
    (type_identifier) @name
    (template_type name: (type_identifier) @name)
    (qualified_identifier name: (type_identifier) @name)
    (qualified_identifier name: (template_type name: (type_identifier) @name))
  ]
  body: (_)) @definition.type
(class_specifier
  name: (qualified_identifier scope: [
    (namespace_identifier) @name
    (template_type name: (type_identifier) @name)
  ])
  body: (_)) @reference.contains
(struct_specifier
  name: [
    (type_identifier) @name
    (template_type name: (type_identifier) @name)
    (qualified_identifier name: (type_identifier) @name)
    (qualified_identifier name: (template_type name: (type_identifier) @name))
  ]
  body: (_)) @definition.type
(struct_specifier
  name: (qualified_identifier scope: [
    (namespace_identifier) @name
    (template_type name: (type_identifier) @name)
  ])
  body: (_)) @reference.contains
(union_specifier
  name: [
    (type_identifier) @name
    (template_type name: (type_identifier) @name)
    (qualified_identifier name: (type_identifier) @name)
    (qualified_identifier name: (template_type name: (type_identifier) @name))
  ]
  body: (_)) @definition.type
(union_specifier
  name: (qualified_identifier scope: [
    (namespace_identifier) @name
    (template_type name: (type_identifier) @name)
  ])
  body: (_)) @reference.contains
(enum_specifier
  name: [
    (type_identifier) @name
    (template_type name: (type_identifier) @name)
    (qualified_identifier name: (type_identifier) @name)
    (qualified_identifier name: (template_type name: (type_identifier) @name))
  ]
  body: (_)) @definition.type
(enum_specifier
  name: (qualified_identifier scope: [
    (namespace_identifier) @name
    (template_type name: (type_identifier) @name)
  ])
  body: (_)) @reference.contains
; `class Widget;` alone. In a declaration, `struct Widget w;`, it is a use.
((class_specifier name: (type_identifier) @name !body) @declaration.type
  (#not-in! "declaration" "field_declaration" "parameter_declaration"
    "optional_parameter_declaration" "type_descriptor" "function_definition" "type_definition"
    "for_range_loop" "new_expression"))
(field_declaration type: (class_specifier name: (type_identifier) @name !body) !declarator)
  @declaration.type
((struct_specifier name: (type_identifier) @name !body) @declaration.type
  (#not-in! "declaration" "field_declaration" "parameter_declaration"
    "optional_parameter_declaration" "type_descriptor" "function_definition" "type_definition"
    "for_range_loop" "new_expression"))
(field_declaration type: (struct_specifier name: (type_identifier) @name !body) !declarator)
  @declaration.type
((union_specifier name: (type_identifier) @name !body) @declaration.type
  (#not-in! "declaration" "field_declaration" "parameter_declaration"
    "optional_parameter_declaration" "type_descriptor" "function_definition" "type_definition"
    "for_range_loop" "new_expression"))
(field_declaration type: (union_specifier name: (type_identifier) @name !body) !declarator)
  @declaration.type
((enum_specifier name: (type_identifier) @name !body) @declaration.type
  (#not-in! "declaration" "field_declaration" "parameter_declaration"
    "optional_parameter_declaration" "type_descriptor" "function_definition" "type_definition"
    "for_range_loop" "new_expression"))
(field_declaration type: (enum_specifier name: (type_identifier) @name !body) !declarator)
  @declaration.type

(alias_declaration name: (type_identifier) @name type: (type_descriptor type: (_) @type))
  @definition.type
; `typedef struct Legacy { ... } LegacyT;`: `LegacyT` does not hold `Legacy`.
((type_definition type: (_ name: (type_identifier) @type body: (_))
  declarator: (type_identifier) @name @_from) @definition.type
  (#body-from! @_from))
((type_definition type: (_ !name body: (_)) declarator: (type_identifier) @name)
  @definition.type)
(type_definition type: (_) @type declarator: (type_identifier) @name) @definition.type
(type_definition declarator: (_ declarator: (type_identifier) @name)) @definition.type
(type_definition
  declarator: (function_declarator
    declarator: (parenthesized_declarator (_ declarator: (type_identifier) @name))))
  @definition.type
(concept_definition name: (identifier) @name) @definition.type
(enumerator name: (identifier) @name) @definition.constant

(base_class_clause [
  (type_identifier) @name
  (template_type name: (type_identifier) @name)
  (qualified_identifier name: (type_identifier) @name)
  (qualified_identifier name: (template_type name: (type_identifier) @name))
  (qualified_identifier name: (qualified_identifier name: (type_identifier) @name))
  (qualified_identifier name: (qualified_identifier name: (template_type name: (type_identifier) @name)))
]) @reference.inherits

; ---- Tests ----

; `TEST_CASE("adds two") { ... }` is named by what it says it proves.
(macro_block arguments: (argument_list . (string_literal . (string_content) @name)))
  @definition.test
((function_definition
  !type
  declarator: (function_declarator
    declarator: (identifier) @_macro
    parameters: (parameter_list
      . (parameter_declaration)
      . (parameter_declaration type: (type_identifier) @name) .))) @definition.test
  (#any-of? @_macro "TEST" "TEST_F" "TEST_P" "TYPED_TEST" "TYPED_TEST_P"))

; ---- Functions ----

; Declared or defined in a class. A constructor is an identifier there.
(field_declaration_list
  [
    (function_definition type: (_)? @type declarator: (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters)) @definition.method
    (template_declaration
      (function_definition type: (_)? @type declarator: (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters)) @definition.method)
    (declaration declarator: (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters)) @declaration.method
    (template_declaration
      (declaration declarator: (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters)) @declaration.method)
  ])
(field_declaration_list
  (function_definition type: (_)? @type declarator: [
    (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
  ]) @definition.method)
(field_declaration_list
  (template_declaration (function_definition type: (_)? @type declarator: [
    (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
  ]) @definition.method))
(field_declaration_list
  (template_declaration (function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: (identifier) @name parameters: (parameter_list) @parameters))
  ]) @definition.method))
(field_declaration_list
  (template_declaration (declaration declarator: [
    (function_declarator declarator: [(identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: [(identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: [(identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: [(identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
  ]) @declaration.method))
(field_declaration_list
  (declaration declarator: (function_declarator declarator: (destructor_name) @name parameters: (parameter_list) @parameters)) @declaration.method)
; `= 0` declares nothing that is defined elsewhere, as a rule.
(field_declaration type: (_)? @type declarator: [
    (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: [(field_identifier) (operator_name)] @name parameters: (parameter_list) @parameters))
    (reference_declarator (function_declarator declarator: [(field_identifier) (operator_name)] @name parameters: (parameter_list) @parameters))
  ] default_value: (number_literal)) @definition.method
(field_declaration type: (_)? @type declarator: [
    (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: [(field_identifier) (destructor_name) (operator_name)] @name parameters: (parameter_list) @parameters))
  ]) @declaration.method
; Defined outside its class or namespace: `Widget::Draw`, up to `a::b::Widget::Draw`.
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]) parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]) parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]) parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]) parameters: (parameter_list) @parameters))
  ]) @definition.method
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])) parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])) parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])) parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])) parameters: (parameter_list) @parameters))
  ]) @definition.method
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]))) parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]))) parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]))) parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ]))) parameters: (parameter_list) @parameters))
  ]) @definition.method
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])))) parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])))) parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])))) parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: [
      (identifier) @name
      (destructor_name) @name
      (operator_name) @name
      (template_function name: (identifier) @name)
    ])))) parameters: (parameter_list) @parameters))
  ]) @definition.method
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))))
    (reference_declarator (function_declarator declarator: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))
  ]) @reference.contains
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))))
    (reference_declarator (function_declarator declarator: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))))
  ]) @reference.contains
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))))
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))))))
    (reference_declarator (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))))
  ]) @reference.contains
(function_definition type: (_)? @type declarator: [
    (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))))
    (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))))))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ])))))))
    (reference_declarator (function_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @name
      (template_type name: (type_identifier) @name)
    ]))))))
  ]) @reference.contains
; Elsewhere: a function, unless a test macro.
((function_definition type: (_)? @type declarator: [
    (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters))
  ]) @definition.function
  (#not-any-of? @name "TEST" "TEST_F" "TEST_P" "TYPED_TEST" "TYPED_TEST_P"))
; In a block, `Widget w(name);` is a local that only reads like a declaration.
((declaration type: (_)? @type declarator: [
    (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters)
    (pointer_declarator declarator: (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters))
    (pointer_declarator declarator: (pointer_declarator declarator: (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters)))
    (reference_declarator (function_declarator declarator: [(identifier) (operator_name)] @name parameters: (parameter_list) @parameters))
  ]) @declaration.function
  (#not-in! "compound_statement" "case_statement" "init_statement" "for_statement"))

; ---- Values ----

(field_declaration type: (_) @type declarator: [
    (field_identifier) @name
    (pointer_declarator declarator: (field_identifier) @name)
    (pointer_declarator declarator: (pointer_declarator declarator: (field_identifier) @name))
    (reference_declarator (field_identifier) @name)
    (array_declarator declarator: (field_identifier) @name)
    (member_pointer_declarator (field_identifier) @name)
  ]) @definition.field
((declaration type: (_) @type declarator: [
    (identifier) @name
    (pointer_declarator declarator: (identifier) @name)
    (pointer_declarator declarator: (pointer_declarator declarator: (identifier) @name))
    (reference_declarator (identifier) @name)
    (array_declarator declarator: (identifier) @name)
    (init_declarator declarator: (identifier) @name)
    (init_declarator declarator: (pointer_declarator declarator: (identifier) @name))
    (init_declarator declarator: (reference_declarator (identifier) @name))
    (init_declarator declarator: (array_declarator declarator: (identifier) @name))
  ]) @definition.variable
  (#not-in! "compound_statement" "case_statement" "init_statement" "for_statement" "field_declaration_list"))
; A static member, defined outside its class.
(declaration type: (_) @type
  declarator: (init_declarator declarator: (qualified_identifier name: (identifier) @name)))
  @definition.field
(declaration type: (_) @type
  declarator: (init_declarator declarator: (qualified_identifier name: (qualified_identifier name: (identifier) @name))))
  @definition.field
(declaration type: (_) @type
  declarator: (init_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier name: (identifier) @name)))))
  @definition.field
(declaration
  declarator: (init_declarator declarator: (qualified_identifier scope: [
    (namespace_identifier) @name
    (template_type name: (type_identifier) @name)
  ]))) @reference.contains
(declaration
  declarator: (init_declarator declarator: (qualified_identifier name: (qualified_identifier scope: [
    (namespace_identifier) @name
    (template_type name: (type_identifier) @name)
  ])))) @reference.contains
(declaration
  declarator: (init_declarator declarator: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
    (namespace_identifier) @name
    (template_type name: (type_identifier) @name)
  ]))))) @reference.contains
(preproc_def name: (identifier) @name value: (_)) @definition.macro
(preproc_function_def name: (identifier) @name parameters: (preproc_params) @parameters)
  @definition.macro

; ---- What a local or parameter is ----

; `auto x = box.Lid();`, `= Make(...)`, `= box.lid`.
(declaration type: (placeholder_type_specifier) declarator: (init_declarator
  declarator: [(identifier) @name (_ (identifier) @name)]
  value: [
    (call_expression function: [
      (identifier) @given @bare
      (template_function name: (identifier) @given @bare)
      (qualified_identifier scope: [
        (namespace_identifier) @scope
        (template_type name: (type_identifier) @scope)
      ] name: (identifier) @given)
      (qualified_identifier name: (qualified_identifier scope: [
        (namespace_identifier) @scope
        (template_type name: (type_identifier) @scope)
      ] name: (identifier) @given))
      (field_expression argument: (identifier) @receiver field: (field_identifier) @given)
      (field_expression argument: (this) @own field: (field_identifier) @given)
      (field_expression argument: (field_expression argument: (this) field: (field_identifier) @receiver)
        field: (field_identifier) @given)
    ])
    (field_expression argument: (identifier) @receiver field: (field_identifier) @given)
  ])) @binding

; `auto x = new Widget`, `= Widget{...}`, `= std::make_unique<Widget>(...)`, `= static_cast<Widget*>(...)`.
(declaration declarator: (init_declarator
  declarator: [(identifier) @name (_ (identifier) @name)]
  value: [
    (new_expression type: (_) @type)
    (compound_literal_expression type: (_) @type)
  ])) @binding
((declaration declarator: (init_declarator
  declarator: [(identifier) @name (_ (identifier) @name)]
  value: (call_expression function: [
    (template_function name: (identifier) @_make
      arguments: (template_argument_list . (type_descriptor type: (_) @type)))
    (qualified_identifier name: (template_function name: (identifier) @_make
      arguments: (template_argument_list . (type_descriptor type: (_) @type))))
  ]))) @binding
  (#any-of? @_make "make_unique" "make_shared" "static_cast" "dynamic_cast" "reinterpret_cast"
    "const_cast" "static_pointer_cast" "dynamic_pointer_cast" "Cast" "CastChecked" "NewObject"
    "MakeShared" "MakeUnique" "CreateDefaultSubobject" "cast" "dyn_cast" "dyn_cast_or_null"))
(declaration type: (_) @type declarator: [
    (identifier) @name
    (pointer_declarator declarator: (identifier) @name)
    (pointer_declarator declarator: (pointer_declarator declarator: (identifier) @name))
    (reference_declarator (identifier) @name)
    (array_declarator declarator: (identifier) @name)
    (init_declarator declarator: (identifier) @name)
    (init_declarator declarator: (pointer_declarator declarator: (identifier) @name))
    (init_declarator declarator: (reference_declarator (identifier) @name))
    (init_declarator declarator: (array_declarator declarator: (identifier) @name))
  ]) @binding
(parameter_declaration type: (_) @type declarator: [
    (identifier) @name
    (pointer_declarator declarator: (identifier) @name)
    (pointer_declarator declarator: (pointer_declarator declarator: (identifier) @name))
    (reference_declarator (identifier) @name)
    (array_declarator declarator: (identifier) @name)
  ]) @binding
(optional_parameter_declaration type: (_) @type declarator: [
    (identifier) @name
    (pointer_declarator declarator: (identifier) @name)
    (pointer_declarator declarator: (pointer_declarator declarator: (identifier) @name))
    (reference_declarator (identifier) @name)
    (array_declarator declarator: (identifier) @name)
  ]) @binding
(for_range_loop type: (_) @type declarator: [
    (identifier) @name
    (pointer_declarator declarator: (identifier) @name)
    (pointer_declarator declarator: (pointer_declarator declarator: (identifier) @name))
    (reference_declarator (identifier) @name)
    (array_declarator declarator: (identifier) @name)
  ]) @binding
(for_range_loop declarator: (_ (structured_binding_declarator (identifier) @name))) @binding
(for_range_loop declarator: (structured_binding_declarator (identifier) @name)) @binding
(declaration declarator: (init_declarator
  declarator: [
    (structured_binding_declarator (identifier) @name)
    (reference_declarator (structured_binding_declarator (identifier) @name))
  ])) @binding
(condition_clause value: (declaration type: (_) @type
  declarator: [(identifier) @name (_ (identifier) @name)]) @binding)
(lambda_capture_initializer left: (identifier) @name) @binding

; A type the text does not say, and one its user chooses.
((auto) @name @opaque)
(type_parameter_declaration (type_identifier) @name) @opaque
(optional_type_parameter_declaration name: (type_identifier) @name) @opaque
(variadic_type_parameter_declaration (type_identifier) @name) @opaque
(template_parameter_list (parameter_declaration declarator: (identifier) @name) @opaque)

; ---- Calls ----

((call_expression function: [
  (identifier) @name @bare
  (template_function name: (identifier) @name @bare)
] arguments: (argument_list) @arguments) @reference.calls
  (#not-any-of? @name "static_cast" "dynamic_cast" "reinterpret_cast" "const_cast" "decltype"
    "alignof" "noexcept"))
(call_expression function: (qualified_identifier scope: [
      (namespace_identifier) @scope
      (template_type name: (type_identifier) @scope)
    ] name: [
      (identifier) @name
      (template_function name: (identifier) @name)
    ])
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @scope
      (template_type name: (type_identifier) @scope)
    ] name: [
      (identifier) @name
      (template_function name: (identifier) @name)
    ]))
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @scope
      (template_type name: (type_identifier) @scope)
    ] name: [
      (identifier) @name
      (template_function name: (identifier) @name)
    ])))
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (qualified_identifier !scope name: (identifier) @name)
  arguments: (argument_list) @arguments) @reference.calls

; Through `this`, a value, a member of `this`, what a call or member gives, a cast or a new
; value, and last any expression, which only says that the name is a member.
(call_expression function: (field_expression argument: (this) @own field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (field_expression argument: (parenthesized_expression (pointer_expression argument: (this) @own)) field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (field_expression argument: (identifier) @receiver field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (field_expression argument: (field_expression argument: (this) field: (field_identifier) @receiver) field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (field_expression argument: [
    (call_expression function: [
      (identifier) @given @bare
      (template_function name: (identifier) @given @bare)
      (qualified_identifier scope: [
        (namespace_identifier) @scope
        (template_type name: (type_identifier) @scope)
      ] name: (identifier) @given)
      (qualified_identifier name: (qualified_identifier scope: [
        (namespace_identifier) @scope
        (template_type name: (type_identifier) @scope)
      ] name: (identifier) @given))
      (field_expression argument: (identifier) @receiver field: (field_identifier) @given)
      (field_expression argument: (this) @own field: (field_identifier) @given)
      (field_expression argument: (field_expression argument: (this) field: (field_identifier) @receiver)
        field: (field_identifier) @given)
    ])
    (field_expression argument: (identifier) @receiver field: (field_identifier) @given)
  ] field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls
((call_expression function: (field_expression argument: (call_expression function: [
      (template_function name: (identifier) @_make
        arguments: (template_argument_list . (type_descriptor type: (_) @scope)))
      (qualified_identifier name: (template_function name: (identifier) @_make
        arguments: (template_argument_list . (type_descriptor type: (_) @scope))))
    ]) field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls
  (#any-of? @_make "make_unique" "make_shared" "static_cast" "dynamic_cast" "reinterpret_cast"
    "const_cast" "static_pointer_cast" "dynamic_pointer_cast" "Cast" "CastChecked" "NewObject"
    "MakeShared" "MakeUnique" "CreateDefaultSubobject" "cast" "dyn_cast" "dyn_cast_or_null"))
(call_expression function: (field_expression argument: [
    (new_expression type: (_) @scope)
    (parenthesized_expression (new_expression type: (_) @scope))
    (compound_literal_expression type: (_) @scope)
  ] field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls
(call_expression function: (field_expression argument: (_) @receiver field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ])
  arguments: (argument_list) @arguments) @reference.calls

; ---- Other uses ----

(field_expression argument: (this) @own field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
(field_expression argument: (parenthesized_expression (pointer_expression argument: (this) @own)) field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
(field_expression argument: (identifier) @receiver field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
(field_expression argument: (field_expression argument: (this) field: (field_identifier) @receiver) field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
(field_expression argument: [
    (call_expression function: [
      (identifier) @given @bare
      (template_function name: (identifier) @given @bare)
      (qualified_identifier scope: [
        (namespace_identifier) @scope
        (template_type name: (type_identifier) @scope)
      ] name: (identifier) @given)
      (qualified_identifier name: (qualified_identifier scope: [
        (namespace_identifier) @scope
        (template_type name: (type_identifier) @scope)
      ] name: (identifier) @given))
      (field_expression argument: (identifier) @receiver field: (field_identifier) @given)
      (field_expression argument: (this) @own field: (field_identifier) @given)
      (field_expression argument: (field_expression argument: (this) field: (field_identifier) @receiver)
        field: (field_identifier) @given)
    ])
    (field_expression argument: (identifier) @receiver field: (field_identifier) @given)
  ] field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
((field_expression argument: (call_expression function: [
      (template_function name: (identifier) @_make
        arguments: (template_argument_list . (type_descriptor type: (_) @scope)))
      (qualified_identifier name: (template_function name: (identifier) @_make
        arguments: (template_argument_list . (type_descriptor type: (_) @scope))))
    ]) field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
  (#any-of? @_make "make_unique" "make_shared" "static_cast" "dynamic_cast" "reinterpret_cast"
    "const_cast" "static_pointer_cast" "dynamic_pointer_cast" "Cast" "CastChecked" "NewObject"
    "MakeShared" "MakeUnique" "CreateDefaultSubobject" "cast" "dyn_cast" "dyn_cast_or_null"))
(field_expression argument: [
    (new_expression type: (_) @scope)
    (parenthesized_expression (new_expression type: (_) @scope))
    (compound_literal_expression type: (_) @scope)
  ] field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
(field_expression argument: (_) @receiver field: [
    (field_identifier) @name
    (template_method name: (field_identifier) @name)
  ]) @reference.member
(qualified_identifier scope: [
      (namespace_identifier) @scope
      (template_type name: (type_identifier) @scope)
    ] name: [
      (identifier) @name
      (template_function name: (identifier) @name)
    ]) @reference.references
(qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @scope
      (template_type name: (type_identifier) @scope)
    ] name: [
      (identifier) @name
      (template_function name: (identifier) @name)
    ])) @reference.references
(qualified_identifier name: (qualified_identifier name: (qualified_identifier scope: [
      (namespace_identifier) @scope
      (template_type name: (type_identifier) @scope)
    ] name: [
      (identifier) @name
      (template_function name: (identifier) @name)
    ]))) @reference.references
(field_initializer (field_identifier) @name @own) @reference.member
; A member by its bare name; one that is a local, a parameter or no member gives nothing.
((identifier) @name @bare @reference.member
  (#not-in! "module_name" "macro_block" "qualified_identifier" "destructor_name"
    "attribute" "preproc_def" "preproc_ifdef" "preproc_defined"))

((type_identifier) @name @reference.type)
