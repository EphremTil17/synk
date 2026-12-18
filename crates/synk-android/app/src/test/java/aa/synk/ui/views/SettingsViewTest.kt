package aa.synk.ui.views

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class SettingsViewTest {

    @Test
    fun updateNoticeAppearsOnlyWhenPcIsNewer() {
        assertNull(SettingsView.updateNotice(pcIsNewer = false, hostAppVersion = null))
        assertNull(SettingsView.updateNotice(pcIsNewer = false, hostAppVersion = "0.5.0"))
        assertNull(SettingsView.updateNotice(pcIsNewer = false, hostAppVersion = "0.6.0"))

        val withVersion = requireNotNull(SettingsView.updateNotice(pcIsNewer = true, hostAppVersion = "0.6.0"))
        assertEquals("Update available", withVersion.title)
        assertEquals("Your PC runs Synk 0.6.0 · get the latest on GitHub", withVersion.subtitle)
        assertEquals("https://github.com/EphremTil17/synk/releases/latest", withVersion.url)

        val withoutVersion = requireNotNull(SettingsView.updateNotice(pcIsNewer = true, hostAppVersion = null))
        assertEquals("Update available", withoutVersion.title)
        assertEquals("Get the latest version on GitHub", withoutVersion.subtitle)
        assertEquals("https://github.com/EphremTil17/synk/releases/latest", withoutVersion.url)
    }

    @Test
    fun aboutShowsSnapshotVersionAndCommitWhenPresent() {
        val about = SettingsView.about(
            mapOf("app_version" to "0.5.0", "build_commit" to "abc123def")::get,
            fallbackVersion = "0.4.0",
        )
        assertEquals("0.5.0", about.version)
        assertEquals("abc123def", about.commit)
        assertEquals("Version 0.5.0 (abc123def)", about.label)
    }

    @Test
    fun aboutOmitsCommitWhenAbsentOrBlank() {
        val absent = SettingsView.about(mapOf("app_version" to "0.5.0")::get, fallbackVersion = "0.4.0")
        assertEquals("0.5.0", absent.version)
        assertNull(absent.commit)
        assertEquals("Version 0.5.0", absent.label)

        val blank = SettingsView.about(
            mapOf("app_version" to "0.5.0", "build_commit" to "   ")::get,
            fallbackVersion = "0.4.0",
        )
        assertEquals("0.5.0", blank.version)
        assertNull(blank.commit)
        assertEquals("Version 0.5.0", blank.label)
    }

    @Test
    fun aboutFallsBackToAppVersionWhenSnapshotVersionAbsentOrBlank() {
        val absent = SettingsView.about(
            mapOf("build_commit" to "abc123def")::get,
            fallbackVersion = "0.4.0",
        )
        assertEquals("0.4.0", absent.version)
        assertEquals("abc123def", absent.commit)
        assertEquals("Version 0.4.0 (abc123def)", absent.label)

        val bothMissing = SettingsView.about(emptyMap<String, String>()::get, fallbackVersion = "0.4.0")
        assertEquals("0.4.0", bothMissing.version)
        assertNull(bothMissing.commit)
        assertEquals("Version 0.4.0", bothMissing.label)

        val bothBlank = SettingsView.about(
            mapOf("app_version" to "", "build_commit" to "")::get,
            fallbackVersion = "0.4.0",
        )
        assertEquals("0.4.0", bothBlank.version)
        assertNull(bothBlank.commit)
        assertEquals("Version 0.4.0", bothBlank.label)
    }
}
