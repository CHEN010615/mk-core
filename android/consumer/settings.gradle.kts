pluginManagement {
    repositories {
        google()
        mavenCentral()
        gradlePluginPortal()
    }
}

dependencyResolutionManagement {
    repositories {
        google()
        mavenCentral()
        maven {
            val localRepository = providers.gradleProperty("localMavenDirectory")
            if (localRepository.isPresent) {
                url = uri(localRepository.get())
            } else {
                url = uri("https://maven.pkg.github.com/chen010615/mk-core")
                credentials {
                    username = providers.environmentVariable("GITHUB_ACTOR").get()
                    password = providers.environmentVariable("GITHUB_TOKEN").get()
                }
            }
            content {
                includeGroup("com.mineknowledge")
            }
        }
    }
}

rootProject.name = "core-fake-consumer"
