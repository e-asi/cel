package dev.cel.idea;

import com.intellij.execution.ExecutionException;
import com.intellij.execution.RunContentExecutor;
import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.execution.process.OSProcessHandler;
import com.intellij.execution.process.ProcessHandler;
import com.intellij.openapi.actionSystem.AnActionEvent;
import com.intellij.openapi.actionSystem.CommonDataKeys;
import com.intellij.openapi.editor.Editor;
import com.intellij.openapi.fileEditor.FileDocumentManager;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;

import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;

/** Shared helpers for the Cel Run/Check/Test/Format actions. */
public final class CelActionSupport {
    private CelActionSupport() {
    }

    public static boolean isCelFile(VirtualFile file) {
        if (file == null || file.isDirectory()) {
            return false;
        }
        String name = file.getName().toLowerCase(Locale.ROOT);
        return name.endsWith(".cer") || name.endsWith(".cel");
    }

    /** Returns the current Cel file from an editor or the project view, if any. */
    public static VirtualFile targetFile(AnActionEvent event) {
        VirtualFile file = event.getData(CommonDataKeys.VIRTUAL_FILE);
        if (isCelFile(file)) {
            return file;
        }
        Editor editor = event.getData(CommonDataKeys.EDITOR);
        if (editor != null) {
            VirtualFile edited = FileDocumentManager.getInstance().getFile(editor.getDocument());
            if (isCelFile(edited)) {
                return edited;
            }
        }
        return null;
    }

    public static String projectDir(Project project) {
        String base = project.getBasePath();
        return base == null ? "" : base;
    }

    /** Path passed to the CLI: relative to the project base when inside the project. */
    public static String pathForCli(Project project, VirtualFile file) {
        Path absolute = Paths.get(file.getPath()).toAbsolutePath().normalize();
        String base = project.getBasePath();
        if (base != null && !base.isBlank()) {
            try {
                Path basePath = Paths.get(base).toAbsolutePath().normalize();
                if (absolute.startsWith(basePath)) {
                    return basePath.relativize(absolute).toString();
                }
            } catch (Exception ignored) {
                // fall back to the absolute path
            }
        }
        return absolute.toString();
    }

    public static List<String> arguments(String command, String... extra) {
        List<String> args = new ArrayList<>();
        args.add(command);
        for (String value : extra) {
            if (value != null) {
                args.add(value);
            }
        }
        return args;
    }

    /** Runs a Cel CLI command in the IDE Run tool window. */
    public static void runInConsole(Project project, String title, List<String> args) {
        if (CelBinary.resolveExecutable(project) == null) {
            CelNotifications.missingCel(project);
            return;
        }
        GeneralCommandLine commandLine = CelBinary.command(project, args, projectDir(project), true);
        try {
            ProcessHandler handler = new OSProcessHandler(commandLine);
            new RunContentExecutor(project, handler)
                    .withTitle(title)
                    .withActivateToolWindow(true)
                    .run();
        } catch (ExecutionException failure) {
            CelNotifications.error(project, "Failed to run cel", failure.getMessage());
        }
    }
}
