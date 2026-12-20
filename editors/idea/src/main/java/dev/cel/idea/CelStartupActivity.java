package dev.cel.idea;

import com.intellij.openapi.application.Application;
import com.intellij.openapi.application.ApplicationManager;
import com.intellij.openapi.application.ModalityState;
import com.intellij.openapi.diagnostic.Logger;
import com.intellij.openapi.fileTypes.ExtensionFileNameMatcher;
import com.intellij.openapi.fileTypes.FileNameMatcher;
import com.intellij.openapi.fileTypes.FileTypeManager;
import com.intellij.openapi.fileTypes.PlainTextFileType;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.startup.StartupActivity;
import org.jetbrains.annotations.NotNull;

import java.util.ArrayList;
import java.util.List;

/**
 * Keeps {@code *.cer} / {@code *.cel} mapped to {@link CelFileType}.
 *
 * <p>Two stale IDE states are repaired here:
 * <ul>
 *   <li>historically "Ignore extension" / manual mappings associated the extension with
 *       plain text, which hides syntax highlighting and shows the "Plugins supporting
 *       *.cer files found" banner;</li>
 *   <li>after removing such a plain-text mapping, the IDE may persist a
 *       {@code removed_mapping ext="cer" type="Cel"} entry. The extension then falls back to
 *       {@code UnknownFileType}, which the TextMate bundle detector claims as its own
 *       {@code textmate} file type. That file type has no {@code ParserDefinition}, so the whole
 *       file becomes one PSI leaf and Ctrl+hover highlights the entire file.</li>
 * </ul>
 */
public final class CelStartupActivity implements StartupActivity.DumbAware {
    private static final Logger LOG = Logger.getInstance(CelStartupActivity.class);
    private static final String[] EXTENSIONS = {"cer", "cel"};

    @Override
    public void runActivity(@NotNull Project project) {
        Application application = ApplicationManager.getApplication();
        application.invokeLater(() -> {
            FileTypeManager manager = FileTypeManager.getInstance();
            List<FileNameMatcher> plainTextAssociations = manager.getAssociations(PlainTextFileType.INSTANCE);
            List<FileNameMatcher> celAssociations = manager.getAssociations(CelFileType.INSTANCE);
            List<String> stalePlainText = new ArrayList<>();
            List<String> missingCel = new ArrayList<>();
            for (String extension : EXTENSIONS) {
                ExtensionFileNameMatcher matcher = new ExtensionFileNameMatcher(extension);
                if (plainTextAssociations.contains(matcher)) {
                    stalePlainText.add(extension);
                }
                if (!celAssociations.contains(matcher)) {
                    missingCel.add(extension);
                }
            }
            LOG.info("CelStartupActivity: plainText=" + plainTextAssociations + " cel=" + celAssociations
                    + " fileType(x.cer)=" + manager.getFileTypeByFileName("x.cer").getName()
                    + " fileType(x.cel)=" + manager.getFileTypeByFileName("x.cel").getName());
            if (stalePlainText.isEmpty() && missingCel.isEmpty()) {
                return;
            }
            // Changing file type associations fires project root listener events that require a write action.
            application.runWriteAction(() -> {
                for (String extension : stalePlainText) {
                    manager.removeAssociatedExtension(PlainTextFileType.INSTANCE, extension);
                }
                // associate() also clears any persisted "removed_mapping" record for Cel + this extension.
                for (String extension : missingCel) {
                    manager.associate(CelFileType.INSTANCE, new ExtensionFileNameMatcher(extension));
                }
            });
        }, ModalityState.defaultModalityState());
    }
}
