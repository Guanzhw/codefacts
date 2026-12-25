; =============================================================================
; CodeGraph: JavaScript / JSX Tree-sitter Queries
; =============================================================================
; Same structure as typescript.scm but without type-specific patterns
; (no interfaces, type aliases, enums, type annotations, generics).
; =============================================================================

; ---------------------------------------------------------------------------
; Function declarations
; ---------------------------------------------------------------------------
(function_declaration
  name: (identifier) @name) @definition.function

(generator_function_declaration
  name: (identifier) @name) @definition.function

; Arrow functions and function expressions assigned to variables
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
  name: (identifier) @name) @definition.class

; Class heritage (extends)
(class_declaration
  name: (identifier) @name
  (class_heritage
    (identifier) @superclass)) @definition.class_with_heritage

; ---------------------------------------------------------------------------
; Method definitions (inside class body)
; ---------------------------------------------------------------------------
(method_definition
  name: [(property_identifier) (private_property_identifier)] @name) @definition.method

; Callable initializers are checked by the extractor, including parentheses.
(field_definition
  property: [(property_identifier) (private_property_identifier)] @name
  value: (_) @value) @definition.callable_field

; Static member assignments supply source owners, not dispatch resolution.
(assignment_expression
  left: (member_expression property: (property_identifier) @name) @assignment_target
  "="
  right: (_) @value) @definition.callable_assignment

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
(export_statement) @export

; Re-exports: export { ... } from "mod"
(export_statement
  source: (string) @source) @reexport

; export default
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
