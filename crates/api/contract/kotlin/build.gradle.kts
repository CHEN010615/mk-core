plugins {
    kotlin("jvm") version "2.2.20"
    application
}

repositories {
    mavenCentral()
}

dependencies {
    implementation("com.google.code.gson:gson:2.11.0")
    implementation("net.java.dev.jna:jna:5.18.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2")
}

layout.buildDirectory.set(rootDir.resolve("../../../../target/contract-kotlin"))
kotlin {
    jvmToolchain(17)
    compilerOptions {
        allWarningsAsErrors.set(true)
    }
    sourceSets.main {
        kotlin.srcDir(providers.environmentVariable("MK_CONTRACT_BINDINGS_DIR"))
    }
}

application {
    mainClass.set("contract.MainKt")
}

tasks.named<JavaExec>("run") {
    workingDir = rootDir.resolve("../../../..")
    systemProperty("jna.library.path", providers.environmentVariable("MK_CONTRACT_NATIVE_DIR").get())
}
