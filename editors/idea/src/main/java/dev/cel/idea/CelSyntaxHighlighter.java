package dev.cel.idea;

import com.intellij.lexer.Lexer;
import com.intellij.openapi.editor.colors.TextAttributesKey;
import com.intellij.psi.tree.IElementType;
import org.jetbrains.annotations.NotNull;
import org.jetbrains.plugins.textmate.language.syntax.highlighting.TextMateHighlighter;
import org.jetbrains.plugins.textmate.language.syntax.lexer.TextMateElementType;

/**
 * Highlighter for Cel files. When fed the TextMate highlighting lexer it maps
 * TextMate scopes onto the Erlang color attributes; when fed
 * {@link CelHighlightLexer} it applies the same attribute keys directly, so
 * highlighting still works if the TextMate bundle cannot be resolved.
 */
public final class CelSyntaxHighlighter extends TextMateHighlighter {
    public CelSyntaxHighlighter(@NotNull Lexer lexer) {
        super(lexer);
    }

    @Override
    public TextAttributesKey @NotNull [] getTokenHighlights(IElementType tokenType) {
        if (tokenType instanceof TextMateElementType) {
            TextAttributesKey key = CelErlangColors.forScope(((TextMateElementType) tokenType).getScope());
            if (key != null) {
                return new TextAttributesKey[]{key};
            }
            return super.getTokenHighlights(tokenType);
        }
        if (tokenType == CelHighlightLexer.COMMENT) {
            return new TextAttributesKey[]{CelErlangColors.COMMENT};
        }
        if (tokenType == CelHighlightLexer.STRING) {
            return new TextAttributesKey[]{CelErlangColors.STRING};
        }
        if (tokenType == CelHighlightLexer.NUMBER) {
            return new TextAttributesKey[]{CelErlangColors.NUMBER};
        }
        if (tokenType == CelHighlightLexer.KEYWORD) {
            return new TextAttributesKey[]{CelErlangColors.KEYWORD};
        }
        if (tokenType == CelHighlightLexer.DECLARATION) {
            return new TextAttributesKey[]{CelErlangColors.ATTRIBUTE};
        }
        if (tokenType == CelHighlightLexer.LITERAL) {
            return new TextAttributesKey[]{CelErlangColors.ATOM};
        }
        if (tokenType == CelHighlightLexer.TYPE) {
            return new TextAttributesKey[]{CelErlangColors.BUILT_IN_TYPE};
        }
        if (tokenType == CelHighlightLexer.FUNCTION) {
            return new TextAttributesKey[]{CelErlangColors.FUNCTION_CALL};
        }
        if (tokenType == CelHighlightLexer.OPERATOR) {
            return new TextAttributesKey[]{CelErlangColors.OP_SIGN};
        }
        return TextAttributesKey.EMPTY_ARRAY;
    }
}
