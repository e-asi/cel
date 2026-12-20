plugins {
    id("java")
    id("org.jetbrains.intellij.platform") version "2.1.0"
}

group = "dev.cel"
version = "1.0.0-rc.1"

repositories {
    mavenCentral()
    intellijPlatform {
        defaultRepositories()
    }
}

dependencies {
    intellijPlatform {
        // Prefer the locally installed IDE (no download, and matches the developer's build).
        // Override with `CEL_IDEA_HOME=/path/to/IntelliJ-IDEA`; otherwise fall back to
        // the pinned IntelliJ IDEA Community release.
        val localIdea = providers.environmentVariable("CEL_IDEA_HOME").orNull
        if (!localIdea.isNullOrBlank()) {
            local(localIdea)
        } else {
            intellijIdeaCommunity("2025.2.6")
        }
        plugin("com.redhat.devtools.lsp4ij:0.21.0")
        bundledPlugin("org.jetbrains.plugins.textmate")
    }
}

intellijPlatform {
    instrumentCode = false
    pluginConfiguration {
        ideaVersion {
            sinceBuild = "252"
            untilBuild = "252.*"
        }
    }
}

tasks {
    processResources {
        // Keep editors/shared as the single source of truth for the generated grammar
        // and the VS Code / TextMate bundle manifest.
        from("../shared/package.json") {
            into("textmate/cel")
        }
        from("../shared/cel.tmLanguage.json") {
            into("textmate/cel")
        }
        from("../shared/language-configuration.json") {
            into("textmate/cel")
        }
    }
}

// Headless searchable-options indexing is unnecessary for this plugin and is slow/flaky
// in offline or CI environments.
tasks.matching { it.name == "buildSearchableOptions" }.configureEach {
    enabled = false
}
