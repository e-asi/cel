package dev.cel.idea

import com.intellij.execution.configurations.GeneralCommandLine
import com.intellij.openapi.project.Project
import com.redhat.devtools.lsp4ij.LanguageServerFactory
import com.redhat.devtools.lsp4ij.server.OSProcessStreamConnectionProvider
import com.redhat.devtools.lsp4ij.server.StreamConnectionProvider

/**
 * Launches `cel lsp --root <project.basePath>` over stdio for LSP4IJ.
 */
class CelLanguageServerFactory : LanguageServerFactory {
    override fun createConnectionProvider(project: Project): StreamConnectionProvider {
        val args = mutableListOf("lsp")
        val basePath = project.basePath
        if (!basePath.isNullOrBlank()) {
            args.add("--root")
            args.add(basePath)
        }
        val cmd = GeneralCommandLine("cel")
            .withParameters(args)
            .withWorkDirectory(basePath)
            .withEnvironment("CEL_BACKEND_OBSERVABILITY", "1")
        return object : OSProcessStreamConnectionProvider(cmd) {}
    }
}
