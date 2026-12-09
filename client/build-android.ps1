# Builds the Android app (debug-signed APK for testing / sideloading).
#   & .\client\build-android.ps1
# Needs: Android Studio (for its Java), the Android SDK + NDK, and the Rust
# Android targets (rustup target add aarch64-linux-android x86_64-linux-android).

param([switch]$Emulator)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
$env:JAVA_HOME = 'C:\Program Files\Android\Android Studio\jbr'
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
$ndk = Get-ChildItem "$env:ANDROID_HOME\ndk" -Directory | Sort-Object Name | Select-Object -Last 1
$env:NDK_HOME = $ndk.FullName

if (-not (Test-Path 'src-tauri\gen\android')) { npx tauri android init --ci }

# The Kotlin sources live in android\; put them in the app. (MainActivity asks
# for Android 17's local-network permission.)
$java = 'src-tauri\gen\android\app\src\main\java\io\github\benmprojects\owndesk'
Copy-Item 'android\KeystorePlugin.kt', 'android\MainActivity.kt' $java -Force

# Android 17 blocks connections to the PC on the local network without this.
$manifest = 'src-tauri\gen\android\app\src\main\AndroidManifest.xml'
if (-not (Select-String -Path $manifest -SimpleMatch 'ACCESS_LOCAL_NETWORK' -Quiet)) {
    $xml = Get-Content $manifest -Raw
    $xml = $xml.Replace('<uses-permission android:name="android.permission.INTERNET" />',
        "<uses-permission android:name=`"android.permission.INTERNET`" />`n    <uses-permission android:name=`"android.permission.ACCESS_LOCAL_NETWORK`" />")
    [IO.File]::WriteAllText((Resolve-Path $manifest), $xml)
}

# Default: an optimised arm64 build for phones (signed with the debug key; see
# gen\android\app\build.gradle.kts). Pass -Emulator for a debug x86_64 build.
if ($Emulator) {
    npx tauri android build --debug --apk --target x86_64
} else {
    npx tauri android build --apk --target aarch64
}
Get-ChildItem 'src-tauri\gen\android\app\build\outputs\apk' -Recurse -Filter *.apk | Select-Object FullName, Length
