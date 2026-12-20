package dev.cel.idea;

import com.intellij.openapi.application.PathManager;
import org.jetbrains.plugins.textmate.api.TextMateBundleProvider;

import java.io.IOException;
import java.io.InputStream;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.nio.file.StandardCopyOption;
import java.util.List;

/**
 * Registers the TextMate bundle bundled inside this plugin with the IDE's
 * TextMate Bundles plugin. Resources live in the plugin jar, so they are
 * extracted to the IDE temp directory once per session to provide the
 * filesystem directory that {@link PluginBundle} requires.
 */
public final class CelTextMateBundleProvider implements TextMateBundleProvider {
    private static final String PREFIX = "textmate/cel/";
    private static final String[] RESOURCES = {
            PREFIX + "package.json",
            PREFIX + "cel.tmLanguage.json",
            PREFIX + "language-configuration.json",
    };

    @Override
    public List<PluginBundle> getBundles() {
        Path dir = extractBundle();
        return List.of(new TextMateBundleProvider.PluginBundle("Cel", dir));
    }

    private static Path extractBundle() {
        Path base = Paths.get(PathManager.getTempPath(), "cel-idea-textmate-bundle");
        try {
            for (String resource : RESOURCES) {
                Path target = base.resolve(resource.substring(PREFIX.length()));
                Files.createDirectories(target.getParent());
                try (InputStream input = CelTextMateBundleProvider.class.getClassLoader().getResourceAsStream(resource)) {
                    if (input != null) {
                        Files.copy(input, target, StandardCopyOption.REPLACE_EXISTING);
                    }
                }
            }
        } catch (IOException ignored) {
            // TextMate plugin will simply report the bundle as unavailable.
        }
        return base;
    }
}
