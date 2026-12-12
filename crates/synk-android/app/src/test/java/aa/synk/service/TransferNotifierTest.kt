package aa.synk.service

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class TransferNotifierTest {

    @Test
    fun onlyTransferProgressIsClearedAtStartNotResultsNorTheServiceNotification() {
        assertTrue(TransferNotifier.isProgress(2000))
        assertTrue(TransferNotifier.isProgress(2999))
        assertFalse("a result stays", TransferNotifier.isProgress(3000))
        assertFalse("the service's own", TransferNotifier.isProgress(SynkForegroundService.NOTIF_ID))
    }
}
