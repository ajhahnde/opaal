# Verify the OPAAL extension for Zed

Use a disposable Zed profile and a matching OPAAL CLI and language server
archive. Record the archive checksum, both installed executable checksums, the
Zed build and host, the extension source revision, and the built grammar and
extension WASM checksums. Repeat on Linux x86_64, Linux AArch64, and macOS arm64.

## Build and install

1. In a clean checkout of the exact grammar repository and revision from
   `extension.toml`, run the [grammar build and corpus checks](../tree-sitter-opaal/README.md#build-and-test).
   Compare the packaged `languages/opaal/highlights.scm` with the pinned
   `queries/highlights.scm` using `cmp`. Compile the packaged query against the
   built parser with `tree-sitter query`.
2. Build the extension with `cargo build --locked --release --target wasm32-wasip2`
   from `editors/zed`. Install the source using **zed: install dev extension**.
   In Zed, check that the extension built the pinned grammar, that `.opaal`
   files use OPAAL, and that the syntax tree and highlighting appear.
3. Follow the [setup guide](README.md) with the installed server. Exercise the
   PATH and explicit binary launch routes. For project mode, record the actual
   binary, arguments, `rootUri`, `workspaceFolders`, and `initializationOptions`
   from the launch and initialize exchange. Use one worktree with matching
   root and workspace folder URIs. Expect `--discover-project` on Linux and the
   explicit manifest URI on macOS.

## Exercise a project

From an empty directory, using the candidate CLI on PATH, run the following.

```sh
opaal project init --example repository-check --destination 'repo check ü' --environment offline
cd 'repo check ü'
opaal check --project opaal.toml --task saved --environment offline --format json
opaal format --check saved-tasks.opaal policy.opaal
opaal test --format json policy-tests.opaal
```

Check that the `saved` task completes with `CHECK000` and no findings, and that
all six policy tests pass. Run `opaal source.opaal` with each of the generated
inputs on stdin. `fixtures/pass.json` should exit 0 with
`{"findings":0,"manifest_ok":true,"passed":true}`. `fixtures/findings.json`
should exit 1 with `{"findings":1,"manifest_ok":true,"passed":false}`.
`fixtures/invalid.json` should exit 1, emit no stdout, and report
`Saved repository input failed.` on stderr.

1. In a disposable copy, change `root_module` from `saved-tasks.opaal` to
   `unopened.opaal` and write `let broken = missing` to the new root. Open the
   folder and `saved-tasks.opaal` in Zed without opening the new root. Verify
   that the server reports `MOD009` at the unopened root's URI. Repeat with
   no manifest selection by temporarily removing the manifest from the Linux
   worktree or clearing its explicit URI on macOS. Verify `MOD009` at the
   unopened root is absent and `PROJECT001` appears in the open file. Restore
   the original generated fixture and restart.
2. In `saved-tasks.opaal`, go to the definition of `policy::checked` and verify
   that Zed lands on `checked` in `policy.opaal`. Replace `saved.code` with
   `"wrong"` in that call and check for `SIG004` over the string. When Zed shows
   related diagnostic information, check that it points to the `Int` parameter.
   Restore the argument and verify the diagnostic clears. Repeat the edit
   with `let label = "💎"; ` immediately before the affected statement on the
   same line. Check that the underline still covers the string.
3. Save a copy of the original `policy.opaal`. Move the opening brace of
   `def checked` to the signature line, then format and save in Zed. Compare
   the bytes to the original and run `opaal format --check policy.opaal`.
   Format a second time and check that the bytes are identical. Introduce an
   unmatched brace, try formatting, and verify the malformed bytes are kept.
4. Quit Zed normally. Verify the server receives `shutdown` and `exit`, exits
   with status 0, and leaves no running process.

## Check startup and trust

- In user settings, use a missing absolute binary path and check that Zed
  reports a launch failure. Repeat with neither an override nor the binary on
  PATH and look for the setup error. Restore the configured executable and
  restart the language server to confirm recovery.
- Use a malformed `opaal.toml` in an otherwise valid project. Verify that
  initialization fails. Restore the manifest and verify the server starts.
- Open a standalone `.opaal` file outside any project. Clear explicit manifest
  selection first. Verify highlighting, diagnostics, and formatting.
- Open a fresh worktree in Restricted Mode. In its `.zed/settings.json`, set
  `lsp.opaal-language-server.binary.path` to an inert test executable that
  records whether it starts and immediately exits. With that worktree still
  restricted, open an `.opaal` file and verify that highlighting works, the test
  executable leaves no marker, and neither the installed server nor a project
  task starts. Check the log for server startup deferred by worktree trust.
