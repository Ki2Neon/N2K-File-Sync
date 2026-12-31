package io.n2k.sync

import android.app.AlertDialog
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.PersistableBundle
import android.os.StatFs
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.webkit.MimeTypeMap
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.FileProvider
import androidx.core.content.IntentCompat
import io.n2k.sync.Notices.CopyState
import org.json.JSONArray
import java.io.File
import java.io.InputStream
import java.util.UUID
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicLong
import java.util.zip.ZipEntry
import java.util.zip.ZipOutputStream

/** Foreground clipboard reads only. No IME or accessibility service. */
internal class ClipboardBridge(private val activity: MainActivity) {
    private val app get() = activity.applicationContext
    private val clipboard by lazy { activity.getSystemService(ClipboardManager::class.java) }
    private val listener = ClipboardManager.OnPrimaryClipChangedListener { capture() }
    private external fun nativeSince(): Long
    private external fun nativeChanged(at: Long)
    private external fun nativeMask(): Int
    private external fun nativeIncluded(mask: Int, name: String, dir: Boolean): Boolean
    private external fun nativeCapture(at: Long, text: String, paths: String, sensitive: Boolean)
    private var listening = false
    private var saving: Incoming? = null
    private val folder = activity.registerForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        if (uri != null) {
            if (nativeSince() == 0L) notice("クリップボードの接続先がない")
            else {
                val document = DocumentsContract.buildDocumentUriUsingTree(uri, DocumentsContract.getTreeDocumentId(uri))
                changed = System.currentTimeMillis()
                nativeChanged(changed)
                submit(changed, "", listOf(document))
            }
        }
    }

    private fun dialog() = AlertDialog.Builder(activity, if (activity.dark)
        android.R.style.Theme_Material_Dialog_Alert else android.R.style.Theme_Material_Light_Dialog_Alert)

    fun sendFolder() {
        if (nativeMask() and FOLDERS == 0) notice("フォルダー送信を許可した機器が未接続")
        else dialog().setTitle("フォルダーを共有")
            .setMessage("選んだフォルダーから、接続中の各機器で許可した種類だけを送る。")
            .setNegativeButton("キャンセル", null)
            .setPositiveButton("フォルダーを選ぶ") { _, _ -> folder.launch(null) }.show()
    }

    private val destination = activity.registerForActivityResult(ActivityResultContracts.OpenDocumentTree()) { uri ->
        val item = saving
        saving = null
        if (uri != null && item != null) worker.execute {
            if (received !== item || !nativeRetained(item.serial)) {
                notice("保存する受信データは期限切れ")
                return@execute
            }
            runCatching {
                val parent = DocumentsContract.buildDocumentUriUsingTree(uri, DocumentsContract.getTreeDocumentId(uri))
                item.files.forEach { saveTree(parent, it) }
            }.onSuccess { activity.runOnUiThread { android.widget.Toast.makeText(app, "受信した項目を保存した", android.widget.Toast.LENGTH_SHORT).show() } }
                .onFailure { notice("保存できなかった項目がある。保存先の権限と空き容量を確認") }
        }
    }

    fun focus(gained: Boolean) {
        if (listening == gained) return
        listening = gained
        focused = gained
        if (!gained) {
            clipboard.removePrimaryClipChangedListener(listener)
            return
        }
        clipboard.addPrimaryClipChangedListener(listener)
        capture()
    }

    private fun notice(text: String) = Notices.message(app, Notices.ERROR, text)

    private fun capture() {
        if (!listening || !activity.hasWindowFocus()) return
        val since = nativeSince()
        if (since == 0L) return
        runCatching {
            val description = clipboard.primaryClipDescription ?: return
            val stamp = description.timestamp
            if (stamp < since || stamp <= lastRead || description.extras?.getBoolean(OWN) == true) return
            lastRead = stamp
            changed = maxOf(changed, stamp)
            nativeChanged(stamp)
            if (description.extras?.getBoolean(SENSITIVE) == true) {
                worker.execute { nativeCapture(stamp, "", "", true) }
                return
            }
            val clip = clipboard.primaryClip ?: return
            if (clip.description.timestamp != stamp || clip.description.extras?.getBoolean(SENSITIVE) == true) return
            if (clip.itemCount !in 1..4096) return
            val items = List(clip.itemCount) { clip.getItemAt(it) }
            val uris = items.mapNotNull { it.uri }
            val text = if (nativeMask() and TEXT == 0) "" else items.mapNotNull { it.text?.toString() }.joinToString("\n")
            submit(stamp, text, uris)
        }.onFailure { notice("クリップボードを読み取れなかった") }
    }

    /** An exported SEND intent is an explicit proposal, not permission for
     * another app to inject data into a trusted machine's clipboard. */
    fun intent(intent: Intent?) {
        if (intent == null || intent.action !in listOf(Intent.ACTION_SEND, Intent.ACTION_SEND_MULTIPLE)) return
        runCatching {
            val uris = if (intent.action == Intent.ACTION_SEND_MULTIPLE) {
                IntentCompat.getParcelableArrayListExtra(intent, Intent.EXTRA_STREAM, Uri::class.java).orEmpty()
            } else listOfNotNull(IntentCompat.getParcelableExtra(intent, Intent.EXTRA_STREAM, Uri::class.java))
            val text = intent.getCharSequenceExtra(Intent.EXTRA_TEXT)?.toString().orEmpty()
            if (uris.size > 4096 || text.length > 8_388_608 || intent.clipData?.description?.extras?.getBoolean(SENSITIVE) == true) {
                Notices.message(app, Notices.EXCLUDED, "機密指定または上限を超えたため送信しなかった")
                return
            }
            if (uris.isEmpty() && text.isEmpty()) return
            dialog().setTitle("クリップボードで送信")
                .setMessage(if (uris.isEmpty()) "接続中の許可した機器にテキストを送る" else
                    "接続中の許可した機器に選択した " + uris.size + " 件を送る")
                .setNegativeButton("キャンセル", null)
                .setPositiveButton("送信") { _, _ ->
                    if (nativeSince() == 0L) notice("クリップボードの接続先がない")
                    else {
                        changed = System.currentTimeMillis()
                        nativeChanged(changed)
                        submit(changed, text, uris)
                    }
                }.show()
        }.onFailure { notice("共有する内容を取得できなかった") }
    }

    private fun submit(stamp: Long, text: String, uris: List<Uri>) {
        val content = uris.filter { it.scheme == "content" }
        val links = uris.filter { it.scheme?.lowercase() in listOf("http", "https") }
        worker.execute {
            val mask = nativeMask()
            if (mask == 0 || stamp < changed || stamp < nativeSince()) return@execute
            runCatching {
                if (content.isNotEmpty()) {
                    if (mask and TEXT.inv() == 0) return@execute
                    val home = scratch(app)
                    try {
                        val budget = Budget(stamp, mask)
                        val files = content.mapNotNull { copy(it, home, 0, budget) }
                        if (files.isNotEmpty() && stamp == changed)
                            nativeCapture(stamp, "", JSONArray(files.map { it.canonicalPath }).toString(), false)
                    } finally {
                        // Native code moves accepted files into its own scoped cache.
                        home.deleteRecursively()
                    }
                } else if (mask and TEXT != 0) {
                    val plain = text.ifEmpty { links.joinToString("\n") }
                    if (plain.isNotEmpty() && plain.length <= 8_388_608) nativeCapture(stamp, plain, "", false)
                }
            }.onFailure {
                if (changed == stamp && nativeMask() != 0) notice("コピーを読み取れなかった。権限と空き容量を確認")
            }
        }
    }

    private class Budget(val stamp: Long, val mask: Int, var entries: Int = 0)

    private fun copy(uri: Uri, parent: File, depth: Int, budget: Budget): File? {
        check(changed == budget.stamp && depth < 128 && ++budget.entries <= 150_000)
        val authority = uri.authority?.substringAfterLast('@')
        check(uri.scheme == "content" && authority != app.packageName + ".clipboard" &&
            authority != ClipboardDocuments.authority(app))
        val resolver = app.contentResolver
        val mime = resolver.getType(uri)
        val extension = MimeTypeMap.getSingleton().getExtensionFromMimeType(mime)
        val raw = resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)?.use {
            if (it.moveToFirst()) it.getString(0) else null
        } ?: ("clip-" + budget.entries + (extension?.let { ".$it" } ?: ""))
        val safe = raw.replace(Regex("""[/\\:*?"<>|\p{Cntrl}]"""), "_").trim().trimEnd('.')
        val directory = mime == DocumentsContract.Document.MIME_TYPE_DIR
        val name = if (!directory && '.' !in safe && extension != null) "$safe.$extension" else safe
        check(name.isNotBlank() && name.toByteArray().size <= 255)
        if (!nativeIncluded(budget.mask, name, directory)) return null
        val file = File(parent, name)
        check(file.canonicalFile.parentFile == parent.canonicalFile && !file.exists())
        if (directory) {
            check(DocumentsContract.isTreeUri(uri) && file.mkdir())
            val id = if (DocumentsContract.isDocumentUri(app, uri)) DocumentsContract.getDocumentId(uri)
                else DocumentsContract.getTreeDocumentId(uri)
            val children = DocumentsContract.buildChildDocumentsUriUsingTree(uri, id)
            checkNotNull(resolver.query(children, arrayOf(DocumentsContract.Document.COLUMN_DOCUMENT_ID), null, null, null)).use {
                while (it.moveToNext()) {
                    val child = DocumentsContract.buildDocumentUriUsingTree(uri, it.getString(0))
                    copy(child, file, depth + 1, budget)
                }
            }
        } else checkNotNull(resolver.openInputStream(uri)).use { source -> write(source, file, budget) }
        return file
    }

    private fun write(source: InputStream, file: File, budget: Budget) {
        check(file.createNewFile())
        // This is temporary data. Reserve space for the app and don't ask
        // Android to evict other apps' caches to accommodate a clipboard.
        val stats = StatFs(file.path)
        file.outputStream().buffered().use { out ->
            val buf = ByteArray(256 * 1024)
            while (true) {
                check(changed == budget.stamp)
                check(nativeMask() and budget.mask == budget.mask)
                val n = source.read(buf)
                if (n < 0) break
                stats.restat(file.path)
                check(n > 0 && stats.availableBytes > n + 16L * 1024 * 1024)
                out.write(buf, 0, n)
            }
        }
    }

    fun save(serial: Long) {
        saving = received?.takeIf { it.serial == serial && it.files.isNotEmpty() && nativeRetained(serial) }
        if (saving == null) notice("保存できるファイルがない")
        else destination.launch(null)
    }

    private fun saveTree(parent: Uri, file: File) {
        val resolver = app.contentResolver
        val mime = if (file.isDirectory) DocumentsContract.Document.MIME_TYPE_DIR
            else MimeTypeMap.getSingleton().getMimeTypeFromExtension(file.extension.lowercase()) ?: "application/octet-stream"
        val child = checkNotNull(DocumentsContract.createDocument(resolver, parent, mime, file.name))
        if (file.isDirectory) checkNotNull(file.listFiles()).forEach { saveTree(child, it) }
        else checkNotNull(resolver.openOutputStream(child)).use { out -> file.inputStream().use { it.copyTo(out) } }
    }

    fun share(serial: Long) {
        val files = received?.takeIf { it.serial == serial && nativeRetained(serial) }?.files.orEmpty()
        if (files.isEmpty()) return
        worker.execute {
            runCatching {
                val items = files.map { if (it.isDirectory) zipped(it, serial) else it }
                val uris = ArrayList(items.map { fileUri(app, it) })
                val intent = Intent(if (uris.size == 1) Intent.ACTION_SEND else Intent.ACTION_SEND_MULTIPLE)
                    .setType(if (uris.size == 1) app.contentResolver.getType(uris.first()) ?: "*/*" else "*/*")
                    .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
                if (uris.size == 1) intent.putExtra(Intent.EXTRA_STREAM, uris.first())
                else intent.putParcelableArrayListExtra(Intent.EXTRA_STREAM, uris)
                intent.clipData = fileClip(app, uris)
                activity.runOnUiThread {
                    if (!nativeRetained(serial)) return@runOnUiThread
                    runCatching {
                        val chooser = Intent.createChooser(intent, "受信した項目を共有").apply {
                            putExtra(Intent.EXTRA_EXCLUDE_COMPONENTS,
                                arrayOf(ComponentName(activity, MainActivity::class.java)))
                        }
                        activity.startActivity(chooser)
                    }.onFailure { notice("共有できるアプリがない") }
                }
            }.onFailure { if (nativeRetained(serial)) notice("共有ファイルを作成できなかった") }
        }
    }

    companion object {
        private const val TEXT = 1
        private const val FOLDERS = 8
        private const val OWN = "io.n2k.sync.RECEIVED"
        private const val SENSITIVE = "android.content.extra.IS_SENSITIVE"
        private val worker = Executors.newSingleThreadExecutor()
        // A long save or ZIP must not hold up newer clipboard deliveries.
        private val delivery = Executors.newSingleThreadExecutor()
        private val main = Handler(Looper.getMainLooper())
        @Volatile private var changed = 0L
        @Volatile private var lastRead = 0L
        @Volatile private var focused = false
        private data class Incoming(val serial: Long, val text: String, val files: List<File>, val folders: Boolean)
        @Volatile private var received: Incoming? = null
        @Volatile private var writeGeneration = 0L
        private val latest = AtomicLong()

        @JvmStatic private external fun nativeCurrent(serial: Long): Boolean
        @JvmStatic private external fun nativeRetained(serial: Long): Boolean

        fun version(): Long = latest.updateAndGet { maxOf(System.currentTimeMillis(), it + 1) }

        fun cache(app: Context) = File(app.cacheDir.canonicalFile, "clipboard")

        private fun scratch(app: Context) = File(cache(app), "n2k-clip-" + UUID.randomUUID().toString().take(16))
            .also { check(it.mkdirs()) }

        private fun fileUri(app: Context, file: File) =
            FileProvider.getUriForFile(app, app.packageName + ".clipboard", file)

        private fun fileClip(app: Context, uris: List<Uri>): ClipData =
            ClipData.newUri(app.contentResolver, "N2K", uris.first()).apply {
                uris.drop(1).forEach { addItem(ClipData.Item(it)) }
            }

        // Only the file worker accesses this list. Retain the original
        // name and put generated ZIPs under the same temporary directory as
        // the receipt, so expiry and cancellation release both copies.
        private val archives = mutableMapOf<File, File>()

        private fun zipped(folder: File, serial: Long): File {
            val root = checkNotNull(folder.parentFile)
            archives.entries.removeAll { !it.value.isFile }
            archives[folder]?.let { return it }
            val stage = File(root, UUID.randomUUID().toString())
            check(stage.mkdir())
            var name = folder.name
            while (name.toByteArray().size > 251) name = name.substring(0, name.offsetByCodePoints(name.length, -1))
            val output = File(stage, "$name.zip")
            try {
                val buffer = ByteArray(256 * 1024)
                val space = StatFs(stage.path)
                ZipOutputStream(output.outputStream().buffered()).use { zip ->
                    folder.walkTopDown().onFail { _, error -> throw error }.forEach { f ->
                        check(received?.serial == serial)
                        val path = f.relativeTo(root).invariantSeparatorsPath
                        zip.putNextEntry(ZipEntry(if (f.isDirectory) "$path/" else path))
                        if (f.isFile) f.inputStream().use { stream ->
                            while (true) {
                                val n = stream.read(buffer)
                                if (n < 0) break
                                space.restat(stage.path)
                                check(received?.serial == serial && space.availableBytes > n + 16L * 1024 * 1024)
                                zip.write(buffer, 0, n)
                            }
                        }
                        zip.closeEntry()
                    }
                }
                check(output.isFile && folder.isDirectory)
                archives[folder] = output
                return output
            } catch (error: Exception) {
                stage.deleteRecursively()
                throw error
            }
        }

        fun apply(app: Context, serial: Long, text: String, paths: String): Boolean {
            if (serial <= 0L || serial < changed || !nativeCurrent(serial)) return false
            val files = if (paths.isEmpty()) emptyList() else JSONArray(paths).let { json ->
                List(json.length()) { File(json.getString(it)) }
            }
            val item = Incoming(serial, text, files, files.any { it.isDirectory })
            main.post {
                if (!nativeCurrent(serial) || serial < changed) return@post
                received?.let { Notices.withdraw(app, it.serial) }
                received = item
                val generation = ++writeGeneration
                if (Notices.autoCopy) publish(app, item, generation, automatic = true, zip = false)
                else Notices.receipt(app, serial, summary(item) + "を受信", item.folders, CopyState.WAITING)
                if (files.isEmpty()) {
                    main.postDelayed({ forget(app, serial) }, 120_000)
                }
            }
            return true
        }

        private fun summary(item: Incoming) = when {
            item.files.isEmpty() -> "テキスト"
            item.folders -> "フォルダーを含む ${item.files.size} 項目"
            else -> "${item.files.size} 項目"
        }

        private fun forget(app: Context, serial: Long) {
            Notices.withdraw(app, serial)
            if (received?.serial == serial) {
                received = null
                writeGeneration++
            }
        }

        fun withdraw(app: Context, serial: Long) {
            main.post { forget(app, serial) }
        }

        fun copyReceived(app: Context, serial: Long, zip: Boolean) {
            main.post {
                val item = received?.takeIf { it.serial == serial && nativeRetained(serial) }
                    ?: return@post
                if (zip && !item.folders) return@post
                publish(app, item, ++writeGeneration, automatic = false, zip = zip)
            }
        }

        private fun documentClip(app: Context, item: Incoming, zip: Boolean): ClipData {
            val files = if (zip) item.files.map { if (it.isDirectory) zipped(it, item.serial) else it } else item.files
            val uris = ClipboardDocuments.publish(app, checkNotNull(item.files.first().parentFile), files)
            val types = files.map(ClipboardDocuments::mime).distinct().toTypedArray()
            // DocumentsUI requires a document URI and a copy operation.
            // A normal FileProvider URI cannot represent a directory.
            return ClipData("N2K", types, ClipData.Item(uris.first())).apply {
                uris.drop(1).forEach { addItem(ClipData.Item(it)) }
            }
        }

        private fun publish(app: Context, item: Incoming, generation: Long, automatic: Boolean, zip: Boolean) {
            fun valid(): Boolean = generation == writeGeneration && received?.serial == item.serial &&
                if (automatic) Notices.autoCopy && item.serial >= changed && nativeCurrent(item.serial)
                else nativeRetained(item.serial)

            // Never do I/O or compress a folder on the activity / service main thread.
            val executor = if (zip) worker else delivery
            executor.execute {
                if (!valid()) return@execute
                val result = runCatching {
                    val clip = if (item.files.isEmpty()) ClipData.newPlainText("N2K", item.text)
                        else documentClip(app, item, zip)
                    clip.description.extras = PersistableBundle().apply {
                        putBoolean(OWN, true)
                        putBoolean(SENSITIVE, true)
                        // "clipper:opType" is used by the system file manager (copy = 1).
                        if (item.files.isNotEmpty()) putInt("clipper:opType", 1)
                    }
                    clip
                }
                main.post {
                    if (!valid()) return@post
                    runCatching {
                        val clip = result.getOrThrow()
                        val clipboard = app.getSystemService(ClipboardManager::class.java)
                        // A background writer cannot inspect another app's clipboard.
                        // Preserve newer local copies whenever the OS lets us see them.
                        if (automatic && focused) {
                            val desc = clipboard.primaryClipDescription
                            if (desc != null && desc.timestamp > item.serial &&
                                desc.extras?.getBoolean(OWN) != true) return@post
                        }
                        if (!valid()) return@post
                        clipboard.setPrimaryClip(clip)
                        val summary = if (zip) "ZIPとしてコピーした" else summary(item) + "をコピーした"
                        Notices.receipt(app, item.serial, summary, item.folders,
                            if (zip) CopyState.ZIP else CopyState.ORIGINAL)
                    }.onFailure {
                        val fallback = if (item.files.isEmpty()) "テキストを受信" else "受信済み · 保存または共有も利用できる"
                        Notices.receipt(app, item.serial, fallback, item.folders, CopyState.WAITING)
                        Notices.message(app, Notices.ERROR, if (zip) "ZIPを作成できなかった。空き容量を確認"
                            else "クリップボードに反映できなかった")
                    }
                }
            }
        }
    }
}
