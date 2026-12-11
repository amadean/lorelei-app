import java.util.Properties
import org.jetbrains.kotlin.gradle.dsl.JvmTarget

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
    id("rust")
}

val tauriProperties = Properties().apply {
    val propFile = file("tauri.properties")
    if (propFile.exists()) {
        propFile.inputStream().use { load(it) }
    }
}

// Release signing: env vars (GitHub Actions secrets) first, then a local keystore.properties
// (storeFile, password, keyAlias) that is gitignored. Missing both = unsigned build.
val releaseSigning: Map<String, String>? = run {
    val envFile = System.getenv("LORELEI_KEYSTORE")
    val envPass = System.getenv("LORELEI_KEYSTORE_PASS")
    if (!envFile.isNullOrBlank() && !envPass.isNullOrBlank() && file(envFile).exists()) {
        return@run mapOf("file" to envFile, "pass" to envPass, "alias" to (System.getenv("LORELEI_KEY_ALIAS") ?: "lorelei"))
    }
    val props = rootProject.file("keystore.properties")
    if (!props.exists()) return@run null
    val p = Properties().apply { props.inputStream().use { load(it) } }
    val f = p.getProperty("storeFile") ?: return@run null
    mapOf("file" to f, "pass" to (p.getProperty("password") ?: ""), "alias" to (p.getProperty("keyAlias") ?: "lorelei"))
}

android {
    compileSdk = 37
    namespace = "app.lorelei.reader"
    signingConfigs {
        if (releaseSigning != null) {
            create("release") {
                storeFile = file(releaseSigning.getValue("file"))
                storePassword = releaseSigning.getValue("pass")
                keyAlias = releaseSigning.getValue("alias")
                keyPassword = releaseSigning.getValue("pass")
            }
        }
    }
    defaultConfig {
        manifestPlaceholders["usesCleartextTraffic"] = "false"
        applicationId = "app.lorelei.reader"
        minSdk = 26
        targetSdk = 37
        versionCode = tauriProperties.getProperty("tauri.android.versionCode", "1").toInt()
        versionName = tauriProperties.getProperty("tauri.android.versionName", "1.0")
    }
    buildTypes {
        getByName("debug") {
            manifestPlaceholders["usesCleartextTraffic"] = "true"
            isDebuggable = true
            isJniDebuggable = true
            isMinifyEnabled = false
            packaging {
                jniLibs.keepDebugSymbols.add("*/arm64-v8a/*.so")
                jniLibs.keepDebugSymbols.add("*/armeabi-v7a/*.so")
                jniLibs.keepDebugSymbols.add("*/x86/*.so")
                jniLibs.keepDebugSymbols.add("*/x86_64/*.so")
            }
        }
        getByName("release") {
            // Signed when a release key is provided (CI secrets or a local keystore.properties);
            // otherwise the APK stays unsigned and Android refuses to install it.
            if (releaseSigning != null) signingConfig = signingConfigs.getByName("release")
            optimization {
               enable = true
            }
            proguardFiles(
                *fileTree(".") {
                  include("**/*.pro")
                  exclude("build/**")
                }.files.toTypedArray()
            )
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_1_8
        targetCompatibility = JavaVersion.VERSION_1_8
    }
    buildFeatures {
        buildConfig = true
    }
}

kotlin {
    compilerOptions {
        jvmTarget = JvmTarget.JVM_1_8
    }
}

rust {
    rootDirRel = "../../../"
}

dependencies {
    implementation("androidx.webkit:webkit:1.14.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.activity:activity-ktx:1.10.1")
    implementation("com.google.android.material:material:1.12.0")
    implementation("androidx.lifecycle:lifecycle-process:2.10.0")
    testImplementation("junit:junit:4.13.2")
    androidTestImplementation("androidx.test.ext:junit:1.1.4")
    androidTestImplementation("androidx.test.espresso:espresso-core:3.5.0")
}

apply(from = file("tauri.build.gradle.kts"))
