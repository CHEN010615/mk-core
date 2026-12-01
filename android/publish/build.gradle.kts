plugins {
    `maven-publish`
}

publishing {
    publications {
        create<MavenPublication>("coreFake") {
            groupId = "com.mineknowledge"
            artifactId = "core-fake"
            version = providers.gradleProperty("versionName").get()
            artifact(file(providers.gradleProperty("aarFile").get()))

            pom.withXml {
                val dependencies = asNode().appendNode("dependencies")
                for ((name, version, type) in listOf(
                    Triple("net.java.dev.jna:jna", "5.18.1", "aar"),
                    Triple("org.jetbrains.kotlinx:kotlinx-coroutines-core-jvm", "1.10.2", "jar"),
                    Triple("org.jetbrains.kotlin:kotlin-stdlib", "2.2.20", "jar"),
                )) {
                    val dependency = dependencies.appendNode("dependency")
                    dependency.appendNode("groupId", name.substringBefore(':'))
                    dependency.appendNode("artifactId", name.substringAfter(':'))
                    dependency.appendNode("version", version)
                    dependency.appendNode("type", type)
                    dependency.appendNode("scope", "compile")
                }
            }
        }
    }
    repositories {
        maven("https://maven.pkg.github.com/chen010615/mk-core") {
            credentials {
                username = providers.environmentVariable("GITHUB_ACTOR").orNull
                password = providers.environmentVariable("GITHUB_TOKEN").orNull
            }
        }
    }
}
