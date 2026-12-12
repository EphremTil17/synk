package aa.synk.ui.views

/**
 * Opens a folder in the system Files app (or the file manager the owner chose), or says where the
 * item was saved when it cannot:
 * [launch] starts the app for a folder's document URI and is false when no app takes it, and
 * [tell] shows a short notice.
 */
class FolderOpener(private val launch: (String) -> Boolean, private val tell: (String) -> Unit) {

    /** Opens [folder]; with no folder known, or no app for it, says the item is in [savedIn]. */
    fun open(folder: String?, savedIn: String) {
        if (folder == null || !launch(folder)) tell("Saved in $savedIn")
    }

    companion object {
        /**
         * Whether opening [folder] passes on Synk's read access: a picked folder's directory,
         * reached through its tree, which Synk holds a grant for. Download/Synk's directories are
         * not Synk's to grant (the system Files app reads them on its own), and asking would fail.
         */
        fun grants(folder: String): Boolean = "/tree/" in folder
    }
}
