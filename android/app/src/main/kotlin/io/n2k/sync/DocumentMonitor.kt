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
import org.json.JSONObject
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
    private val changed = linkedMapOf<String, Changes>()
    private val failed = mutableSetOf<String>()
    private var open = 0
    private var rows = 0

    private external fun nativeChanged()

    private class Changes {
        val paths = linkedSetOf<String?>()
        var bytes = 0

        fun add(path: String?) {
            if (null in paths || !paths.add(path)) return
            val size = path?.toByteArray()?.size ?: 0
            bytes += size
            if (path == null || size > 4096 || paths.size > 4096 || bytes > 1024 * 1024) {
                paths.clear()
                paths.add(null)
            }
        }
    }

    private fun mark(target: String, path: String?) = changed.getOrPut(target) { Changes() }.add(path)

    fun configure(json: String) {
        // Keep healthy subscriptions and queued changes while retrying an
        // unavailable grant, or while another registration is added.
        val targets = JSONArray(json)
        val previous = roots.toMutableList()
        val repair = failed.toSet()
        failed.clear()
        roots.clear()
        var failure: Exception? = null
        for (i in 0 until targets.length()) {
            val item = targets.getJSONArray(i)
            val target = item.getString(0)
            val tree = item.getString(1).toUri()
            val file = if (item.isNull(2)) null else item.getString(2)
            val rules = item.getBoolean(3)
            try {
                DocumentTree.label(resolver, tree)
                val old = previous.find { !it.closed && it.target == target &&
                    it.tree == tree && it.selected == file && it.rules == rules }
                if (old != null && target !in repair) {
                    previous.remove(old)
                    roots.add(old)
                } else {
                    val root = Directory(target, tree, DocumentTree.documentId(tree), file, 0, rules)
                    roots.add(root)
                    root.update(false)
                    if (target in repair) mark(target, null)
                }
            } catch (e: Exception) {
                failed.add(target)
                failure = failure ?: e
            }
        }
        previous.forEach { it.close() }
        discover.removeAll { it.closed }
        overflow.removeAll { it.closed }
        changed.keys.retainAll(roots.map { it.target }.toSet())
        failure?.let { throw it }
    }

    // Return [milliseconds until more work, changes]. Null delay means that
    // only an observer callback or a configuration change needs to wake us.
    fun changed(flush: Boolean): String? {
        val start = SystemClock.elapsedRealtime()
        // The SQLite inventory patrol covers directories without a retained
        // cursor. Only retry subscriptions here when there is room for one.
        // A manual sync drains the current FIFO prefix regardless of the normal
        // time slice. New callbacks stay queued without starving the transfer.
        val queued = if (flush) synchronized(pending) { pending.size } else 0
        var count = 0
        var fallback = 0
        while (count < queued || !flush && count < 32 && SystemClock.elapsedRealtime() - start < 35) {
            count++
            val dirty = synchronized(pending) {
                pending.firstOrNull()?.also { pending.remove(it) }
            }
            if (flush && dirty == null) break
            val next = dirty ?: discover.removeFirstOrNull() ?: run {
                if (fallback >= 2 || open >= MAX_CURSORS || rows >= MAX_ROWS ||
                    (overflow.peek()?.pollAt ?: Long.MAX_VALUE) > start) null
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
                if (!next.rules || next.containsRules()) next.missing()
                next.close()
                if (next.depth == 0) {
                    failed.add(next.target)
                    throw e
                }
            } catch (e: Exception) {
                // Do not retain a provider cursor after a grant is revoked.
                next.close()
                failed.add(next.target)
                throw e
            }
        }
        val delay = when {
            synchronized(pending) { pending.isNotEmpty() } || discover.isNotEmpty() -> 0L
            open >= MAX_CURSORS || rows >= MAX_ROWS -> null
            else -> overflow.peek()?.let { (it.pollAt - SystemClock.elapsedRealtime()).coerceAtLeast(0) }
        }
        if (delay == null && changed.isEmpty()) return null
        val result = JSONArray()
        for ((target, changes) in changed) {
            for (path in changes.paths) result.put(JSONArray().put(target).put(path ?: JSONObject.NULL))
        }
        return JSONArray().put(delay ?: JSONObject.NULL).put(result).toString().also { changed.clear() }
    }

    override fun close() {
        roots.forEach { it.close() }
        roots.clear()
        synchronized(pending) { pending.clear() }
        discover.clear()
        overflow.clear()
        changed.clear()
        failed.clear()
    }

    private data class Stamp(val id: String, val directory: Boolean, val size: Long, val modified: Long)

    private inner class Directory(
        val target: String, val tree: Uri, val id: String, val selected: String?, val depth: Int,
        val rules: Boolean, val added: Boolean = false, val path: String = ""
    ) : ContentObserver(null), Closeable {
        private val children = mutableMapOf<String, Directory>()
        private var held: Cursor? = null
        private var count = 0
        private var signature: Long? = null
        private var entries: Map<String, Stamp>? = null
        private var hasRule = false
        var pollAt = 0L
            private set
        var closed = false

        fun containsRules(): Boolean = hasRule || children.values.any { it.containsRules() }
        private fun relativeName(name: String) = if (path.isEmpty()) name else "$path/$name"
        fun missing() = mark(target, path.takeIf { !rules && it.isNotEmpty() })

        override fun onChange(selfChange: Boolean) {
            val wake = synchronized(pending) {
                !closed && pollAt == 0L && pending.add(this) && pending.size == 1
            }
            if (wake) nativeChanged()
        }

        override fun close() {
            if (closed) return
            synchronized(pending) {
                closed = true
                pending.remove(this)
            }
            release()
            entries = null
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
                // Bound per-child snapshots by the same row budget as held
                // cursors. Overflow directories keep only a rolling signature.
                val rowsByName = if (retain && selected == null) mutableMapOf<String, Stamp>() else null
                var stamp = 0L
                var foundRule = false
                while (cursor.moveToNext()) {
                    val child = cursor.getString(0)
                    val name = cursor.getString(1)
                    check(name.isNotEmpty() && name != "." && name != ".." &&
                        '/' !in name && '\\' !in name) { "項目名を確認できない。" }
                    val directory = cursor.getString(2) == Doc.MIME_TYPE_DIR
                    if (directory && depth < 128 && (selected == null || rules) &&
                        !(rules && name.equals(".git", ignoreCase = true))) {
                        folders[child] = name
                    }
                    if (selected != null && name != selected) continue
                    if (rules && directory) continue
                    if (rules) foundRule = true
                    if (rowsByName != null) {
                        val info = Stamp(child, directory, cursor.getLong(3), cursor.getLong(4))
                        check(rowsByName.put(name, info) == null) { "同名の項目を監視できない。" }
                    }
                    stamp = 31 * stamp + child.hashCode()
                    stamp = 31 * stamp + name.hashCode()
                    stamp = 31 * stamp + if (directory) 1 else 0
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
                            mark(target, if (rules || selected == ".gitignore") null else relativeName(name))
                        }
                    }
                }
                // Initial discovery establishes a baseline. A subtree discovered
                // later can carry rules even when no child file event was emitted.
                val addedBranch = added || signature != null
                val before = entries
                if (selected != null) {
                    if (signature != null && signature != stamp || signature == null && added && foundRule) {
                        mark(target, if (rules || selected == ".gitignore") null else relativeName(selected))
                    }
                } else if (before != null && rowsByName != null) {
                    if (before == rowsByName && notified) {
                        // Same-size edits can share the provider's coarse timestamp.
                        mark(target, "$path/")
                    } else {
                        for ((name, info) in rowsByName) {
                            if (before[name] != info) mark(target, relativeName(name))
                        }
                        for (name in before.keys) if (name !in rowsByName) mark(target, relativeName(name))
                    }
                } else if (signature != null && (signature != stamp || notified)) {
                    mark(target, "$path/")
                }
                hasRule = foundRule
                signature = stamp
                entries = rowsByName
                for (gone in children.keys - folders.keys) {
                    val old = children.remove(gone) ?: continue
                    if (rules && old.containsRules()) mark(target, null)
                    if (selected == null) old.missing()
                    old.close()
                }
                for ((child, name) in folders) {
                    val old = children[child]
                    val relative = relativeName(name)
                    if (old == null || old.closed || old.path != relative) {
                        if (old != null) {
                            if (rules && old.containsRules()) mark(target, null)
                            if (selected == null) old.missing()
                            old.close()
                        }
                        if (addedBranch && selected == null) mark(target, relative)
                        val watch = Directory(target, tree, child, selected, depth + 1,
                            rules, addedBranch, relative)
                        children[child] = watch
                        discover.addLast(watch)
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
                        pollAt = SystemClock.elapsedRealtime() + 15 * 60_000L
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
