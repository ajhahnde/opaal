# OPAAL Tree-sitter grammar

This grammar provides syntax trees, highlights, and symbol tags for `.opaal`
buffers. It targets the syntax available in OPAAL 1.14. Highlighting covers
prefixed expression builtins such as `@status`, `@int(...)`, and `@number(...)`, built-in types,
and built-in commands. The OPAAL CLI and language server remain authoritative
for validation and diagnostics.

Clients can build from `src/parser.c` and `src/scanner.c` with `src` on the
include path. The parser exports `tree_sitter_opaal` and uses language ABI 14.
The queries are in `queries/`. The project license is [MPL-2.0](../../LICENSE).
The generated Tree-sitter headers carry the [upstream MIT notice](LICENSE.tree-sitter).

## Build and test

Use Tree-sitter CLI 0.26.11, Node.js, and a C compiler. Run these commands from
this directory. For WebAssembly, Tree-sitter uses WASI SDK 29.0. Set
`TREE_SITTER_WASI_SDK_PATH` to an existing SDK directory to build offline.

```sh
build_dir=$(mktemp -d)
tree-sitter generate --abi 14 --output "$build_dir/src"
diff -ru --exclude=scanner.c src "$build_dir/src"
tree-sitter build --output "$build_dir/opaal.so"
tree-sitter build --wasm --output "$build_dir/opaal.wasm"
tree-sitter test --lib-path "$build_dir/opaal.so" --lang-name opaal
tree-sitter parse --lib-path "$build_dir/opaal.so" --lang-name opaal --quiet ../../examples/repository-check/*.opaal
tree-sitter query --lib-path "$build_dir/opaal.so" --lang-name opaal queries/highlights.scm ../../examples/repository-check/tasks.opaal
tree-sitter query --lib-path "$build_dir/opaal.so" --lang-name opaal queries/tags.scm ../../examples/repository-check/tasks.opaal
tree-sitter parse --lib-path "$build_dir/opaal.so" --lang-name opaal --quiet ../../tests/opaal-foundation/language/explicit-builtins/*.opaal
tree-sitter parse --lib-path "$build_dir/opaal.so" --lang-name opaal --quiet ../../tests/golden/source-formatting/explicit-builtins/standalone.opaal
tree-sitter parse --lib-path "$build_dir/opaal.so" --lang-name opaal --quiet ../../tests/golden/source-formatting/match-expressions/after.opaal
tree-sitter query --lib-path "$build_dir/opaal.so" --lang-name opaal queries/highlights.scm ../../tests/golden/source-formatting/match-expressions/after.opaal
tree-sitter query --lib-path "$build_dir/opaal.so" --lang-name opaal queries/tags.scm ../../tests/golden/source-formatting/match-expressions/after.opaal
```

The corpus checks tree structure for valid source and recovery around syntax
errors and unfinished edits. The highlight fixture checks built-in captures
and ordinary members and calls with the same spelling. The grammar can still
produce a tree for source that OPAAL rejects because of context or semantic
constraints.
