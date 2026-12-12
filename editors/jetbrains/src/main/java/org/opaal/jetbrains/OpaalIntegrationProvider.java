package org.opaal.jetbrains;

import com.intellij.ide.trustedProjects.TrustedProjects;
import com.intellij.openapi.application.ApplicationInfo;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.roots.ModuleRootEvent;
import com.intellij.openapi.roots.ModuleRootListener;
import com.intellij.openapi.roots.ProjectRootManager;
import com.intellij.openapi.util.SystemInfoRt;
import com.intellij.openapi.vfs.VFileProperty;
import com.intellij.openapi.vfs.VfsUtilCore;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.platform.ide.productMode.IdeProductMode;
import com.intellij.platform.lsp.api.LspClientManager;
import com.intellij.platform.lsp.api.LspIntegrationProvider;
import com.intellij.util.system.CpuArch;

public final class OpaalIntegrationProvider implements LspIntegrationProvider {
    @Override
    public void fileOpened(Project project, VirtualFile file, LspClientStarter starter) {
        if (!isOpaalFile(file) || !canLaunchIn(project)) {
            return;
        }
        VirtualFile root = localRoot(project);
        if (root != null && isUnderRoot(root, file)) {
            starter.ensureClientStarted(new OpaalClientDescriptor(project, root));
        }
    }

    static boolean canLaunchIn(Project project) {
        String product = ApplicationInfo.getInstance().getBuild().getProductCode();
        boolean supportedHost = (SystemInfoRt.isLinux && (CpuArch.isIntel64() || CpuArch.isArm64()))
                || (SystemInfoRt.isMac && CpuArch.isArm64());
        return supportedHost && ("IU".equals(product) || "PY".equals(product))
                && IdeProductMode.isMonolith() && project.isOpen() && !project.isDisposed()
                && TrustedProjects.isProjectTrusted(project);
    }

    static VirtualFile localRoot(Project project) {
        VirtualFile[] roots = ProjectRootManager.getInstance(project).getContentRoots();
        if (roots.length != 1) {
            return null;
        }
        VirtualFile root = roots[0];
        return root.isValid() && root.isDirectory() && root.isInLocalFileSystem() ? root : null;
    }

    static boolean isOpaalFile(VirtualFile file) {
        return file.isValid() && !file.isDirectory() && file.isInLocalFileSystem()
                && "opaal".equals(file.getExtension());
    }

    static boolean isUnderRoot(VirtualFile root, VirtualFile file) {
        if (!VfsUtilCore.isAncestor(root, file, true)) {
            return false;
        }
        for (VirtualFile entry = file; entry != null && !root.equals(entry); entry = entry.getParent()) {
            if (entry.is(VFileProperty.SYMLINK)) {
                return false;
            }
        }
        return true;
    }

    public static final class RootsListener implements ModuleRootListener {
        @Override
        public void rootsChanged(ModuleRootEvent event) {
            // Opening a folder can restore its editor tabs before creating the content root.
            Project project = event.getProject();
            if (canLaunchIn(project) && localRoot(project) != null) {
                LspClientManager.getInstance(project).startClientsIfNeeded(OpaalIntegrationProvider.class);
            }
        }
    }
}
