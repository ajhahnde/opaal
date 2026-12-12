package org.opaal.jetbrains;

import com.intellij.execution.ExecutionException;
import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.execution.process.BaseProcessHandler;
import com.intellij.openapi.application.ReadAction;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.platform.lsp.api.LspClient;
import com.intellij.platform.lsp.api.LspClientDescriptor;
import com.intellij.platform.lsp.api.LspClientManager;
import com.intellij.platform.lsp.api.LspServerListener;
import com.intellij.platform.lsp.api.LspServerState;
import com.intellij.platform.lsp.api.customization.LspCustomization;
import com.intellij.platform.lsp.api.customization.LspFormattingCustomizer;
import com.intellij.platform.lsp.api.customization.LspFormattingSupport;
import com.intellij.util.SystemProperties;
import java.io.IOException;
import java.nio.file.Files;
import java.nio.file.InvalidPathException;
import java.nio.file.LinkOption;
import java.nio.file.NoSuchFileException;
import java.nio.file.Path;
import java.nio.file.attribute.BasicFileAttributes;
import java.util.List;
import java.util.Map;
import org.eclipse.lsp4j.InitializeParams;
import org.eclipse.lsp4j.WorkspaceFolder;

final class OpaalClientDescriptor extends LspClientDescriptor {
    private final LspCustomization customization = new LspCustomization() {
        private final LspFormattingCustomizer formatting = new LspFormattingSupport() {
            @Override
            public boolean shouldFormatThisFileExclusivelyByServer(
                    VirtualFile file, boolean ideCanFormat, boolean dynamicallyRegistered) {
                return isSupportedFile(file);
            }
        };

        @Override
        public LspFormattingCustomizer getFormattingCustomizer() {
            return formatting;
        }
    };
    private volatile OpaalStartup.Attempt attempt;
    private volatile Workspace workspace;

    OpaalClientDescriptor(Project project, VirtualFile root) {
        // The SDK includes descriptor roots in the client identity. Keep one identity
        // per project and send the selected root in the initialization request.
        super(project, "OPAAL");
        workspace = new Workspace(root, null);
    }

    @Override
    public boolean isSupportedFile(VirtualFile file) {
        return OpaalIntegrationProvider.isOpaalFile(file)
                && OpaalIntegrationProvider.isUnderRoot(workspace.root(), file);
    }

    @Override
    public String getLanguageId(VirtualFile file) {
        return "opaal";
    }

    @Override
    public LspCustomization getLspCustomization() {
        return customization;
    }

    @Override
    public BaseProcessHandler<?> startServerProcess() throws ExecutionException {
        Project project = getProject();
        VirtualFile root = ReadAction.computeBlocking(this::selectRoot);
        LspClient client = findStartingClient();
        OpaalStartup.Attempt starting = project.getService(OpaalStartup.class).beginAttempt(client);
        attempt = starting;
        String manifest;
        try {
            manifest = selectManifest(root);
        } catch (IOException | InvalidPathException failure) {
            starting.updateFailure(OpaalStartup.Failure.PROJECT);
            throw new ExecutionException("Could not inspect the OPAAL project root.", failure);
        }
        if (!root.equals(ReadAction.computeBlocking(this::selectRoot))) {
            throw new ExecutionException("The OPAAL project root changed before launch. Restart the server.");
        }
        if (client.getState() != LspServerState.Initializing) {
            throw new ExecutionException("The OPAAL language server launch was stopped.");
        }
        workspace = new Workspace(root, manifest);
        try {
            BaseProcessHandler<?> process = super.startServerProcess();
            starting.launched();
            return process;
        } catch (ExecutionException failure) {
            starting.updateFailure(OpaalStartup.Failure.LAUNCH);
            throw failure;
        }
    }

    private VirtualFile selectRoot() throws ExecutionException {
        Project project = getProject();
        VirtualFile root = OpaalIntegrationProvider.canLaunchIn(project)
                ? OpaalIntegrationProvider.localRoot(project) : null;
        if (root == null) {
            throw new ExecutionException("OPAAL requires a trusted local project with one content root.");
        }
        return root;
    }

    private LspClient findStartingClient() throws ExecutionException {
        // The SDK starts the worker and registers its client in an EDT write action.
        return ReadAction.computeBlocking(() -> LspClientManager.getInstance(getProject())
                .getClients(OpaalIntegrationProvider.class).stream()
                .filter(client -> client.getDescriptor() == this && client.getState() == LspServerState.Initializing)
                .findFirst()
                .orElseThrow(() -> new ExecutionException("The OPAAL language server launch was stopped.")));
    }

    private static String selectManifest(VirtualFile root) throws IOException {
        Path directory = root.toNioPath();
        if (!Files.readAttributes(directory, BasicFileAttributes.class).isDirectory()) {
            throw new IOException("OPAAL project root is not a directory.");
        }
        Path manifest = directory.resolve("opaal.toml");
        try {
            Files.readAttributes(manifest, BasicFileAttributes.class, LinkOption.NOFOLLOW_LINKS);
        } catch (NoSuchFileException missing) {
            return null;
        }
        // The server validates the selected entry, including symlinks and non-regular files.
        return manifest.toUri().toASCIIString();
    }

    @Override
    public GeneralCommandLine createCommandLine() throws ExecutionException {
        Path executable;
        try {
            executable = Path.of(OpaalSettings.getInstance().getExecutable());
        } catch (InvalidPathException failure) {
            throw new ExecutionException("Set an absolute OPAAL language server path in OPAAL settings.");
        }
        if (!executable.isAbsolute() || !Files.isRegularFile(executable) || !Files.isExecutable(executable)) {
            throw new ExecutionException("Set an absolute path to the executable OPAAL language server in OPAAL settings.");
        }
        return new GeneralCommandLine(executable.toString())
                .withWorkDirectory(SystemProperties.getUserHome())
                .withParentEnvironmentType(GeneralCommandLine.ParentEnvironmentType.SYSTEM);
    }

    @Override
    @SuppressWarnings("deprecation") // The single-root initialize request also includes the legacy root URI.
    public InitializeParams createInitializeParams() {
        Workspace selected = workspace;
        InitializeParams params = super.createInitializeParams();
        VirtualFile root = selected.root();
        String uri = getFileUri(root);
        params.setRootUri(uri);
        params.setWorkspaceFolders(List.of(new WorkspaceFolder(uri, root.getName())));
        String manifest = selected.manifestUri();
        if (manifest != null) {
            params.setInitializationOptions(Map.of("opaal", Map.of("projectManifest", manifest)));
        }
        return params;
    }

    @Override
    public LspServerListener getLspServerListener() {
        return attempt;
    }

    private record Workspace(VirtualFile root, String manifestUri) {}
}
