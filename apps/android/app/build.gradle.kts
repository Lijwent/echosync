// The apps' version (SemVer), from the root Cargo.toml: the phone and the
// desktop app share it.
val appVersion: String = Regex("""(?m)^version = "([^"]+)"""")
    .find(rootDir.resolve("../../Cargo.toml").readText())!!.groupValues[1]

/// Grows with each version: 0.5.0 → 50099, 0.6.0-alpha.2 → 60002 (before 0.6.0).
fun versionCodeOf(v: String): Int {
    val (core, pre) = v.split("-", limit = 2).let { it[0] to it.getOrNull(1) }
    val (major, minor, patch) = core.split(".").map { it.toInt() }
    val n = pre?.substringAfterLast(".")?.toIntOrNull()?.coerceIn(0, 98) ?: 99
    return ((major * 100 + minor) * 100 + patch) * 100 + n
}

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.plugin.compose")
}

android {
    namespace = "dev.echosync.android"
    compileSdk {
        version = release(37) { minorApiLevel = 1 }
    }
    ndkVersion = "29.0.14206865"

    defaultConfig {
        applicationId = "dev.echosync.android"
        // AAudio and the Rust core's networking need API 26.
        minSdk = 26
        targetSdk = 36
        versionCode = versionCodeOf(appVersion)
        versionName = appVersion
        // `-PsideBySide`: a test build that installs next to the normal app, with
        // its own identity, pairings and receiver port.
        val sideBySide = providers.gradleProperty("sideBySide").isPresent
        if (sideBySide) applicationIdSuffix = ".test"
        manifestPlaceholders["appLabel"] = if (sideBySide) "EchoSync test" else "@string/app_name"
        buildConfigField("int", "RECEIVER_PORT", if (sideBySide) "47010" else "47000")
        ndk {
            // Phones, and the x86_64 emulator.
            abiFilters += listOf("arm64-v8a", "x86_64")
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            // Until there is a release key: installable for testing.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    bundle {
        // The language can be changed in the app: ship them all.
        language { enableSplit = false }
    }

    buildFeatures {
        compose = true
        buildConfig = true
    }

    sourceSets {
        getByName("main") {
            kotlin.directories += "build/generated/uniffi"
        }
    }
}

dependencies {
    val composeBom = platform("androidx.compose:compose-bom:2026.12.00")
    implementation(composeBom)
    implementation("androidx.compose.material3:material3")
    implementation("androidx.compose.ui:ui")
    implementation("androidx.compose.ui:ui-tooling-preview")
    debugImplementation("androidx.compose.ui:ui-tooling")
    implementation("androidx.activity:activity-compose:1.13.0")
    implementation("androidx.lifecycle:lifecycle-runtime-compose:2.11.1")
    implementation("androidx.core:core-ktx:1.20.0")
    // Scanning a sender's pairing QR code: CameraX for frames, ZXing to decode
    // (no Google Play services needed).
    implementation("androidx.camera:camera-camera2:1.7.0")
    implementation("androidx.camera:camera-lifecycle:1.7.0")
    implementation("androidx.camera:camera-view:1.7.0")
    implementation("com.google.zxing:core:3.5.4")
    // UniFFI's Kotlin bindings call the Rust library through JNA.
    implementation("net.java.dev.jna:jna:5.19.1@aar")
}

// --- Rust: the receiver core (crates/echosync-ffi) -------------------------

val workspace = rootDir.resolve("../..").canonicalFile
val cargoPath = "${System.getProperty("user.home")}/.cargo/bin${File.pathSeparator}${System.getenv("PATH")}"
val ndkDir = androidComponents.sdkComponents.ndkDirectory
val jniLibs = file("src/main/jniLibs")

// Builds libechosync_ffi.so for each ABI into src/main/jniLibs.
val buildRust = tasks.register<Exec>("buildRust") {
    group = "rust"
    workingDir = workspace
    environment("PATH", cargoPath)
    doFirst { environment("ANDROID_NDK_HOME", ndkDir.get().asFile.absolutePath) }
    commandLine(
        "cargo", "ndk", "-t", "arm64-v8a", "-t", "x86_64", "-P", "26",
        "-o", jniLibs.absolutePath, "build", "--release", "-p", "echosync-ffi",
    )
    inputs.dir(workspace.resolve("crates"))
    inputs.file(workspace.resolve("Cargo.lock"))
    outputs.dir(jniLibs)
}

// Generates the Kotlin bindings from the built library.
val generateBindings = tasks.register<Exec>("generateBindings") {
    group = "rust"
    dependsOn(buildRust)
    val out = file("build/generated/uniffi")
    workingDir = workspace
    environment("PATH", cargoPath)
    commandLine(
        "cargo", "run", "-q", "-p", "echosync-ffi", "--features", "bindgen",
        "--bin", "uniffi-bindgen", "--", "generate",
        "--library", jniLibs.resolve("arm64-v8a/libechosync_ffi.so").absolutePath,
        "--language", "kotlin", "--no-format", "--out-dir", out.absolutePath,
    )
    inputs.file(jniLibs.resolve("arm64-v8a/libechosync_ffi.so"))
    inputs.file(workspace.resolve("crates/echosync-ffi/uniffi.toml"))
    outputs.dir(out)
}

tasks.named("preBuild") { dependsOn(generateBindings) }
