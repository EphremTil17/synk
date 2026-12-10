package aa.synk.trackpad

import aa.synk.nativebridge.SynkNative

/**
 * Current mouse-button mask, owned in one place so the pad and the on-screen buttons never
 * overwrite each other's bits. Each button bit is counted per holder: it stays down until every
 * holder has released it, so a tap on the pad cannot drop a hold from an on-screen button. Every
 * change of the mask is sent whole through [send]. [press] and [release] take one button bit.
 */
class ButtonState(private val send: (Int) -> Unit) {

    var mask: Int = 0
        private set

    private val holds = IntArray(Int.SIZE_BITS)

    @Synchronized
    fun press(bit: Int) {
        holds[Integer.numberOfTrailingZeros(bit)]++
        update(mask or bit)
    }

    @Synchronized
    fun release(bit: Int) {
        val index = Integer.numberOfTrailingZeros(bit)
        if (holds[index] > 0) holds[index]--
        if (holds[index] == 0) update(mask and bit.inv())
    }

    @Synchronized
    fun releaseAll() {
        holds.fill(0)
        update(0)
    }

    private fun update(next: Int) {
        if (next == mask) return
        mask = next
        send(next)
    }
}

/** The process-wide button state that feeds [SynkNative.setButtons]. */
object Buttons {
    val state = ButtonState { SynkNative.setButtons(it) }
}
