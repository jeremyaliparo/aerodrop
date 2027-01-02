plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "com.aerodrop.app"
    compileSdk = 36
    buildToolsVersion = "36.0.0"

    defaultConfig {
        applicationId = "com.aerodrop.app"
        minSdk = 26
        targetSdk = 36
        versionCode = 10
        versionName = "0.5.1"

        ndk {
            abiFilters += listOf("arm64-v8a")
        }
    }

    signingConfigs {
        val keystorePath = System.getenv("ANDROID_KEYSTORE_PATH")
        if (!keystorePath.isNullOrBlank() && file(keystorePath).exists()) {
            create("release") {
                storeFile = file(keystorePath)
                storePassword = System.getenv("ANDROID_KEYSTORE_PASSWORD")
                keyAlias = System.getenv("ANDROID_KEY_ALIAS")
                keyPassword = System.getenv("ANDROID_KEY_PASSWORD")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
            signingConfig = signingConfigs.findByName("release")
                ?: signingConfigs.getByName("debug")
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
    buildFeatures {
        compose = true
    }
    packaging {
        resources {
            excludes += "/META-INF/{AL2.0,LGPL2.1}"
        }
    }
    applicationVariants.configureEach {
        val ver = versionName ?: defaultConfig.versionName ?: "0.0.0"
        val isRelease = buildType.name == "release"
        outputs.configureEach {
            val out = this as com.android.build.gradle.internal.api.BaseVariantOutputImpl
            out.outputFileName = if (isRelease) {
                "aerodrop-android-v$ver.apk"
            } else {
                "aerodrop-android-v$ver-${buildType.name}.apk"
            }
        }
    }
}

// Build the Rust cdylib for arm64-v8a into src/main/jniLibs (gitignored).
// Manual equivalent, from the repo root:
//   cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p aerodrop-ffi
tasks.register<Exec>("buildRustLib") {
    workingDir = rootProject.file("..")
    val cargoProfile = System.getenv("CARGO_PROFILE")?.takeIf { it.isNotBlank() } ?: "release"
    val profileArgs = if (cargoProfile == "release") {
        listOf("--release")
    } else {
        listOf("--profile", cargoProfile)
    }
    val cargoNdkArgs = listOf(
        "cargo", "ndk", "-t", "arm64-v8a",
        "-o", "android/app/src/main/jniLibs",
        "build", "--locked"
    ) + profileArgs + listOf("-p", "aerodrop-ffi")
    val isWindows = System.getProperty("os.name").lowercase().contains("windows")
    val userProfile = System.getenv("USERPROFILE")
    val winRustup = if (userProfile != null) file("$userProfile\\.cargo\\bin\\rustup.exe") else null
    if (isWindows && winRustup != null && winRustup.exists()) {
        // Use the rustup gnullvm toolchain (has the aarch64-linux-android std);
        // the Flock host toolchain does not.
        commandLine(
            listOf(winRustup.absolutePath, "run", "stable-x86_64-pc-windows-gnullvm") + cargoNdkArgs
        )
    } else {
        commandLine(cargoNdkArgs)
    }
    onlyIf { file("${rootProject.file("..")}/crates/ffi/Cargo.toml").exists() }
    inputs.property("cargoProfile", cargoProfile)
    inputs.dir(rootProject.file("../crates"))
    inputs.file(rootProject.file("../Cargo.toml"))
    outputs.dir("src/main/jniLibs")
}
tasks.named("preBuild") {
    dependsOn("buildRustLib")
}

dependencies {
    implementation("androidx.core:core-ktx:1.16.0")
    implementation("androidx.activity:activity-compose:1.10.1")
    implementation("androidx.lifecycle:lifecycle-runtime-ktx:2.9.0")
    implementation(platform("androidx.compose:compose-bom:2025.06.01"))
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-graphics")
    implementation("androidx.compose.foundation:foundation")
    implementation("androidx.compose.material3:material3")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.10.2")
    implementation("net.java.dev.jna:jna:5.17.0@aar")
    implementation("com.google.android.gms:play-services-code-scanner:16.1.0")
    testImplementation("junit:junit:4.13.2")
}
