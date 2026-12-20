package dev.cel.idea;

import com.intellij.openapi.fileChooser.FileChooser;
import com.intellij.openapi.fileChooser.FileChooserDescriptor;
import com.intellij.openapi.fileChooser.FileChooserDescriptorFactory;
import com.intellij.openapi.options.Configurable;
import com.intellij.openapi.project.Project;
import com.intellij.openapi.vfs.VirtualFile;
import org.jetbrains.annotations.Nls;
import org.jetbrains.annotations.Nullable;

import javax.swing.JButton;
import javax.swing.JComponent;
import javax.swing.JLabel;
import javax.swing.JPanel;
import javax.swing.JTextField;
import java.awt.BorderLayout;
import java.awt.Component;
import java.awt.GridBagConstraints;
import java.awt.GridBagLayout;
import java.awt.Insets;

/** Settings page: {@code Settings | Languages & Frameworks | Cel}. */
public final class CelSettingsConfigurable implements Configurable {
    private JTextField celPathField;
    private JPanel panel;

    @Override
    public @Nls(capitalization = Nls.Capitalization.Title) String getDisplayName() {
        return "Cel";
    }

    @Override
    public @Nullable JComponent createComponent() {
        celPathField = new JTextField(CelSettings.getInstance().getCelPath(), 36);

        JButton browse = new JButton("Browse...");
        browse.addActionListener(event -> browseForExecutable());

        JPanel fieldRow = new JPanel(new BorderLayout(6, 0));
        fieldRow.add(celPathField, BorderLayout.CENTER);
        fieldRow.add(browse, BorderLayout.EAST);

        JLabel label = new JLabel("Cel executable:");
        JLabel hint = new JLabel(
                "<html>Command name looked up on <code>PATH</code> (default <code>cel</code>), an absolute path to "
                        + "<code>cel</code>/<code>cel.exe</code>, or a directory containing it. "
                        + "Falls back to <code>&lt;project&gt;/target/release/cel</code> and <code>target/debug/cel</code>. "
                        + "Used for both <code>cel lsp</code> and the Run/Check/Test/Format actions; "
                        + "restart the language server session (or IDE) after changing it.</html>");

        panel = new JPanel(new GridBagLayout());
        GridBagConstraints constraints = new GridBagConstraints();
        constraints.insets = new Insets(4, 4, 4, 4);
        constraints.anchor = GridBagConstraints.WEST;

        constraints.gridx = 0;
        constraints.gridy = 0;
        panel.add(label, constraints);

        constraints.gridx = 1;
        constraints.fill = GridBagConstraints.HORIZONTAL;
        constraints.weightx = 1.0;
        panel.add(fieldRow, constraints);

        constraints.gridx = 0;
        constraints.gridy = 1;
        constraints.gridwidth = 2;
        constraints.fill = GridBagConstraints.HORIZONTAL;
        panel.add(hint, constraints);

        constraints.gridy = 2;
        constraints.weighty = 1.0;
        constraints.fill = GridBagConstraints.BOTH;
        panel.add(new JPanel(), constraints);

        return panel;
    }

    private void browseForExecutable() {
        FileChooserDescriptor descriptor = FileChooserDescriptorFactory.createSingleFileOrFolderDescriptor();
        descriptor.setTitle("Select Cel Executable or Directory");
        VirtualFile chosen = FileChooser.chooseFile(descriptor, (Component) null, (Project) null, (VirtualFile) null);
        if (chosen != null && chosen.getPath() != null) {
            celPathField.setText(chosen.getPath());
        }
    }

    @Override
    public boolean isModified() {
        return celPathField != null
                && !celPathField.getText().trim().equals(CelSettings.getInstance().getCelPath());
    }

    @Override
    public void apply() {
        if (celPathField != null) {
            CelSettings.getInstance().setCelPath(celPathField.getText());
        }
    }

    @Override
    public void reset() {
        if (celPathField != null) {
            celPathField.setText(CelSettings.getInstance().getCelPath());
        }
    }

    @Override
    public void disposeUIResources() {
        celPathField = null;
        panel = null;
    }
}
