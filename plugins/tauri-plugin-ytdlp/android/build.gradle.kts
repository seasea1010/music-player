plugins {
    id("com.android.library")
    id("org.jetbrains.kotlin.android")
}

android {
    namespace = "app.seasea.musicplayer.ytdlp"
    compileSdk = 36

    defaultConfig {
        minSdk = 24
        // youtubedl-android のネイティブライブラリ（Python / ffmpeg）を
        // そのまま展開させるために必要。アプリ側 build.gradle.kts でも
        // packaging { jniLibs { useLegacyPackaging = true } } を付けること（docs 参照）。
        ndk {
            abiFilters += listOf("arm64-v8a", "armeabi-v7a", "x86_64")
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }
    kotlinOptions {
        jvmTarget = "17"
    }
}

dependencies {
    // Tauri が生成する Android プロジェクト側で解決される
    implementation(project(":tauri-android"))
    implementation("androidx.core:core-ktx:1.13.1")
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-android:1.8.1")

    // yt-dlp + Python 同梱ライブラリと ffmpeg（GPL-3.0）
    val youtubedlAndroid = "0.18.1"
    implementation("io.github.junkfood02.youtubedl-android:library:$youtubedlAndroid")
    implementation("io.github.junkfood02.youtubedl-android:ffmpeg:$youtubedlAndroid")
}
