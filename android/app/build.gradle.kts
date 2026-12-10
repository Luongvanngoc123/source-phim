import java.util.Properties

plugins {
    id("com.android.application")
}

// Release signing comes from android/signing.properties (untracked; the keystore lives outside
// the repository). Without it, only debug builds are signed.
val releaseSigning = Properties().apply {
    val file = rootProject.file("signing.properties")
    if (file.isFile) file.inputStream().use { load(it) }
}

android {
    namespace = "site.lvn123.animora"
    compileSdk = 36

    defaultConfig {
        applicationId = "site.lvn123.animora"
        // The Discord Social SDK supports Android 7.0+.
        minSdk = 24
        targetSdk = 36
        versionCode = 4
        versionName = "1.1.2"
        buildConfigField("String", "SITE_ORIGIN", "\"https://phim.lvn123.site\"")
    }

    signingConfigs {
        if (!releaseSigning.isEmpty) {
            create("release") {
                storeFile = file(releaseSigning.getProperty("storeFile"))
                storePassword = releaseSigning.getProperty("storePassword")
                keyAlias = releaseSigning.getProperty("keyAlias")
                keyPassword = releaseSigning.getProperty("keyPassword")
            }
        }
    }

    buildTypes {
        release {
            isMinifyEnabled = false
            if (!releaseSigning.isEmpty) {
                signingConfig = signingConfigs.getByName("release")
            }
        }
    }

    compileOptions {
        sourceCompatibility = JavaVersion.VERSION_17
        targetCompatibility = JavaVersion.VERSION_17
    }

    buildFeatures {
        buildConfig = true
    }
}

dependencies {
    implementation("androidx.core:core-ktx:1.18.0")
    implementation("androidx.activity:activity-ktx:1.13.0")
    implementation("androidx.webkit:webkit:1.18.0")
    implementation("androidx.media3:media3-exoplayer:1.11.1")
    implementation("androidx.media3:media3-exoplayer-hls:1.11.1")
    implementation("androidx.media3:media3-ui:1.11.1")
    testImplementation("junit:junit:4.13.2")
    // android.jar only has stubs of org.json; unit tests parse bridge messages with the real one.
    testImplementation("org.json:json:20260814")
}
