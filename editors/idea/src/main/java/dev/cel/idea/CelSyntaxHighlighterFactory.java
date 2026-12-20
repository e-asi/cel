package dev.cel.idea;

import com.intellij.openapi.diagnostic.Logger;
import com.intellij.openapi.editor.colors.EditorColorsManager;
import com.intellij.openapi.editor.colors.EditorColorsScheme;
import com.intellij.openapi.editor.colors.TextAttributesKey;
import com.intellij.openapi.editor.markup.TextAttributes;
import com.intellij.openapi.fileTypes.SyntaxHighlighter;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import org.jetbrains.annotations.NotNull;
import org.jetbrains.annotations.Nullable;
import org.jetbrains.plugins.textmate.language.syntax.highlighting.TextMateSyntaxHighlighterFactory;

import java.util.concurrent.atomic.AtomicInteger;

/**
 * Applies the Cel highlighting colors to {@link CelFileType}. The built-in
 * {@link CelHighlightLexer} + {@link CelSyntaxHighlighter} map Cel tokens onto
 * the Erlang attribute keys ({@code ERL_*}) and work independently of whether
 * the TextMate plugin resolves a bundle for the file.
 */
public final class CelSyntaxHighlighterFactory extends TextMateSyntaxHighlighterFactory {
    private static final Logger LOG = Logger.getInstance(CelSyntaxHighlighterFactory.class);
    private static final AtomicInteger DIAGNOSTIC_LOGS = new AtomicInteger();

    @Override
    public @NotNull SyntaxHighlighter getSyntaxHighlighter(@Nullable Project project, @Nullable VirtualFile virtualFile) {
        if (DIAGNOSTIC_LOGS.incrementAndGet() <= 3) {
            EditorColorsScheme scheme = EditorColorsManager.getInstance().getGlobalScheme();
            TextAttributes kw = scheme.getAttributes(CelErlangColors.KEYWORD);
            TextAttributes text = scheme.getAttributes(TextAttributesKey.find("TEXT"));
            LOG.info("CelSyntaxHighlighterFactory: file=" + (virtualFile == null ? "null" : virtualFile.getName())
                    + " scheme=" + scheme.getName()
                    + " keywordFg=" + (kw == null || kw.getForegroundColor() == null ? "null" : Integer.toHexString(kw.getForegroundColor().getRGB()))
                    + " textFg=" + (text == null || text.getForegroundColor() == null ? "null" : Integer.toHexString(text.getForegroundColor().getRGB())));
        }
        return new CelSyntaxHighlighter(new CelHighlightLexer());
    }
}
