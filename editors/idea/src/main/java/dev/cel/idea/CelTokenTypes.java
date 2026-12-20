package dev.cel.idea;

import com.intellij.lang.Language;
import com.intellij.psi.tree.IElementType;
import com.intellij.psi.tree.IFileElementType;

/** PSI token types for Cel (used only to build a per-token PSI tree, not for coloring). */
final class CelTokenTypes {
    private CelTokenTypes() {
    }

    static final IFileElementType FILE = new IFileElementType("CelFile", CelLanguage.INSTANCE);
    static final IElementType IDENTIFIER = new IElementType("CEL_IDENTIFIER", CelLanguage.INSTANCE);
    static final IElementType NUMBER = new IElementType("CEL_NUMBER", CelLanguage.INSTANCE);
    static final IElementType STRING = new IElementType("CEL_STRING", CelLanguage.INSTANCE);
    static final IElementType COMMENT = new IElementType("CEL_COMMENT", CelLanguage.INSTANCE);
    static final IElementType PUNCTUATION = new IElementType("CEL_PUNCTUATION", CelLanguage.INSTANCE);
}
