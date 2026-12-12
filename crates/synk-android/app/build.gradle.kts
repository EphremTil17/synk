plugins {
    id("com.android.application")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "aa.synk"
    compileSdk = 35

    defaultConfig {
        applicationId = "aa.synk"
        minSdk = 30
        targetSdk = 35
        versionCode = 3
        versionName = "0.3.0"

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
            // Sideloaded builds are signed with the debug key; use a real keystore to distribute.
            signingConfig = signingConfigs.getByName("debug")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_21
        targetCompatibility = JavaVersion.VERSION_21
    }

    kotlinOptions {
        jvmTarget = "21"
    }
}

dependencies {
    // FileProvider and a few helpers; everything else is the platform API.
    implementation("androidx.core:core-ktx:1.15.0")

    testImplementation("junit:junit:4.13.2")
}
