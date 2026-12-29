package io.n2k.sync

import android.content.Context
import android.database.ContentObserver
import android.database.Cursor
import android.net.Uri
import android.os.SystemClock
import android.provider.DocumentsContract as Docs
import android.provider.DocumentsContract.Document as Doc
import android.system.Os
import androidx.core.net.toUri
import org.json.JSONArray
import java.io.Closeable
import java.io.FileNotFoundException
import java.util.PriorityQueue

/**
 * Watch only directories below a persisted grant. Android's external storage
 * provider watches a directory while its child cursor is open. Registering on
 * the tree URI alone doesn't arm that watch or cover nested directories.
 *
 * Rust owns this object on one worker thread. Binder callbacks only enqueue a
 * directory. Parsing, discovery, resource limits and closure stay on the worker.
 */
internal class DocumentMonitor(context: Context) : Closeable {
    private val resolver = context.contentResolver
    private val roots = mutableListOf<Directory>()
    private val pending = linkedSetOf<Directory>()
    private val discover = ArrayDeque<Directory>()
    private val overflow = PriorityQueue(compareBy<Directory> { it.pollAt })
    private val changed = linkedSetOf<String>()
    private var open = 0
    private var rows = 0

    fun configure(json: String) {
        close()
        val targets = JSONArray(json)
        var failure: Exception? = null
        for (i in 0 until targets.length()) {
            val item = targets.getJSONArray(i)
            val tree = item.getString(1).toUri()
            val file = if (item.isNull(2)) null else item.getString(2)
            try {
                DocumentTree.label(resolver, tree)
                val root = Directory(item.getString(0), tree, DocumentTree.documentId(tree),
                    file, 0, item.getBoolean(3))
                roots.add(root)
                root.update(false)
            } catch (e: Exception) {
                failure = failure ?: e
            }
        }
        failure?.let { throw it }
    }

    fun changed(): String? {
        val start = SystemClock.elapsedRealtime()
        // Keep recursive discovery and the metadata fallback bounded per tick.
        var count = 0
        var fallback = 0
        while (count++ < 32 && SystemClock.elapsedRealtime() - start < 35) {
            val dirty = synchronized(pending) {
                pending.firstOrNull()?.also { pending.remove(it) }
            }
            val next = dirty ?: discover.removeFirstOrNull() ?: run {
                if (fallback >= 2 || (overflow.peek()?.pollAt ?: Long.MAX_VALUE) > start) null
                else {
                    fallback++
                    overflow.poll()
                }
            } ?: break
            if (next.closed) continue
            try {
                next.update(dirty != null)
            } catch (e: FileNotFoundException) {
                // A directory may vanish before the parent reports its removal.
                if (!next.rules || next.containsRules()) changed.add(next.target)
                next.close()
                if (next.depth == 0) throw e
            } catch (e: Exception) {
                // Do not retain a provider cursor after a grant is revoked.
                next.close()
                throw e
            }
        }
        if (changed.isEmpty()) return null
        return JSONArray(changed).toString().also { changed.clear() }
    }

    override fun close() {
        roots.forEach { it.close() }
        roots.clear()
        synchronized(pending) { pending.clear() }
        discover.clear()
        overflow.clear()
        changed.clear()
    }

    private inner class Directory(
        val target: String, val tree: Uri, val id: String, val selected: String?, val depth: Int,
        val rules: Boolean, val added: Boolean = false, var label: String = ""
    ) : ContentObserver(null), Closeable {
        private val children = mutableMapOf<String, Directory>()
        private var held: Cursor? = null
        private var count = 0
        private var signature: Long? = null
        private var hasRule = false
        var pollAt = 0L
            private set
        var closed = false

        fun containsRules(): Boolean = hasRule || children.values.any { it.containsRules() }

        override fun onChange(selfChange: Boolean) {
            synchronized(pending) { if (!closed && pollAt == 0L) pending.add(this) }
        }

        override fun close() {
            if (closed) return
            synchronized(pending) {
                closed = true
                pending.remove(this)
            }
            release()
            children.values.forEach { it.close() }
            children.clear()
        }

        private fun release() {
            held?.let {
                held = null
                open--
                rows -= count
                count = 0
                it.close()
            }
        }

        fun update(notified: Boolean) {
            val uri = Docs.buildChildDocumentsUriUsingTree(tree, id)
            val cursor = resolver.query(uri, COLUMNS, null, null, null)
                ?: throw FileNotFoundException("フォルダーの変更を監視できない。")
            try {
                check(!cursor.extras.getBoolean(Docs.EXTRA_LOADING) &&
                    cursor.extras.getString(Docs.EXTRA_ERROR) == null) {
                    "フォルダーの一覧を取得できない。"
                }
                // Keep the old cursor alive until its replacement can report events.
                val retain = (held != null || open < MAX_CURSORS) &&
                    rows - count + cursor.count <= MAX_ROWS
                if (retain) cursor.registerContentObserver(this)
                val folders = mutableMapOf<String, String>()
                var stamp = 0L
                var foundRule = false
                while (cursor.moveToNext()) {
                    val child = cursor.getString(0)
                    val name = cursor.getString(1)
                    val directory = cursor.getString(2) == Doc.MIME_TYPE_DIR
                    if (directory && depth < 128 && (selected == null || rules) &&
                        !(rules && name.equals(".git", ignoreCase = true))) {
                        folders[child] = name
                    }
                    if (selected != null && name != selected) continue
                    if (rules && directory) continue
                    if (rules) foundRule = true
                    stamp = 31 * stamp + child.hashCode()
                    stamp = 31 * stamp + cursor.getLong(3)
                    stamp = 31 * stamp + cursor.getLong(4)
                    if (selected != null && !directory) {
                        // A sibling write also wakes this directory. Distinguish
                        // same-size edits and atomic replacement of the chosen file.
                        val file = Docs.buildDocumentUriUsingTree(tree, child)
                        try {
                            resolver.openFileDescriptor(file, "r")?.use {
                                val info = Os.fstat(it.fileDescriptor)
                                stamp = 31 * stamp + info.st_ino
                                stamp = 31 * stamp + info.st_mtim.tv_nsec
                            }
                        } catch (_: FileNotFoundException) {
                            // An editor can rename the file between the query
                            // and open. Keep monitoring its containing directory.
                            changed.add(target)
                        }
                    }
                }
                // Initial discovery establishes a baseline. A subtree discovered
                // later can carry rules even when no child file event was emitted.
                val addedBranch = added || signature != null
                if (signature != null && (signature != stamp || (notified && selected == null)) ||
                    signature == null && added && foundRule) {
                    changed.add(target)
                }
                hasRule = foundRule
                signature = stamp
                for (gone in children.keys - folders.keys) {
                    val old = children.remove(gone) ?: continue
                    if (rules && old.containsRules()) changed.add(target)
                    old.close()
                }
                for ((child, name) in folders) {
                    val old = children[child]
                    if (old == null || old.closed) {
                        val watch = Directory(target, tree, child, selected, depth + 1,
                            rules, addedBranch, name)
                        children[child] = watch
                        discover.addLast(watch)
                    } else if (rules && old.label != name) {
                        // Some providers preserve document IDs across a rename.
                        if (old.containsRules()) changed.add(target)
                        old.label = name
                    }
                }
                release()
                if (retain) {
                    synchronized(pending) { pollAt = 0L }
                    held = cursor
                    open++
                    count = cursor.count
                    rows += count
                } else {
                    synchronized(pending) {
                        pending.remove(this)
                        pollAt = SystemClock.elapsedRealtime() + if (cursor.count > MAX_ROWS) 10_000 else 2_000
                    }
                    overflow.add(this)
                }
            } finally {
                if (held !== cursor) cursor.close()
            }
        }
    }

    private companion object {
        // A remote cursor can pin a window and file descriptors in two processes.
        const val MAX_CURSORS = 128
        const val MAX_ROWS = 20_000
        val COLUMNS = arrayOf(Doc.COLUMN_DOCUMENT_ID, Doc.COLUMN_DISPLAY_NAME,
            Doc.COLUMN_MIME_TYPE, Doc.COLUMN_SIZE, Doc.COLUMN_LAST_MODIFIED)
    }
}
