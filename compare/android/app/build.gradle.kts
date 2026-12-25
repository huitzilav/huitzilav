// SPDX-License-Identifier: MPL-2.0
plugins { id("com.android.application") version "9.5.3" }
android {
    namespace = "dev.mediabench"
    compileSdk = 37
    buildToolsVersion = "37.0.0"
    defaultConfig { applicationId = "dev.mediabench"; minSdk = 34; targetSdk = 36; versionCode = 1; versionName = "1"; ndk { abiFilters += "arm64-v8a" } }
    buildTypes { release { isMinifyEnabled = true; isShrinkResources = false; proguardFiles(getDefaultProguardFile("proguard-android-optimize.txt"), "keep.pro"); signingConfig = signingConfigs.getByName("debug") } }
    compileOptions { sourceCompatibility = JavaVersion.VERSION_17; targetCompatibility = JavaVersion.VERSION_17 }
    lint { checkReleaseBuilds = false }
}
dependencies { implementation("androidx.media3:media3-inspector:1.11.2"); implementation("androidx.media3:media3-datasource-okhttp:1.11.2") }
