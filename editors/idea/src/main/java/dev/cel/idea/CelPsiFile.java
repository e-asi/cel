package dev.cel.idea;

import com.intellij.extapi.psi.PsiFileBase;
import com.intellij.openapi.fileTypes.FileType;
import com.intellij.psi.FileViewProvider;
import org.jetbrains.annotations.NotNull;

/** PSI file for Cel source files. */
public final class CelPsiFile extends PsiFileBase {
    public CelPsiFile(@NotNull FileViewProvider viewProvider) {
        super(viewProvider, CelLanguage.INSTANCE);
    }

    @Override
    public @NotNull FileType getFileType() {
        return CelFileType.INSTANCE;
    }
}
