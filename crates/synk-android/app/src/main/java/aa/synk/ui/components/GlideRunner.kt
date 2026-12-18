package aa.synk.ui.components

import android.view.Choreographer
import android.view.View

/** Steps a [Glide] on every frame while it moves, calling [onFrame] after each step and redrawing [view]. */
class GlideRunner(
    private val view: View,
    private val glide: Glide,
    private val onFrame: () -> Unit = {},
) : Choreographer.FrameCallback {

    private var running = false
    private var lastNanos = 0L

    fun start() {
        if (running) return
        running = true
        // One frame back: the first frame's vsync time can predate this call, and the first step
        // must still move.
        val refreshHz = view.display?.refreshRate ?: 60f
        lastNanos = System.nanoTime() - (1e9f / refreshHz).toLong()
        Choreographer.getInstance().postFrameCallback(this)
    }

    fun stop() {
        running = false
        Choreographer.getInstance().removeFrameCallback(this)
    }

    override fun doFrame(frameTimeNanos: Long) {
        val dt = (frameTimeNanos - lastNanos) / 1e9f
        lastNanos = frameTimeNanos
        val moving = glide.step(dt)
        onFrame()
        view.invalidate()
        if (moving) {
            Choreographer.getInstance().postFrameCallback(this)
        } else {
            running = false
        }
    }
}
