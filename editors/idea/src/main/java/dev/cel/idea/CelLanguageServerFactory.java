package dev.cel.idea;

import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.openapi.project.Project;
import com.redhat.devtools.lsp4ij.LanguageServerFactory;
import com.redhat.devtools.lsp4ij.server.CannotStartProcessException;
import com.redhat.devtools.lsp4ij.server.OSProcessStreamConnectionProvider;
import com.redhat.devtools.lsp4ij.server.StreamConnectionProvider;
import org.jetbrains.annotations.NotNull;

import java.util.ArrayList;
import java.util.List;

/**
 * Launches {@code cel lsp --root <project.basePath>} over stdio for LSP4IJ.
 */
public final class CelLanguageServerFactory implements LanguageServerFactory {

    @Override
    public @NotNull StreamConnectionProvider createConnectionProvider(@NotNull Project project) {
        List<String> args = new ArrayList<>();
        args.add("lsp");
        String basePath = project.getBasePath();
        if (basePath != null && !basePath.isBlank()) {
            args.add("--root");
            args.add(basePath);
        }

        String executable = CelBinary.resolveExecutable(project);
        if (executable == null) {
            CelNotifications.missingCel(project);
            executable = CelBinary.configured();
        }

        GeneralCommandLine commandLine = new GeneralCommandLine(executable);
        commandLine.withParameters(args);
        if (basePath != null && !basePath.isBlank()) {
            commandLine.withWorkDirectory(basePath);
        }

        final String displayExecutable = executable;
        return new OSProcessStreamConnectionProvider(commandLine) {
            @Override
            public void start() throws CannotStartProcessException {
                if (CelBinary.resolveExecutable(project) == null) {
                    CelNotifications.missingCel(project);
                }
                try {
                    super.start();
                } catch (CannotStartProcessException failure) {
                    String detail = failure.getMessage() == null ? "" : failure.getMessage();
                    CelNotifications.error(
                            project,
                            "Failed to start cel lsp",
                            "Executable: " + displayExecutable + (detail.isEmpty() ? "" : "\n" + detail));
                    throw failure;
                }
            }
        };
    }
}
