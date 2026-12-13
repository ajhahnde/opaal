(function_definition name: (identifier) @name) @definition.function
(action_definition name: (identifier) @name) @definition.function
(task_definition name: (identifier) @name) @definition.function
(type_declaration name: (identifier) @name) @definition.type
(enum_declaration name: (identifier) @name) @definition.type

(call_expression function: (identifier) @name) @reference.call
(call_expression function: (qualified_name member: (identifier) @name)) @reference.call
(task_definition action: (identifier) @name) @reference.call
(task_definition action: (qualified_name member: (identifier) @name)) @reference.call
