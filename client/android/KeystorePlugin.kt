package io.github.benmprojects.owndesk

// Seals and unseals owndesk's device key with an AES-256-GCM key kept in the
// Android Keystore. The AES key never leaves the Keystore (hardware-backed on
// phones that have a secure element or TEE). Called from Rust (keystore.rs).
//
// Kept here as the source of truth; build-android.ps1 copies it into the
// generated Android project (gen/android/app/src/main/java/io/github/benmprojects/owndesk).

import android.app.Activity
import android.Manifest
import android.content.Intent
import android.content.pm.PackageManager
import android.net.Uri
import android.os.Build
import android.os.PowerManager
import android.provider.Settings
import org.json.JSONObject
import android.provider.OpenableColumns
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.util.Base64
import app.tauri.annotation.Command
import app.tauri.annotation.InvokeArg
import app.tauri.annotation.TauriPlugin
import app.tauri.plugin.Invoke
import app.tauri.plugin.JSObject
import app.tauri.plugin.Plugin
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

@InvokeArg
class KeystoreData {
    lateinit var data: String
}

@TauriPlugin
class KeystorePlugin(private val activity: Activity) : Plugin(activity) {
    private val alias = "owndesk-device-key"
    private val flags = Base64.URL_SAFE or Base64.NO_PADDING or Base64.NO_WRAP

    private fun key(): SecretKey {
        val store = KeyStore.getInstance("AndroidKeyStore").apply { load(null) }
        (store.getKey(alias, null) as? SecretKey)?.let { return it }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, "AndroidKeyStore")
        generator.init(
            KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .build()
        )
        return generator.generateKey()
    }

    private fun reply(invoke: Invoke, bytes: ByteArray) {
        val ret = JSObject()
        ret.put("data", Base64.encodeToString(bytes, flags))
        invoke.resolve(ret)
    }

    @Command
    fun wrap(invoke: Invoke) {
        try {
            val plain = Base64.decode(invoke.parseArgs(KeystoreData::class.java).data, flags)
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.ENCRYPT_MODE, key())
            reply(invoke, cipher.iv + cipher.doFinal(plain))
        } catch (e: Exception) {
            invoke.reject(e.message ?: "could not seal the key")
        }
    }

    @Command
    fun unwrap(invoke: Invoke) {
        try {
            val sealed = Base64.decode(invoke.parseArgs(KeystoreData::class.java).data, flags)
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            cipher.init(Cipher.DECRYPT_MODE, key(), GCMParameterSpec(128, sealed, 0, 12))
            reply(invoke, cipher.doFinal(sealed, 12, sealed.size - 12))
        } catch (e: Exception) {
            invoke.reject(e.message ?: "could not unseal the key")
        }
    }

    // Not about keys: the display name of a file chosen in the file picker
    // (a content:// address has no name in it). Used when sending files.
    @Command
    fun fileName(invoke: Invoke) {
        try {
            val uri = Uri.parse(invoke.parseArgs(KeystoreData::class.java).data)
            var name = uri.lastPathSegment ?: "file"
            activity.contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use { c ->
                if (c.moveToFirst() && !c.isNull(0)) name = c.getString(0)
            }
            val ret = JSObject()
            ret.put("data", name)
            invoke.resolve(ret)
        } catch (e: Exception) {
            invoke.reject(e.message ?: "could not read the file's name")
        }
    }

    // Not about keys either: light or dark system bars to match the page.
    // The bars are see-through; the app's own view shows behind them.
    @Command
    fun systemBars(invoke: Invoke) {
        val dark = invoke.parseArgs(KeystoreData::class.java).data == "dark"
        activity.runOnUiThread {
            MainActivity.paintBars(activity, dark)
            invoke.resolve(JSObject())
        }
    }

    // The clipboard, while the app is in front: whether what was copied is
    // marked as a password or the like, and copying text with that mark.
    @Command
    fun copiedPrivate(invoke: Invoke) {
        activity.runOnUiThread { reply(invoke, if (Files.clipboardIsPrivate(activity)) "yes" else "no") }
    }

    @Command
    fun copyPrivate(invoke: Invoke) {
        val text = invoke.parseArgs(KeystoreData::class.java).data
        activity.runOnUiThread {
            try {
                Files.putOnClipboard(activity, text, private = true)
                reply(invoke, "ok")
            } catch (e: Exception) {
                invoke.reject("the phone couldn't take that on its clipboard: ${e.javaClass.simpleName}")
            }
        }
    }

    // ── the phone host (phonehost/ in the Rust code) ──────────────────────────

    private fun reply(invoke: Invoke, text: String) {
        val ret = JSObject()
        ret.put("data", text)
        invoke.resolve(ret)
    }

    // Android's version, as its API level (30 is Android 11).
    @Command
    fun sdk(invoke: Invoke) {
        reply(invoke, Build.VERSION.SDK_INT.toString())
    }

    // The phone's own name (Settings > About phone), else maker and model.
    @Command
    fun deviceInfo(invoke: Invoke) {
        fun usable(name: String?) = name?.trim()?.takeIf { it.isNotEmpty() && !it.equals("error", true) && !it.equals("unknown", true) }
        val resolver = activity.contentResolver
        val own = usable(try { Settings.Global.getString(resolver, Settings.Global.DEVICE_NAME) } catch (_: Exception) { null })
            ?: usable(try { Settings.System.getString(resolver, "device_name") } catch (_: Exception) { null })
            ?: usable(try { Settings.Secure.getString(resolver, "bluetooth_name") } catch (_: Exception) { null })
        val model = Build.MANUFACTURER.replaceFirstChar { it.uppercase() } + " " + Build.MODEL
        reply(invoke, own ?: model)
    }

    // The phone's IPv4 addresses, by network (wlan0 for Wi-Fi, tun0 for a VPN
    // such as Tailscale): a JSON list of {name, ip}.
    @Command
    fun addresses(invoke: Invoke) {
        val list = org.json.JSONArray()
        try {
            for (nic in java.net.NetworkInterface.getNetworkInterfaces()) {
                if (!nic.isUp || nic.isLoopback) continue
                for (address in nic.inetAddresses) {
                    if (address is java.net.Inet4Address) {
                        list.put(JSONObject().put("name", nic.name).put("ip", address.hostAddress))
                    }
                }
            }
        } catch (_: Exception) {}
        reply(invoke, list.toString())
    }

    // Starts (or updates) and stops the foreground service that keeps the
    // app alive while the host is on.
    @Command
    fun hostService(invoke: Invoke) {
        val args = JSONObject(invoke.parseArgs(KeystoreData::class.java).data)
        activity.runOnUiThread {
            try {
                if (args.optBoolean("on")) {
                    if (Build.VERSION.SDK_INT >= 33 &&
                        activity.checkSelfPermission(Manifest.permission.POST_NOTIFICATIONS) != PackageManager.PERMISSION_GRANTED) {
                        activity.requestPermissions(arrayOf(Manifest.permission.POST_NOTIFICATIONS), 4712)
                    }
                    HostService.start(activity, args.optString("text"))
                } else {
                    HostService.stop(activity)
                }
                reply(invoke, "ok")
            } catch (e: Exception) {
                invoke.reject(e.message ?: "could not start the background service")
            }
        }
    }

    // Asks the person holding the phone to allow a device; answers "allow",
    // "deny" or "timeout".
    @Command
    fun askConsent(invoke: Invoke) {
        val args = JSONObject(invoke.parseArgs(KeystoreData::class.java).data)
        activity.runOnUiThread {
            ConsentPrompt.ask(activity, args.optString("device"), args.optBoolean("control"), args.optInt("timeout", 30)) {
                reply(invoke, it)
            }
        }
    }

    // Whether Android may stop OwnDesk in the background to save battery
    // ("restricted") or not ("unrestricted").
    @Command
    fun batteryStatus(invoke: Invoke) {
        val power = activity.getSystemService(PowerManager::class.java)
        reply(invoke, if (power.isIgnoringBatteryOptimizations(activity.packageName)) "unrestricted" else "restricted")
    }

    // Asks Android to let OwnDesk run in the background (a system prompt).
    @Command
    fun askBattery(invoke: Invoke) {
        activity.runOnUiThread {
            try {
                activity.startActivity(
                    Intent(Settings.ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS, Uri.parse("package:" + activity.packageName))
                )
                reply(invoke, "asked")
            } catch (e: Exception) {
                activity.startActivity(Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS))
                reply(invoke, "settings")
            }
        }
    }

    // The local link to the Rust side for video and input (Bridge.kt).
    @Command
    fun bridgeConnect(invoke: Invoke) {
        val args = JSONObject(invoke.parseArgs(KeystoreData::class.java).data)
        Bridge.connect(activity, args.getInt("port"), args.getString("token"))
        reply(invoke, "ok")
    }

    // Opens the settings page the This phone page points to.
    @Command
    fun openSettings(invoke: Invoke) {
        val which = invoke.parseArgs(KeystoreData::class.java).data
        activity.runOnUiThread {
            try {
                val intent = when (which) {
                    "accessibility" -> Intent(Settings.ACTION_ACCESSIBILITY_SETTINGS)
                    else -> Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, Uri.parse("package:" + activity.packageName))
                }
                activity.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
                reply(invoke, "ok")
            } catch (e: Exception) {
                invoke.reject(e.message ?: "could not open settings")
            }
        }
    }

    // The company lock's device admin: "on" shows Android's prompt, "off"
    // lets go of it, "status" says "active" or "inactive".
    @Command
    fun deviceAdmin(invoke: Invoke) {
        val what = invoke.parseArgs(KeystoreData::class.java).data
        activity.runOnUiThread {
            try {
                when (what) {
                    "on" -> OwnDeskAdmin.ask(activity)
                    "off" -> OwnDeskAdmin.release(activity)
                }
                reply(invoke, if (OwnDeskAdmin.active(activity)) "active" else "inactive")
            } catch (e: Exception) {
                invoke.reject(e.message ?: "device admin")
            }
        }
    }

    // What the This phone page shows about the picture and control.
    @Command
    fun phoneState(invoke: Invoke) {
        reply(invoke, PhoneState.read(activity).put("sound", AudioCapture.allowed(activity)).toString())
    }

    // Asks for permission to capture the phone's sound (Android's prompt).
    @Command
    fun askSound(invoke: Invoke) {
        activity.runOnUiThread {
            activity.requestPermissions(arrayOf(Manifest.permission.RECORD_AUDIO), 4714)
            reply(invoke, "asked")
        }
    }

    // Updates (update.rs): installs a downloaded, verified APK through a
    // PackageInstaller session, as an app store does (Updater.kt says why).
    // The first time, Android wants OwnDesk allowed as a source of app installs.
    @Command
    fun installApk(invoke: Invoke) {
        val path = invoke.parseArgs(KeystoreData::class.java).data
        if (!activity.packageManager.canRequestPackageInstalls()) {
            activity.runOnUiThread {
                activity.startActivity(
                    Intent(Settings.ACTION_MANAGE_UNKNOWN_APP_SOURCES, Uri.parse("package:" + activity.packageName))
                )
                reply(invoke, "allow")
            }
            return
        }
        // Copying the APK into the session takes a moment: not on the UI thread.
        Thread {
            try {
                Updater.install(activity, path)
                reply(invoke, "started")
            } catch (e: Exception) {
                invoke.reject(e.message ?: "could not start the installer")
            }
        }.start()
    }
}
