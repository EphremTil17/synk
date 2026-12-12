package aa.synk.ui.views

import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.app.Dialog
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.ColorDrawable
import android.view.ViewGroup
import android.view.Window
import android.widget.LinearLayout

/** A question before something that cannot be undone, in the pairing dialog's style: Cancel, or [confirm]. */
object ConfirmSheet {

    fun show(ctx: Context, title: String, body: CharSequence, confirm: String, onConfirm: () -> Unit): Dialog {
        val dialog = Dialog(ctx)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        // A second tap before the dialog is gone answers nothing more.
        var answered = false

        val card = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            val pad = SynkTheme.dp(ctx, 24)
            setPadding(pad, pad, pad, pad)
            background = SynkTheme.roundedBox(
                fillColor = Color.parseColor("#101010"),
                strokeColor = SynkTheme.BORDER_SUBTLE,
                radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CARD_DP).toFloat(),
                strokePx = SynkTheme.dp(ctx, 1),
            )
        }
        card.addView(SynkTheme.text(ctx, title, 21f, SynkTheme.fontSemiBold(ctx), SynkTheme.TEXT_PRIMARY, 1.2f))
        card.addView(
            SynkTheme.text(ctx, body, 14f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_SECONDARY, 1.4f).apply {
                setPadding(0, SynkTheme.dp(ctx, 8), 0, 0)
            },
        )

        val actions = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(ctx, 24), 0, 0)
        }
        actions.addView(
            SynkRows.secondaryButton(ctx, "Cancel") { dialog.dismiss() }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = SynkTheme.dp(ctx, 12)
                }
            },
        )
        actions.addView(
            SynkRows.primaryButton(ctx, confirm) {
                if (!answered) {
                    answered = true
                    dialog.dismiss()
                    onConfirm()
                }
            }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        card.addView(actions)

        dialog.setContentView(card)
        dialog.window?.apply {
            setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
            setLayout((ctx.resources.displayMetrics.widthPixels * 0.88f).toInt(), ViewGroup.LayoutParams.WRAP_CONTENT)
        }
        dialog.show()
        return dialog
    }
}
