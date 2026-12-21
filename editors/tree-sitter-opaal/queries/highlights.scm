[
  "action" "as" "catch" "def" "effects" "else" "enum"
  "export" "for" "if" "import" "in" "let" "match" "mut" "return" "task"
  "throw" "try" "type" "unset" "while"
] @keyword
[(break_statement) (continue_statement)] @keyword

[
  "=" "+=" "-=" "*=" "/=" "%=" "==" "!=" "<" "<=" ">" ">="
  "+" "-" "*" "/" "%" "!" ".." "..=" "..." "->" "=>"
  "|" "|&" "&&" "||" "&" "^" ">>" ">&"
] @operator

["(" ")" "[" "]" "{" "}"] @punctuation.bracket
["," "." ":" ";" "::"] @punctuation.delimiter

(comment) @comment
(line_continuation) @string.escape
[(single_quoted_string) (double_quoted_string)] @string
[(escape_sequence) (escaped_brace) (bare_escape)] @string.escape
(interpolation ["{" "}"] @punctuation.special)
[(integer) (float)] @number
[(boolean) (null)] @constant.builtin

(module_name (identifier) @module)
(qualified_name namespace: (identifier) @module)
(import_entry alias: (identifier) @module)

(type_reference name: (identifier) @type)
(type_reference name: (qualified_name member: (identifier) @type))
(type_parameter name: (identifier) @type)
(type_constraint (identifier) @type)
(type_declaration name: (identifier) @type)
(enum_declaration name: (identifier) @type)
(enum_variant name: (identifier) @constructor)
(nominal_record_expression type: (identifier) @type)
(nominal_record_expression type: (qualified_name member: (identifier) @type))
(record_pattern type: (identifier) @type)
(variant_pattern variant: (identifier) @constructor)
((match_expression_arm pattern: (identifier) @variable)
 (#not-eq? @variable "_"))
(match_expression_arm pattern: (qualified_name member: (identifier) @constructor .))
(match_expression_arm pattern: (variant_pattern
  variant: (qualified_name member: (identifier) @constructor .)))
(invalid_match_arm_list) @error

(function_definition name: (identifier) @function)
(action_definition name: (identifier) @function)
(task_definition name: (identifier) @function)
(task_definition action: (identifier) @function)
(task_definition action: (qualified_name member: (identifier) @function))
(command_name) @function
(job_statement (identifier) @function)
(call_expression function: (identifier) @function)
(call_expression function: (qualified_name member: (identifier) @function))
(parameter pattern: (identifier) @variable.parameter)

(type_field name: (identifier) @property)
(record_field name: (identifier) @property)
(pattern_field name: (identifier) @property)
(member_expression member: (identifier) @property)
(effect family: (identifier) @module operation: (identifier) @function)

((builtin_reference) @variable.builtin
 (#any-of? @variable.builtin "@status" "@args"))

((call_expression function: (builtin_reference) @function.builtin)
 (#any-of? @function.builtin "@env" "@float" "@glob" "@int" "@number"))

((type_reference name: (identifier) @type.builtin)
 (#any-of? @type.builtin
  "Any" "Bool" "ByteSize" "Bytes" "Closure" "Duration" "Error" "Float"
  "Function" "Int" "List" "Null" "Number" "Path" "Range" "Record" "Status" "String" "Table"))

([
  (command !force name: (command_name) @function.builtin)
  (job_statement (identifier) @function.builtin)
  (pipeline left: (identifier) @function.builtin)
  (pipeline right: (identifier) @function.builtin)
  (and_chain left: (identifier) @function.builtin)
  (and_chain right: (identifier) @function.builtin)
  (or_chain left: (identifier) @function.builtin)
  (or_chain right: (identifier) @function.builtin)
 ]
 (#any-of? @function.builtin
  "bg" "cd" "check" "collect" "decode" "each" "encode" "exit" "fg" "first"
  "from" "get" "help" "jobs" "kill" "last" "length" "lines" "ls" "open"
  "pwd" "save" "select" "sort" "to" "update" "wait" "where" "which"))
