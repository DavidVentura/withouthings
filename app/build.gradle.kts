plugins {
    alias(libs.plugins.android.application)
    alias(libs.plugins.kotlin.android)
    alias(libs.plugins.kotlin.compose)
}

android {
    namespace = "dev.davidv.withoutings"
    compileSdk = 35
    buildToolsVersion = "35.0.0"
    ndkVersion = "28.0.13004108"

    defaultConfig {
        applicationId = "dev.davidv.withoutings"
        minSdk = 31
        targetSdk = 35
        versionCode = 1
        versionName = "1.0"

        testInstrumentationRunner = "androidx.test.runner.AndroidJUnitRunner"

        // Only arm64 gets a libwpp_ffi.so, so JNA's other six ABIs are dead weight.
        ndk { abiFilters += "arm64-v8a" }
    }

    buildTypes {
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            vcsInfo { include = false }
            proguardFiles(
                getDefaultProguardFile("proguard-android-optimize.txt"),
                "proguard-rules.pro"
            )
        }
    }
    lint {
        // Lint cannot follow the supertype chain of androidx.activity.ComponentActivity
        // and claims every Kotlin activity is not an Activity; reproducible on an empty project.
        disable += "Instantiatable"
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_11
        targetCompatibility = JavaVersion.VERSION_11
    }
    kotlinOptions {
        jvmTarget = "11"
    }
    buildFeatures {
        compose = true
        buildConfig = true
    }
    dependenciesInfo {
        includeInApk = false
        includeInBundle = false
    }
}

val cargoHome = providers.environmentVariable("CARGO_HOME")
    .orElse(providers.systemProperty("user.home").map { "$it/.cargo" })

val pathIndependentRustflags = listOf(
    "--remap-path-prefix=${rootProject.projectDir}=/withoutings",
    "--remap-path-prefix=${cargoHome.get()}=/cargo"
).joinToString("\u001f")

enum class NativeBuild(val buildType: String, val cargoProfile: String) {
    Debug("debug", "release"),
    Release("release", "reproducible")
}

// The Rust is the app; Gradle only packages it. Both steps hang off the variant's
// preBuild so assembling cannot ship a stale .so or stale bindings.
NativeBuild.values().forEach { native ->
    val variant = native.buildType.replaceFirstChar(Char::uppercase)
    val jniLibs = layout.buildDirectory.dir("generated/jniLibs/${native.buildType}")
    val bindings = layout.buildDirectory.dir("generated/uniffi/${native.buildType}")

    val cargoNdk = tasks.register<Exec>("cargoNdk$variant") {
        workingDir = rootProject.projectDir
        environment("ANDROID_NDK_HOME", android.ndkDirectory.absolutePath)
        if (native == NativeBuild.Release) {
            environment("CARGO_ENCODED_RUSTFLAGS", pathIndependentRustflags)
        }
        commandLine(
            "cargo", "ndk", "-t", "arm64-v8a", "-o", jniLibs.get().asFile.path,
            "build", "--locked", "--profile", native.cargoProfile, "-p", "wpp-ffi"
        )
    }

    val uniffiBindings = tasks.register<Exec>("uniffiBindings$variant") {
        dependsOn(cargoNdk)
        workingDir = rootProject.projectDir
        commandLine(
            "cargo", "run", "--quiet", "--locked", "--release", "-p", "uniffi-bindgen",
            "--", "generate",
            "--library", "target/aarch64-linux-android/${native.cargoProfile}/libwpp_ffi.so",
            "--language", "kotlin",
            "--no-format",
            "--out-dir", bindings.get().asFile.path
        )
    }

    android.sourceSets[native.buildType].jniLibs.srcDir(jniLibs)
    android.sourceSets[native.buildType].java.srcDir(bindings)
    tasks.matching { it.name == "pre${variant}Build" }.configureEach { dependsOn(uniffiBindings) }
}

dependencies {

    implementation(libs.androidx.core.ktx)
    implementation(libs.androidx.lifecycle.runtime.ktx)
    implementation(libs.androidx.activity.compose)
    implementation(platform(libs.androidx.compose.bom))
    implementation(libs.androidx.ui)
    implementation(libs.androidx.ui.graphics)
    implementation(libs.androidx.ui.tooling.preview)
    implementation(libs.androidx.material3)
    implementation(libs.androidx.material.icons.extended)
    implementation(libs.androidx.lifecycle.viewmodel.compose)
    implementation(libs.androidx.navigation.compose)
    implementation(libs.kotlinx.coroutines.android)
    implementation(libs.jna) { artifact { type = "aar" } }
    testImplementation(libs.junit)
    androidTestImplementation(libs.androidx.junit)
    androidTestImplementation(libs.androidx.espresso.core)
    androidTestImplementation(platform(libs.androidx.compose.bom))
    androidTestImplementation(libs.androidx.ui.test.junit4)
    debugImplementation(libs.androidx.ui.tooling)
    debugImplementation(libs.androidx.ui.test.manifest)
}