# Builds the Android app (debug-signed APK for testing / sideloading).
#   & .\client\build-android.ps1
# Needs: Android Studio (for its Java), the Android SDK + NDK, and the Rust
# Android targets (rustup target add aarch64-linux-android x86_64-linux-android).

param([switch]$Emulator, [switch]$Debug)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
# Use what is already set (a build server sets these); otherwise Android
# Studio's Java and the SDK in its usual place, with the newest NDK there.
if (-not $env:JAVA_HOME) { $env:JAVA_HOME = 'C:\Program Files\Android\Android Studio\jbr' }
if (-not $env:ANDROID_HOME) { $env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk" }
if (-not $env:NDK_HOME) {
    $ndk = Get-ChildItem "$env:ANDROID_HOME\ndk" -Directory | Sort-Object Name | Select-Object -Last 1
    $env:NDK_HOME = $ndk.FullName
}

if (-not (Test-Path 'src-tauri\gen\android')) { npx tauri android init --ci }

# The Kotlin sources and resources live in android\; put them in the app.
# (MainActivity asks for Android 17's local-network permission; HostService
# and ConsentPrompt are the phone host's Android side.)
$java = 'src-tauri\gen\android\app\src\main\java\io\github\benmprojects\owndesk'
Copy-Item 'android\*.kt' $java -Force
Copy-Item 'android\res\*' 'src-tauri\gen\android\app\src\main\res' -Recurse -Force

# Permissions: Android 17 blocks connections on the local network without
# ACCESS_LOCAL_NETWORK (searching the network and waking a PC are plain UDP
# broadcasts, which need nothing more); the phone host needs a foreground service (with its
# notification) and may ask to run unrestricted in the background, and holds
# a Wi-Fi multicast lock so devices searching the network can find it.
# Updates install themselves (Updater.kt): after the first, Android 12 and
# later let them through without asking, given UPDATE_PACKAGES_WITHOUT_USER_ACTION.
$manifest = 'src-tauri\gen\android\app\src\main\AndroidManifest.xml'
$xml = Get-Content $manifest -Raw
$internet = '<uses-permission android:name="android.permission.INTERNET" />'
foreach ($permission in 'ACCESS_LOCAL_NETWORK', 'FOREGROUND_SERVICE', 'FOREGROUND_SERVICE_SPECIAL_USE',
                        'FOREGROUND_SERVICE_MEDIA_PROJECTION', 'FOREGROUND_SERVICE_MICROPHONE',
                        'RECORD_AUDIO', 'POST_NOTIFICATIONS', 'REQUEST_INSTALL_PACKAGES', 'UPDATE_PACKAGES_WITHOUT_USER_ACTION',
                        'REQUEST_IGNORE_BATTERY_OPTIMIZATIONS', 'CHANGE_WIFI_MULTICAST_STATE',
                        'RECEIVE_BOOT_COMPLETED', 'WRITE_SECURE_SETTINGS') {
    $line = "<uses-permission android:name=`"android.permission.$permission`" />"
    if (-not $xml.Contains("android.permission.$permission`"")) { $xml = $xml.Replace($internet, "$internet`n    $line") }
}
if (-not $xml.Contains('.HostService')) {
    $service = @'
        <service
            android:name=".HostService"
            android:exported="false"
            android:foregroundServiceType="specialUse">
            <property
                android:name="android.app.PROPERTY_SPECIAL_USE_FGS_SUBTYPE"
                android:value="Remote access host: keeps this phone reachable by the user's own paired devices" />
        </service>
'@
    $xml = $xml.Replace('</application>', "$service    </application>")
}
# The device key and pairings stay off cloud backup: a restored key could not
# be unlocked on another phone anyway.
if (-not $xml.Contains('android:allowBackup=')) {
    $xml = $xml.Replace('<application', "<application`n        android:allowBackup=`"false`"")
}
# The host's service may also share the screen (smooth video).
$xml = $xml.Replace('android:foregroundServiceType="specialUse">', 'android:foregroundServiceType="specialUse|mediaProjection|microphone">')
$xml = $xml.Replace('android:foregroundServiceType="specialUse|mediaProjection">', 'android:foregroundServiceType="specialUse|mediaProjection|microphone">')
# The Accessibility service (screenshots, taps, typing), the screen-sharing
# prompt and the wake/unlock screen.
if (-not $xml.Contains('.OwnDeskAccessibility')) {
    $more = @'
        <service
            android:name=".OwnDeskAccessibility"
            android:exported="false"
            android:label="OwnDesk"
            android:permission="android.permission.BIND_ACCESSIBILITY_SERVICE">
            <intent-filter>
                <action android:name="android.accessibilityservice.AccessibilityService" />
            </intent-filter>
            <meta-data
                android:name="android.accessibilityservice"
                android:resource="@xml/owndesk_accessibility" />
        </service>
        <activity
            android:name=".ProjectionActivity"
            android:exported="false"
            android:excludeFromRecents="true"
            android:taskAffinity=""
            android:theme="@android:style/Theme.Translucent.NoTitleBar" />
        <activity
            android:name=".WakeActivity"
            android:exported="false"
            android:excludeFromRecents="true"
            android:taskAffinity=""
            android:theme="@android:style/Theme.Translucent.NoTitleBar" />
'@
    $xml = $xml.Replace('</application>', "$more    </application>")
}
# The company lock's device admin (OwnDeskAdmin.kt): no policies, it only
# keeps OwnDesk from being uninstalled while the phone is locked by IT.
if (-not $xml.Contains('.OwnDeskAdmin')) {
    $admin = @'
        <receiver
            android:name=".OwnDeskAdmin"
            android:exported="true"
            android:label="OwnDesk company lock"
            android:permission="android.permission.BIND_DEVICE_ADMIN">
            <meta-data
                android:name="android.app.device_admin"
                android:resource="@xml/owndesk_admin" />
            <intent-filter>
                <action android:name="android.app.action.DEVICE_ADMIN_ENABLED" />
            </intent-filter>
        </receiver>
'@
    $xml = $xml.Replace('</application>', "$admin    </application>")
}
# Where Android sends the result of installing an update (Updater.kt).
if (-not $xml.Contains('.InstallResult')) {
    $result = @'
        <receiver
            android:name=".InstallResult"
            android:exported="false" />
'@
    $xml = $xml.Replace('</application>', "$result    </application>")
}
# Puts the Accessibility service back after an update or a restart, if
# Android switched it off (KeepAccessibility.kt). WRITE_SECURE_SETTINGS is
# only ever granted by hand over adb; without it this does nothing.
if (-not $xml.Contains('.KeepAccessibilityReceiver')) {
    $keep = @'
        <receiver
            android:name=".KeepAccessibilityReceiver"
            android:exported="true">
            <intent-filter>
                <action android:name="android.intent.action.MY_PACKAGE_REPLACED" />
                <action android:name="android.intent.action.BOOT_COMPLETED" />
            </intent-filter>
        </receiver>
'@
    $xml = $xml.Replace('</application>', "$keep    </application>")
}
if (-not $xml.Contains('xmlns:tools=')) {
    $xml = $xml.Replace('<manifest xmlns:android="http://schemas.android.com/apk/res/android"', '<manifest xmlns:android="http://schemas.android.com/apk/res/android" xmlns:tools="http://schemas.android.com/tools"')
}
$xml = $xml.Replace('<uses-permission android:name="android.permission.WRITE_SECURE_SETTINGS" />', '<uses-permission android:name="android.permission.WRITE_SECURE_SETTINGS" tools:ignore="ProtectedPermissions" />')
[IO.File]::WriteAllText((Resolve-Path $manifest), $xml)

# Default: an optimised arm64 build for phones (signed with the debug key; see
# gen\android\app\build.gradle.kts). Pass -Emulator for a debug x86_64 build.
if ($Emulator) {
    npx tauri android build --debug --apk --target x86_64
} elseif ($Debug) {
    # A debug build for a real phone: slower, but its WebView can be inspected.
    npx tauri android build --debug --apk --target aarch64
} else {
    npx tauri android build --apk --target aarch64
}
Get-ChildItem 'src-tauri\gen\android\app\build\outputs\apk' -Recurse -Filter *.apk | Select-Object FullName, Length
