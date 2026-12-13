use std::path::Path;
use zed_extension_api as zed;

const SERVER: &str = "opaal-language-server";

struct OpaalExtension;

impl zed::Extension for OpaalExtension {
    fn new() -> Self {
        Self
    }

    fn language_server_command(
        &mut self,
        _server: &zed::LanguageServerId,
        worktree: &zed::Worktree,
    ) -> zed::Result<zed::Command> {
        let (os, _) = zed::current_platform();
        let args = match os {
            zed::Os::Linux => vec!["--discover-project".into()],
            zed::Os::Mac => Vec::new(),
            _ => return Err("The OPAAL language server is available on Linux and macOS.".into()),
        };

        // Zed resolves relative PATH entries against the worktree directory.
        if worktree
            .shell_env()
            .iter()
            .find(|(key, _)| key == "PATH")
            .is_some_and(|(_, path)| path.split(':').any(|entry| !Path::new(entry).is_absolute()))
        {
            return Err(format!(
                "Use absolute PATH entries or set lsp.{SERVER}.binary.path in Zed user settings."
            ));
        }

        let command = worktree.which(SERVER).ok_or_else(|| {
            format!(
                "Install {SERVER} on Zed's PATH or set lsp.{SERVER}.binary.path in Zed user settings."
            )
        })?;

        Ok(zed::Command {
            command,
            args,
            env: Default::default(),
        })
    }
}

zed::register_extension!(OpaalExtension);
