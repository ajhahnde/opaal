package org.opaal.jetbrains;

import com.intellij.notification.Notification;
import com.intellij.notification.NotificationAction;
import com.intellij.notification.NotificationGroupManager;
import com.intellij.notification.NotificationType;
import com.intellij.openapi.Disposable;
import com.intellij.openapi.application.ApplicationManager;
import com.intellij.openapi.components.Service;
import com.intellij.openapi.options.ShowSettingsUtil;
import com.intellij.openapi.project.Project;
import com.intellij.platform.lsp.api.LspClient;
import com.intellij.platform.lsp.api.LspClientManager;
import com.intellij.platform.lsp.api.LspServerListener;
import com.intellij.platform.lsp.api.LspServerState;
import java.util.concurrent.atomic.AtomicReference;
import org.eclipse.lsp4j.InitializeResult;

@Service(Service.Level.PROJECT)
public final class OpaalStartup implements Disposable {
    private static final String GROUP = "OPAAL Language Server";

    enum Failure {
        LAUNCH("Could not start the OPAAL language server",
                "Check the installed executable and its path in OPAAL settings, then choose Restart Server."),
        PROJECT("Could not select the OPAAL project manifest",
                "Check access to the project root and its opaal.toml, then choose Restart Server."),
        INITIALIZATION("The OPAAL language server did not initialize",
                "Check the project root and its opaal.toml, then choose Restart Server. "
                        + "See the Language Services log for other causes.");

        final String title;
        final String guidance;

        Failure(String title, String guidance) {
            this.title = title;
            this.guidance = guidance;
        }
    }

    private final Project project;
    private final AtomicReference<Attempt> current = new AtomicReference<>();
    private Notification notice;
    private Failure reported;

    public OpaalStartup(Project project) {
        this.project = project;
    }

    Attempt beginAttempt(LspClient client) {
        Attempt attempt = new Attempt(client);
        current.set(attempt);
        return attempt;
    }

    private void show(Failure failure) {
        if (reported == failure && notice != null && !notice.isExpired()) {
            return;
        }
        clear();
        Notification next = NotificationGroupManager.getInstance().getNotificationGroup(GROUP)
                .createNotification(failure.title, failure.guidance, NotificationType.ERROR);
        if (failure == Failure.LAUNCH) {
            next.addAction(NotificationAction.createSimple("Open OPAAL Settings",
                    () -> ShowSettingsUtil.getInstance().showSettingsDialog(project, OpaalConfigurable.class)));
        }
        next.addAction(NotificationAction.createSimple("Restart Server", () -> {
            if (OpaalIntegrationProvider.canLaunchIn(project)) {
                LspClientManager.getInstance(project).stopAndRestartClientsIfNeeded(OpaalIntegrationProvider.class);
            }
        }));
        notice = next;
        reported = failure;
        next.notify(project);
    }

    private void clear() {
        if (notice != null) {
            notice.expire();
            notice = null;
        }
        reported = null;
    }

    @Override
    public void dispose() {
        current.set(null);
        clear();
    }

    final class Attempt implements LspServerListener {
        private final LspClient client;
        private volatile boolean launched;
        private volatile Failure failure;

        Attempt(LspClient client) {
            this.client = client;
        }

        void launched() {
            launched = true;
        }

        void updateFailure(Failure failure) {
            this.failure = failure;
            updateNotice();
        }

        @Override
        public void serverInitialized(InitializeResult result) {
            if (client.getInitializeResult() == result && client.getState() == LspServerState.Running) {
                updateFailure(null);
            }
        }

        @Override
        public void serverStopped(boolean normally) {
            // Restart can reuse a descriptor while the previous client disconnects.
            LspServerState expected = normally ? LspServerState.ShutdownNormally : LspServerState.ShutdownUnexpectedly;
            if (client.getState() != expected) {
                return;
            }
            if (normally) {
                updateFailure(null);
            } else if (launched && client.getInitializeResult() == null && failure == null) {
                updateFailure(Failure.INITIALIZATION);
            }
        }

        private void updateNotice() {
            ApplicationManager.getApplication().invokeLater(() -> {
                if (current.get() != this || !OpaalIntegrationProvider.canLaunchIn(project)) {
                    return;
                }
                Failure latest = failure;
                if (latest == null) {
                    clear();
                } else {
                    show(latest);
                }
            }, ignored -> project.isDisposed());
        }
    }
}
