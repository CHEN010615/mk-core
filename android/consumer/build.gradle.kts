plugins {
    id("com.android.application") version "8.11.1"
    kotlin("android") version "2.2.20"
}

android {
    namespace = "com.mineknowledge.core.consumer"
    compileSdk = 35
    buildToolsVersion = "35.0.0"
    defaultConfig {
        applicationId = "com.mineknowledge.core.consumer"
        minSdk = 34
        targetSdk = 35
        ndk {
            abiFilters.addAll(listOf("arm64-v8a", "x86_64"))
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

kotlin {
    jvmToolchain(17)
}

dependencies {
    implementation("com.mineknowledge:core-fake:${providers.gradleProperty("coreFakeVersion").get()}")
}
