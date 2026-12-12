package aa.synk.clipboard

import aa.synk.BuildConfig
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class UriPolicyTest {

    private fun ok(scheme: String?, authority: String?) = UriPolicy.isAcceptable(scheme, authority)

    @Test
    fun contentUrisFromOtherAppsAreAccepted() {
        assertTrue(ok("content", "media"))
        assertTrue(ok("content", "com.google.android.apps.photos.contentprovider"))
        assertTrue(ok("CONTENT", "com.android.providers.media.documents"))
    }

    @Test
    fun fileUrisAreRejected() {
        assertFalse(ok("file", ""))
        assertFalse(ok("file", null))
    }

    @Test
    fun otherSchemesAreRejected() {
        assertFalse(ok("android.resource", BuildConfig.APPLICATION_ID))
        assertFalse(ok("http", "example.com"))
        assertFalse(ok(null, "media"))
    }

    @Test
    fun ourOwnProviderIsRejected() {
        assertFalse(ok("content", UriPolicy.OWN_AUTHORITY))
        assertFalse(ok("content", UriPolicy.OWN_AUTHORITY.uppercase()))
    }

    @Test
    fun ourOwnProviderIsRejectedEvenWithAUserIdPrefix() {
        assertFalse(ok("content", "10@${UriPolicy.OWN_AUTHORITY}"))
        assertTrue(ok("content", "10@media"))
    }

    @Test
    fun missingAuthorityIsRejected() {
        assertFalse(ok("content", null))
        assertFalse(ok("content", ""))
    }
}
