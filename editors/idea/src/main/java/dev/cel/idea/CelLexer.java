package dev.cel.idea;

import com.intellij.lexer.LexerBase;
import com.intellij.psi.tree.IElementType;
import com.intellij.psi.TokenType;
import org.jetbrains.annotations.NotNull;
import org.jetbrains.annotations.Nullable;

/**
 * Lightweight stateless lexer that splits a Cel file into small PSI tokens. The
 * syntax colors come from {@link CelSyntaxHighlighter}; this lexer exists so the
 * PSI tree has per-token leaves instead of one leaf spanning the whole file
 * (which made Ctrl+hover highlight the rest of the file).
 */
final class CelLexer extends LexerBase {
    private CharSequence buffer = "";
    private int bufferEnd;
    private int tokenStart;
    private int tokenEnd;
    private IElementType tokenType;

    @Override
    public void start(@NotNull CharSequence buffer, int startOffset, int endOffset, int initialState) {
        this.buffer = buffer;
        this.bufferEnd = endOffset;
        this.tokenStart = Math.max(0, Math.min(startOffset, endOffset));
        this.tokenEnd = this.tokenStart;
        this.tokenType = null;
        locateToken();
    }

    @Override
    public int getState() {
        return tokenStart;
    }

    @Override
    public @Nullable IElementType getTokenType() {
        return tokenType;
    }

    @Override
    public int getTokenStart() {
        return tokenStart;
    }

    @Override
    public int getTokenEnd() {
        return tokenEnd;
    }

    @Override
    public void advance() {
        if (tokenType != null) {
            locateToken();
        }
    }

    @Override
    public @NotNull CharSequence getBufferSequence() {
        return buffer;
    }

    @Override
    public int getBufferEnd() {
        return bufferEnd;
    }

    private void locateToken() {
        tokenStart = tokenEnd;
        if (tokenStart >= bufferEnd) {
            tokenEnd = bufferEnd;
            tokenType = null;
            return;
        }
        int i = tokenStart;
        char c = buffer.charAt(i);
        if (Character.isWhitespace(c)) {
            i++;
            while (i < bufferEnd && Character.isWhitespace(buffer.charAt(i))) {
                i++;
            }
            tokenType = TokenType.WHITE_SPACE;
        } else if (c == '/' && i + 1 < bufferEnd && buffer.charAt(i + 1) == '/') {
            i += 2;
            while (i < bufferEnd && buffer.charAt(i) != '\n') {
                i++;
            }
            tokenType = CelTokenTypes.COMMENT;
        } else if (c == '/' && i + 1 < bufferEnd && buffer.charAt(i + 1) == '*') {
            i += 2;
            while (i + 1 < bufferEnd && !(buffer.charAt(i) == '*' && buffer.charAt(i + 1) == '/')) {
                i++;
            }
            i = i + 1 < bufferEnd ? i + 2 : bufferEnd;
            tokenType = CelTokenTypes.COMMENT;
        } else if (c == '%') {
            i++;
            while (i < bufferEnd && buffer.charAt(i) != '\n') {
                i++;
            }
            tokenType = CelTokenTypes.COMMENT;
        } else if (c == '"' || c == '\'') {
            char quote = c;
            i++;
            while (i < bufferEnd) {
                char d = buffer.charAt(i++);
                if (d == '\\' && i < bufferEnd) {
                    i++;
                } else if (d == quote) {
                    break;
                }
            }
            tokenType = CelTokenTypes.STRING;
        } else if (Character.isDigit(c)) {
            i++;
            while (i < bufferEnd) {
                char d = buffer.charAt(i);
                if (Character.isLetterOrDigit(d) || d == '_') {
                    i++;
                } else if (d == '.' && i + 1 < bufferEnd && Character.isDigit(buffer.charAt(i + 1))) {
                    i++;
                } else {
                    break;
                }
            }
            tokenType = CelTokenTypes.NUMBER;
        } else if (Character.isLetter(c) || c == '_') {
            i++;
            while (i < bufferEnd) {
                char d = buffer.charAt(i);
                if (Character.isLetterOrDigit(d) || d == '_') {
                    i++;
                } else {
                    break;
                }
            }
            tokenType = CelTokenTypes.IDENTIFIER;
        } else {
            i += i + 1 < bufferEnd && isTwoCharOperator(c, buffer.charAt(i + 1)) ? 2 : 1;
            tokenType = CelTokenTypes.PUNCTUATION;
        }
        tokenEnd = i;
    }

    private static boolean isTwoCharOperator(char first, char second) {
        switch (first) {
            case '-':
                return second == '>' || second == '-';
            case '=':
                return second == '>' || second == '=';
            case ':':
                return second == ':' || second == '=';
            case '<':
                return second == '<' || second == '=';
            case '>':
                return second == '>' || second == '=';
            case '!':
                return second == '=';
            case '|':
                return second == '|' || second == '>';
            case '&':
                return second == '&';
            case '+':
                return second == '+';
            default:
                return false;
        }
    }
}
