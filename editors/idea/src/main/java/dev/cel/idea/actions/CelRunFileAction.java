package dev.cel.idea.actions;

import com.intellij.openapi.actionSystem.AnActionEvent;
import com.intellij.openapi.project.DumbAwareAction;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import dev.cel.idea.CelActionSupport;
import org.jetbrains.annotations.NotNull;

/** Runs the current Cel file with {@code cel run <file>}. */
public final class CelRunFileAction extends DumbAwareAction {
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
        String path = CelActionSupport.pathForCli(project, file);
        CelActionSupport.runInConsole(
                project,
                "Cel Run: " + file.getName(),
                CelActionSupport.arguments("run", path));
    }
}
