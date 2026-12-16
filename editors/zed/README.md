# OPAAL for Zed

This development extension associates `.opaal` files with OPAAL and uses a
pinned Tree-sitter grammar for highlighting. An installed OPAAL language server
provides diagnostics, go to definition, and whole-document formatting.

The checked-in grammar pin and highlights support the OPAAL 1.12 source
syntax. The 1.13 expression builtin syntax requires a matching grammar and
query update for Zed highlighting.

## Install from source

1. Install Zed and the matching OPAAL CLI and language server. On Linux, use
   a server build that supports `--discover-project`. Project discovery needs
   procfs mounted at `/proc` and a kernel with `openat2`.
2. Install Rust through `rustup` and make `cargo`, `rustup`, and `git` available
   to Zed. Run `rustup target add wasm32-wasip2` from the source checkout. Zed
   downloads its grammar build toolchain and fetches the grammar revision in
   [extension.toml](extension.toml). See [Developing Zed extensions](https://zed.dev/docs/extensions/developing-extensions).
3. Run **zed: install dev extension** in the command palette and select this
   `editors/zed` directory. Open an `.opaal` file and check that Zed identifies
   its language as OPAAL.
4. Open only the directory that directly contains your project's `opaal.toml`.
   Review its project settings before trusting the worktree. Zed defers
   language server startup and project settings while the worktree is in
   Restricted Mode. Keep the executable settings below in your Zed **user**
   settings. See [Zed worktree trust](https://zed.dev/docs/worktree-trust).

## Select the language server and project

By default the extension looks for `opaal-language-server` on the PATH that
Zed sees. Use a PATH that contains only trusted, absolute directories. The
extension uses the installed server and has no server download step.

On Linux the extension starts the server with `--discover-project`. If Zed
cannot find the installed server, set its absolute path in user settings. Zed
uses the argument list from the same settings when you supply an explicit path.

```json
{
  "lsp": {
    "opaal-language-server": {
      "binary": {
        "path": "/home/alex/.local/bin/opaal-language-server",
        "arguments": ["--discover-project"]
      }
    }
  }
}
```

On macOS, set `initialization_options.opaal.projectManifest` to the absolute
file URI of the project's `opaal.toml` in user settings. Use a URI with escaped
spaces and non-ASCII characters. For example, run
`python3 -c 'from pathlib import Path; print(Path("opaal.toml").resolve().as_uri())'`
from the project directory. The optional `binary` entry supplies the absolute
server path for desktop launches where PATH differs.

```json
{
  "lsp": {
    "opaal-language-server": {
      "binary": {
        "path": "/Users/alex/.local/bin/opaal-language-server"
      },
      "initialization_options": {
        "opaal": {
          "projectManifest": "file:///Users/alex/src/repo%20check%20%C3%BC/opaal.toml"
        }
      }
    }
  }
}
```

For standalone work, open a file from a directory without an `opaal.toml`.
Remove any explicit `projectManifest` before opening the file. Restart the
language server after changing the executable or manifest selection.

## Use the extension

- Use **Go to Definition** on a function or symbol reference.
- Use **Format** from the command palette to format the whole file. If you have
  a different default formatter, set `"formatter": "language_server"` for
  `"OPAAL"` under `"languages"` in your Zed user settings.
- For startup failures, check Zed's log for the `opaal-language-server` entry.
  Check the executable path and permissions, the manifest URI and TOML, and
  the worktree trust setting before restarting the server.
- To remove the development extension, close OPAAL worktrees, uninstall it
  from Zed's Extensions page, and remove its entries from user settings.

See [Verification](VERIFY.md) for the client replay.
