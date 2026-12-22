import java.util.Base64
import java.util.Properties

plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

/**
 * The release key, from the environment (CI: `SYNK_KEYSTORE_BASE64` or `SYNK_KEYSTORE_FILE`, with
 * `SYNK_KEYSTORE_PASSWORD`, `SYNK_KEY_ALIAS` and `SYNK_KEY_PASSWORD`) or else from the untracked
 * `keystore.properties` beside `settings.gradle.kts` (local: `storeFile`, `storePassword`,
 * `keyAlias`, `keyPassword`). Null when neither is there; a half-set key fails the build.
 */
fun releaseKey(): Map<String, String>? {
    val env = System.getenv()
    val base64 = env["SYNK_KEYSTORE_BASE64"].orEmpty()
    val path = env["SYNK_KEYSTORE_FILE"].orEmpty()
    if (base64.isNotEmpty() || path.isNotEmpty()) {
        val names = listOf("SYNK_KEYSTORE_PASSWORD", "SYNK_KEY_ALIAS", "SYNK_KEY_PASSWORD")
        val missing = names.filter { env[it].isNullOrEmpty() }
        if (missing.isNotEmpty()) {
            throw GradleException("Release signing: ${missing.joinToString()} not set")
        }
        val store = if (base64.isNotEmpty()) {
            layout.buildDirectory.file("signing/release.keystore").get().asFile.also {
                it.parentFile.mkdirs()
                it.writeBytes(Base64.getMimeDecoder().decode(base64))
            }
        } else {
            rootProject.file(path)
        }
        return mapOf(
            "storeFile" to store.path,
            "storePassword" to env.getValue("SYNK_KEYSTORE_PASSWORD"),
            "keyAlias" to env.getValue("SYNK_KEY_ALIAS"),
            "keyPassword" to env.getValue("SYNK_KEY_PASSWORD"),
        )
    }
    val local = rootProject.file("keystore.properties")
    if (!local.exists()) return null
    val props = Properties().apply { local.inputStream().use { load(it) } }
    val names = listOf("storeFile", "storePassword", "keyAlias", "keyPassword")
    val missing = names.filter { props.getProperty(it).isNullOrEmpty() }
    if (missing.isNotEmpty()) {
        throw GradleException("Release signing: keystore.properties lacks ${missing.joinToString()}")
    }
    return names.associateWith { props.getProperty(it).orEmpty() } +
        ("storeFile" to rootProject.file(props.getProperty("storeFile")).path)
}

val releaseKey = releaseKey()
if (releaseKey == null && System.getenv("SYNK_REQUIRE_RELEASE_KEY") == "true") {
    throw GradleException("Release signing: SYNK_REQUIRE_RELEASE_KEY is set but no release key was given")
}

android {
    namespace = "aa.synk"
    compileSdk = 35
    // Gradle strips the APK's copy of libsynk_ffi.so with this NDK; the engine is built with line
    // tables ([profile.release] in the root Cargo.toml), and without the NDK they would ship.
    ndkVersion = "27.1.12297006"

    defaultConfig {
        // Set in gradle.properties, the one place the application id lives.
        applicationId = providers.gradleProperty("synk.applicationId").get()
        minSdk = 30
        targetSdk = 35
        versionCode = 7
        versionName = "0.6.0"

        ndk {
            abiFilters += listOf("arm64-v8a")
        }
        manifestPlaceholders["appLabel"] = "Synk"
    }

    buildFeatures {
        buildConfig = true
    }

    androidResources {
        localeFilters += "en"
    }

    signingConfigs {
        if (releaseKey != null) {
            create("release") {
                storeFile = file(releaseKey.getValue("storeFile"))
                storePassword = releaseKey.getValue("storePassword")
                keyAlias = releaseKey.getValue("keyAlias")
                keyPassword = releaseKey.getValue("keyPassword")
            }
        }
    }

    buildTypes {
        // Debug builds install beside the release app, so trying one never replaces the daily one.
        debug {
            applicationIdSuffix = ".debug"
            manifestPlaceholders["appLabel"] = "Synk Debug"
        }
        release {
            isMinifyEnabled = true
            isShrinkResources = true
            proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"))
            // Without a release key, the release build is signed with the debug key, for sideloading.
            signingConfig = signingConfigs.findByName("release") ?: signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_21
        targetCompatibility = JavaVersion.VERSION_21
    }

    kotlinOptions {
        jvmTarget = "21"
    }

    lint {
        // Findings already known are listed in lint-baseline.xml (`gradle updateLintBaseline`
        // rewrites it); a new error fails the build.
        baseline = file("lint-baseline.xml")
    }
}

if (releaseKey == null) {
    tasks.matching { it.name == "packageRelease" }.configureEach {
        doFirst {
            logger.warn(
                "Synk: no release key (SYNK_KEYSTORE_* variables or keystore.properties), " +
                    "so this release APK is signed with the debug key",
            )
        }
    }
}

dependencies {
    // FileProvider and a few helpers; everything else is the platform API.
    implementation("androidx.core:core-ktx:1.15.0")

    testImplementation("junit:junit:4.13.2")
}
