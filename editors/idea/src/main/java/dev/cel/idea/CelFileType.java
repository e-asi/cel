package dev.cel.idea;

import com.intellij.icons.AllIcons;
import com.intellij.openapi.fileTypes.LanguageFileType;
import org.jetbrains.annotations.NotNull;

import javax.swing.Icon;

/** Registers {@code .cer} and {@code .cel} with the IDE so they are no longer unknown/plain text. */
public final class CelFileType extends LanguageFileType {
    public static final CelFileType INSTANCE = new CelFileType();

    private CelFileType() {
        super(CelLanguage.INSTANCE);
    }

    @Override
    public @NotNull String getName() {
        return "Cel";
    }

    @Override
    public @NotNull String getDescription() {
        return "Cel source file";
    }

    @Override
    public @NotNull String getDefaultExtension() {
        return "cer";
    }

    @Override
    public Icon getIcon() {
        return AllIcons.FileTypes.Text;
    }
}
