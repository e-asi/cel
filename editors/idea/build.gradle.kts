plugins {
    id("java")
    id("org.jetbrains.kotlin.jvm") version "2.0.21"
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
        intellijIdeaCommunity("2024.2")
        plugin("com.redhat.devtools.lsp4ij:0.6.0")
        bundledPlugin("org.jetbrains.plugins.textmate")
    }
}

tasks {
    val syncTextMateGrammar by registering(Copy::class) {
        from("../shared/cel.tmLanguage.json", "../shared/language-configuration.json")
        into(layout.buildDirectory.dir("resources/main/textmate/cel"))
    }

    processResources {
        dependsOn(syncTextMateGrammar)
    }
}
