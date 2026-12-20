package dev.cel.idea;

import com.intellij.openapi.application.ApplicationManager;
import com.intellij.openapi.components.PersistentStateComponent;
import com.intellij.openapi.components.State;
import com.intellij.openapi.components.Storage;
import org.jetbrains.annotations.NotNull;
import org.jetbrains.annotations.Nullable;

/**
 * Application-level settings for the Cel plugin. Persisted to {@code cel-idea.xml}
 * in the IDE configuration directory.
 */
@State(name = "CelSettings", storages = @Storage("cel-idea.xml"))
public final class CelSettings implements PersistentStateComponent<CelSettings.State> {

    public static final class State {
        public String celPath = "cel";
    }

    private State state = new State();

    public static CelSettings getInstance() {
        return ApplicationManager.getApplication().getService(CelSettings.class);
    }

    @Override
    public @Nullable State getState() {
        return state;
    }

    @Override
    public void loadState(@NotNull State state) {
        this.state = state;
    }

    public String getCelPath() {
        String value = state.celPath;
        if (value == null || value.trim().isEmpty()) {
            return "cel";
        }
        return value.trim();
    }

    public void setCelPath(String value) {
        String next = value == null ? "" : value.trim();
        state.celPath = next.isEmpty() ? "cel" : next;
    }
}
