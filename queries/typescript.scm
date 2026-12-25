; =============================================================================
; CodeGraph: TypeScript / TSX Tree-sitter Queries
; =============================================================================
; Captures follow the convention:
;   @definition.<kind>  – a symbol definition (function, class, method, ...)
;   @reference.<kind>   – a reference to a symbol (call, type, class, ...)
;   @import / @export    – module boundary crossings
;   @name               – the identifier token for a definition
;   @source             – the module specifier string in import/export
; =============================================================================

; ---------------------------------------------------------------------------
; Function declarations
; ---------------------------------------------------------------------------
(function_declaration
  name: (identifier) @name) @definition.function

(generator_function_declaration
  name: (identifier) @name) @definition.function

; Arrow functions and function expressions assigned to const/let/var
(lexical_declaration
  (variable_declarator
    name: (identifier) @name
    value: [(arrow_function) (function_expression)]) @definition.function)

(variable_declaration
  (variable_declarator
    name: (identifier) @name
    value: [(arrow_function) (function_expression)]) @definition.function)

; ---------------------------------------------------------------------------
; Class declarations
; ---------------------------------------------------------------------------
(class_declaration
  name: (type_identifier) @name) @definition.class

(abstract_class_declaration
  name: (type_identifier) @name) @definition.class

; Class heritage (extends / implements)
(class_declaration
  name: (type_identifier) @name
  (class_heritage
    (extends_clause
      value: (identifier) @superclass))) @definition.class_with_heritage

(class_declaration
  (class_heritage
    (implements_clause
      (type_identifier) @interface_name))) @implements

; ---------------------------------------------------------------------------
; Method definitions (inside class body)
; ---------------------------------------------------------------------------
(method_definition
  name: [(property_identifier) (private_property_identifier)] @name) @definition.method

; The extractor checks that the initializer is callable after transparent wrappers.
(public_field_definition
  name: [(property_identifier) (private_property_identifier)] @name
  value: (_) @value) @definition.callable_field

; ---------------------------------------------------------------------------
; Static member assignments supply source owners, not dispatch resolution.
(assignment_expression
  left: (member_expression property: (property_identifier) @name) @assignment_target
  "="
  right: (_) @value) @definition.callable_assignment

; ---------------------------------------------------------------------------
; Interface declarations
; ---------------------------------------------------------------------------
(interface_declaration
  name: (type_identifier) @name) @definition.interface

; Interface extends
(interface_declaration
  name: (type_identifier) @name
  (extends_type_clause
    (type_identifier) @superinterface)) @definition.interface_extends

; ---------------------------------------------------------------------------
; Type alias declarations
; ---------------------------------------------------------------------------
(type_alias_declaration
  name: (type_identifier) @name) @definition.type

; ---------------------------------------------------------------------------
; Enum declarations
; ---------------------------------------------------------------------------
(enum_declaration
  name: (identifier) @name) @definition.enum

; ---------------------------------------------------------------------------
; Variable declarations (non-function values)
; ---------------------------------------------------------------------------
(lexical_declaration
  (variable_declarator
    name: (identifier) @name
    value: (_) @value) @definition.variable
  (#not-match? @value "^(arrow_function|function_expression)$"))

; ---------------------------------------------------------------------------
; Import statements
; ---------------------------------------------------------------------------
; Bind specifiers from this statement, including aliases, type imports
; and mixed clauses. Separate query matches lose the module source.
(import_statement
  source: (string) @source) @import

; ---------------------------------------------------------------------------
; Export statements
; ---------------------------------------------------------------------------
; export { ... }
(export_statement) @export

; Re-exports: export { ... } from "mod"
(export_statement
  source: (string) @source) @reexport

; export default ...
(export_statement
  "default" @is_default) @export_default

; ---------------------------------------------------------------------------
; Call expressions
; ---------------------------------------------------------------------------
; Direct calls: foo()
(call_expression
  function: (identifier) @name) @reference.call

; Method calls: obj.method()
(call_expression
  function: (member_expression
    object: (identifier) @object
    property: (property_identifier) @method)) @reference.call

; Chained method calls: obj.a.b()
(call_expression
  function: (member_expression
    property: (property_identifier) @method)) @reference.method_call

; Private names use the enclosing class only.
(call_expression
  function: (member_expression
    property: (private_property_identifier) @method)) @reference.method_call

; new X()
(new_expression
  constructor: (identifier) @name) @reference.class

; ---------------------------------------------------------------------------
; Type references (TypeScript-specific)
; ---------------------------------------------------------------------------
; Variable type annotations: x: Foo
(type_annotation
  (type_identifier) @name) @reference.type

; Generic type arguments: Promise<Foo>
(generic_type
  name: (type_identifier) @name) @reference.type

; Module-level var declarations can be exported directly or by a later
; export list. Leave function-scoped var bindings out of the module index.
[
  (program
    (variable_declaration
      (variable_declarator name: (identifier) @name value: (_) @value) @definition.variable))
  (export_statement
    declaration: (variable_declaration
      (variable_declarator name: (identifier) @name value: (_) @value) @definition.variable))
]
