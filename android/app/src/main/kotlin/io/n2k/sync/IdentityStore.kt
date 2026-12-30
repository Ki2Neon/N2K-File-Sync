package io.n2k.sync

import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** The wrapping key never leaves Android Keystore. No Activity is required. */
internal object IdentityStore {
    private const val PROVIDER = "AndroidKeyStore"
    private const val ALIAS = "io.n2k.sync.identity.v1"
    private const val IV_BYTES = 12
    private const val TAG_BITS = 128

    private fun key(encrypt: Boolean): SecretKey {
        val store = KeyStore.getInstance(PROVIDER).apply { load(null) }
        if (store.containsAlias(ALIAS)) {
            return checkNotNull(store.getKey(ALIAS, null) as? SecretKey) {
                "Android Keystore の端末鍵を取得できない"
            }
        }
        // Losing a wrapping key is not a request to replace the identity.
        check(encrypt) { "Android Keystore に端末鍵が見つからない" }
        val generator = KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, PROVIDER)
        generator.init(
            KeyGenParameterSpec.Builder(
                ALIAS,
                KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
            )
                .setKeySize(256)
                .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
                .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
                .build()
        )
        return generator.generateKey()
    }

    // Activity and service initialization can race on first launch.
    @Synchronized
    fun transform(input: ByteArray, encrypt: Boolean): ByteArray {
        try {
            val cipher = Cipher.getInstance("AES/GCM/NoPadding")
            if (encrypt) {
                cipher.init(Cipher.ENCRYPT_MODE, key(true))
                check(cipher.iv.size == IV_BYTES)
            } else {
                require(input.size > IV_BYTES + TAG_BITS / 8)
                val spec = GCMParameterSpec(TAG_BITS, input, 0, IV_BYTES)
                cipher.init(Cipher.DECRYPT_MODE, key(false), spec)
            }
            cipher.updateAAD(ALIAS.toByteArray(Charsets.UTF_8))
            return if (encrypt) {
                cipher.iv + cipher.doFinal(input)
            } else {
                cipher.doFinal(input, IV_BYTES, input.size - IV_BYTES)
            }
        } finally {
            if (encrypt) input.fill(0)
        }
    }
}
