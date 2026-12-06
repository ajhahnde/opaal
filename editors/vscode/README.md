# OPAAL for VS Code

Open `.opaal` files with syntax highlighting, diagnostics, go to definition, and
the editor’s **Format Document** command. The extension runs the installed
`opaal-language-server` on Linux and macOS.

## Install from a VSIX

Use the extension and the CLI/language server pair from the same OPAAL release
or source build. On Linux, workspace support requires a language server with
`--discover-project`, procfs at `/proc`, and a kernel with `openat2`. If you are
building this VSIX from source, build the CLI and server from the same checkout.
In the editor, choose **Extensions: Install from VSIX…** and
select the VSIX. The same file can be installed from disk in VS Code, VSCodium,
and Cursor.

By default the extension finds `opaal-language-server` on the editor’s `PATH`.
If the desktop launcher uses a different `PATH` from your terminal, set
`opaal.serverPath` in **User Settings** to the absolute path of the executable.
Reload the window after changing the setting or installing a new toolchain.

## Open a project

Open the folder containing `opaal.toml` as a single trusted workspace. Open an
`.opaal` file to start the language server. On Linux the server discovers the
manifest in that folder. On macOS the extension supplies its explicit file URI.
Reload the window after changing the manifest or switching projects. A loose
file or a workspace folder without a manifest can use standalone analysis.
Restricted Mode keeps syntax highlighting available. Grant workspace trust to
enable the language server. Review server failures in the **OPAAL** output
channel and reload the window after correcting the cause.

## Build from source

Use Node.js 22 or later. Run these commands from `editors/vscode` in the source
checkout.

```sh
npm ci
npm run package
```

Install the resulting `opaal-*.vsix` from disk.
