/* SPDX-License-Identifier: MPL-2.0 */

#include "tree_sitter/alloc.h"
#include "tree_sitter/array.h"
#include "tree_sitter/parser.h"

enum TokenType {
    EQUALITY_NEWLINE,
    COMPARISON_NEWLINE,
    RANGE_NEWLINE,
    SUM_NEWLINE,
    PRODUCT_NEWLINE,
    POSTFIX_NEWLINE,
    PIPE_NEWLINE,
    AND_NEWLINE,
    OR_NEWLINE,
    FIELD_NEWLINE,
    LONG_OPTION,
    FILE_DESCRIPTOR,
    TUPLE_OR_GROUP_OPEN,
    INVALID_TUPLE_COMMA,
    INVALID_TUPLE_ITEM,
    INVALID_TUPLE_END,
    ASSIGNMENT_EQUALS,
    INVALID_ASSIGNMENT,
    INVALID_INDEXED_ASSIGNMENT,
    INVALID_ASSIGNMENT_VALUE,
    EXPECTED_ASSIGNMENT_EQUALS,
    ERROR_RECOVERY,
};

enum LayoutEnd {
    LAYOUT_COMPLETE,
    LAYOUT_INVALID,
    LAYOUT_BARE_ESCAPE,
};

typedef struct {
    bool pending_tuple_end;
} Scanner;

void *tree_sitter_opaal_external_scanner_create(void) { return ts_calloc(1, sizeof(Scanner)); }
void tree_sitter_opaal_external_scanner_destroy(void *payload) { ts_free(payload); }

unsigned tree_sitter_opaal_external_scanner_serialize(void *payload, char *buffer) {
    const Scanner *scanner = payload;
    buffer[0] = scanner->pending_tuple_end;
    return 1;
}

void tree_sitter_opaal_external_scanner_deserialize(void *payload, const char *buffer,
                                                   unsigned length) {
    Scanner *scanner = payload;
    scanner->pending_tuple_end = length != 0 && buffer[0] != 0;
}

static bool horizontal_space(int32_t character) {
    return character == ' ' || character == '\t';
}

static bool identifier_character(int32_t character) {
    return (character >= 'a' && character <= 'z') ||
           (character >= 'A' && character <= 'Z') ||
           (character >= '0' && character <= '9') || character == '_';
}

static int continuation_symbol(TSLexer *lexer) {
    switch (lexer->lookahead) {
        case '+': case '-':
            return SUM_NEWLINE;
        case '*': case '/': case '%':
            return PRODUCT_NEWLINE;
        case '<': case '>':
            return COMPARISON_NEWLINE;
        case '[': case '(':
            return POSTFIX_NEWLINE;
        case '.':
            lexer->advance(lexer, false);
            return lexer->lookahead == '.' ? RANGE_NEWLINE : POSTFIX_NEWLINE;
        case '|':
            lexer->advance(lexer, false);
            return lexer->lookahead == '|' ? OR_NEWLINE : PIPE_NEWLINE;
        case '&':
            lexer->advance(lexer, false);
            return lexer->lookahead == '&' ? AND_NEWLINE : -1;
        case '!': case '=':
            lexer->advance(lexer, false);
            return lexer->lookahead == '=' ? EQUALITY_NEWLINE : -1;
        case ':':
            lexer->advance(lexer, false);
            return lexer->lookahead == ':' ? -1 : FIELD_NEWLINE;
        case 'i':
            lexer->advance(lexer, false);
            if (lexer->lookahead != 'n') return -1;
            lexer->advance(lexer, false);
            return identifier_character(lexer->lookahead) ? -1 : COMPARISON_NEWLINE;
        default:
            return -1;
    }
}

static bool consume_newline(TSLexer *lexer) {
    if (lexer->lookahead == '\r') lexer->advance(lexer, false);
    if (lexer->lookahead != '\n') return false;
    lexer->advance(lexer, false);
    return true;
}

static enum LayoutEnd consume_layout(TSLexer *lexer) {
    for (;;) {
        while (horizontal_space(lexer->lookahead)) lexer->advance(lexer, false);
        if (lexer->lookahead == '#') {
            do {
                lexer->advance(lexer, false);
            } while (lexer->lookahead != '\n' && lexer->lookahead != '\r' &&
                     lexer->lookahead != '\0');
        } else if (lexer->lookahead == '\\') {
            lexer->advance(lexer, false);
            if (lexer->lookahead != '\r' && lexer->lookahead != '\n') return LAYOUT_BARE_ESCAPE;
        } else if (lexer->lookahead != '\r' && lexer->lookahead != '\n') {
            return LAYOUT_COMPLETE;
        }
        if (!consume_newline(lexer)) return LAYOUT_INVALID;
    }
}

static bool scan_continued_newline(TSLexer *lexer, const bool *valid_symbols) {
    if (!consume_newline(lexer)) return false;
    // Emit only the first newline. The parser consumes the remaining layout
    // so comments and explicit line continuations still appear in the tree.
    lexer->mark_end(lexer);
    if (consume_layout(lexer) != LAYOUT_COMPLETE) return false;
    int symbol = continuation_symbol(lexer);
    if (symbol < 0 || !valid_symbols[symbol]) return false;
    lexer->result_symbol = (TSSymbol)symbol;
    return true;
}

static bool scan_long_option(TSLexer *lexer) {
    // The Rust parser distinguishes a spaced --word from subtraction at a
    // command head. Leave quoted and escaped parts to the command word rule.
    lexer->advance(lexer, false);
    if (lexer->lookahead != '-') return false;
    do {
        lexer->advance(lexer, false);
    } while (identifier_character(lexer->lookahead) || lexer->lookahead == '-');
    lexer->result_symbol = LONG_OPTION;
    return true;
}

static bool decimal_digit(int32_t character) {
    return character >= '0' && character <= '9';
}

static bool scan_attached_tuple_open(TSLexer *lexer) {
    lexer->advance(lexer, false);
    // Include the head and comma in the lookahead of the opener so edits
    // between them also invalidate an incrementally reused opener.
    lexer->mark_end(lexer);
    if (consume_layout(lexer) != LAYOUT_COMPLETE || !identifier_character(lexer->lookahead) ||
        decimal_digit(lexer->lookahead)) return false;
    do {
        lexer->advance(lexer, false);
    } while (identifier_character(lexer->lookahead));
    if (lexer->lookahead != ',') return false;
    lexer->advance(lexer, false);
    bool attached_hash = lexer->lookahead == '#';
    enum LayoutEnd tail = consume_layout(lexer);
    // An attached `#` does not count as layout before the closing parenthesis.
    if (!attached_hash && tail == LAYOUT_COMPLETE && lexer->lookahead == ')') return false;
    lexer->result_symbol = TUPLE_OR_GROUP_OPEN;
    return true;
}

static bool scan_invalid_tuple_comma(TSLexer *lexer) {
    lexer->advance(lexer, false);
    lexer->mark_end(lexer);
    if (consume_layout(lexer) != LAYOUT_BARE_ESCAPE) return false;
    lexer->result_symbol = INVALID_TUPLE_COMMA;
    return true;
}

static bool scan_invalid_tuple_item(TSLexer *lexer, Scanner *scanner) {
    // Mark the start of the escape without consuming it. The parser sees
    // the escape as an error before the scanner can close the tuple.
    lexer->mark_end(lexer);
    lexer->advance(lexer, false);
    if (lexer->lookahead == '\n' || lexer->lookahead == '\r') return false;
    scanner->pending_tuple_end = true;
    lexer->result_symbol = INVALID_TUPLE_ITEM;
    return true;
}

static bool scan_invalid_tuple_end(TSLexer *lexer, Scanner *scanner) {
    // Emit a zero-width boundary after the error. Leave any delimiter or
    // statement separator for the parser and clear the pending boundary.
    lexer->mark_end(lexer);
    switch (lexer->lookahead) {
        case '\n': case '\r': case ')': case ']': case '}':
            break;
        default:
            if (!lexer->eof(lexer)) return false;
    }
    scanner->pending_tuple_end = false;
    lexer->result_symbol = INVALID_TUPLE_END;
    return true;
}

static bool scan_file_descriptor(TSLexer *lexer) {
    int32_t first = lexer->lookahead;
    lexer->advance(lexer, false);
    if (first == '0') {
        int32_t prefix = lexer->lookahead;
        if (prefix == 'x' || prefix == 'X' || prefix == 'o' || prefix == 'O' ||
            prefix == 'b' || prefix == 'B') {
            lexer->advance(lexer, false);
            // These digits only identify the token boundary. The language
            // implementation checks the descriptor spelling and value.
            while (identifier_character(lexer->lookahead)) lexer->advance(lexer, false);
        }
    }
    while (decimal_digit(lexer->lookahead) || lexer->lookahead == '_') {
        lexer->advance(lexer, false);
    }
    if (lexer->lookahead != '<' && lexer->lookahead != '>') return false;
    lexer->result_symbol = FILE_DESCRIPTOR;
    return true;
}

static bool scan_assignment_equals(TSLexer *lexer, const bool *valid_symbols) {
    lexer->advance(lexer, false);
    if (lexer->lookahead != '=' && lexer->lookahead != '>') {
        lexer->result_symbol = ASSIGNMENT_EQUALS;
        return true;
    }
    // Keep == and => whole. After an index, == can still be an expression.
    if (valid_symbols[ERROR_RECOVERY]) return false;
    if (valid_symbols[INVALID_ASSIGNMENT]) {
        lexer->result_symbol = INVALID_ASSIGNMENT;
    } else if (valid_symbols[INVALID_INDEXED_ASSIGNMENT] && lexer->lookahead == '>') {
        lexer->result_symbol = INVALID_INDEXED_ASSIGNMENT;
    } else {
        return false;
    }
    lexer->advance(lexer, false);
    return true;
}

static bool assignment_value_line_end(TSLexer *lexer) {
    return lexer->eof(lexer) || lexer->lookahead == '\n' || lexer->lookahead == '\r';
}

static bool finish_assignment_value_token(TSLexer *lexer, int32_t character) {
    // Comment admission follows the operator token, including when it ends in '>'.
    int32_t next = lexer->lookahead;
    switch (character) {
        case ' ': case '\t': case '(': case ')': case '[': case ']':
        case '{': case '}': case ';': case '|': case '&':
            return true;
        case '<': case '>':
            if (next == '=') {
                lexer->advance(lexer, false);
                return false;
            }
            if (character == '>' && (next == '>' || next == '&')) lexer->advance(lexer, false);
            return true;
        case '=': case '-':
            if (next == '=' || next == '>') lexer->advance(lexer, false);
            return false;
        case '!': case '+': case '*': case '/': case '%':
            if (next == '=') lexer->advance(lexer, false);
            return false;
        case '.':
            if (next == '.') {
                lexer->advance(lexer, false);
                if (lexer->lookahead == '.' || lexer->lookahead == '=') lexer->advance(lexer, false);
            }
            return false;
        default:
            return false;
    }
}

static void skip_assignment_value_escape(TSLexer *lexer, bool in_string) {
    if (assignment_value_line_end(lexer)) return;
    bool unicode = in_string && lexer->lookahead == 'u';
    lexer->advance(lexer, false);
    if (!unicode || lexer->lookahead != '{') return;
    lexer->advance(lexer, false);
    int32_t digit = lexer->lookahead;
    while (decimal_digit(digit) || (digit >= 'a' && digit <= 'f') ||
           (digit >= 'A' && digit <= 'F')) {
        lexer->advance(lexer, false);
        digit = lexer->lookahead;
    }
    if (lexer->lookahead == '}') lexer->advance(lexer, false);
}

static bool scan_assignment_value_statement_start(TSLexer *lexer, int32_t delimiter,
                                                   bool record_field_start, bool *comment_boundary) {
    if (lexer->lookahead == '^' && record_field_start) return true;
    if (!identifier_character(lexer->lookahead)) return false;
    *comment_boundary = false;
    char word[9];
    size_t length = 0;
    while (identifier_character(lexer->lookahead)) {
        if (length < sizeof(word)) word[length++] = (char)lexer->lookahead;
        lexer->advance(lexer, false);
    }
    if (length < sizeof(word)) {
        word[length] = '\0';
        const char *const keywords[] = {
            "let", "mut", "def", "action", "task", "type", "enum", "import", "export",
            "unset", "while", "match", "try", "throw", "return", "break", "continue",
        };
        for (size_t i = 0; i < sizeof(keywords) / sizeof(keywords[0]); i++) {
            if (strcmp(word, keywords[i]) == 0) return true;
        }
        if (delimiter != ']' && strcmp(word, "for") == 0) return true;
        if (record_field_start && strcmp(word, "if") == 0) return true;
    }
    while (horizontal_space(lexer->lookahead)) {
        lexer->advance(lexer, false);
        *comment_boundary = true;
    }
    // A record field can end after its name or continue with ':'.
    // Indexing and adjacent words here start a following statement.
    if (record_field_start &&
        (lexer->lookahead == '[' || identifier_character(lexer->lookahead))) {
        return true;
    }
    if (delimiter != ')' && lexer->lookahead == '=') {
        lexer->advance(lexer, false);
        if (lexer->lookahead != '=' && lexer->lookahead != '>') return true;
        *comment_boundary = finish_assignment_value_token(lexer, '=');
    }
    return false;
}

static bool scan_invalid_assignment_value(TSLexer *lexer, bool comment_boundary) {
    // Let the grammar retain each leading assignment operator separately.
    if (lexer->lookahead == '=') return false;
    Array(int32_t) closing = array_new();
    unsigned quotes = 0;
    bool nominal_record_head = identifier_character(lexer->lookahead) &&
                               !decimal_digit(lexer->lookahead);
    bool record_field_start = false;
    bool has_fallback = false;
    bool consumed = false;
    while (!lexer->eof(lexer)) {
        int32_t character = lexer->lookahead;
        int32_t delimiter = closing.size ? *array_back(&closing) : 0;
        bool quoted = delimiter == '\'' || delimiter == '"';
        bool comment = !quoted && comment_boundary && character == '#';
        bool separator = assignment_value_line_end(lexer) || (!quoted && character == ';');
        if (character == '}' && delimiter != '}' && !quotes) break;
        if (separator || comment) {
            if (!closing.size) break;
            // A balanced value may contain separators. Keep the first one
            // available if the value stays open or a new statement starts.
            if (!has_fallback) {
                lexer->mark_end(lexer);
                has_fallback = true;
            }
            if (comment) {
                while (!assignment_value_line_end(lexer)) lexer->advance(lexer, false);
                continue;
            }
            if (!quotes) {
                lexer->advance(lexer, false);
                while (horizontal_space(lexer->lookahead)) lexer->advance(lexer, false);
                comment_boundary = true;
                bool name = identifier_character(lexer->lookahead);
                if (scan_assignment_value_statement_start(lexer, delimiter, record_field_start,
                                                           &comment_boundary)) break;
                if (name) record_field_start = false;
                continue;
            }
        }
        bool opens_record = character == '{' && !closing.size &&
                            (!consumed || nominal_record_head);
        nominal_record_head = nominal_record_head &&
                              (identifier_character(character) || character == ':');
        lexer->advance(lexer, false);
        if (!horizontal_space(character)) {
            record_field_start = (opens_record && lexer->lookahead != '|') ||
                (closing.size == 1 && delimiter == '}' && character == ',');
        }
        consumed = true;
        bool invalid_single_quoted_character = delimiter == '\'' &&
            (character == '\0' || (character == '\r' && lexer->lookahead != '\n'));
        if (closing.size && (character == delimiter || invalid_single_quoted_character)) {
            (void)array_pop(&closing);
            if (quoted) quotes--;
            if (!closing.size) has_fallback = false;
            comment_boundary = !quoted;
        } else if (delimiter == '"') {
            if (character == '\\') skip_assignment_value_escape(lexer, true);
            if (character == '{') {
                if (lexer->lookahead == '{') {
                    lexer->advance(lexer, false);
                } else {
                    array_push(&closing, '}');
                }
            }
            comment_boundary = character == '{';
        } else if (delimiter != '\'') {
            switch (character) {
                case '\'': case '"':
                    array_push(&closing, character);
                    quotes++;
                    break;
                case '{': array_push(&closing, '}'); break;
                case '[': array_push(&closing, ']'); break;
                case '(': array_push(&closing, ')'); break;
                case '\\': skip_assignment_value_escape(lexer, false); break;
            }
            comment_boundary = finish_assignment_value_token(lexer, character);
        } else {
            comment_boundary = false;
        }
    }
    array_delete(&closing);
    if (!consumed) return false;
    if (!has_fallback) lexer->mark_end(lexer);
    lexer->result_symbol = INVALID_ASSIGNMENT_VALUE;
    return true;
}

bool tree_sitter_opaal_external_scanner_scan(void *payload, TSLexer *lexer,
                                            const bool *valid_symbols) {
    Scanner *scanner = payload;
    bool spaced = horizontal_space(lexer->lookahead);
    while (horizontal_space(lexer->lookahead)) lexer->advance(lexer, true);

    if (valid_symbols[TUPLE_OR_GROUP_OPEN] && lexer->lookahead == '(') {
        return scan_attached_tuple_open(lexer);
    }
    // Tree-sitter enables every external symbol during error recovery.
    if (valid_symbols[INVALID_TUPLE_COMMA] && !valid_symbols[ERROR_RECOVERY] &&
        lexer->lookahead == ',') {
        return scan_invalid_tuple_comma(lexer);
    }
    if (valid_symbols[INVALID_TUPLE_ITEM] && !valid_symbols[ERROR_RECOVERY] &&
        lexer->lookahead == '\\') {
        return scan_invalid_tuple_item(lexer, scanner);
    }
    if (scanner->pending_tuple_end && valid_symbols[INVALID_TUPLE_END]) {
        return scan_invalid_tuple_end(lexer, scanner);
    }
    if (valid_symbols[ASSIGNMENT_EQUALS] && lexer->lookahead == '=') {
        return scan_assignment_equals(lexer, valid_symbols);
    }
    if (valid_symbols[INVALID_ASSIGNMENT_VALUE] && !valid_symbols[ERROR_RECOVERY]) {
        return scan_invalid_assignment_value(lexer, spaced);
    }
    if (valid_symbols[LONG_OPTION] && spaced && lexer->lookahead == '-') {
        return scan_long_option(lexer);
    }
    if (valid_symbols[FILE_DESCRIPTOR] && decimal_digit(lexer->lookahead)) {
        return scan_file_descriptor(lexer);
    }
    if (lexer->lookahead == '\r' || lexer->lookahead == '\n') {
        for (int symbol = EQUALITY_NEWLINE; symbol <= FIELD_NEWLINE; symbol++) {
            if (valid_symbols[symbol]) return scan_continued_newline(lexer, valid_symbols);
        }
    }
    return false;
}
