package dev.cel.idea.actions;

import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.openapi.actionSystem.AnActionEvent;
import com.intellij.openapi.application.ApplicationManager;
import com.intellij.openapi.editor.Document;
import com.intellij.openapi.fileEditor.FileDocumentManager;
import com.intellij.openapi.project.DumbAwareAction;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import dev.cel.idea.CelActionSupport;
import dev.cel.idea.CelBinary;
import dev.cel.idea.CelNotifications;
import org.jetbrains.annotations.NotNull;

import java.nio.charset.StandardCharsets;
import java.util.List;

/** Formats the current Cel file in place with {@code cel fmt <file> --write}. */
public final class CelFormatFileAction extends DumbAwareAction {
    @Override
    public void update(@NotNull AnActionEvent event) {
        Project project = event.getProject();
        VirtualFile file = CelActionSupport.targetFile(event);
        event.getPresentation().setEnabledAndVisible(project != null && file != null);
    }

    @Override
    public void actionPerformed(@NotNull AnActionEvent event) {
        Project project = event.getProject();
        VirtualFile file = CelActionSupport.targetFile(event);
        if (project == null || file == null) {
            return;
        }
        if (CelBinary.resolveExecutable(project) == null) {
            CelNotifications.missingCel(project);
            return;
        }
        Document document = FileDocumentManager.getInstance().getDocument(file);
        if (document != null) {
            FileDocumentManager.getInstance().saveDocument(document);
        }
        String relativePath = CelActionSupport.pathForCli(project, file);
        String workDir = CelActionSupport.projectDir(project);
        ApplicationManager.getApplication().executeOnPooledThread(() -> {
            String output = "";
            int exitCode = -1;
            try {
                GeneralCommandLine commandLine = CelBinary.command(
                        project, List.of("fmt", relativePath, "--write"), workDir, false);
                commandLine.withRedirectErrorStream(true);
                Process process = commandLine.createProcess();
                output = new String(process.getInputStream().readAllBytes(), StandardCharsets.UTF_8).trim();
                exitCode = process.waitFor();
            } catch (Exception failure) {
                output = failure.getMessage() == null ? failure.toString() : failure.getMessage();
            }
            final int code = exitCode;
            final String result = output;
            ApplicationManager.getApplication().invokeLater(() -> {
                if (code == 0) {
                    file.refresh(false, false);
                } else {
                    CelNotifications.error(
                            project,
                            "Cel format failed",
                            result.isEmpty() ? "exit code " + code : result);
                }
            });
        });
    }
}
