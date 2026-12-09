package io.github.benmprojects.owndesk

// Seals and unseals owndesk's device key with an AES-256-GCM key kept in the
// Android Keystore. The AES key never leaves the Keystore (hardware-backed on
// phones that have a secure element or TEE). Called from Rust (keystore.rs).
//
// Kept here as the source of truth; build-android.ps1 copies it into the
// generated Android project (gen/android/app/src/main/java/io/github/benmprojects/owndesk).

import android.app.Activity
import android.net.Uri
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
}
