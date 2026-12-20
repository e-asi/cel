package dev.cel.idea;

import com.intellij.patterns.PlatformPatterns;
import com.intellij.psi.PsiElement;
import com.intellij.psi.PsiElementResolveResult;
import com.intellij.psi.PsiFile;
import com.intellij.psi.PsiPolyVariantReferenceBase;
import com.intellij.psi.PsiReference;
import com.intellij.psi.PsiReferenceContributor;
import com.intellij.psi.PsiReferenceProvider;
import com.intellij.psi.PsiReferenceRegistrar;
import com.intellij.psi.ResolveResult;
import com.intellij.util.ProcessingContext;
import dev.cel.idea.CelSymbols.Kind;
import dev.cel.idea.CelSymbols.Symbol;
import dev.cel.idea.CelSymbols.Target;
import org.jetbrains.annotations.NotNull;
import org.jetbrains.annotations.Nullable;

import java.util.ArrayList;
import java.util.EnumSet;
import java.util.HashSet;
import java.util.List;
import java.util.Set;

/**
 * Resolves identifier references inside Cel files to declarations in the same
 * file (or, as a fallback, in other Cel files of the project). This provides
 * go-to-declaration / Ctrl+Click navigation for functions, types, struct
 * fields, enum variants and actor members even without the LSP server.
 */
public final class CelReferenceContributor extends PsiReferenceContributor {
    @Override
    public void registerReferenceProviders(@NotNull PsiReferenceRegistrar registrar) {
        registrar.registerReferenceProvider(
                PlatformPatterns.psiElement(CelTokenTypes.IDENTIFIER),
                new PsiReferenceProvider() {
                    @Override
                    public PsiReference @NotNull [] getReferencesByElement(@NotNull PsiElement element, @NotNull ProcessingContext context) {
                        if (element.getLanguage() != CelLanguage.INSTANCE || element.getTextLength() == 0) {
                            return PsiReference.EMPTY_ARRAY;
                        }
                        return new PsiReference[]{new CelReference(element)};
                    }

                    @Override
                    public boolean acceptsTarget(@NotNull PsiElement target) {
                        return target.getLanguage() == CelLanguage.INSTANCE;
                    }
                });
    }

    private static final class CelReference extends PsiPolyVariantReferenceBase<PsiElement> {
        CelReference(@NotNull PsiElement element) {
            super(element, com.intellij.openapi.util.TextRange.from(0, element.getTextLength()), true);
        }

        @Override
        public ResolveResult @NotNull [] multiResolve(boolean incompleteCode) {
            PsiElement element = getElement();
            PsiFile file = element.getContainingFile();
            if (file == null || !(file instanceof CelPsiFile)) {
                return ResolveResult.EMPTY_ARRAY;
            }
            String name = element.getText();
            if (name.isEmpty() || !isIdentifierStart(name.charAt(0))) {
                return ResolveResult.EMPTY_ARRAY;
            }
            int offset = element.getTextRange().getStartOffset();
            CelSymbols local = CelSymbols.forFile(file);

            List<Target> targets = resolveCandidates(file, local, name, offset);
            if (targets.isEmpty()) {
                return ResolveResult.EMPTY_ARRAY;
            }
            List<ResolveResult> results = new ArrayList<>();
            Set<String> seen = new HashSet<>();
            for (Target target : targets) {
                PsiElement leaf = target.file.findElementAt(target.symbol.start);
                if (leaf == null) {
                    leaf = target.file;
                }
                String key = target.file.getVirtualFile() + "@" + target.symbol.start;
                if (seen.add(key)) {
                    results.add(new PsiElementResolveResult(leaf));
                }
            }
            return results.toArray(ResolveResult.EMPTY_ARRAY);
        }

        private List<Target> resolveCandidates(PsiFile file, CelSymbols local, String name, int offset) {
            Set<Kind> kinds = CelSymbols.classify(local, offset);
            List<Target> out = new ArrayList<>();
            for (Symbol s : local.named(name, kinds)) {
                out.add(new Target(file, s));
            }
            if (!out.isEmpty()) {
                return out;
            }
            return CelSymbols.findInProject(file.getProject(), name, kinds, file.getVirtualFile());
        }

        private static boolean isIdentifierStart(char c) {
            return Character.isLetter(c) || c == '_';
        }

        @Override
        public boolean isSoft() {
            return true;
        }
    }
}
