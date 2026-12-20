package dev.cel.idea;

import com.intellij.notification.Notification;
import com.intellij.notification.NotificationAction;
import com.intellij.notification.NotificationGroupManager;
import com.intellij.notification.NotificationType;
import com.intellij.openapi.options.ShowSettingsUtil;
import com.intellij.openapi.project.Project;

import java.util.concurrent.ConcurrentHashMap;

/** User-visible notifications for missing binaries and CLI/LSP failures. */
public final class CelNotifications {
    private static final String GROUP = "Cel";
    private static final long THROTTLE_MS = 5_000L;
    private static final ConcurrentHashMap<String, Long> LAST_SHOWN = new ConcurrentHashMap<>();

    private CelNotifications() {
    }

    public static void missingCel(Project project) {
        String configured = CelBinary.configured();
        if (!shouldShow("missing:" + configured)) {
            return;
        }
        Notification notification = NotificationGroupManager.getInstance()
                .getNotificationGroup(GROUP)
                .createNotification(
                        "Cel executable not found",
                        "Could not find <code>" + escape(configured) + "</code>. "
                                + "Set the path in <b>Settings | Languages &amp; Frameworks | Cel</b>, "
                                + "or add <code>cel</code> to <code>PATH</code> (requires cel &gt;= 1.0.0).",
                        NotificationType.WARNING);
        notification.addAction(NotificationAction.createSimple(
                "Open Settings",
                () -> ShowSettingsUtil.getInstance().showSettingsDialog(project, CelSettingsConfigurable.class)));
        notification.notify(project);
    }

    public static void error(Project project, String title, String content) {
        if (!shouldShow("error:" + title + ":" + (content == null ? "" : content))) {
            return;
        }
        NotificationGroupManager.getInstance()
                .getNotificationGroup(GROUP)
                .createNotification(title, content == null ? "" : escape(content), NotificationType.ERROR)
                .notify(project);
    }

    private static boolean shouldShow(String key) {
        long now = System.currentTimeMillis();
        Long previous = LAST_SHOWN.get(key);
        if (previous != null && now - previous < THROTTLE_MS) {
            return false;
        }
        LAST_SHOWN.put(key, now);
        return true;
    }

    private static String escape(String text) {
        return text.replace("&", "&amp;")
                .replace("<", "&lt;")
                .replace(">", "&gt;")
                .replace("\n", "<br>");
    }
}
