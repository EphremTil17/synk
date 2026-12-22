package aa.synk

import aa.synk.service.EventFields

/**
 * What the connected PC says about its input ([SynkApp.hostNotice]), from the engine's
 * `HostNotice` event. [inputBlock]: 0 = input reaches Windows, 1 = an administrator window is in
 * front, 2 = a UAC prompt is up, 3 = the PC is locked, 4 = remote input is turned off in Synk on
 * the PC. [helperOn]: the PC's administrator helper runs.
 */
data class HostNotice(val inputBlock: Int, val helperOn: Boolean) {
    companion object {
        const val UAC_PROMPT = 2

        /** A value this app does not know is treated as a UAC prompt (the contract's rule). */
        fun of(inputBlock: Int, helperOn: Boolean) = HostNotice(if (inputBlock in 0..4) inputBlock else UAC_PROMPT, helperOn)
    }
}

/**
 * What the app knows about the connected PC beyond its name: [hostNotice], [notepadTip] and the PC's app
 * version ([hostAppVersion], [pcIsNewer]). Fed by the service from engine events; all of it
 * clears on disconnect. An engine that never sends `HostNotice` or `host_app_version` leaves both null.
 */
class LinkFacts(private val localVersion: String) {

    var hostNotice: HostNotice? = null
        private set

    /** Whether the PC's notice about text garbled in Notepad is open. */
    var notepadTip: Boolean = false
        private set

    var hostAppVersion: String? = null
        private set

    /** Whether the PC runs a newer Synk than this app. */
    val pcIsNewer: Boolean get() = AppVersion.isNewer(hostAppVersion, localVersion)

    /**
     * Takes what it needs from engine event [type] (`Connected`, `Disconnected`, `NotepadTip`;
     * `HostNotice` comes through [onHostNotice]). Returns whether [hostNotice] or [notepadTip] changed.
     */
    fun onEvent(type: String, fields: EventFields): Boolean = when (type) {
        "Connected" -> {
            onConnected(fields.string("host_app_version"))
            false
        }
        "Disconnected" -> onDisconnected()
        "NotepadTip" -> onNotepadTip(fields.bool("open"))
        else -> false
    }

    /** A `Connected` event; [hostAppVersion] is null or blank when the engine did not send it. */
    fun onConnected(hostAppVersion: String?) {
        this.hostAppVersion = hostAppVersion?.takeIf { it.isNotBlank() }
    }

    /** A `HostNotice` event. Returns whether [hostNotice] changed. */
    fun onHostNotice(inputBlock: Int, helperOn: Boolean): Boolean {
        val next = HostNotice.of(inputBlock, helperOn)
        if (next == hostNotice) return false
        hostNotice = next
        return true
    }

    private fun onNotepadTip(open: Boolean): Boolean {
        val changed = open != notepadTip
        notepadTip = open
        return changed
    }

    /** A `Disconnected` event. Returns whether [hostNotice] or [notepadTip] changed. */
    fun onDisconnected(): Boolean {
        hostAppVersion = null
        val had = hostNotice != null || notepadTip
        hostNotice = null
        notepadTip = false
        return had
    }
}

/** Dotted version numbers ("0.5.0") compared part by part as numbers. */
object AppVersion {
    /** Whether [remote] is greater than [local]; false when either is absent or not all numbers. */
    fun isNewer(remote: String?, local: String): Boolean {
        val r = parse(remote) ?: return false
        val l = parse(local) ?: return false
        for (i in 0 until maxOf(r.size, l.size)) {
            val a = r.getOrElse(i) { 0 }
            val b = l.getOrElse(i) { 0 }
            if (a != b) return a > b
        }
        return false
    }

    private fun parse(version: String?): List<Int>? {
        if (version.isNullOrBlank()) return null
        val parts = version.trim().split('.').map { it.toIntOrNull() ?: return null }
        return parts.takeIf { it.all { p -> p >= 0 } }
    }
}
