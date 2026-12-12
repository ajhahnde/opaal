package org.opaal.jetbrains;

import com.intellij.openapi.fileChooser.FileChooserDescriptorFactory;
import com.intellij.openapi.options.SearchableConfigurable;
import com.intellij.openapi.ui.TextFieldWithBrowseButton;
import com.intellij.util.ui.FormBuilder;
import javax.swing.JComponent;
import javax.swing.JPanel;

public final class OpaalConfigurable implements SearchableConfigurable {
    private TextFieldWithBrowseButton executableField;

    @Override
    public String getId() {
        return "org.opaal.jetbrains.settings";
    }

    @Override
    public String getDisplayName() {
        return "OPAAL";
    }

    @Override
    public JComponent createComponent() {
        executableField = new TextFieldWithBrowseButton();
        executableField.addBrowseFolderListener(null, FileChooserDescriptorFactory.singleFile()
                .withTitle("Select the OPAAL Language Server"));
        return FormBuilder.createFormBuilder()
                .addLabeledComponent("Language server executable:", executableField)
                .addTooltip("Enter the absolute path to the installed opaal-language-server.")
                .addComponentFillVertically(new JPanel(), 0)
                .getPanel();
    }

    @Override
    public boolean isModified() {
        return !OpaalSettings.getInstance().getExecutable().equals(executableField.getText());
    }

    @Override
    public void apply() {
        OpaalSettings.getInstance().setExecutable(executableField.getText());
    }

    @Override
    public void reset() {
        executableField.setText(OpaalSettings.getInstance().getExecutable());
    }

    @Override
    public void disposeUIResources() {
        executableField = null;
    }
}
