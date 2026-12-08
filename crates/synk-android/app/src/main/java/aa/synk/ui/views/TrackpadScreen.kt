package aa.synk.ui.views

import aa.synk.nativebridge.SynkNative
import aa.synk.trackpad.StreamingKeyEditText
import aa.synk.trackpad.TrackpadView
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.content.Context
import android.graphics.drawable.GradientDrawable
import android.text.InputType
import android.view.Gravity
import android.view.HapticFeedbackConstants
import android.view.View
import android.view.ViewGroup
import android.view.inputmethod.InputMethodManager
import android.widget.LinearLayout

/**
 * Full-height precision trackpad + tactile click pads + live-streaming keyboard bar.
 *
 * The typing bar rises flush above Gboard when focused (via IME window insets in MainActivity)
 * and streams keystrokes, swipe typing, autocorrect, and voice dictation automatically—no
 * dedicated Send button needed.
 */
object TrackpadScreen {

    fun build(ctx: Context, onTelemetryUpdate: (Int) -> Unit): View {
        val col = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            )
        }

        val keyInput = StreamingKeyEditText(ctx).apply {
            hint = "Type or dictate live to Windows…"
            setHintTextColor(SynkTheme.TEXT_MUTED)
            setTextColor(SynkTheme.TEXT_PRIMARY)
            textSize = 14.5f
            typeface = SynkTheme.fontRegular(ctx)
            inputType = InputType.TYPE_CLASS_TEXT or
                InputType.TYPE_TEXT_FLAG_CAP_SENTENCES or
                InputType.TYPE_TEXT_FLAG_AUTO_CORRECT
            setSingleLine(true)
            background = null
            setPadding(SynkTheme.dp(ctx, 10), SynkTheme.dp(ctx, 11), SynkTheme.dp(ctx, 8), SynkTheme.dp(ctx, 11))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }

        val pad = TrackpadView(ctx).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                0,
                1f,
            )
            this.onTelemetryUpdate = onTelemetryUpdate
            setOnClickListener {
                // Tapping the trackpad dismisses the soft keyboard cleanly if open.
                if (keyInput.hasFocus()) {
                    keyInput.clearFocus()
                    val imm = ctx.getSystemService(Context.INPUT_METHOD_SERVICE) as? InputMethodManager
                    imm?.hideSoftInputFromWindow(keyInput.windowToken, 0)
                }
            }
        }
        col.addView(pad)

        // Tactile Left / Right mouse buttons
        val clickRow = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(ctx, 10), 0, SynkTheme.dp(ctx, 10))
        }
        clickRow.addView(
            SynkRows.secondaryButton(ctx, "Left Click") { }.apply {
                setOnClickListener {
                    performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
                    SynkNative.sendMouseButton(SynkNative.BTN_LEFT_DOWN)
                    SynkNative.sendMouseButton(SynkNative.BTN_LEFT_UP)
                }
                layoutParams = LinearLayout.LayoutParams(0, SynkTheme.dp(ctx, 46), 1f).apply {
                    marginEnd = SynkTheme.dp(ctx, 8)
                }
            },
        )
        clickRow.addView(
            SynkRows.secondaryButton(ctx, "Right Click") { }.apply {
                setOnClickListener {
                    performHapticFeedback(HapticFeedbackConstants.CLOCK_TICK)
                    SynkNative.sendMouseButton(SynkNative.BTN_RIGHT_DOWN)
                    SynkNative.sendMouseButton(SynkNative.BTN_RIGHT_UP)
                }
                layoutParams = LinearLayout.LayoutParams(0, SynkTheme.dp(ctx, 46), 1f)
            },
        )
        col.addView(clickRow)

        // Sleek floating live-streaming keyboard bar (rises directly above Gboard when focused)
        val keyBar = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 2), SynkTheme.dp(ctx, 6), SynkTheme.dp(ctx, 2))
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_SURFACE,
                strokeColor = SynkTheme.BORDER_SUBTLE,
                radiusPx = SynkTheme.dp(ctx, 12).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
        }

        // Subtle live streaming indicator dot
        keyBar.addView(View(ctx).apply {
            val size = SynkTheme.dp(ctx, 7)
            layoutParams = LinearLayout.LayoutParams(size, size)
            background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(SynkTheme.STATUS_GREEN)
            }
        })
        keyBar.addView(keyInput)
        keyBar.addView(
            SynkRows.secondaryButton(ctx, "⌫") {
                SynkNative.sendVirtualKey(0x08, true)
                SynkNative.sendVirtualKey(0x08, false)
            }.apply {
                setPadding(SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 8), SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 8))
                layoutParams = LinearLayout.LayoutParams(
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                    ViewGroup.LayoutParams.WRAP_CONTENT,
                ).apply {
                    marginEnd = SynkTheme.dp(ctx, 6)
                }
            },
        )
        keyBar.addView(
            SynkRows.secondaryButton(ctx, "↵") {
                SynkNative.sendVirtualKey(0x0D, true)
                SynkNative.sendVirtualKey(0x0D, false)
                keyInput.clearLocalBufferSilently()
            }.apply {
                setPadding(SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 8), SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 8))
            },
        )

        col.addView(keyBar)
        return col
    }
}
