package app.ember.bench

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import android.security.keystore.StrongBoxUnavailableException
import java.io.File
import java.io.FileOutputStream
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Keystore-encrypted secret vault (manual AES-256-GCM; no deprecated
 * EncryptedSharedPreferences). One file per slot under
 * noBackupFilesDir/secrets/, one Keystore alias per slot, AAD binds
 * each blob to app+slot+format version. Called only from the
 * :player process via Bridge; plaintext is wiped after use.
 *
 * Slots: "server" (Nuvio server config), "session" (tokens),
 * "tmdb"/"mdblist"/"omdb" (owner-entered API keys), "prefs" (kept
 * here for one storage path). Passwords and PINs are never stored.
 *
 * Failure (missing key/file, bad tag, invalidated key) returns
 * "absent" and deletes the blob: re-login / re-enter, never crash.
 */
object SecureStore {
    private const val MAGIC = "EMB1"
    private const val VERSION: Byte = 1
    private val locks = HashMap<String, Any>()

    private fun lockFor(slot: String): Any =
        synchronized(locks) { locks.getOrPut(slot) { Any() } }

    private fun dir(context: Context): File =
        File(context.noBackupFilesDir, "secrets").apply { mkdirs() }

    private val allowedSlots = setOf("server", "session", "tmdb", "prefs", "mdblist", "omdb", "iptv")

    private fun file(context: Context, slot: String): File {
        require(slot in allowedSlots) { "unknown slot" }
        return File(dir(context), "$slot.v1")
    }

    private fun alias(slot: String): String = "ember.$slot.v1"

    private fun aad(slot: String): ByteArray =
        "app.ember.player/$slot/v1".toByteArray(Charsets.UTF_8)

    private fun keyStore(): KeyStore =
        KeyStore.getInstance("AndroidKeyStore").apply { load(null) }

    private fun getOrCreateKey(slot: String): SecretKey {
        val ks = keyStore()
        (ks.getEntry(alias(slot), null) as? KeyStore.SecretKeyEntry)?.let {
            return it.secretKey
        }
        fun generate(strongBox: Boolean): SecretKey {
            val spec = KeyGenParameterSpec.Builder(
                alias(slot),
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
            )
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .setKeySize(256)
                .setRandomizedEncryptionRequired(true)
                .setUserAuthenticationRequired(false)
                .apply { if (strongBox) setIsStrongBoxBacked(true) }
                .build()
            val generator = KeyGenerator.getInstance(
                KeyProperties.KEY_ALGORITHM_AES,
                "AndroidKeyStore",
            )
            generator.init(spec)
            return generator.generateKey()
        }
        return try {
            generate(strongBox = true)
        } catch (e: Exception) {
            // Any StrongBox provider failure: drop partial alias, retry.
            Breadcrumbs.mark("secure-store-strongbox-unavailable")
            try {
                val ks2 = keyStore()
                if (ks2.containsAlias(alias(slot))) ks2.deleteEntry(alias(slot))
            } catch (_: Exception) {
            }
            generate(strongBox = false)
        }
    }

    fun put(context: Context, slot: String, plaintext: ByteArray): Boolean =
        synchronized(lockFor(slot)) {
            try {
                val cipher = Cipher.getInstance("AES/GCM/NoPadding")
                cipher.init(Cipher.ENCRYPT_MODE, getOrCreateKey(slot))
                cipher.updateAAD(aad(slot))
                val iv = cipher.iv
                val ciphertext = cipher.doFinal(plaintext)
                val blob = MAGIC.toByteArray(Charsets.US_ASCII) +
                    byteArrayOf(VERSION, iv.size.toByte()) + iv + ciphertext
                val target = file(context, slot)
                val tmp = File(target.parentFile, "$slot.tmp")
                FileOutputStream(tmp).use { out ->
                    out.write(blob)
                    out.flush()
                    out.fd.sync()
                }
                if (!tmp.renameTo(target)) {
                    tmp.delete()
                    return@synchronized false
                }
                // Fsync parent dir so power loss cannot resurrect the
                // previous blob.
                try {
                    java.io.RandomAccessFile(dir(context), "r").use {
                        it.fd.sync()
                    }
                } catch (_: Exception) {
                }
                true
            } catch (_: Exception) {
                Breadcrumbs.mark("secure-store-$slot-write-failed")
                false
            } finally {
                plaintext.fill(0)
            }
        }

    fun get(context: Context, slot: String): ByteArray? =
        synchronized(lockFor(slot)) {
            try {
                val target = file(context, slot)
                if (!target.exists()) return@synchronized null
                val blob = target.readBytes()
                val header = MAGIC.length + 2
                if (blob.size <= header ||
                    String(blob, 0, MAGIC.length, Charsets.US_ASCII) != MAGIC ||
                    blob[MAGIC.length] != VERSION
                ) {
                    deleteLocked(context, slot)
                    return@synchronized null
                }
                val ivLen = blob[MAGIC.length + 1].toInt()
                if (ivLen <= 0 || blob.size <= header + ivLen) {
                    deleteLocked(context, slot)
                    return@synchronized null
                }
                val iv = blob.copyOfRange(header, header + ivLen)
                val ciphertext = blob.copyOfRange(header + ivLen, blob.size)
                val ks = keyStore()
                val key = (ks.getEntry(alias(slot), null)
                    as? KeyStore.SecretKeyEntry)?.secretKey
                    ?: run {
                        deleteLocked(context, slot)
                        return@synchronized null
                    }
                val cipher = Cipher.getInstance("AES/GCM/NoPadding")
                cipher.init(
                    Cipher.DECRYPT_MODE,
                    key,
                    GCMParameterSpec(128, iv),
                )
                cipher.updateAAD(aad(slot))
                cipher.doFinal(ciphertext)
            } catch (e: javax.crypto.AEADBadTagException) {
                // Definitive corruption/wrong key: crypto-shred.
                Breadcrumbs.mark("secure-store-$slot-unreadable")
                deleteLocked(context, slot)
                null
            } catch (_: Exception) {
                // Transient IO/Keystore failure: keep the blob, retry
                // next launch instead of forcing re-login.
                Breadcrumbs.mark("secure-store-$slot-transient-failure")
                null
            }
        }

    fun delete(context: Context, slot: String) {
        synchronized(lockFor(slot)) { deleteLocked(context, slot) }
    }

    /** Crypto-shredding: blob and its Keystore alias both go. */
    private fun deleteLocked(context: Context, slot: String) {
        try {
            file(context, slot).delete()
        } catch (_: Exception) {
        }
        try {
            val ks = keyStore()
            if (ks.containsAlias(alias(slot))) ks.deleteEntry(alias(slot))
        } catch (_: Exception) {
        }
    }
}
