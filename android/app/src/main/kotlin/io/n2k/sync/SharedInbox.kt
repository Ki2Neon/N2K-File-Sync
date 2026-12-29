package io.n2k.sync

import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract as Docs
import android.provider.DocumentsContract.Document as Doc
import androidx.core.net.toUri
import java.util.TreeSet

/** The default destination always lives in the file manager's Documents folder. */
internal class SharedInbox(app: Context) {
    private val resolver = app.contentResolver
    private val settings = app.getSharedPreferences("shared-inbox", Context.MODE_PRIVATE)

    // An unrelated user-selected Documents target is not approval to set up
    // this inbox. Remember only the grant explicitly picked for that purpose.
    fun permission(): Uri? {
        val saved = settings.getString("grant", null)?.toUri() ?: return null
        return resolver.persistedUriPermissions.firstOrNull {
            it.uri == saved && it.isReadPermission && it.isWritePermission
        }?.uri
    }

    fun authorized(): Boolean {
        val grant = permission() ?: return false
        // Android can retain a grant after a folder was moved or removed.
        // In that case let the next attempt open the permission picker.
        return runCatching { DocumentTree.label(resolver, grant) }.isSuccess
    }

    @Suppress("UseKtx") // The KTX edit helper discards commit()'s success flag.
    fun prepare(grant: Uri) {
        DocumentTree.checkUri(grant)
        root(grant)
        check(settings.edit().putString("grant", grant.toString()).commit()) {
            "保存先の許可を記録できない。"
        }
    }

    private fun current() = root(checkNotNull(permission()) {
        "Documents または Documents/N2K へのアクセスを許可する。"
    })

    fun exists(child: String): Boolean = find(current(), child).matching != null

    fun location(child: String, reuse: Boolean): Uri {
        val parent = current()
        if (child.isEmpty()) return parent
        val found = find(parent, child)
        if (reuse) {
            return checkNotNull(found.matching) { "選択したフォルダーが見つからない。保存先を指定し直す。" }
        }
        return create(parent, availableName(child, found.names))
    }

    private fun root(grant: Uri): Uri {
        val id = DocumentTree.documentId(grant)
        require(id == DOCUMENTS || id == ROOT) { "内部ストレージの Documents または Documents/N2K を選ぶ。" }
        DocumentTree.label(resolver, grant)
        if (id == ROOT) return grant
        val found = find(grant, "N2K")
        found.matching?.let { return it }
        check("N2K" !in found.names) { "Documents に N2K と同名の項目がある。保存先を指定し直す。" }
        return create(grant, "N2K")
    }

    private data class Found(val names: Set<String>, val matching: Uri?)

    // Resolve the actual provider ID under the selected parent. Never form
    // a document URI from a peer-supplied name, or trust an auto-renamed ID.
    private fun find(parent: Uri, name: String): Found {
        require(validChild(name)) { "保存先のフォルダー名を確認する。" }
        val id = DocumentTree.documentId(parent)
        val children = Docs.buildChildDocumentsUriUsingTree(parent, id)
        val cursor = checkNotNull(resolver.query(children, COLUMNS, null, null, null)) {
            "保存先のフォルダーを確認できない。"
        }
        val names = TreeSet(String.CASE_INSENSITIVE_ORDER)
        var match: String? = null
        cursor.use {
            check(it.count <= 150_000 && !it.extras.getBoolean(Docs.EXTRA_LOADING) &&
                it.extras.getString(Docs.EXTRA_ERROR) == null) { "保存先の一覧を確認できない。" }
            var bytes = 0
            var count = 0
            while (it.moveToNext()) {
                count++
                val actual = checkNotNull(it.getString(1))
                bytes += actual.toByteArray().size
                check(bytes <= 24 * 1024 * 1024) { "保存先の一覧が大きすぎる。" }
                if (!names.add(actual) && actual.equals(name, ignoreCase = true)) {
                    error("保存先に同名と解釈される項目が複数ある。")
                }
                if (actual == name && it.getString(2) == Doc.MIME_TYPE_DIR) {
                    match = checkNotNull(it.getString(0))
                }
            }
            check(count == it.count) { "保存先の一覧が途中で変わった。" }
        }
        val existing = match?.let { Docs.buildDocumentUriUsingTree(parent, it) }
        if (existing != null) {
            check(DocumentTree.documentId(existing) == "$id/$name") { "保存先の場所が変わった。" }
            DocumentTree.label(resolver, existing)
        }
        return Found(names, existing)
    }

    private fun create(parent: Uri, name: String): Uri {
        val id = DocumentTree.documentId(parent)
        val uri = checkNotNull(Docs.createDocument(resolver, Docs.buildDocumentUriUsingTree(parent, id),
            Doc.MIME_TYPE_DIR, name)) { "保存先のフォルダーを作成できない。" }
        check(DocumentTree.documentId(uri) == "$id/$name") { "保存先が別の名前で作成された。" }
        DocumentTree.label(resolver, uri)
        return uri
    }

    companion object {
        const val DOCUMENTS = "primary:Documents"
        const val PATH = "Documents/N2K"
        const val ROOT = "primary:$PATH"
        private val COLUMNS = arrayOf(Doc.COLUMN_DOCUMENT_ID, Doc.COLUMN_DISPLAY_NAME, Doc.COLUMN_MIME_TYPE)

        fun validChild(name: String) = name.isNotBlank() && name != "." && name != ".." &&
            name.toByteArray().size <= 255 && name.none { it == '/' || it == '\\' || it.isISOControl() }

        private fun availableName(name: String, taken: Set<String>): String {
            if (name !in taken) return name
            var prefix = name
            for (number in 2..(taken.size + 2)) {
                val suffix = " ($number)"
                while ((prefix + suffix).toByteArray().size > 255) {
                    prefix = prefix.substring(0, prefix.offsetByCodePoints(prefix.length, -1))
                }
                val candidate = prefix + suffix
                if (candidate !in taken) return candidate
            }
            error("保存先に同名の項目が多すぎる。")
        }
    }
}
