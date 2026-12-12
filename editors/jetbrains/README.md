# OPAAL for IntelliJ IDEA and PyCharm

The plugin targets the unified IntelliJ IDEA and PyCharm distributions starting
with 2026.1.4, including their free tiers. Use a local desktop IDE on Linux
x86_64, Linux AArch64, or macOS arm64. The plugin requires the IDE's bundled
Language Services module. Standalone IntelliJ IDEA Community builds and Android
Studio are outside this compatibility range.

## Build and install

Use the JetBrains Runtime 25.0.3 bundled with the IntelliJ IDEA 2026.1.4 SDK
for the pinned compiler build. Set `JAVA_HOME` to that JDK and run from this
directory.

```sh
./gradlew buildPlugin
```

Gradle builds one ZIP under `build/distributions/` using the pinned IntelliJ
IDEA 2026.1.4 SDK. To build with an already installed copy of this SDK, pass
`-Popaal.localIde=/absolute/path/to/ide`. On macOS, point to the IDE's
`Contents` directory. Run `./gradlew verifyPlugin` to check the ZIP against
IntelliJ IDEA and PyCharm 2026.1.4 and 2026.3.1.

1. Install the OPAAL CLI and `opaal-language-server` from the
   [OPAAL downloads](https://opaal-lang.org/download/).
2. In **Settings → Plugins**, open the gear menu, select **Install Plugin from
   Disk**, and choose the ZIP. Restart the IDE when prompted.
3. In **Settings → Tools → OPAAL**, set **Language server executable** to the
   absolute path of your installed `opaal-language-server`.
4. Open an OPAAL file within a trusted project with one local content root.

The path belongs to the IDE's user settings. Safe Mode still recognizes
`.opaal` files and leaves the server stopped. After trusting a project, reopen
an OPAAL file to start the server.

The server uses the `opaal.toml` directly in the content root when present.
With no manifest there, the server analyzes files in standalone mode. For
project mode, open the physical project directory and keep its manifest at the
root. The server validates the manifest and its path. Restart the server after
changing the root or manifest.

## Use the language server

- View diagnostics in the editor and through the IDE's Problems tool window.
- Use **Navigate → Declaration or Usages** to follow a definition.
- Use **Code → Reformat Code** with no selection to format the whole file.
- Use the **Language Services** status widget to see server status and open its
  log. Closing the project shuts down the server.

## Recover from startup failures

- **Could not start the OPAAL language server.** Use **Open OPAAL Settings** in
  the notification and check the installed executable and the absolute path.
- **The OPAAL language server did not initialize.** Check the project root and
  `opaal.toml`. Use the Language Services log to investigate other causes.
- **Could not select the OPAAL project manifest.** Check that the IDE can
  access the content root and its `opaal.toml` entry.

After correcting the issue, select **Restart Server** in the notification or
for OPAAL in the **Language Services** widget. Reopening the project also
starts a fresh attempt when you open an OPAAL file.
