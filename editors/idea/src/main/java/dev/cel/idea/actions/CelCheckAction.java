package dev.cel.idea.actions;

import com.intellij.openapi.actionSystem.AnActionEvent;
import com.intellij.openapi.project.DumbAwareAction;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import dev.cel.idea.CelActionSupport;
import org.jetbrains.annotations.NotNull;

/** Type-checks the current Cel file, or the whole project, with {@code cel check}. */
public final class CelCheckAction extends DumbAwareAction {
    @Override
    public void update(@NotNull AnActionEvent event) {
        event.getPresentation().setEnabledAndVisible(event.getProject() != null);
    }

    @Override
    public void actionPerformed(@NotNull AnActionEvent event) {
        Project project = event.getProject();
        if (project == null) {
            return;
        }
        VirtualFile file = CelActionSupport.targetFile(event);
        String target = file != null ? CelActionSupport.pathForCli(project, file) : ".";
        CelActionSupport.runInConsole(
                project,
                "Cel Check",
                CelActionSupport.arguments("check", target));
    }
}
