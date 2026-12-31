package io.n2k.sync

import android.content.Context
import android.database.Cursor
import android.database.MatrixCursor
import android.net.Uri
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.provider.DocumentsContract.Document
import android.provider.DocumentsContract.Root
import android.provider.DocumentsProvider
import android.webkit.MimeTypeMap
import java.io.File
import java.io.FileNotFoundException
import java.util.UUID

/**
 * Read-only document URIs let DocumentsUI copy a whole subtree. There is no
 * browseable picker root. Only finalized incoming batches are published, never
 * the staging directories used to send files or the application's other data.
 */
class ClipboardDocuments : DocumentsProvider() {
    override fun onCreate() = true

    override fun queryRoots(projection: Array<out String>?): Cursor =
        MatrixCursor(projection ?: arrayOf(Root.COLUMN_ROOT_ID, Root.COLUMN_DOCUMENT_ID,
            Root.COLUMN_TITLE, Root.COLUMN_FLAGS))

    override fun queryDocument(documentId: String, projection: Array<out String>?): Cursor =
        MatrixCursor(projection ?: columns).apply { row(documentId, resolve(documentId)) }

    override fun queryChildDocuments(parentDocumentId: String, projection: Array<out String>?,
                                     sortOrder: String?): Cursor {
        val parent = resolve(parentDocumentId)
        val children = parent.listFiles() ?: throw FileNotFoundException()
        return MatrixCursor(projection ?: columns).apply {
            for (file in children) {
                if (file.canonicalFile == file && (file.isFile || file.isDirectory))
                    row(parentDocumentId + "/" + file.name, file)
            }
        }
    }

    override fun isChildDocument(parentDocumentId: String, documentId: String): Boolean =
        runCatching {
            documentId.startsWith("$parentDocumentId/") && resolve(parentDocumentId).isDirectory &&
                resolve(documentId).exists()
        }.getOrDefault(false)

    override fun getDocumentType(documentId: String) = mime(resolve(documentId))

    override fun openDocument(documentId: String, mode: String, signal: CancellationSignal?): ParcelFileDescriptor {
        if (mode != "r") throw FileNotFoundException()
        signal?.throwIfCanceled()
        val file = resolve(documentId)
        if (!file.isFile) throw FileNotFoundException()
        return ParcelFileDescriptor.open(file, ParcelFileDescriptor.MODE_READ_ONLY)
    }

    private fun MatrixCursor.row(id: String, file: File) {
        val row = newRow()
        columnNames.forEach { key ->
            row.add(when (key) {
                Document.COLUMN_DOCUMENT_ID -> id
                Document.COLUMN_DISPLAY_NAME -> file.name
                Document.COLUMN_MIME_TYPE -> mime(file)
                Document.COLUMN_SIZE -> if (file.isFile) file.length() else null
                Document.COLUMN_LAST_MODIFIED -> file.lastModified()
                Document.COLUMN_FLAGS -> 0
                else -> null
            })
        }
    }

    private fun resolve(id: String): File {
        val app = checkNotNull(context)
        val token = id.substringBefore('/')
        if (token.length != 36 || token == id) throw FileNotFoundException()
        val path = id.substringAfter('/')
        if (path.split('/').any { it.isEmpty() || it == "." || it == ".." || '\u0000' in it })
            throw FileNotFoundException()
        val root = batch(app, grants(app).getString(token, null)) ?: throw FileNotFoundException()
        val file = File(root, path)
        if (file.canonicalFile != file || !file.toPath().startsWith(root.toPath()) ||
            !(file.isFile || file.isDirectory)) throw FileNotFoundException()
        return file
    }

    companion object {
        private val columns = arrayOf(Document.COLUMN_DOCUMENT_ID, Document.COLUMN_DISPLAY_NAME,
            Document.COLUMN_MIME_TYPE, Document.COLUMN_FLAGS, Document.COLUMN_SIZE, Document.COLUMN_LAST_MODIFIED)
        private val directory = Regex("n2k-clip-[A-Za-z0-9-]{16}")
        private const val TTL_MS = 24 * 60 * 60 * 1000L
        private const val MAX_BATCHES = 4

        fun authority(app: Context) = app.packageName + ".receipts"

        fun mime(file: File): String = if (file.isDirectory) Document.MIME_TYPE_DIR
            else MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase())
                ?: "application/octet-stream"

        // Keep only opaque, app-generated directory names and expiry. The
        // provider can be restarted by the OS after the window has closed.
        private fun grants(app: Context) = app.getSharedPreferences("clip_batches", Context.MODE_PRIVATE)

        private fun batch(app: Context, value: String?): File? {
            val name = value?.substringAfter(':') ?: return null
            val until = value.substringBefore(':').toLongOrNull() ?: return null
            if (until <= System.currentTimeMillis() || !directory.matches(name)) return null
            return File(ClipboardBridge.cache(app), name).takeIf { it.canonicalFile == it && it.isDirectory }
        }

        @Synchronized
        fun publish(app: Context, root: File, files: List<File>): List<Uri> {
            check(root.parentFile == ClipboardBridge.cache(app) && directory.matches(root.name)
                && root.canonicalFile == root && root.isDirectory && files.isNotEmpty())
            val paths = files.map {
                check(it.canonicalFile == it && it.toPath().startsWith(root.toPath()) &&
                    it != root && (it.isFile || it.isDirectory))
                it.relativeTo(root).invariantSeparatorsPath
            }
            val prefs = grants(app)
            val existing = prefs.all.mapNotNull { (id, raw) ->
                val value = raw as? String ?: return@mapNotNull null
                val dir = batch(app, value) ?: return@mapNotNull null
                Triple(id, dir, value.substringBefore(':').toLong())
            }.sortedByDescending { it.third }
            val token = existing.firstOrNull { it.second == root }?.first ?: run {
                val key = UUID.randomUUID().toString()
                val keep = existing.take(MAX_BATCHES - 1).map { it.first }
                // The KTX edit helper discards commit()'s success flag.
                // Never hand out URIs that could not be persisted.
                @android.annotation.SuppressLint("UseKtx")
                val edit = prefs.edit()
                prefs.all.keys.filterNot { it in keep }.forEach { edit.remove(it) }
                check(edit.putString(key, (System.currentTimeMillis() + TTL_MS).toString() + ":" + root.name).commit())
                key
            }
            return paths.map { DocumentsContract.buildDocumentUri(authority(app), "$token/$it") }
        }
    }
}
