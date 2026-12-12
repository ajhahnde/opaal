package org.opaal.jetbrains;

import com.intellij.openapi.application.ApplicationManager;
import com.intellij.openapi.components.PersistentStateComponent;
import com.intellij.openapi.components.RoamingType;
import com.intellij.openapi.components.Service;
import com.intellij.openapi.components.State;
import com.intellij.openapi.components.Storage;

@Service
@State(name = "OpaalSettings", storages = @Storage(value = "opaal.xml", roamingType = RoamingType.DISABLED))
public final class OpaalSettings implements PersistentStateComponent<OpaalSettings.SettingsState> {
    private volatile String executable = "";

    static OpaalSettings getInstance() {
        return ApplicationManager.getApplication().getService(OpaalSettings.class);
    }

    String getExecutable() {
        return executable;
    }

    void setExecutable(String executable) {
        this.executable = executable;
    }

    @Override
    public SettingsState getState() {
        SettingsState state = new SettingsState();
        state.executable = executable;
        return state;
    }

    @Override
    public void loadState(SettingsState state) {
        executable = state.executable;
    }

    public static final class SettingsState {
        public String executable = "";
    }
}
