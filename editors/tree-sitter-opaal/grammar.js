const operators = [
  ['==', '!='],
  ['<', '<=', '>', '>=', 'in'],
  ['..', '..='],
  ['+', '-'],
  ['*', '/', '%'],
];
const commandHeadText = /[^=!+*\/%. \t\r\n;|&<>()\[\]{}'"\\$\x00-]+/;
const assignmentEquals = $ => alias($._assignment_equals, '=');

function assignmentTail($, value, invalidOperator = $._invalid_assignment) {
  return choice(
    seq(assignmentEquals($), layout($), value),
    // Keep an unfinished value on this statement. The missing '=' marks the
    // malformed statement as an error.
    seq(
      alias(invalidOperator, $.invalid_assignment_operator),
      repeat(choice('==', '=>', '=')), optional($.invalid_assignment_value),
      alias($._expected_assignment_equals, '='),
    ),
  );
}

function layout($) {
  return optional($._line_breaks);
}

function continuationLayout($, newline) {
  return optional(seq(newline, layout($)));
}

// Delimited lists can span lines and allow a trailing comma.
function commaList($, item, first = item) {
  return seq(first, layout($), repeat(seq(',', layout($), item, layout($))), optional(seq(',', layout($))));
}

function delimited($, open, item, close, allowEmpty = true) {
  const contents = commaList($, item);
  return seq(open, layout($), allowEmpty ? optional(contents) : contents, close);
}

function tuple($, item) {
  return seq('(', layout($), item, layout($), ',', layout($), commaList($, item), ')');
}

function nominalFields($, first) {
  return seq('{', layout($), commaList($, alias($._named_record_field, $.record_field), first), '}');
}

function statements($, statement, allowJobs = false) {
  const terminated = seq(statement, repeat1($._separator));
  return seq(
    repeat($._separator),
    repeat(allowJobs ? choice(terminated, seq(alias($.background_job, $.job_statement), repeat($._separator))) : terminated),
    optional(statement),
  );
}

function expressions(continued, expression = $ => continued ? $._continued_expression : $._expression) {
  const gap = $ => continued ? [continuationLayout($, $._postfix_newline)] : [];
  const binaryGaps = $ => [
    $._equality_newline, $._comparison_newline, $._range_newline, $._sum_newline, $._product_newline,
  ];
  return {
    binary_expression: $ => choice(...operators.map((group, index) => prec.left(index + 1, seq(
      field('left', expression($)), ...(continued ? [continuationLayout($, binaryGaps($)[index])] : []),
      field('operator', choice(...group)),
      layout($), field('right', expression($)),
    )))),
    unary_expression: $ => prec(6, seq(
      field('operator', choice('!', '+', '-')), layout($), field('operand', expression($)),
    )),
    call_expression: $ => choice(
      prec(7, seq(field('function', expression($)), ...gap($), $.arguments)),
      prec.dynamic(1, prec(7, seq(
        field('function', expression($)), ...gap($), $.type_arguments, ...gap($), $.arguments,
      ))),
    ),
    index_expression: $ => prec(7, seq(
      field('target', expression($)), ...gap($), '[', layout($),
      field('index', $._continued_expression), layout($), ']',
    )),
    slice_expression: $ => prec(7, seq(
      field('target', expression($)), ...gap($), '[', layout($),
      field('start', $._continued_expression), layout($), ':', layout($),
      field('end', $._continued_expression), layout($), ']',
    )),
    member_expression: $ => prec(7, seq(
      field('object', expression($)), ...gap($), '.',
      ...(continued ? [layout($)] : []), field('member', $.identifier),
    )),
  };
}

const continuedExpressions = expressions(true);
const matchSubjectOperations = expressions(true, $ => $._match_subject);

function nonNominalAtoms($) {
  return [
    $._literal, $.builtin_reference, $.invalid_builtin_reference,
    $.grouped_expression, $.tuple_expression,
    alias($._recovered_tuple, $.tuple_expression), alias($._recovered_group, $.grouped_expression),
    $.if_expression, $.match_expression, $.closure,
    $.list_expression, $.list_comprehension, $.record_expression,
  ];
}

module.exports = grammar({
  name: 'opaal',

  extras: $ => [/[ \t]/, $.comment, $.line_continuation],
  word: $ => $.identifier,
  externals: $ => [
    $._equality_newline, $._comparison_newline, $._range_newline, $._sum_newline, $._product_newline,
    $._postfix_newline, $._pipe_newline, $._and_newline, $._or_newline,
    $._field_newline, $._long_option, $._file_descriptor,
    $._tuple_or_group_open, $._invalid_tuple_comma, $._invalid_tuple_item, $._invalid_tuple_end,
    $._assignment_equals, $._invalid_assignment, $._invalid_indexed_assignment,
    $.invalid_assignment_value, $._expected_assignment_equals, $._error_recovery,
  ],
  conflicts: $ => [
    [$._expression, $._continued_expression],
    [$._non_name_atom, $._match_subject],
    [$._expression_atom, $._match_subject],
    [$._expression_atom, $._match_subject, $._match_subject_record],
    [$._match_subject, $._match_subject_record],
    [$.type_reference, $._expression_atom],
    [$.command],
    [$._recovered_tuple],
    [$._recovered_group],
    [$.import_member],
    [$._separator, $.value_block],
    [$.type_reference],
    [$.indexed_assignment, $._name],
    [$._name, $.command],
    [$._name, $._tuple_head],
    [$._expression_atom, $._tuple_head],
    [$._non_name_atom, $._recovered_group],
    [$._continued_expression, $._tuple_head],
    [$._name, $.nominal_record_expression, $._shorthand_nominal_record, $.command],
    [$._name, $.nominal_record_expression],
    [$._name, $.nominal_record_expression, $._shorthand_nominal_record],
    [$._name, $._shorthand_record_field],
  ],

  rules: {
    source_file: $ => statements($, $._top_level_statement, true),

    _newline: _ => /\r?\n/,
    _line_breaks: $ => repeat1($._newline),
    _separator: $ => choice($._newline, ';'),
    comment: _ => token(/#[^\r\n\x00]*/),
    line_continuation: _ => token(/\\\r?\n/),

    _top_level_statement: $ => choice(
      $._statement, $.import_statement, $.export_statement,
      $.type_declaration, $.enum_declaration, $.action_definition, $.task_definition,
    ),
    _statement: $ => choice(
      $.binding_declaration, $.assignment, $.indexed_assignment, $.unset_statement,
      $.function_definition, $.environment_export,
      $.if_statement, $.while_statement, $.for_statement, $.match_statement,
      $.try_statement, $.throw_statement, $.return_statement,
      $.break_statement, $.continue_statement, $.job_statement,
    ),
    block: $ => seq('{', statements($, $._statement, true), '}'),

    import_statement: $ => seq('import', choice(
      $.import_entry, delimited($, '{', $.import_entry, '}', false),
    )),
    import_entry: $ => seq(
      field('source', choice($.single_quoted_string, $.module_name)),
      optional(choice(
        seq('as', field('alias', $.identifier)),
        seq('::', delimited($, '{', $.import_member, '}', false)),
      )),
    ),
    module_name: $ => seq(
      field('namespace', alias(choice('std', 'project'), $.identifier)), '::',
      field('name', $.identifier),
    ),
    import_member: $ => seq(field('name', $.identifier), optional(seq(layout($), 'as', layout($), field('alias', $.identifier)))),
    export_statement: $ => seq('export', choice(
      delimited($, '{', $.export_member, '}', false),
      $.function_definition, $.action_definition,
      $.type_declaration, $.enum_declaration, $.binding_declaration,
    )),
    export_member: $ => seq(field('name', $.identifier), optional('*')),
    environment_export: $ => seq(
      'export', field('name', $.identifier), assignmentTail($, field('value', $._expression)),
    ),
    unset_statement: $ => seq('unset', field('name', $.identifier)),

    binding_declaration: $ => seq(
      choice('let', 'mut'), field('pattern', $._pattern),
      optional(seq(':', field('type', $._type))),
      assignmentTail($, field('value', $._expression)),
    ),
    assignment: $ => seq(
      field('target', $.identifier), field('operator', choice(assignmentEquals($), '+=', '-=', '*=', '/=', '%=')),
      layout($), field('value', $._expression),
    ),
    indexed_assignment: $ => seq(
      field('target', $.identifier), '[', layout($), field('index', $._continued_expression), layout($), ']',
      assignmentTail($, field('value', $._expression), $._invalid_indexed_assignment),
    ),
    type_declaration: $ => seq(
      'type', field('name', $.identifier), optional($.type_parameters),
      assignmentTail($, delimited($, '{', $.type_field, '}')),
    ),
    type_field: $ => seq(field('name', $.identifier), ':', field('type', $._type)),
    enum_declaration: $ => seq(
      'enum', field('name', $.identifier), optional($.type_parameters), layout($),
      delimited($, '{', $.enum_variant, '}', false),
    ),
    enum_variant: $ => seq(field('name', $.identifier), optional(delimited($, '(', $._type, ')'))),
    type_parameters: $ => delimited($, '[', $.type_parameter, ']', false),
    type_parameter: $ => seq(
      field('name', $.identifier), optional(seq(':', $.type_constraint, repeat(seq('+', $.type_constraint)))),
    ),
    type_constraint: $ => $.identifier,
    _type: $ => choice($.type_reference, $.tuple_type),
    type_reference: $ => seq(field('name', $._name), optional($.type_arguments)),
    tuple_type: $ => tuple($, $._type),
    type_arguments: $ => delimited($, '[', $._type, ']', false),

    function_definition: $ => seq(
      'def', field('name', $.identifier), optional($.type_parameters), $.parameters,
      optional(seq('->', layout($), field('result', $._type))), layout($), field('body', $.block),
    ),
    action_definition: $ => seq(
      'action', field('name', $.identifier), optional($.type_parameters), $.parameters,
      '->', layout($), field('result', $._type), layout($), field('body', $.action_block),
    ),
    action_block: $ => seq('{', layout($), $.effects_block, statements($, $._statement, true), '}'),
    effects_block: $ => seq('effects', layout($), delimited($, '{', $.effect, '}')),
    effect: $ => seq(
      field('family', $.identifier), '.', field('operation', $.identifier),
      optional(delimited($, '(', choice($._name, $._literal), ')')),
    ),
    task_definition: $ => seq(
      'task', field('name', $.identifier), assignmentTail($, field('action', $._name)),
    ),
    parameters: $ => delimited($, '(', $.parameter, ')'),
    parameter: $ => seq(field('pattern', $._pattern), optional(seq(':', layout($), field('type', $._type)))),

    if_statement: $ => prec.dynamic(1, seq(
      'if', field('condition', $._control_chain), field('consequence', $.block),
      optional($.else_clause),
    )),
    else_clause: $ => prec.dynamic(1, seq('else', field('body', choice($.if_statement, $.block)))),
    while_statement: $ => seq('while', field('condition', $._control_chain), field('body', $.block)),
    for_statement: $ => seq(
      'for', $.loop_binders, 'in', layout($), field('iterable', $._expression), field('body', $.block),
    ),
    loop_binders: $ => seq(optional(seq(field('index', $.identifier), ',', layout($))), field('item', $._loop_pattern)),
    _loop_pattern: $ => choice($.identifier, alias($._loop_tuple, $.tuple_pattern)),
    _loop_tuple: $ => tuple($, $._loop_pattern),
    match_statement: $ => prec.dynamic(2, seq(
      'match', field('value', $._expression), '{', statements($, $.match_arm), '}',
    )),
    match_arm: $ => seq(
      field('pattern', $._pattern), optional(seq('if', field('guard', $._expression))),
      '=>', layout($), field('body', $.block),
    ),
    try_statement: $ => seq('try', field('body', $.block), 'catch', field('binding', $.identifier), field('handler', $.block)),
    throw_statement: $ => seq('throw', layout($), field('value', $._expression)),
    return_statement: $ => seq('return', optional(field('value', $._expression))),
    break_statement: _ => 'break',
    continue_statement: _ => 'continue',

    _pattern: $ => choice($._name, $._literal, $.record_pattern, $.variant_pattern, $.tuple_pattern, $.list_pattern),
    record_pattern: $ => seq(field('type', $._name), delimited($, '{', $.pattern_field, '}')),
    pattern_field: $ => seq(field('name', $.identifier), optional(seq(':', layout($), field('pattern', $._pattern)))),
    variant_pattern: $ => seq(field('variant', $._name), delimited($, '(', $._pattern, ')')),
    tuple_pattern: $ => tuple($, $._pattern),
    list_pattern: $ => seq('[', layout($), optional(choice(
      seq($._pattern, layout($), repeat(seq(',', layout($), $._pattern, layout($))), optional(seq(',', layout($), optional(seq($.rest_pattern, layout($)))))),
      seq($.rest_pattern, layout($)),
    )), ']'),
    rest_pattern: $ => seq('...', field('name', $.identifier)),

    _name: $ => choice($.identifier, $.qualified_name),
    qualified_name: $ => seq(field('namespace', $.identifier), repeat1(seq('::', field('member', $.identifier)))),
    identifier: _ => /[a-zA-Z_][a-zA-Z_0-9]*/,

    _expression_atom: $ => choice(
      $._name, $._non_name_atom,
      alias($._shorthand_nominal_record, $.nominal_record_expression),
    ),
    _non_name_atom: $ => choice(...nonNominalAtoms($), $.nominal_record_expression),
    builtin_reference: _ => token(/@[a-zA-Z_][a-zA-Z_0-9]*/),
    // Keep an invalid prefix together during recovery so a valid-looking
    // fragment cannot be highlighted as a builtin.
    invalid_builtin_reference: _ => token(prec(-1, /@[^ \t\r\n;|&<>()\[\]{}'"\\,:.!+*/%=\x00-]*/)),
    _expression: $ => choice(
      $._expression_atom, $.binary_expression, $.unary_expression,
      $.call_expression, $.index_expression, $.slice_expression, $.member_expression,
    ),
    ...expressions(false),
    _continued_expression: $ => choice($._expression_atom, $._continued_operation),
    _continued_operation: $ => choice(
      alias($._continued_binary_expression, $.binary_expression),
      alias($._continued_unary_expression, $.unary_expression),
      alias($._continued_call_expression, $.call_expression),
      alias($._continued_index_expression, $.index_expression),
      alias($._continued_slice_expression, $.slice_expression),
      alias($._continued_member_expression, $.member_expression),
    ),
    _continued_binary_expression: continuedExpressions.binary_expression,
    _continued_unary_expression: continuedExpressions.unary_expression,
    _continued_call_expression: continuedExpressions.call_expression,
    _continued_index_expression: continuedExpressions.index_expression,
    _continued_slice_expression: continuedExpressions.slice_expression,
    _continued_member_expression: continuedExpressions.member_expression,
    arguments: $ => delimited($, '(', $._continued_expression, ')'),
    grouped_expression: $ => choice(
      seq('(', layout($), $._value_chain, layout($), ')'),
      // An attached comma can occur inside an expression. Keeping this path
      // also lets recovery reach the closing parenthesis of a malformed tuple.
      seq(alias($._tuple_or_group_open, '('), layout($), $._continued_expression, layout($), ')'),
    ),
    tuple_expression: $ => prec.dynamic(1, seq(
      choice(
        // The opener inspects the attached comma. The grammar still classifies the head token.
        seq(
          alias($._tuple_or_group_open, '('), layout($),
          choice($.identifier, $.boolean, $.null, $.if_expression, $.match_expression), ',',
        ),
        seq('(', layout($), $._tuple_head, layout($), ','),
      ), layout($), commaList($, $._continued_expression), ')',
    )),
    // Let recovery report the escape inside the tuple. A remaining closing
    // parenthesis can also close an enclosing group or call.
    _recovered_tuple: $ => seq(
      alias($._tuple_or_group_open, '('), layout($),
      choice($.identifier, $.boolean, $.null, $.if_expression, $.match_expression),
      alias($._invalid_tuple_comma, ','), layout($), $._invalid_tuple_item, $._invalid_tuple_end, optional(')'),
    ),
    _recovered_group: $ => seq('(', layout($), choice(
      alias($._recovered_tuple, $.tuple_expression), alias($._recovered_group, $.grouped_expression),
    ), layout($), optional(')')),
    _tuple_head: $ => choice($.qualified_name, $._non_name_atom, $._continued_operation),
    if_expression: $ => seq(
      'if', field('condition', $._control_chain), field('consequence', $.value_block),
      layout($), 'else', field('alternative', choice($.if_expression, $.value_block)),
    ),
    match_expression: $ => seq(
      'match', field('subject', $._match_subject), layout($), choice(
        seq('{', repeat($._separator), $.match_expression_arm,
          repeat(seq(repeat1($._separator), $.match_expression_arm)), repeat($._separator), '}'),
        $.invalid_match_arm_list,
      ),
    ),
    // Keep an empty arm list local during recovery, including inside a group.
    invalid_match_arm_list: $ => seq('{', repeat($._separator), '}'),
    _match_subject: $ => choice(
      $._name, ...nonNominalAtoms($),
      alias($._match_subject_record, $.nominal_record_expression),
      alias($._match_subject_binary, $.binary_expression),
      alias($._match_subject_unary, $.unary_expression),
      alias($._match_subject_call, $.call_expression),
      alias($._match_subject_index, $.index_expression),
      alias($._match_subject_slice, $.slice_expression),
      alias($._match_subject_member, $.member_expression),
    ),
    _match_subject_record: $ => seq(
      field('type', $._name), nominalFields($, alias($._explicit_record_field, $.record_field)),
    ),
    _match_subject_binary: matchSubjectOperations.binary_expression,
    _match_subject_unary: matchSubjectOperations.unary_expression,
    _match_subject_call: matchSubjectOperations.call_expression,
    _match_subject_index: matchSubjectOperations.index_expression,
    _match_subject_slice: matchSubjectOperations.slice_expression,
    _match_subject_member: matchSubjectOperations.member_expression,
    match_expression_arm: $ => seq(
      field('pattern', $._pattern), optional(seq('if', field('guard', $._expression))),
      '=>', layout($), field('value', $.value_block),
    ),
    value_block: $ => seq('{', layout($), $._continued_expression, layout($), '}'),
    closure: $ => seq(
      '{', choice(token.immediate('||'), seq(token.immediate('|'), layout($), optional(commaList($, $.parameter)), '|')),
      layout($), optional(seq('->', layout($), field('result', $._type), layout($))),
      field('body', $._value_chain), layout($), '}',
    ),
    list_expression: $ => delimited($, '[', choice($._continued_expression, $.list_spread), ']'),
    list_spread: $ => seq('...', layout($), field('value', $._continued_expression)),
    list_comprehension: $ => seq(
      '[', layout($), field('projection', $._continued_expression), layout($),
      'for', layout($), $.loop_binders, layout($), 'in', layout($),
      field('iterable', $._continued_expression), layout($),
      optional(seq('if', layout($), field('guard', $._continued_expression), layout($))), ']',
    ),
    record_expression: $ => delimited($, '{', $.record_field, '}'),
    nominal_record_expression: $ => choice(
      seq(field('type', $.qualified_name), delimited($, '{', alias($._named_record_field, $.record_field), '}')),
      // An unqualified record only starts a tuple when its first field has a colon.
      seq(field('type', $.identifier), nominalFields($, alias($._explicit_record_field, $.record_field))),
    ),
    _shorthand_nominal_record: $ => seq(field('type', $.identifier), choice(
      seq('{', layout($), '}'), nominalFields($, alias($._shorthand_record_field, $.record_field)),
    )),
    record_field: $ => choice($._named_record_field, seq(
      field('name', choice($.single_quoted_string, $.double_quoted_string)), $._record_field_value,
    )),
    _named_record_field: $ => choice($._explicit_record_field, $._shorthand_record_field),
    _explicit_record_field: $ => seq(field('name', $.identifier), $._record_field_value),
    _shorthand_record_field: $ => field('name', $.identifier),
    _record_field_value: $ => seq(
      continuationLayout($, $._field_newline), ':', layout($), field('value', $._continued_expression),
    ),

    _literal: $ => choice($.integer, $.float, $.boolean, $.null, $.single_quoted_string, $.double_quoted_string),
    integer: _ => token(choice(/0[xX][0-9a-fA-F_]+/, /0[oO][0-7_]+/, /0[bB][01_]+/, /[0-9][0-9_]*/)),
    float: _ => token(/[0-9][0-9_]*(\.[0-9][0-9_]*([eE][+-]?[0-9][0-9_]*)?|[eE][+-]?[0-9][0-9_]*)/),
    boolean: _ => choice('true', 'false'),
    null: _ => 'null',
    single_quoted_string: _ => token(/'([^'\r\x00]|\r\n)*'/),
    double_quoted_string: $ => doubleQuoted($, '"'),
    _immediate_double_quoted_string: $ => doubleQuoted($, token.immediate('"')),
    _string_text: _ => token.immediate(prec(1, /[^"\\{}\r\x00]+|\r\n/)),
    escape_sequence: _ => token.immediate(/\\([\\"nrt0]|u\{[0-9a-fA-F]+\}|\r?\n)/),
    escaped_brace: _ => token.immediate(choice('{{', '}}')),
    _string_interpolation: $ => seq(token.immediate('{'), layout($), field('value', $._continued_expression), layout($), '}'),
    interpolation: $ => seq('{', layout($), field('value', $._continued_expression), layout($), '}'),

    job_statement: $ => $._chain,
    background_job: $ => seq($._chain, '&'),
    _chain: $ => choice($._stage, $.pipeline, $.and_chain, $.or_chain),
    _value_chain: $ => choice($._continued_expression, $.command,
      alias($._equals_head_command, $.command),
      alias($._continued_pipeline, $.pipeline), alias($._continued_and_chain, $.and_chain), alias($._continued_or_chain, $.or_chain),
    ),
    _control_chain: $ => $._chain,
    _stage: $ => choice(prec.dynamic(1, $._expression), $.command),
    pipeline: $ => prec.left(3, seq(field('left', $._chain), field('operator', choice('|', '|&')), layout($), field('right', $._chain))),
    and_chain: $ => prec.left(2, seq(field('left', $._chain), '&&', layout($), field('right', $._chain))),
    or_chain: $ => prec.left(1, seq(field('left', $._chain), '||', layout($), field('right', $._chain))),
    _continued_pipeline: $ => prec.left(3, seq(
      field('left', $._value_chain), continuationLayout($, $._pipe_newline), field('operator', choice('|', '|&')),
      layout($), field('right', $._value_chain),
    )),
    _continued_and_chain: $ => prec.left(2, seq(
      field('left', $._value_chain), continuationLayout($, $._and_newline), '&&', layout($), field('right', $._value_chain),
    )),
    _continued_or_chain: $ => prec.left(1, seq(
      field('left', $._value_chain), continuationLayout($, $._or_newline), '||', layout($), field('right', $._value_chain),
    )),
    command: $ => choice(
      prec.dynamic(-1, field('name', alias($.identifier, $.command_name))),
      seq(
        field('name', alias($.identifier, $.command_name)),
        repeat1($._command_item),
      ),
      seq(field('name', alias($._bare_command_name, $.command_name)), repeat($._command_item)),
      seq(field('name', alias($.bare_escape, $.command_name)), repeat($._command_item)),
      seq(field('name', alias($._compound_command_name, $.command_name)), repeat($._command_item)),
      seq(field('force', '^'), field('name', alias($._forced_name, $.command_name)), repeat($._command_item)),
    ),
    // Inside a value chain, an attached `=` can be part of a word's command head.
    _equals_head_command: $ => seq(field('name', alias($._equals_command_name, $.command_name)), repeat($._command_item)),
    _equals_command_name: $ => prec.right(seq(
      $.identifier,
      alias($._equals_head_start, $.bare_word), repeat(choice(
        alias($._equals_head_chunk, $.bare_word),
        alias($._equals_head_operator, $.bare_word),
        $._quoted_word_suffix,
      )),
    )),
    _equals_head_start: _ => token.immediate(seq(choice('=', '=>'), optional(commandHeadText))),
    _equals_head_chunk: _ => token.immediate(commandHeadText),
    // Keep multi-character operators whole before deciding whether `>` is a redirection.
    _equals_head_operator: _ => token.immediate(seq(
      choice(
        '=>', '->', '==', '!=', '+=', '-=', '*=', '/=', '%=', '..=', '..',
        '=', '!', '+', '-', '*', '/', '%', '.',
      ),
      optional(commandHeadText),
    )),
    _bare_command_name: _ => token(/[^a-zA-Z_0-9 \t\r\n;|&<>()\[\]{}'"\\$#@+!^\x00-][^ \t\r\n;|&<>()\[\]{}'"\\$\x00]*/),
    _compound_command_name: $ => choice(
      seq(
        $.identifier,
        alias($._attached_comma, $.bare_word), repeat($._word_suffix),
      ),
      prec.right(seq(
        choice(
          seq(
            $.identifier,
            choice(alias($._identifier_head_text, $.bare_word), $._quoted_word_suffix),
          ),
          seq(choice($._bare_command_name, $.bare_escape), $._word_suffix),
        ), repeat($._word_suffix),
      )),
    ),
    _attached_comma: _ => token.immediate(','),
    // Expression operators after an identifier belong to the expression stage.
    _identifier_head_text: _ => token.immediate(/[^a-zA-Z_0-9 \t\r\n;|&<>()\[\]{}'"\\$,:.!+*/%=\x00-][^ \t\r\n;|&<>()\[\]{}'"\\$\x00]*/),
    _forced_name: $ => prec.right(seq(choice(
      token.immediate(/[^ \t\r\n;|&<>()\[\]{}'"\\$\x00]+/),
      alias($._immediate_single_quoted_string, $.single_quoted_string),
      alias($._immediate_double_quoted_string, $.double_quoted_string),
      alias($._immediate_bare_escape, $.bare_escape),
    ), repeat($._word_suffix))),
    _command_item: $ => choice($.command_word, $.redirection, $.command_spread, $.closure),
    command_word: $ => prec.right(seq(
      choice(
        $.identifier, $.bare_word, alias($._at_word, $.bare_word), $.bare_escape, $.single_quoted_string, $.double_quoted_string,
        $.interpolation, $.integer, $.float, alias($._bare_escaped_brace, $.escaped_brace), alias(',', $.bare_word),
        alias($._long_option, $.bare_word),
      ),
      repeat($._word_suffix),
    )),
    _word_suffix: $ => choice(
      alias($._immediate_bare_word, $.bare_word), alias($._attached_comma, $.bare_word),
      $._quoted_word_suffix,
    ),
    _quoted_word_suffix: $ => choice(
      alias($._immediate_bare_escape, $.bare_escape),
      alias($._immediate_single_quoted_string, $.single_quoted_string),
      alias($._immediate_double_quoted_string, $.double_quoted_string),
      alias($._string_interpolation, $.interpolation), $.escaped_brace,
    ),
    bare_word: _ => token(prec(-1, /[^# \t\r\n;|&<>()\[\]{}'"\\$\x00][^ \t\r\n;|&<>()\[\]{}'"\\$\x00]*/)),
    _at_word: _ => token(/@[^ \t\r\n;|&<>()\[\]{}'"\\\x00]*/),
    _immediate_bare_word: _ => token.immediate(/[^ \t\r\n;|&<>()\[\]{}'"\\$\x00]+/),
    _immediate_single_quoted_string: _ => token.immediate(/'([^'\r\x00]|\r\n)*'/),
    _immediate_bare_escape: _ => token.immediate(/\\[^\r\n$\x00]/),
    _bare_escaped_brace: _ => token(choice('{{', '}}')),
    bare_escape: _ => token(/\\[^\r\n$\x00]/),
    command_spread: $ => seq('...', alias($._string_interpolation, $.interpolation)),
    redirection: $ => choice(
      seq(
        optional(field('descriptor', alias($._file_descriptor, $.integer))),
        field('operator', choice('<', '>', '>>')),
        field('target', $.command_word),
      ),
      seq(
        field('descriptor', alias($._file_descriptor, $.integer)),
        field('operator', '>&'), field('target', choice($.integer, '-')),
      ),
    ),
  },
});

function doubleQuoted($, open) {
  return seq(open, repeat(choice(
    $._string_text, $.escape_sequence, $.escaped_brace, alias($._string_interpolation, $.interpolation),
  )), token.immediate('"'));
}
