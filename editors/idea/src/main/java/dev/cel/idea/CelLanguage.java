package dev.cel.idea;

import com.intellij.lang.Language;

/** The Cel language ({@code .cer} / {@code .cel} files). */
public final class CelLanguage extends Language {
    public static final CelLanguage INSTANCE = new CelLanguage();

    private CelLanguage() {
        super("Cel");
    }
}
