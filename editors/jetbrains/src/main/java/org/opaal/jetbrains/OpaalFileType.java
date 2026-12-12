package org.opaal.jetbrains;

import com.intellij.icons.AllIcons;
import com.intellij.openapi.fileTypes.FileType;
import javax.swing.Icon;

public final class OpaalFileType implements FileType {
    public static final OpaalFileType INSTANCE = new OpaalFileType();

    private OpaalFileType() {}

    @Override
    public String getName() {
        return "OPAAL";
    }

    @Override
    public String getDescription() {
        return "OPAAL source";
    }

    @Override
    public String getDefaultExtension() {
        return "opaal";
    }

    @Override
    public Icon getIcon() {
        return AllIcons.FileTypes.Text;
    }

    @Override
    public boolean isBinary() {
        return false;
    }
}
