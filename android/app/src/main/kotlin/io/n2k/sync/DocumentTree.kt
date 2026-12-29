package io.n2k.sync

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.os.Environment
import android.os.storage.StorageManager
import android.provider.DocumentsContract as Docs
import android.provider.DocumentsContract.Document as Doc
import android.system.Os
import android.system.OsConstants
import android.system.StructStat
import android.util.AtomicFile
import org.json.JSONObject
import java.io.File
import java.io.FileNotFoundException
import java.security.MessageDigest
import java.util.UUID

/**
 * One local Storage Access Framework grant for one sync session. Rust owns the
 * file descriptors. Data never goes through a JSON string or the WebView.
 * Use IDs returned by the provider, never a path supplied by the network.
 */
class DocumentTree(context: Context, private val tree: Uri, private val readOnly: Boolean = false) {
    private val resolver = context.contentResolver
    private val storage = context.getSystemService(StorageManager::class.java)
    private val rootId = documentId(tree)
    private val dirs = mutableMapOf("" to rootId)
    private val files = mutableMapOf<String, String>()
    private val ids = mutableSetOf(rootId)
    private val listed = mutableSetOf<String>()
    private val pending = mutableMapOf<String, Pending>()
    private var lastRead: Pair<String, StructStat>? = null
    private val journal = AtomicFile(File(context.noBackupFilesDir, "replace-" +
        MessageDigest.getInstance("SHA-256").digest(tree.toString().toByteArray())
            .joinToString("") { "%02x".format(it) } + ".json"))

    private data class Node(val id: String, val name: String, val dir: Boolean, val flags: Int)
    private data class Pending(val parent: String, val node: Node, val stat: StructStat)

    companion object {
        const val STORAGE = "com.android.externalstorage.documents"
        // A background inventory may open a second handle to the same tree.
        // Do not recover its journal during an active replacement.
        private val replacementLock = Any()
        private const val MAX_ITEMS = 150_000
        private const val MAX_NAMES = 24 * 1024 * 1024
        private val projection = arrayOf(
            Doc.COLUMN_DOCUMENT_ID, Doc.COLUMN_DISPLAY_NAME, Doc.COLUMN_MIME_TYPE, Doc.COLUMN_FLAGS
        )
        private val metadataProjection = projection + arrayOf(Doc.COLUMN_SIZE, Doc.COLUMN_LAST_MODIFIED)
        private val ruleColumns = arrayOf(Doc.COLUMN_DISPLAY_NAME, Doc.COLUMN_MIME_TYPE)

        // The Android local provider returns seekable files, unique names and
        // collision-safe renames. Cloud providers may return pipes or duplicate names.
        fun checkUri(tree: Uri) {
            require(tree.scheme == ContentResolver.SCHEME_CONTENT && tree.authority == STORAGE &&
                Docs.isTreeUri(tree) && tree.pathSegments.size == 2) {
                "端末の内部ストレージまたは SD カードからフォルダーを選ぶ。"
            }
            val id = Docs.getTreeDocumentId(tree)
            val location = id.substringAfter(':', "")
            val parts = location.split('/')
            val protectedAndroid = parts.first().equals("Android", true) &&
                !parts.getOrNull(1).equals("media", true)
            require(!location.equals("Download", true) && !protectedAndroid &&
                parts.none { it.isEmpty() || it == "." || it == ".." || it.any(Char::isISOControl) }) {
                "Documents や Download の中に同期用フォルダーを作成して選ぶ。"
            }
        }

        // A normal picker grant and a document within a grant are different
        // objects. Only the inbox can narrow a picker grant to a child root.
        // File enumeration and monitoring must start at that child.
        fun permissionUri(tree: Uri): Uri {
            if (tree.pathSegments.size == 2) {
                checkUri(tree)
                return tree
            }
            require(Docs.isTreeUri(tree) && tree.pathSegments.size == 4) {
                "保存先のフォルダーを指定し直す。"
            }
            val base = Docs.getTreeDocumentId(tree)
            val permission = Docs.buildTreeDocumentUri(STORAGE, base)
            val id = Docs.getDocumentId(tree)
            require((base == SharedInbox.DOCUMENTS || base == SharedInbox.ROOT) &&
                tree == Docs.buildDocumentUriUsingTree(permission, id) &&
                (id == SharedInbox.ROOT || id.startsWith(SharedInbox.ROOT + "/") &&
                    SharedInbox.validChild(id.removePrefix(SharedInbox.ROOT + "/")))) {
                "N2K の保存先の範囲外。"
            }
            return permission
        }

        fun documentId(tree: Uri): String {
            val grant = permissionUri(tree)
            return if (grant == tree) Docs.getTreeDocumentId(tree) else Docs.getDocumentId(tree)
        }

        private fun node(cursor: android.database.Cursor): Node {
            val flags = cursor.getInt(3)
            check(flags and (Doc.FLAG_VIRTUAL_DOCUMENT or Doc.FLAG_PARTIAL) == 0) {
                "仮想ファイルやダウンロード中の項目は同期できない。"
            }
            val name = checkNotNull(cursor.getString(1))
            check(name.isNotEmpty() && '/' !in name && name != "." && name != ".." &&
                name.none { it.isISOControl() }) { "項目名を確認できない。" }
            return Node(checkNotNull(cursor.getString(0)), name,
                checkNotNull(cursor.getString(2)) == Doc.MIME_TYPE_DIR, flags)
        }

        private fun inspect(resolver: ContentResolver, uri: Uri): Node {
            val cursor = resolver.query(uri, projection, null, null, null)
                ?: throw FileNotFoundException("選択した場所を開けない。")
            return cursor.use {
                check(it.moveToFirst()) { "項目が見つからない。" }
                val item = node(it)
                check(!it.moveToNext() && item.id == Docs.getDocumentId(uri)) { "項目を特定できない。" }
                item
            }
        }

        fun label(resolver: ContentResolver, tree: Uri): String {
            val grant = permissionUri(tree)
            check(resolver.persistedUriPermissions.any {
                it.uri == grant && it.isReadPermission && it.isWritePermission
            }) { "アクセスの許可がない。保存先を指定し直す。" }
            val id = documentId(tree)
            val root = inspect(resolver, Docs.buildDocumentUriUsingTree(tree, id))
            check(root.dir && root.flags and Doc.FLAG_DIR_SUPPORTS_CREATE != 0) {
                "書き込みが可能なフォルダーを選ぶ。"
            }
            val volume = id.substringBefore(':').let { if (it == "primary") "内部ストレージ" else it }
            val path = id.substringAfter(':')
            check(path.substringAfterLast('/') == root.name) { "フォルダー名が変わった。選択し直す。" }
            return "$volume/$path"
        }
    }

    init {
        label(resolver, tree)
        // Only the transfer owns its replacement journal. Registration may
        // validate another destination in this tree while a write is pending.
        if (!readOnly) synchronized(replacementLock) { recover() }
    }

    private fun uri(id: String): Uri = Docs.buildDocumentUriUsingTree(tree, id)
    // A partial scan or a transfer from a cached manifest may visit a nested
    // folder first. Walk from the granted root and use only returned child IDs.
    private fun directory(parent: String): String {
        dirs[parent]?.let { return it }
        var prefix = ""
        for (name in parent.split('/')) {
            val path = child(prefix, name)
            if (path !in dirs) listChildren(prefix) { _, _ -> }
            check(path in dirs) { "指定されたフォルダーを開けない。" }
            prefix = path
        }
        return checkNotNull(dirs[parent])
    }
    private fun child(parent: String, name: String) = if (parent.isEmpty()) name else "$parent/$name"

    private inline fun queryChildren(parentId: String, columns: Array<String>, each: (android.database.Cursor) -> Unit) {
        val children = Docs.buildChildDocumentsUriUsingTree(tree, parentId)
        val cursor = resolver.query(children, columns, null, null, null)
            ?: throw FileNotFoundException("フォルダー内を確認できない。")
        cursor.use {
            check(it.count <= MAX_ITEMS && !it.extras.getBoolean(Docs.EXTRA_LOADING) &&
                it.extras.getString(Docs.EXTRA_ERROR) == null) { "フォルダー内の全項目を取得できない。" }
            var count = 0
            while (it.moveToNext()) {
                each(it)
                count++
            }
            check(count == it.count) { "フォルダー内の一覧が途中で変わった。" }
        }
    }

    private fun children(parentId: String, each: (Node) -> Unit) {
        queryChildren(parentId, projection) { each(node(it)) }
    }

    // Query only names and types in an already granted, previously enumerated
    // directory. Do not add duplicate child IDs to the transfer's lookup maps.
    fun hasGitignore(parent: String): Boolean {
        queryChildren(directory(parent), ruleColumns) {
            if (checkNotNull(it.getString(0)) == ".gitignore" && it.getString(1) != Doc.MIME_TYPE_DIR) return true
        }
        return false
    }

    // Re-reading a folder is valid. Repeated names within one query, IDs
    // shared by distinct paths and changes of identity still abort this pass.
    private fun listChildren(parent: String, metadata: Boolean = false,
                             each: (Node, android.database.Cursor) -> Unit) {
        var bytes = 0
        val seen = hashSetOf<String>()
        queryChildren(directory(parent), if (metadata) metadataProjection else projection) { cursor ->
            val entry = node(cursor)
            val path = child(parent, entry.name)
            bytes += path.toByteArray().size
            check(bytes <= MAX_NAMES) { "ファイル一覧の上限を超えた。" }
            val index = if (entry.dir) dirs else files
            val previous = index[path]
            check(entry.id.isNotEmpty() && seen.add(entry.name) &&
                (previous == entry.id || (path !in dirs && path !in files && ids.add(entry.id)))) {
                "重複する項目が見つかった。"
            }
            check(ids.size <= MAX_ITEMS + 1) { "ファイル一覧の上限を超えた。" }
            index[path] = entry.id
            each(entry, cursor)
        }
        listed.add(parent)
    }

    private fun ensureListed(parent: String) {
        if (parent !in listed) listChildren(parent) { _, _ -> }
    }

    fun entries(parent: String): String = listing(parent, false)
    fun metadataEntries(parent: String): String = listing(parent, true)

    private fun listing(parent: String, metadata: Boolean): String {
        val result = StringBuilder("[")
        var idBudget = MAX_NAMES
        listChildren(parent, metadata) { entry, cursor ->
            if (result.length > 1) result.append(',')
            result.append('[').append(JSONObject.quote(entry.name)).append(',').append(entry.dir)
            if (metadata) {
                val size = if (entry.dir || cursor.isNull(4)) -1L else cursor.getLong(4)
                val millis = if (entry.dir || cursor.isNull(5)) 0L else cursor.getLong(5)
                val bytes = entry.id.toByteArray().size
                if (size >= 0 && millis in 1L..(Long.MAX_VALUE / 1_000_000L) &&
                    bytes <= 4096 && bytes <= idBudget) {
                    idBudget -= bytes
                    result.append(",[").append(size).append(',').append(millis * 1_000_000L)
                        .append(',').append(JSONObject.quote(entry.id)).append(']')
                } else {
                    result.append(",null")
                }
            }
            result.append(']')
        }
        return result.append(']').toString()
    }

    private fun create(parent: String, name: String, directory: Boolean): Node {
        check(!readOnly) { "保存先の確認中は書き込めない。" }
        val mime = if (directory) Doc.MIME_TYPE_DIR else "application/octet-stream"
        val created = Docs.createDocument(resolver, uri(directory(parent)), mime, name)
            ?: throw FileNotFoundException("項目を作成できない。")
        val item = inspect(resolver, created)
        check(item.dir == directory && item.name == name && ids.add(item.id)) {
            "同じ名前の項目があるか、Android が名前を変更した。"
        }
        return item
    }

    fun createDirectory(path: String) {
        val parent = path.substringBeforeLast('/', "")
        ensureListed(parent)
        check(path !in files && path !in dirs) { "同名の項目がある。" }
        val item = create(parent, path.substringAfterLast('/'), true)
        dirs[path] = item.id
    }

    // The local provider's deleteDocument can delete a whole subtree. Authorize
    // a native empty-directory operation only for this exact, live SAF child.
    // null means we cannot verify access. An empty result invalidates the receipt.
    fun directoryCleanupRoot(path: String): String? {
        if (readOnly || !Environment.isExternalStorageManager()) return null
        require(path.split('/').none { it.isEmpty() || it == "." || it == ".." })
        try {
            label(resolver, tree)
            val key = rootId.substringBefore(':')
            val volume = storage?.storageVolumes?.singleOrNull {
                if (key == "primary") it.isPrimary else it.uuid.equals(key, true)
            } ?: return null
            val mount = volume.directory ?: return null
            if (!mount.isAbsolute || volume.state != Environment.MEDIA_MOUNTED) return null

            ensureListed(path.substringBeforeLast('/', ""))
            val id = dirs[path] ?: return ""
            if (id != "$rootId/$path") return ""
            val item = inspect(resolver, uri(id))
            if (!item.dir || item.name != path.substringAfterLast('/')) return ""
            if (item.flags and Doc.FLAG_SUPPORTS_DELETE == 0) return null
            return File(mount, rootId.substringAfter(':')).absolutePath
        } catch (_: SecurityException) {
            return null
        } catch (_: FileNotFoundException) {
            return null
        } catch (_: IllegalStateException) {
            // A revoked grant, partial listing or unavailable provider is not
            // evidence of deletion. Retry on the next complete snapshot.
            return null
        }
    }

    private fun descriptor(id: String, mode: String) =
        resolver.openFileDescriptor(uri(id), mode) ?: throw FileNotFoundException("項目を開けない。")

    fun openRead(path: String): Int {
        if (path !in files) ensureListed(path.substringBeforeLast('/', ""))
        val id = checkNotNull(files[path]) { "ファイルが見つからない。" }
        return descriptor(id, "r").use {
            val stat = Os.fstat(it.fileDescriptor)
            check(OsConstants.S_ISREG(stat.st_mode) && stat.st_nlink == 1L) {
                "通常のファイルだけを同期できる。"
            }
            lastRead = path to stat
            it.detachFd()
        }
    }

    fun beginWrite(parent: String, token: String): Int {
        // A cached destination may be opened only after staging. Resolve its
        // current ID before our own temporary file appears in this directory.
        ensureListed(parent)
        val temp = create(parent, ".n2k-stage-$token.part", false)
        val required = Doc.FLAG_SUPPORTS_RENAME or Doc.FLAG_SUPPORTS_DELETE
        check(temp.flags and required == required) { "この場所では安全にファイルを置き換えられない。" }
        return descriptor(temp.id, "rw").use {
            val stat = Os.fstat(it.fileDescriptor)
            check(OsConstants.S_ISREG(stat.st_mode) && stat.st_size == 0L && stat.st_nlink == 1L)
            pending[token] = Pending(parent, temp, stat)
            it.detachFd()
        }
    }

    // Android may expose different devices for "r" and "rw" on the same
    // volume. Compare a descriptor using the same mode as its original.
    private fun current(id: String, mode: String = "r") =
        descriptor(id, mode).use { Os.fstat(it.fileDescriptor) }

    private fun sameFile(a: StructStat, b: StructStat) =
        a.st_dev == b.st_dev && a.st_ino == b.st_ino && OsConstants.S_ISREG(b.st_mode) && b.st_nlink == 1L

    private fun sameVersion(a: StructStat, b: StructStat) =
        sameFile(a, b) && a.st_size == b.st_size && a.st_mtim == b.st_mtim

    private fun removeOwned(node: Node, stat: StructStat, mode: String = "rw") {
        val actual = inspect(resolver, uri(node.id))
        check(!actual.dir && actual.name == node.name && sameFile(stat, current(node.id, mode))) {
            "保存中のファイルが変更された。"
        }
        check(Docs.deleteDocument(resolver, uri(node.id))) { "一時ファイルを削除できない。" }
    }

    // Only a copy opened and hashed through this grant is eligible. Rename
    // first so that a replacement racing the check can be restored intact.
    fun removeVerified(path: String) = synchronized(replacementLock) {
        check(!readOnly)
        val checked = checkNotNull(lastRead)
        lastRead = null
        val id = checkNotNull(files[path])
        val parent = directory(path.substringBeforeLast('/', ""))
        val name = path.substringAfterLast('/')
        val item = inspect(resolver, uri(id))
        val required = Doc.FLAG_SUPPORTS_RENAME or Doc.FLAG_SUPPORTS_DELETE
        check(checked.first == path && !item.dir && item.name == name &&
            item.flags and required == required && sameVersion(checked.second, current(id))) {
            "削除前にファイルが変更されたか、削除が許可されていない。"
        }
        val backup = "n2k-recovery-${UUID.randomUUID()}.bak"
        recordReplacement(parent, name, backup)
        try {
            val held = rename(id, backup)
            check(held.name == backup && sameVersion(checked.second, current(held.id))) {
                "削除中のファイルが変更された。"
            }
            removeOwned(held, checked.second, "r")
            journal.delete()
            files.remove(path)
            ids.remove(id)
        } finally {
            if (journal.baseFile.exists()) recover()
        }
        Unit
    }

    fun discard(token: String) {
        val temp = pending.remove(token) ?: return
        removeOwned(temp.node, temp.stat)
        ids.remove(temp.node.id)
    }

    private fun rename(id: String, name: String): Node {
        val updated = Docs.renameDocument(resolver, uri(id), name)
            ?: throw FileNotFoundException("ファイル名を変更できない。")
        return inspect(resolver, updated).also { check(!it.dir) }
    }

    // The local provider auto-numbers collisions. Report them to the sync engine
    // without replacing the other file, and clean up only our own staged inode.
    fun publish(token: String, name: String, replace: Boolean): Boolean =
        synchronized(replacementLock) { publishLocked(token, name, replace) }

    private fun publishLocked(token: String, name: String, replace: Boolean): Boolean {
        val temp = checkNotNull(pending[token])
        val path = child(temp.parent, name)
        val oldId = files[path]
        if (!replace && (oldId != null || path in dirs)) return false
        val complete = current(temp.node.id, "rw")
        check(sameFile(temp.stat, complete)) { "一時ファイルが変更された。" }
        val checked = lastRead
        try {
            val original = if (replace) {
                check(oldId != null && checked != null && checked.first == path &&
                    sameVersion(checked.second, current(oldId))) { "受信先が同期中に変更された。" }
                val backup = "n2k-recovery-${UUID.randomUUID()}.bak"
                recordReplacement(directory(temp.parent), name, backup)
                rename(oldId, backup).also {
                    check(it.name == backup && sameVersion(checked.second, current(it.id))) {
                        "旧ファイルを保護できなかった。"
                    }
                }
            } else null
            val result = rename(temp.node.id, name)
            pending.remove(token)
            ids.remove(temp.node.id)
            if (result.name != name) {
                removeOwned(result, complete)
                return false
            }
            check(sameVersion(complete, current(result.id, "rw"))) { "保存したファイルを確認できない。" }
            check(result.id == oldId || ids.add(result.id)) { "保存した項目の識別子が重複している。" }
            files[path] = result.id
            if (original != null) {
                check(sameVersion(checked!!.second, current(original.id))) {
                    "退避した旧ファイルが変更された。"
                }
                removeOwned(original, checked.second, "r")
                journal.delete()
            }
            return true
        } finally {
            if (replace && journal.baseFile.exists()) recover()
        }
    }

    // SAF has no atomic replace. Keep the original on the same volume, and
    // durably record how to restore its name before moving it out of the way.
    private fun recordReplacement(parentId: String, name: String, backup: String) {
        val data = JSONObject().put("tree", tree.toString()).put("parent", parentId)
            .put("name", name).put("backup", backup).toString().toByteArray()
        val output = journal.startWrite()
        try {
            output.write(data)
            journal.finishWrite(output)
        } catch (e: Exception) {
            journal.failWrite(output)
            throw e
        }
        check(journal.readFully().contentEquals(data)) { "旧ファイルの復元情報を保存できない。" }
    }

    private fun recover() {
        if (!journal.baseFile.exists()) return
        val saved = JSONObject(String(journal.readFully()))
        check(saved.getString("tree") == tree.toString()) { "復元対象のフォルダーが異なる。" }
        val name = saved.getString("name")
        val backup = saved.getString("backup")
        var previous: Node? = null
        var exists = false
        children(saved.getString("parent")) {
            if (it.name == name) exists = true
            if (it.name == backup) previous = it
        }
        previous?.let {
            check(!it.dir && !exists) {
                "中断された更新を検出。$name と $backup の両方がある。内容を確認して $backup を別の場所に移す。"
            }
            check(rename(it.id, name).name == name) { "旧ファイルを復元できない。$backup を確認。" }
        }
        journal.delete()
    }
}
