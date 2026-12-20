package dev.cel.idea;

import com.intellij.openapi.editor.DefaultLanguageHighlighterColors;
import com.intellij.openapi.editor.colors.TextAttributesKey;
import org.jetbrains.plugins.textmate.language.syntax.lexer.TextMateScope;

/**
 * Maps Cel TextMate scopes to the attribute keys used by the Erlang plugin, so Cel
 * inherits the Erlang colors from the active editor color scheme (for example the
 * Monokai "ERL_*" entries) and falls back to the same default keys as Erlang when
 * the theme does not define them.
 */
final class CelErlangColors {
    private CelErlangColors() {
    }

    static final TextAttributesKey COMMENT = key("ERL_COMMENT", DefaultLanguageHighlighterColors.LINE_COMMENT);
    static final TextAttributesKey STRING = key("ERL_STRING", DefaultLanguageHighlighterColors.STRING);
    static final TextAttributesKey NUMBER = key("ERL_NUMBER", DefaultLanguageHighlighterColors.NUMBER);
    static final TextAttributesKey KEYWORD = key("ERL_KEYWORD", DefaultLanguageHighlighterColors.KEYWORD);
    static final TextAttributesKey ATOM = key("ERL_ATOM", DefaultLanguageHighlighterColors.IDENTIFIER);
    static final TextAttributesKey MACRO = key("ERL_MACRO", DefaultLanguageHighlighterColors.STATIC_FIELD);
    static final TextAttributesKey VARIABLES = key("ERL_VARIABLES", DefaultLanguageHighlighterColors.GLOBAL_VARIABLE);
    static final TextAttributesKey RECORDS = key("ERL_RECORDS", DefaultLanguageHighlighterColors.INSTANCE_FIELD);
    static final TextAttributesKey FUNCTION = key("ERL_FUNCTION", DefaultLanguageHighlighterColors.FUNCTION_DECLARATION);
    static final TextAttributesKey TYPE = key("ERL_TYPE", DefaultLanguageHighlighterColors.METADATA);
    static final TextAttributesKey BUILT_IN_TYPE = key("ERL_BUILT_IN_TYPE", DefaultLanguageHighlighterColors.METADATA);
    static final TextAttributesKey FUNCTION_CALL = key("ERL_FUNCTION_CALL", DefaultLanguageHighlighterColors.FUNCTION_CALL);
    static final TextAttributesKey MODULE_REF = key("ERL_MODULE_REF", DefaultLanguageHighlighterColors.CLASS_NAME);
    static final TextAttributesKey OP_SIGN = key("ERL_OP_SIGN", DefaultLanguageHighlighterColors.OPERATION_SIGN);
    static final TextAttributesKey ATTRIBUTE = key("ERL_ATTRIBUTE", DefaultLanguageHighlighterColors.METADATA);

    private static TextAttributesKey key(String id, TextAttributesKey fallback) {
        return TextAttributesKey.createTextAttributesKey(id, fallback);
    }

    /** Returns the Erlang-equivalent key for a TextMate scope chain, or {@code null} to keep TextMate defaults. */
    static TextAttributesKey forScope(TextMateScope scope) {
        for (TextMateScope current = scope; current != null; current = current.getParent()) {
            TextAttributesKey key = forScopeName(current.getScopeName());
            if (key != null) {
                return key;
            }
        }
        return null;
    }

    private static TextAttributesKey forScopeName(CharSequence rawName) {
        if (rawName == null) {
            return null;
        }
        String name = rawName.toString();
        if (name.isEmpty() || name.equals("source.cel") || name.equals("text.cel")) {
            return null;
        }
        if (name.startsWith("comment")) {
            return COMMENT;
        }
        if (name.startsWith("string") || name.startsWith("constant.character")) {
            return STRING;
        }
        if (name.startsWith("constant.numeric")) {
            return NUMBER;
        }
        if (name.startsWith("constant.other.symbol") || name.startsWith("constant.language")) {
            return ATOM;
        }
        if (name.startsWith("entity.name.function.preprocessor") || name.startsWith("entity.name.macro")) {
            return MACRO;
        }
        if (name.startsWith("entity.name.function.call")) {
            return FUNCTION_CALL;
        }
        if (name.startsWith("entity.name.function")) {
            return FUNCTION;
        }
        if (name.startsWith("entity.name.namespace")) {
            return MODULE_REF;
        }
        if (name.startsWith("entity.name.type")) {
            return TYPE;
        }
        if (name.startsWith("storage.type.primitive")) {
            return BUILT_IN_TYPE;
        }
        if (name.startsWith("storage.type")) {
            return KEYWORD;
        }
        if (name.startsWith("keyword.declaration")) {
            return ATTRIBUTE;
        }
        if (name.startsWith("keyword.operator.word")) {
            return KEYWORD;
        }
        if (name.startsWith("keyword.operator")) {
            return OP_SIGN;
        }
        if (name.startsWith("keyword.")) {
            return KEYWORD;
        }
        if (name.startsWith("meta.embedded")) {
            return VARIABLES;
        }
        return null;
    }
}
