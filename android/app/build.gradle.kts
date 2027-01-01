plugins {
    id("com.android.application") version "9.3.1"
}

android {
    namespace = "io.n2k.sync"
    compileSdk = 37
    ndkVersion = "28.2.13676358"
    buildFeatures { buildConfig = true }
    defaultConfig {
        applicationId = "io.n2k.sync"
        minSdk = 30
        targetSdk = 37
        versionCode = 11
        versionName = "0.7.0"
        ndk {
            abiFilters += providers.gradleProperty("n2kAbis")
                .orElse("arm64-v8a,x86_64").get().split(",")
        }
    }
    buildTypes {
        create("local") {
            initWith(getByName("release"))
            signingConfig = signingConfigs.getByName("debug")
            matchingFallbacks += "release"
        }
    }
    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
}

dependencies {
    implementation("androidx.webkit:webkit:1.14.0")
    implementation("androidx.appcompat:appcompat:1.7.1")
    implementation("androidx.camera:camera-camera2:1.5.3")
    implementation("androidx.camera:camera-lifecycle:1.5.3")
    implementation("androidx.camera:camera-view:1.5.3")
    implementation("com.google.zxing:core:3.5.4")
}
