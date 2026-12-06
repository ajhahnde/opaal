# OPAAL for Vim and Neovim

The shared runtime detects the `opaal` file type and highlights `.opaal`
source. The optional language server setup adds diagnostics, go to definition,
and whole-document formatting.

Use the `editors/vim` directory from the OPAAL tag or source checkout that
matches your installed CLI and language server. On Linux, project mode
requires a server with `--discover-project`, procfs at `/proc`, and a kernel
with `openat2`. On macOS, the client sends the manifest URI directly.

## Vim

Add these lines to your personal `vimrc`. Replace the checkout path with
the location of your OPAAL source.

```vim
execute 'set runtimepath^=' .. fnameescape('/path/to/opaal/editors/vim')
filetype plugin on
syntax enable
```

For language server support, use Vim 9.2.1302 with jobs and channels and install
[vim-lsp at revision `977e704`](https://github.com/prabirshrestha/vim-lsp/tree/977e704cdbbbbc89a54f8f226d3468b0aa0405c9)
in your user packages or plugin manager. Add the following to the `vimrc`
before plugins load. Use the absolute path to the installed server.

```vim
let g:opaal_lsp_server = '/path/to/bin/opaal-language-server'
source /path/to/opaal/editors/vim/examples/vim-lsp.vim
```

Start Vim from the directory containing `opaal.toml`, then open a project
source file. The configuration uses Vim's startup working directory as the
workspace for the entire session. Start a separate Vim session from a directory
without `opaal.toml` for standalone files, or from the root of another project.

- Use `:LspDefinition` to jump to a definition.
- Use `:LspDocumentDiagnostics` to list diagnostics.
- Use `:LspDocumentFormatSync` to format the current file, then `:write` to save.

## Neovim

Use Neovim 0.11 or later. Add the runtime to your personal `init.lua`.

```lua
vim.opt.runtimepath:prepend('/path/to/opaal/editors/vim')
```

For language server support, add the following to the same file. Use the
absolute path to the installed server.

```lua
dofile('/path/to/opaal/editors/vim/examples/neovim.lua')('/path/to/bin/opaal-language-server')
```

Open an `.opaal` file. Neovim uses the nearest ancestor directory containing
`opaal.toml` as the workspace root. Files without a manifest in an ancestor
directory use standalone analysis.

- Use `:lua vim.lsp.buf.definition()` to jump to a definition.
- Use `:lua vim.diagnostic.open_float()` to see diagnostics at the cursor.
- Use `:lua vim.lsp.buf.format({ name = 'opaal' })` to format the current file,
  then `:write` to save.

## Troubleshooting

Both LSP examples disable project-local configuration and modelines. Load
them from your personal editor configuration and keep those options disabled
when opening untrusted projects.

If the server does not attach, confirm the configured path is executable and
the buffer's `:set filetype?` reports `opaal`. Check `:LspStatus` in Vim or
`:checkhealth vim.lsp` in Neovim. Initialization errors can indicate an invalid
manifest or unsafe workspace path. Use the physical project path and restart
the editor after changing the manifest, toolchain, or launch settings.
