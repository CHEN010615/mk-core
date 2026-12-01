plugins {
    id("com.android.library") version "8.11.1"
    kotlin("android") version "2.2.20"
}

android {
    namespace = "com.mineknowledge.core"
    compileSdk = 35
    buildToolsVersion = "35.0.0"
    defaultConfig {
        minSdk = 34
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    sourceSets["main"].java.srcDir("../bindings/kotlin")
    sourceSets["main"].jniLibs.srcDir(providers.gradleProperty("jniDir").get())
    // The packaging script strips and measures these exact binaries.
    packaging.jniLibs.keepDebugSymbols.add("**/libmkcore.so")
}

kotlin {
    jvmToolchain(17)
    compilerOptions {
        allWarningsAsErrors.set(true)
    }
}

dependencies {
    implementation("net.java.dev.jna:jna:5.18.1@aar")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.10.2")
}
