package dev.cel.idea;

import com.intellij.lang.Language;
import com.intellij.lexer.LexerBase;
import com.intellij.psi.TokenType;
import com.intellij.psi.tree.IElementType;
import org.jetbrains.annotations.NotNull;
import org.jetbrains.annotations.Nullable;

import java.util.Set;

/**
 * Self-contained lexer used by {@link CelSyntaxHighlighter} when the TextMate
 * bundle cannot be resolved (for example when {@code TextMateService} returns no
 * language descriptor yet). It classifies identifiers enough to apply the Erlang
 * color keys without depending on the TextMate plugin.
 */
final class CelHighlightLexer extends LexerBase {
    static final IElementType COMMENT = new IElementType("CEL_HL_COMMENT", CelLanguage.INSTANCE);
    static final IElementType STRING = new IElementType("CEL_HL_STRING", CelLanguage.INSTANCE);
    static final IElementType NUMBER = new IElementType("CEL_HL_NUMBER", CelLanguage.INSTANCE);
    static final IElementType KEYWORD = new IElementType("CEL_HL_KEYWORD", CelLanguage.INSTANCE);
    static final IElementType DECLARATION = new IElementType("CEL_HL_DECLARATION", CelLanguage.INSTANCE);
    static final IElementType LITERAL = new IElementType("CEL_HL_LITERAL", CelLanguage.INSTANCE);
    static final IElementType TYPE = new IElementType("CEL_HL_TYPE", CelLanguage.INSTANCE);
    static final IElementType OPERATOR = new IElementType("CEL_HL_OPERATOR", CelLanguage.INSTANCE);
    static final IElementType FUNCTION = new IElementType("CEL_HL_FUNCTION", CelLanguage.INSTANCE);
    static final IElementType IDENTIFIER = new IElementType("CEL_HL_IDENTIFIER", CelLanguage.INSTANCE);

    private static final Set<String> KEYWORDS = Set.of(
            "begin", "fn", "fn_ref", "pub", "async", "return", "if", "else", "while", "for", "in", "by",
            "case", "of", "end", "try", "catch", "after", "select",
            "break", "continue", "defer", "maybe", "move", "where", "spawn", "send", "await", "receive",
            "on", "andalso", "orelse", "not", "band", "bnot", "bor", "bxor", "bsl", "bsr",
            "is", "when", "let", "mut");
    private static final Set<String> DECLARATIONS = Set.of(
            "module", "import", "export", "export_all", "struct", "enum", "actor", "trait", "impl",
            "const", "type", "codec", "state");
    private static final Set<String> LITERALS = Set.of("true", "false", "Ok", "Err", "Some", "None");
    private static final Set<String> TYPES = Set.of(
            "u8", "u16", "u32", "u64", "u128", "i8", "i16", "i32", "i64", "i128", "f32", "f64",
            "usize", "isize", "bool", "char", "void", "String", "Binary", "Vec", "Map", "Set", "Option", "Result",
            "List", "atom", "Atom", "Self", "ActorRef", "RequestRef", "Pid", "Port");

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
            tokenType = COMMENT;
        } else if (c == '/' && i + 1 < bufferEnd && buffer.charAt(i + 1) == '*') {
            i += 2;
            while (i + 1 < bufferEnd && !(buffer.charAt(i) == '*' && buffer.charAt(i + 1) == '/')) {
                i++;
            }
            i = i + 1 < bufferEnd ? i + 2 : bufferEnd;
            tokenType = COMMENT;
        } else if (c == '%') {
            i++;
            while (i < bufferEnd && buffer.charAt(i) != '\n') {
                i++;
            }
            tokenType = COMMENT;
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
            tokenType = STRING;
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
            tokenType = NUMBER;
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
            String word = buffer.subSequence(tokenStart, i).toString();
            if (KEYWORDS.contains(word)) {
                tokenType = KEYWORD;
            } else if (DECLARATIONS.contains(word)) {
                tokenType = DECLARATION;
            } else if (LITERALS.contains(word)) {
                tokenType = LITERAL;
            } else if (TYPES.contains(word) || (!word.isEmpty() && Character.isUpperCase(word.charAt(0)))) {
                tokenType = TYPE;
            } else if (nextNonSpaceIsOpenParen(i)) {
                tokenType = FUNCTION;
            } else {
                tokenType = IDENTIFIER;
            }
        } else {
            i += multiCharOperatorLength(buffer, i, bufferEnd);
            tokenType = OPERATOR;
        }
        tokenEnd = i;
    }

    private boolean nextNonSpaceIsOpenParen(int from) {
        int j = from;
        while (j < bufferEnd && (buffer.charAt(j) == ' ' || buffer.charAt(j) == '\t')) {
            j++;
        }
        return j < bufferEnd && buffer.charAt(j) == '(';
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
