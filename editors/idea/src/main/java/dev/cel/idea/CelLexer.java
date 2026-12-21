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
            i += multiCharOperatorLength(buffer, i, bufferEnd);
            tokenType = CelTokenTypes.PUNCTUATION;
        }
        tokenEnd = i;
    }

    private static int multiCharOperatorLength(CharSequence buf, int pos, int end) {
        char c0 = buf.charAt(pos);
        if (pos + 2 < end) {
            char c1 = buf.charAt(pos + 1);
            char c2 = buf.charAt(pos + 2);
            if ((c0 == '|' && c1 == '>' && c2 == '>')
                    || (c0 == '=' && c1 == ':' && c2 == '=')
                    || (c0 == '=' && c1 == '/' && c2 == '=')
                    || (c0 == '.' && c1 == '.' && c2 == '=')) {
                return 3;
            }
        }
        if (pos + 1 < end) {
            char c1 = buf.charAt(pos + 1);
            switch (c0) {
                case '=':
                    return (c1 == '>' || c1 == '=') ? 2 : 1;
                case '.':
                    return (c1 == '.') ? 2 : 1;
                case '-':
                    return (c1 == '>' || c1 == '=') ? 2 : 1;
                case '<':
                    return (c1 == '-' || c1 == '<' || c1 == '=') ? 2 : 1;
                case '>':
                    return (c1 == '>' || c1 == '=') ? 2 : 1;
                case ':':
                    return (c1 == '=' || c1 == ':') ? 2 : 1;
                case '!':
                    return (c1 == '=') ? 2 : 1;
                case '|':
                    return (c1 == '|' || c1 == '>') ? 2 : 1;
                case '+':
                case '*':
                case '/':
                case '%':
                    return (c1 == '=') ? 2 : 1;
                case '?':
                    if (c1 == '?') {
                        return 2;
                    }
                    if (c1 == '=' && !(pos + 2 < end && buf.charAt(pos + 2) == '=')) {
                        return 2;
                    }
                    return 1;
                default:
                    return 1;
            }
        }
        return 1;
    }
}
