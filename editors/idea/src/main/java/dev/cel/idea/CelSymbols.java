package dev.cel.idea;

import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import com.intellij.psi.PsiFile;
import com.intellij.psi.PsiManager;
import com.intellij.psi.search.FileTypeIndex;
import com.intellij.psi.search.GlobalSearchScope;
import com.intellij.psi.util.CachedValue;
import com.intellij.psi.util.CachedValueProvider;
import com.intellij.psi.util.CachedValuesManager;
import com.intellij.psi.util.PsiModificationTracker;
import com.intellij.openapi.util.Key;
import org.jetbrains.annotations.NotNull;
import org.jetbrains.annotations.Nullable;

import java.util.ArrayList;
import java.util.Collections;
import java.util.Comparator;
import java.util.EnumSet;
import java.util.LinkedHashSet;
import java.util.List;
import java.util.Set;

/**
 * Lightweight, text-based symbol index for Cel files. It complements the
 * TextMate highlighter with just enough declarations (types, fields, enum
 * variants, functions, actor handlers, constants) for local go-to-declaration
 * when the LSP server is not available.
 */
final class CelSymbols {
    enum Kind {
        TYPE,
        FIELD,
        STATE_FIELD,
        VARIANT,
        FUNCTION,
        METHOD,
        CONST,
        TYPE_ALIAS
    }

    static final class Symbol {
        final String name;
        final Kind kind;
        final int start;
        final int end;
        /** Enclosing struct/enum/actor/trait/impl name, or {@code null} for top-level symbols. */
        final @Nullable String owner;

        Symbol(String name, Kind kind, int start, int end, @Nullable String owner) {
            this.name = name;
            this.kind = kind;
            this.start = start;
            this.end = end;
            this.owner = owner;
        }

        boolean isFieldLike() {
            return kind == Kind.FIELD || kind == Kind.STATE_FIELD;
        }
    }

    static final class Tok {
        final String text;
        final int start;
        final int end;
        final boolean ident;

        Tok(String text, int start, int end, boolean ident) {
            this.text = text;
            this.start = start;
            this.end = end;
            this.ident = ident;
        }

        boolean is(String s) {
            return text.equals(s);
        }
    }

    private static final Key<CachedValue<CelSymbols>> CACHE_KEY = Key.create("dev.cel.idea.symbols");

    final List<Tok> tokens;
    final List<Symbol> symbols;

    private CelSymbols(List<Tok> tokens, List<Symbol> symbols) {
        this.tokens = tokens;
        this.symbols = symbols;
    }

    static CelSymbols forFile(@NotNull PsiFile file) {
        return CachedValuesManager.getManager(file.getProject()).getCachedValue(
                file,
                CACHE_KEY,
                () -> CachedValueProvider.Result.create(build(file.getText()), PsiModificationTracker.MODIFICATION_COUNT),
                false);
    }

    static CelSymbols build(@NotNull String text) {
        List<Tok> toks = tokenize(text);
        Builder b = new Builder(text, toks);
        b.parseTopLevel(0, toks.size());
        return new CelSymbols(toks, b.symbols);
    }

    int indexOfTokenAt(int offset) {
        int lo = 0;
        int hi = tokens.size() - 1;
        while (lo <= hi) {
            int mid = (lo + hi) >>> 1;
            Tok t = tokens.get(mid);
            if (offset < t.start) {
                hi = mid - 1;
            } else if (offset > t.end) {
                lo = mid + 1;
            } else {
                return mid;
            }
        }
        return -1;
    }

    @Nullable
    Tok token(int index) {
        return index >= 0 && index < tokens.size() ? tokens.get(index) : null;
    }

    /**
     * Determines which declaration kinds a reference at {@code offset} may resolve to,
     * based on the surrounding tokens (field access, qualified path, call, type annotation).
     */
    static Set<Kind> classify(CelSymbols local, int offset) {
        int idx = local.indexOfTokenAt(offset);
        Tok prevTok = local.token(idx - 1);
        Tok nextTok = local.token(idx + 1);
        String prev = prevTok == null ? "" : prevTok.text;
        String next = nextTok == null ? "" : nextTok.text;
        if (".".equals(prev)) {
            return EnumSet.of(Kind.FIELD, Kind.STATE_FIELD, Kind.METHOD, Kind.VARIANT);
        }
        if ("::".equals(prev)) {
            return EnumSet.of(Kind.VARIANT, Kind.TYPE_ALIAS, Kind.METHOD, Kind.FUNCTION, Kind.TYPE, Kind.CONST);
        }
        if ("(".equals(next)) {
            return EnumSet.of(Kind.FUNCTION, Kind.METHOD, Kind.TYPE, Kind.VARIANT);
        }
        if (":".equals(prev)) {
            return EnumSet.of(Kind.TYPE, Kind.TYPE_ALIAS, Kind.FUNCTION, Kind.METHOD, Kind.CONST, Kind.VARIANT);
        }
        if (":".equals(next)) {
            return EnumSet.of(Kind.FIELD, Kind.STATE_FIELD);
        }
        return EnumSet.of(Kind.TYPE, Kind.TYPE_ALIAS, Kind.CONST, Kind.FUNCTION, Kind.METHOD, Kind.VARIANT);
    }

    List<Symbol> named(String name) {
        List<Symbol> out = new ArrayList<>();
        for (Symbol s : symbols) {
            if (s.name.equals(name)) {
                out.add(s);
            }
        }
        return out;
    }

    List<Symbol> named(String name, Set<Kind> kinds) {
        List<Symbol> out = new ArrayList<>();
        for (Symbol s : symbols) {
            if (s.name.equals(name) && kinds.contains(s.kind)) {
                out.add(s);
            }
        }
        return out;
    }

    /**
     * Searches every Cel file in the project for declarations named {@code name}.
     * Used as a fallback for cross-file references such as {@code module:helper}.
     */
    static List<Target> findInProject(@NotNull Project project, @NotNull String name, Set<Kind> kinds, @Nullable VirtualFile preferred) {
        List<Target> out = new ArrayList<>();
        List<VirtualFile> files = new ArrayList<>();
        try {
            files.addAll(FileTypeIndex.getFiles(CelFileType.INSTANCE, GlobalSearchScope.projectScope(project)));
        } catch (Exception ignored) {
            return out;
        }
        files.sort(Comparator.comparing(VirtualFile::getPath));
        PsiManager psiManager = PsiManager.getInstance(project);
        for (VirtualFile vf : files) {
            if (vf == null || !vf.isValid()) {
                continue;
            }
            PsiFile psiFile = psiManager.findFile(vf);
            if (!(psiFile instanceof CelPsiFile)) {
                continue;
            }
            CelSymbols index = forFile(psiFile);
            for (Symbol s : index.named(name, kinds)) {
                out.add(new Target(psiFile, s));
                if (out.size() >= 64) {
                    return out;
                }
            }
        }
        // Prefer files in the same directory as the reference (and the preferred file first).
        if (preferred != null) {
            String preferredDir = preferred.getParent() == null ? "" : preferred.getParent().getPath();
            out.sort((a, b) -> {
                int sa = rank(a.file.getVirtualFile(), preferred, preferredDir);
                int sb = rank(b.file.getVirtualFile(), preferred, preferredDir);
                return Integer.compare(sa, sb);
            });
        }
        return out;
    }

    private static int rank(@Nullable VirtualFile file, VirtualFile preferred, String preferredDir) {
        if (file == null) {
            return 2;
        }
        if (file == preferred) {
            return 0;
        }
        if (preferredDir.equals(file.getParent() == null ? "" : file.getParent().getPath())) {
            return 1;
        }
        return 2;
    }

    static final class Target {
        final PsiFile file;
        final Symbol symbol;

        Target(PsiFile file, Symbol symbol) {
            this.file = file;
            this.symbol = symbol;
        }
    }

    // ------------------------------------------------------------------
    // Tokenizer
    // ------------------------------------------------------------------

    private static final String[] MULTI_PUNCT = {
            "::", "->", "=>", ":=", "||", "<<", ">>", "<=", ">=", "!=", "==",
            "&&", "++", "|>", "..", "<-",
    };

    static List<Tok> tokenize(String text) {
        List<Tok> out = new ArrayList<>();
        int n = text.length();
        int i = 0;
        while (i < n) {
            char c = text.charAt(i);
            if (Character.isWhitespace(c)) {
                i++;
                continue;
            }
            if (c == '/' && i + 1 < n && text.charAt(i + 1) == '/') {
                i += 2;
                while (i < n && text.charAt(i) != '\n') {
                    i++;
                }
                continue;
            }
            if (c == '/' && i + 1 < n && text.charAt(i + 1) == '*') {
                i += 2;
                while (i + 1 < n && !(text.charAt(i) == '*' && text.charAt(i + 1) == '/')) {
                    i++;
                }
                i = i + 1 < n ? i + 2 : n;
                continue;
            }
            if (c == '%') {
                while (i < n && text.charAt(i) != '\n') {
                    i++;
                }
                continue;
            }
            if (c == '"' || c == '\'') {
                char quote = c;
                i++;
                while (i < n) {
                    char d = text.charAt(i++);
                    if (d == '\\' && i < n) {
                        i++;
                    } else if (d == quote) {
                        break;
                    }
                }
                out.add(new Tok(text.substring(i - 1, i), i - 1, i, false));
                continue;
            }
            if (Character.isDigit(c)) {
                int s = i++;
                while (i < n) {
                    char d = text.charAt(i);
                    if (Character.isLetterOrDigit(d) || d == '_') {
                        i++;
                    } else if (d == '.' && i + 1 < n && Character.isDigit(text.charAt(i + 1))) {
                        i++;
                    } else {
                        break;
                    }
                }
                out.add(new Tok(text.substring(s, i), s, i, false));
                continue;
            }
            if (Character.isLetter(c) || c == '_') {
                int s = i++;
                while (i < n) {
                    char d = text.charAt(i);
                    if (Character.isLetterOrDigit(d) || d == '_') {
                        i++;
                    } else {
                        break;
                    }
                }
                out.add(new Tok(text.substring(s, i), s, i, true));
                continue;
            }
            int len = 1;
            for (String p : MULTI_PUNCT) {
                if (text.startsWith(p, i)) {
                    len = p.length();
                    break;
                }
            }
            out.add(new Tok(text.substring(i, i + len), i, i + len, false));
            i += len;
        }
        return out;
    }

    // ------------------------------------------------------------------
    // Parser
    // ------------------------------------------------------------------

    private static final Set<String> NON_DECL_KEYWORDS = Set.of(
            "if", "else", "while", "for", "in", "case", "of", "end", "return", "break", "continue",
            "spawn", "send", "receive", "await", "assert", "print", "len", "andalso", "orelse", "not",
            "true", "false", "Ok", "Err", "Some", "None", "when", "is", "let", "mut", "self", "Self");

    private static final class Builder {
        final String text;
        final List<Tok> toks;
        final List<Symbol> symbols = new ArrayList<>();

        Builder(String text, List<Tok> toks) {
            this.text = text;
            this.toks = toks;
        }

        Tok t(int i) {
            return i >= 0 && i < toks.size() ? toks.get(i) : null;
        }

        boolean is(int i, String s) {
            Tok tok = t(i);
            return tok != null && tok.text.equals(s) && !tok.ident;
        }

        boolean ident(int i) {
            Tok tok = t(i);
            return tok != null && tok.ident;
        }

        void add(String name, Kind kind, Tok at, @Nullable String owner) {
            if (name == null || name.isEmpty()) {
                return;
            }
            symbols.add(new Symbol(name, kind, at.start, at.end, owner));
        }

        int findNext(int from, int to, String s) {
            for (int i = from; i < to; i++) {
                if (is(i, s)) {
                    return i;
                }
            }
            return -1;
        }

        int matchBrace(int open, int limit) {
            int depth = 0;
            for (int i = open; i < limit; i++) {
                Tok tok = toks.get(i);
                if (!tok.ident && tok.text.equals("{")) {
                    depth++;
                } else if (!tok.ident && tok.text.equals("}")) {
                    depth--;
                    if (depth == 0) {
                        return i;
                    }
                }
            }
            return limit - 1;
        }

        int matchParen(int open, int limit) {
            int depth = 0;
            for (int i = open; i < limit; i++) {
                Tok tok = toks.get(i);
                if (!tok.ident && tok.text.equals("(")) {
                    depth++;
                } else if (!tok.ident && tok.text.equals(")")) {
                    depth--;
                    if (depth == 0) {
                        return i;
                    }
                }
            }
            return -1;
        }

        int skipAngle(int open, int limit) {
            int depth = 0;
            for (int i = open; i < limit; i++) {
                Tok tok = toks.get(i);
                if (tok.ident) {
                    continue;
                }
                switch (tok.text) {
                    case "<":
                        depth++;
                        break;
                    case ">":
                        depth--;
                        break;
                    case ">>":
                        depth -= 2;
                        break;
                    default:
                        break;
                }
                if (depth <= 0) {
                    return i;
                }
            }
            return limit - 1;
        }

        /** True when a '.' token at {@code end} terminates a line (possibly before a trailing comment). */
        boolean endsLine(int end) {
            int i = end;
            int n = text.length();
            while (i < n) {
                char c = text.charAt(i);
                if (c == ' ' || c == '\t' || c == '\r') {
                    i++;
                } else if (c == '\n') {
                    return true;
                } else {
                    return c == '/' && i + 1 < n && text.charAt(i + 1) == '/';
                }
            }
            return true;
        }

        /**
         * Skips an Erlang-style body (statements separated by commas, terminated by a
         * top-level '.' at end of line, or by the enclosing '}').
         */
        int skipErlBody(int from, int limit) {
            int paren = 0;
            int brace = 0;
            int bracket = 0;
            for (int i = from; i < limit; i++) {
                Tok tok = toks.get(i);
                if (tok.ident) {
                    continue;
                }
                switch (tok.text) {
                    case "(":
                        paren++;
                        break;
                    case ")":
                        paren--;
                        break;
                    case "{":
                        brace++;
                        break;
                    case "}":
                        brace--;
                        break;
                    case "[":
                        bracket++;
                        break;
                    case "]":
                        bracket--;
                        break;
                    case ".":
                        if (paren <= 0 && brace <= 0 && bracket <= 0 && endsLine(tok.end)) {
                            return i;
                        }
                        break;
                    default:
                        break;
                }
            }
            return limit;
        }

        void parseTopLevel(int from, int to) {
            int i = from;
            while (i < to) {
                Tok tok = t(i);
                if (tok == null) {
                    break;
                }
                if (!tok.ident) {
                    if (tok.text.equals("{")) {
                        i = matchBrace(i, to) + 1;
                        continue;
                    }
                    i++;
                    continue;
                }
                if (tok.text.equals("pub") || tok.text.equals("async") || tok.text.equals("extern") || tok.text.equals("unsafe")) {
                    i++;
                    continue;
                }
                switch (tok.text) {
                    case "struct": {
                        int nameIdx = i + 1;
                        if (ident(nameIdx)) {
                            Tok nameTok = t(nameIdx);
                            add(nameTok.text, Kind.TYPE, nameTok, null);
                            int open = findNext(nameIdx + 1, to, "{");
                            if (open >= 0) {
                                int close = matchBrace(open, to);
                                parseFieldList(open + 1, close, nameTok.text, Kind.FIELD);
                                i = close + 1;
                                continue;
                            }
                        }
                        i = nameIdx + 1;
                        continue;
                    }
                    case "enum": {
                        int nameIdx = i + 1;
                        if (ident(nameIdx)) {
                            Tok nameTok = t(nameIdx);
                            add(nameTok.text, Kind.TYPE, nameTok, null);
                            int open = findNext(nameIdx + 1, to, "{");
                            if (open >= 0) {
                                int close = matchBrace(open, to);
                                parseVariants(open + 1, close, nameTok.text);
                                i = close + 1;
                                continue;
                            }
                        }
                        i = nameIdx + 1;
                        continue;
                    }
                    case "actor": {
                        int nameIdx = i + 1;
                        if (ident(nameIdx)) {
                            Tok nameTok = t(nameIdx);
                            add(nameTok.text, Kind.TYPE, nameTok, null);
                            int open = findNext(nameIdx + 1, to, "{");
                            if (open >= 0) {
                                int close = matchBrace(open, to);
                                parseBody(open + 1, close, nameTok.text, true);
                                i = close + 1;
                                continue;
                            }
                        }
                        i = nameIdx + 1;
                        continue;
                    }
                    case "trait": {
                        int nameIdx = i + 1;
                        if (ident(nameIdx)) {
                            Tok nameTok = t(nameIdx);
                            add(nameTok.text, Kind.TYPE, nameTok, null);
                            int open = findNext(nameIdx + 1, to, "{");
                            if (open >= 0) {
                                int close = matchBrace(open, to);
                                parseBody(open + 1, close, nameTok.text, false);
                                i = close + 1;
                                continue;
                            }
                        }
                        i = nameIdx + 1;
                        continue;
                    }
                    case "impl": {
                        int p = i + 1;
                        if (is(p, "<")) {
                            p = skipAngle(p, to) + 1;
                        }
                        if (ident(p)) {
                            String ownerName = t(p).text;
                            p++;
                            if (p < to && t(p) != null && t(p).ident && t(p).text.equals("for")) {
                                p++;
                                if (ident(p)) {
                                    ownerName = t(p).text;
                                }
                            }
                            int open = findNext(p, to, "{");
                            if (open >= 0) {
                                int close = matchBrace(open, to);
                                parseBody(open + 1, close, ownerName, false);
                                i = close + 1;
                                continue;
                            }
                        }
                        i++;
                        continue;
                    }
                    case "fn": {
                        int nameIdx = i + 1;
                        if (ident(nameIdx)) {
                            add(t(nameIdx).text, Kind.FUNCTION, t(nameIdx), null);
                            i = nameIdx + 1;
                            continue;
                        }
                        i++;
                        continue;
                    }
                    case "const": {
                        int nameIdx = i + 1;
                        if (ident(nameIdx)) {
                            add(t(nameIdx).text, Kind.CONST, t(nameIdx), null);
                            i = nameIdx + 1;
                            continue;
                        }
                        i++;
                        continue;
                    }
                    case "type": {
                        int nameIdx = i + 1;
                        if (ident(nameIdx)) {
                            add(t(nameIdx).text, Kind.TYPE_ALIAS, t(nameIdx), null);
                            i = nameIdx + 1;
                            continue;
                        }
                        i++;
                        continue;
                    }
                    default:
                        break;
                }
                // Erlang-style top-level function: `name(args): Ret -> ... .`
                if (is(i + 1, "(")) {
                    int close = matchParen(i + 1, to);
                    if (close > 0 && close + 1 < to && (is(close + 1, ":") || is(close + 1, "->"))) {
                        add(tok.text, Kind.FUNCTION, tok, null);
                        i = skipErlBody(close + 2, to) + 1;
                        continue;
                    }
                }
                i++;
            }
        }

        void parseFieldList(int from, int to, String owner, Kind kind) {
            int p = from;
            while (p < to) {
                while (p < to) {
                    Tok tok = t(p);
                    if (tok != null && !tok.ident && (tok.text.equals(",") || tok.text.equals(";"))) {
                        p++;
                    } else if (tok != null && tok.ident && tok.text.equals("pub")) {
                        p++;
                    } else {
                        break;
                    }
                }
                if (p >= to) {
                    break;
                }
                if (ident(p) && is(p + 1, ":")) {
                    add(t(p).text, kind, t(p), owner);
                    p += 2;
                } else {
                    p++;
                }
                int paren = 0;
                int angle = 0;
                while (p < to) {
                    Tok tok = t(p);
                    if (tok == null) {
                        break;
                    }
                    String s = tok.text;
                    if (!tok.ident) {
                        if (s.equals("(")) {
                            paren++;
                        } else if (s.equals(")")) {
                            paren--;
                        } else if (s.equals("<")) {
                            angle++;
                        } else if (s.equals(">")) {
                            angle--;
                        } else if (s.equals(">>")) {
                            angle -= 2;
                        } else if ((s.equals(",") || s.equals(";")) && paren <= 0 && angle <= 0) {
                            break;
                        }
                    }
                    p++;
                }
            }
        }

        void parseVariants(int from, int to, String owner) {
            int p = from;
            while (p < to) {
                while (p < to) {
                    Tok tok = t(p);
                    if (tok != null && !tok.ident && (tok.text.equals(",") || tok.text.equals(";"))) {
                        p++;
                    } else {
                        break;
                    }
                }
                if (p >= to) {
                    break;
                }
                if (ident(p) && !NON_DECL_KEYWORDS.contains(t(p).text)) {
                    add(t(p).text, Kind.VARIANT, t(p), owner);
                    p++;
                } else {
                    p++;
                }
                int paren = 0;
                while (p < to) {
                    Tok tok = t(p);
                    if (tok == null) {
                        break;
                    }
                    if (!tok.ident) {
                        if (tok.text.equals("(")) {
                            paren++;
                        } else if (tok.text.equals(")")) {
                            paren--;
                        } else if (paren <= 0 && (tok.text.equals(",") || tok.text.equals(";"))) {
                            break;
                        }
                    }
                    p++;
                }
            }
        }

        /**
         * Parses an actor / trait / impl body. For actors, {@code state { ... }} fields
         * become STATE_FIELD symbols; methods and handlers become METHOD symbols.
         */
        void parseBody(int from, int to, String owner, boolean actor) {
            int p = from;
            while (p < to) {
                Tok tok = t(p);
                if (tok == null) {
                    break;
                }
                if (!tok.ident) {
                    if (tok.text.equals("{")) {
                        p = matchBrace(p, to) + 1;
                        continue;
                    }
                    p++;
                    continue;
                }
                if (tok.text.equals("pub") || tok.text.equals("async")) {
                    p++;
                    continue;
                }
                if (actor && tok.text.equals("state") && is(p + 1, "{")) {
                    int close = matchBrace(p + 1, to);
                    parseFieldList(p + 2, close, owner, Kind.STATE_FIELD);
                    p = close + 1;
                    continue;
                }
                if (tok.text.equals("type")) {
                    if (ident(p + 1)) {
                        add(t(p + 1).text, Kind.TYPE_ALIAS, t(p + 1), owner);
                    }
                    p += 2;
                    int paren = 0;
                    while (p < to) {
                        Tok tk = t(p);
                        if (tk == null) {
                            break;
                        }
                        if (!tk.ident) {
                            if (tk.text.equals("(")) {
                                paren++;
                            } else if (tk.text.equals(")")) {
                                paren--;
                            } else if (paren <= 0 && (tk.text.equals(";") || tk.text.equals("}") || tk.text.equals("."))) {
                                break;
                            }
                        }
                        p++;
                    }
                    if (p < to && t(p) != null && t(p).text.equals(";")) {
                        p++;
                    }
                    continue;
                }
                if (tok.text.equals("fn")) {
                    if (ident(p + 1)) {
                        add(t(p + 1).text, Kind.METHOD, t(p + 1), owner);
                        p += 2;
                        continue;
                    }
                    p++;
                    continue;
                }
                // `name(args) [: Ret] -> body .` (Erlang-style handler / method)
                if (is(p + 1, "(")) {
                    int close = matchParen(p + 1, to);
                    if (close > 0 && close + 1 < to && (is(close + 1, ":") || is(close + 1, "->"))) {
                        add(tok.text, Kind.METHOD, tok, owner);
                        p = skipErlBody(close + 2, to) + 1;
                        continue;
                    }
                }
                p++;
            }
        }
    }
}
