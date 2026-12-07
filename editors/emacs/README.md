# OPAAL for Emacs

`opaal-mode` recognizes `.opaal` files and provides syntax highlighting and
Emacs comment commands. Eglot can add diagnostics, go to definition, and
whole-buffer formatting.

## Install the mode

Copy `editors/emacs` from the OPAAL source tag matching your installed
CLI and language server to a directory you control outside the projects you
edit. Add these lines to your personal Emacs initialization file, using the
path where you copied the directory.

```elisp
(add-to-list 'load-path "/path/to/personal/opaal-emacs")
(require 'opaal-mode)
```

Open an `.opaal` file. The mode line shows `OPAAL`. Use `M-;` to comment or
uncomment a region. This setup works without the language server.

## Enable Eglot

Use Emacs 31.1 with built-in Eglot 1.24.31. For a clean session, run `emacs -Q`
and load a personal setup file containing the mode setup above and the example
below before opening project files. Use `M-x load-file` to load the setup.
You can also put the same forms in your personal init file.

```elisp
(setq opaal-eglot-server "/path/to/bin/opaal-language-server"
      opaal-eglot-project-directory "/path/to/project")
(load "/path/to/personal/opaal-emacs/examples/opaal-eglot.el")
```

Use the absolute path to the executable from your OPAAL installation. The
example disables file-local variables, directory-local variables, and local
evaluation throughout the Emacs session. Keep the setup in your personal
configuration and load it before visiting files so project-local settings
cannot change the server command.

Set `opaal-eglot-project-directory` to the directory containing `opaal.toml`.
The setup uses its physical path, including when you open a file through a
symlink to the project. This works for projects without a Git repository.
On Linux, project discovery requires `--discover-project` support, procfs
mounted at `/proc`, and a kernel with `openat2`. To select the manifest
explicitly on Linux, set `opaal-eglot-use-discovery` to `nil` after loading
the example. On macOS, the example always selects the manifest explicitly.
With `opaal-eglot-project-directory` set to `nil`, Eglot runs the server in
standalone mode. Files outside the selected directory also use standalone mode.

Open a local `.opaal` file and run `M-x eglot` to connect. For example, generate
an offline project with the following command and select its destination as the
project directory.

```sh
opaal project init --example repository-check --destination /path/to/project --environment offline
```

Some Emacs builds require a file to be trusted before Flymake will run the
Eglot diagnostic backend. For this walkthrough, add the generated `source.opaal`
to `trusted-content` in your personal setup before visiting it. Only add files
you trust. Keep the local-variable settings from the example disabled.

```elisp
(add-to-list 'trusted-content
             (abbreviate-file-name (file-truename "/path/to/project/source.opaal")))
```

- In `source.opaal`, place point on `checked` in the call to `policy::checked`
  and run `M-x xref-find-definitions` to jump to `policy.opaal`.
- Change the `saved.code` argument to `"bad"`. Use
  `M-x flymake-show-buffer-diagnostics` to see the argument type error. Restore
  `saved.code` to clear it.
- Run `M-x eglot-format-buffer` to format the current buffer, then `C-x C-s`
  to save it.

## Restart and remove

If the server fails to start, check the configured executable, the project
directory, and `opaal.toml`. Use `M-x eglot-events-buffer` from a managed
buffer to inspect the connection. After changing the manifest, selected
directory, or toolchain, run `M-x eglot-shutdown`, reload your personal setup
if its settings changed, and run `M-x eglot` again.

To remove the integration, shut down Eglot for the OPAAL session, remove the
setup forms, any walkthrough trust entry, and the mode's `load-path` entry
from your personal configuration, and restart Emacs.
