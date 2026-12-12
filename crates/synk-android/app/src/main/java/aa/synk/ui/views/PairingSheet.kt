package aa.synk.ui.views

import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import android.app.Dialog
import android.content.Context
import android.graphics.Color
import android.graphics.drawable.ColorDrawable
import android.view.Gravity
import android.view.ViewGroup
import android.view.Window
import android.widget.LinearLayout

/**
 * The 6-digit verification-code dialog shown while pairing with a PC.
 */
object PairingSheet {

    fun show(
        ctx: Context,
        hostName: String,
        sasCode: String,
        fingerprintShort: String,
        onDecision: (Boolean) -> Unit,
    ): Dialog {
        val dialog = Dialog(ctx)
        dialog.requestWindowFeature(Window.FEATURE_NO_TITLE)
        dialog.setCancelable(false)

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

        card.addView(SynkTheme.text(ctx, "Pair with $hostName?", 21f, SynkTheme.fontSemiBold(ctx), SynkTheme.TEXT_PRIMARY, 1.2f))

        card.addView(
            SynkTheme.text(
                ctx,
                "Confirm this 6-digit verification code matches your Windows PC before trusting its certificate ($fingerprintShort).",
                14f,
                SynkTheme.fontMedium(ctx),
                SynkTheme.TEXT_SECONDARY,
                1.4f,
            ).apply { setPadding(0, SynkTheme.dp(ctx, 8), 0, SynkTheme.dp(ctx, 16)) },
        )

        val spaced = if (sasCode.length == 6) {
            "${sasCode.substring(0, 3)}   ${sasCode.substring(3)}"
        } else {
            sasCode
        }

        card.addView(
            SynkTheme.text(ctx, spaced, 28f, SynkTheme.fontSemiBold(ctx), SynkTheme.TEXT_PRIMARY, 1.2f).apply {
                fontFeatureSettings = "tnum"
                letterSpacing = 0.14f
                gravity = Gravity.CENTER
                setPadding(SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 16), SynkTheme.dp(ctx, 12), SynkTheme.dp(ctx, 16))
                background = SynkTheme.roundedBox(
                    fillColor = SynkTheme.BG_CANVAS,
                    strokeColor = SynkTheme.BORDER_SUBTLE,
                    radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
                    strokePx = SynkTheme.dp(ctx, 1),
                )
            },
        )

        val actions = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(ctx, 24), 0, 0)
        }
        actions.addView(
            SynkRows.secondaryButton(ctx, "Reject") {
                dialog.dismiss()
                onDecision(false)
            }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = SynkTheme.dp(ctx, 12)
                }
            },
        )
        actions.addView(
            SynkRows.primaryButton(ctx, "Trust PC") {
                dialog.dismiss()
                onDecision(true)
            }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        card.addView(actions)

        dialog.setContentView(card)
        dialog.window?.apply {
            setBackgroundDrawable(ColorDrawable(Color.TRANSPARENT))
            setLayout(
                (ctx.resources.displayMetrics.widthPixels * 0.88f).toInt(),
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
        dialog.show()
        return dialog
    }
}
