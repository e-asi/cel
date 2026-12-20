package dev.cel.idea.actions;

import com.intellij.openapi.actionSystem.AnActionEvent;
import com.intellij.openapi.project.DumbAwareAction;
import com.intellij.openapi.project.Project;
import dev.cel.idea.CelActionSupport;
import org.jetbrains.annotations.NotNull;

/** Runs the project's Cel tests with {@code cel test .}. */
public final class CelTestAction extends DumbAwareAction {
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
        CelActionSupport.runInConsole(
                project,
                "Cel Test",
                CelActionSupport.arguments("test", "."));
    }
}
