// The native library comes from Rust: `cargo ndk` (see ../../scripts/build)
// writes it to src/main/jniLibs/<abi>/libdroidgipbridge.so before Gradle runs.
plugins {
    id("com.android.application")
}

android {
    namespace = "nl.rhtenhove.droidgipbridge"
    // Newest final platform (37.2); targetSdk follows the major level.
    compileSdk {
        version = release(37) {
            minorApiLevel = 2
        }
    }
    buildToolsVersion = "37.0.0"

    defaultConfig {
        applicationId = "nl.rhtenhove.droidgipbridge"
        minSdk = 30
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0"
    }

    buildTypes {
        release {
            isMinifyEnabled = false
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}
