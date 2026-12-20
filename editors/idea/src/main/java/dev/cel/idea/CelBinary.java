package dev.cel.idea;

import com.intellij.execution.configurations.GeneralCommandLine;
import com.intellij.openapi.project.Project;

import java.io.File;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.util.ArrayList;
import java.util.List;
import java.util.Locale;
import java.util.regex.Pattern;

/**
 * Resolves the {@code cel} executable from settings, {@code PATH}, or the project's
 * {@code target/release} / {@code target/debug} directories.
 */
public final class CelBinary {
    private CelBinary() {
    }

    public static String configured() {
        return CelSettings.getInstance().getCelPath();
    }

    public static boolean isWindows() {
        return System.getProperty("os.name", "").toLowerCase(Locale.ROOT).contains("win");
    }

    static List<String> candidateNames(String name) {
        List<String> names = new ArrayList<>();
        names.add(name);
        if (isWindows()) {
            String lower = name.toLowerCase(Locale.ROOT);
            if (!lower.endsWith(".exe") && !lower.endsWith(".cmd") && !lower.endsWith(".bat")) {
                names.add(name + ".exe");
                names.add(name + ".cmd");
                names.add(name + ".bat");
            }
        }
        return names;
    }

    static boolean isExplicitPath(String configured) {
        if (configured.contains("/") || configured.contains("\\")) {
            return true;
        }
        try {
            return Paths.get(configured).isAbsolute();
        } catch (Exception ignored) {
            return false;
        }
    }

    private static String findExecutableInDirectory(Path directory) {
        if (!Files.isDirectory(directory)) {
            return null;
        }
        for (String name : candidateNames("cel")) {
            try {
                Path candidate = directory.resolve(name);
                if (Files.isRegularFile(candidate) && (isWindows() || Files.isExecutable(candidate))) {
                    return candidate.toAbsolutePath().toString();
                }
            } catch (Exception ignored) {
                // keep searching
            }
        }
        return null;
    }

    /**
     * Returns the absolute executable path, or {@code null} when the configured
     * command/path cannot be found. When {@code project} is non-null and nothing is
     * configured, {@code <project>/target/release/cel} and {@code target/debug/cel}
     * are used as a convenience for building Cel from source.
     */
    public static String resolveExecutable(Project project) {
        String configured = configured();
        if (isExplicitPath(configured)) {
            for (String name : candidateNames(configured)) {
                try {
                    Path candidate = Paths.get(name);
                    if (Files.isRegularFile(candidate)) {
                        return candidate.toAbsolutePath().toString();
                    }
                    if (Files.isDirectory(candidate)) {
                        String nested = findExecutableInDirectory(candidate);
                        if (nested != null) {
                            return nested;
                        }
                    }
                } catch (Exception ignored) {
                    // fall through to PATH search / missing
                }
            }
            return null;
        }
        String pathEnv = System.getenv("PATH");
        if (pathEnv != null && !pathEnv.isEmpty()) {
            for (String entry : pathEnv.split(Pattern.quote(File.pathSeparator))) {
                if (entry == null || entry.trim().isEmpty()) {
                    continue;
                }
                for (String name : candidateNames(configured)) {
                    try {
                        Path candidate = Paths.get(entry.trim(), name);
                        if (Files.isRegularFile(candidate) && (isWindows() || Files.isExecutable(candidate))) {
                            return candidate.toAbsolutePath().toString();
                        }
                    } catch (Exception ignored) {
                        // keep searching
                    }
                }
            }
        }
        if (project != null && "cel".equals(configured)) {
            String basePath = project.getBasePath();
            if (basePath != null && !basePath.isBlank()) {
                Path base = Paths.get(basePath);
                for (String profile : new String[]{"release", "debug"}) {
                    String found = findExecutableInDirectory(base.resolve("target").resolve(profile));
                    if (found != null) {
                        return found;
                    }
                }
            }
        }
        return null;
    }

    public static String resolveExecutable() {
        return resolveExecutable(null);
    }

    public static String executableOrConfigured(Project project) {
        String resolved = resolveExecutable(project);
        return resolved != null ? resolved : configured();
    }

    public static String executableOrConfigured() {
        return executableOrConfigured(null);
    }

    public static GeneralCommandLine command(Project project, List<String> args, String workDir, boolean observability) {
        GeneralCommandLine commandLine = new GeneralCommandLine(executableOrConfigured(project));
        commandLine.withParameters(args);
        if (workDir != null && !workDir.isEmpty()) {
            commandLine.withWorkDirectory(workDir);
        }
        if (observability) {
            commandLine.withEnvironment("CEL_BACKEND_OBSERVABILITY", "1");
        }
        return commandLine;
    }

    public static GeneralCommandLine command(List<String> args, String workDir, boolean observability) {
        return command(null, args, workDir, observability);
    }
}
