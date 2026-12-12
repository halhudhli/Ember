plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "app.ember.bench"
    compileSdk = 37
    // Rust cdylib is built by cargo-ndk in CI (scripts/build-rust.sh)
    // and copied into src/main/jniLibs/arm64-v8a before Gradle runs.
    defaultConfig {
        applicationId = "app.ember.bench"
        minSdk = 35
        targetSdk = 37
        versionCode = 1
        versionName = "0.1.0-phase0a"
        ndk {
            abiFilters += "arm64-v8a"
        }
    }
    buildTypes {
        release {
            // Bench APK must be installable straight from the GitHub
            // release; debug signing is deliberate for Phase 0a only.
            signingConfig = signingConfigs.getByName("debug")
            isMinifyEnabled = false
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    packaging {
        jniLibs {
            useLegacyPackaging = false
        }
    }
}

dependencies {
    // GameActivity: Slint renders into its SurfaceView inside the view
    // hierarchy, which is what allows the video SurfaceView underneath.
    // Version pinned to 4.4.0: it must match the GameActivity C++ headers
    // vendored in the android-activity 0.6.1 crate (GAMEACTIVITY 4.4.0);
    // a mismatch aborts at RegisterNatives time, not at build time.
    implementation("androidx.games:games-activity:4.4.0")
    // GameActivity extends AppCompatActivity but its POM declares no
    // dependencies, so AppCompat (and with it androidx.core/FileProvider
    // and activity-result APIs) must be declared explicitly.
    implementation("androidx.appcompat:appcompat:1.8.0")
    // libmpv + FFmpeg + libplacebo AAR (GPL-3.0-or-later), Kotlin wrapper
    // dev.jdtech.mpv.MPVLib. See THIRD_PARTY.md.
    implementation("io.github.midasvo:libmpv:1.4.0")
}
