package aa.synk.ui.views

import aa.synk.R
import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.ui.SEP
import aa.synk.ui.Toasts
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import aa.synk.ui.word
import android.content.Context
import android.text.InputType
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.LinearLayout
import android.widget.ScrollView
import org.json.JSONObject

/** The devices screen: the connection card, nearby PCs, connecting by IP address, and paired PCs. */
object DevicesView {

    /** What a discovered PC's `update_needed` value says to the user; null when the versions match. */
    fun updateNotice(updateNeeded: String): String? = when (updateNeeded) {
        "pc" -> "Update Synk on the PC"
        "phone" -> "Update this app"
        else -> null
    }

    /**
     * The manual address field. The caller keeps one instance and passes it to every [build], so
     * a rebuild triggered by an engine event does not lose what the user is typing.
     */
    fun newIpField(ctx: Context): EditText = EditText(ctx).apply {
        hint = "Windows LAN IP (e.g. 192.168.1.20)"
        setHintTextColor(SynkTheme.TEXT_MUTED)
        setTextColor(SynkTheme.TEXT_PRIMARY)
        textSize = 16f
        typeface = SynkTheme.fontMedium(ctx)
        inputType = InputType.TYPE_CLASS_TEXT
        setSingleLine(true)
        minHeight = SynkTheme.dp(ctx, SynkRows.TOUCH_TARGET_DP)
        setPadding(SynkTheme.dp(ctx, 16), 0, SynkTheme.dp(ctx, 16), 0)
        background = SynkTheme.roundedBox(
            fillColor = SynkTheme.BG_CANVAS,
            strokeColor = SynkTheme.BORDER_SUBTLE,
            radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
            strokePx = SynkTheme.dp(ctx, 1),
        )
    }

    /** [ipInput] must not have a parent: detach it from the previous screen first. */
    fun build(
        ctx: Context,
        app: SynkApp,
        snapshot: JSONObject,
        ipInput: EditText,
        onRefreshRequested: () -> Unit,
    ): View {
        val scroll = ScrollView(ctx).apply {
            isVerticalScrollBarEnabled = false
        }
        val col = LinearLayout(ctx).apply {
            orientation = LinearLayout.VERTICAL
            setPadding(0, 0, 0, SynkTheme.dp(ctx, 24))
        }

        val isConnected = !snapshot.isNull("connected_host")
        val connectedHost = snapshot.optString("connected_host", "")
        val connectedIp = snapshot.optString("connected_ip", "")

        // Hero connection card
        val hero = SynkRows.surfaceCard(ctx)
        val heroTop = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        heroTop.addView(
            SynkRows.textStack(
                ctx,
                title = if (isConnected) connectedHost else "Ready on LAN",
                subtitle = if (isConnected) {
                    SynkTheme.readout(ctx, listOf(word("Connected"), SEP, word(connectedIp), SEP, word("mTLS 1.3")))
                } else {
                    "Listening for Windows Synk on local Wi-Fi"
                },
            ),
        )
        heroTop.addView(SynkRows.badgePill(ctx, if (isConnected) "UDP" else "41720"))
        hero.addView(heroTop)

        if (isConnected) {
            hero.addView(
                SynkRows.secondaryButton(ctx, "Disconnect") {
                    SynkNative.disconnectHost()
                    onRefreshRequested()
                }.apply {
                    layoutParams = LinearLayout.LayoutParams(
                        ViewGroup.LayoutParams.MATCH_PARENT,
                        ViewGroup.LayoutParams.WRAP_CONTENT,
                    ).apply { topMargin = SynkTheme.dp(ctx, 16) }
                },
            )
        }
        col.addView(hero)

        // Nearby discovered Windows PCs
        col.addView(SynkRows.sectionLabel(ctx, "Nearby Windows PCs"))
        val discovered = snapshot.optJSONArray("discovered_hosts")
        if (discovered == null || discovered.length() == 0) {
            col.addView(
                SynkTheme.text(
                    ctx,
                    "Open Synk on your Windows PC on the same Wi-Fi network, or connect directly by IP below.",
                    14f,
                    SynkTheme.fontMedium(ctx),
                    SynkTheme.TEXT_SECONDARY,
                    1.4f,
                ),
            )
        } else {
            for (i in 0 until discovered.length()) {
                val h = discovered.getJSONObject(i)
                val name = h.optString("device_name")
                val ip = h.optString("ip")
                val port = h.optInt("control_port", 41721)
                val trusted = h.optBoolean("is_trusted", false)

                val update = updateNotice(h.optString("update_needed"))
                // A PC on another protocol version is listed but cannot be connected.
                val action = when {
                    update != null -> null
                    trusted -> SynkRows.secondaryButton(ctx, "Connect") {
                        app.connect(ip, port, false)
                        Toasts.show(ctx, "Connecting to $name…")
                    }
                    else -> SynkRows.primaryButton(ctx, "Pair") {
                        app.connect(ip, port, true)
                        Toasts.show(ctx, "Pairing with $name…")
                    }
                }
                val row = SynkRows.row(
                    ctx,
                    R.drawable.ic_monitor,
                    name,
                    update ?: SynkTheme.readout(ctx, listOf(word("$ip:$port"), SEP, word(if (trusted) "Paired" else "New PC"))),
                    action,
                )
                col.addView(row)
            }
        }

        // Direct LAN IP connect card
        col.addView(SynkRows.sectionLabel(ctx, "Direct LAN connect"))
        val manualCard = SynkRows.surfaceCard(ctx)
        manualCard.addView(ipInput)

        val btnRow = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(ctx, 12), 0, 0)
        }
        btnRow.addView(
            SynkRows.secondaryButton(ctx, "Pair new PC") {
                val ip = ipInput.text.toString().trim()
                if (ip.isNotEmpty()) {
                    app.connect(ip, 41721, true)
                    Toasts.show(ctx, "Pairing with $ip…")
                }
            }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = SynkTheme.dp(ctx, 12)
                }
            },
        )
        btnRow.addView(
            SynkRows.primaryButton(ctx, "Connect") {
                val ip = ipInput.text.toString().trim()
                if (ip.isNotEmpty()) {
                    app.connect(ip, 41721, false)
                    Toasts.show(ctx, "Connecting to $ip…")
                }
            }.apply {
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        manualCard.addView(btnRow)
        col.addView(manualCard)

        // Paired hosts list
        val trustedHosts = snapshot.optJSONArray("trusted_hosts")
        if (trustedHosts != null && trustedHosts.length() > 0) {
            col.addView(SynkRows.sectionLabel(ctx, "Paired PCs"))
            for (i in 0 until trustedHosts.length()) {
                val h = trustedHosts.getJSONObject(i)
                val id = h.optString("device_id")
                val name = h.optString("device_name")
                val fp = h.optString("fingerprint_short")

                val row = SynkRows.row(
                    ctx,
                    R.drawable.ic_shield_check,
                    name,
                    SynkTheme.readout(ctx, listOf(word("Pinned"), SEP, word(fp))),
                    SynkRows.secondaryButton(ctx, "Forget") {
                        if (h.optString("ip") == app.lastHostIp) app.forgetLastHost()
                        SynkNative.forgetHost(id)
                        onRefreshRequested()
                    },
                )
                col.addView(row)
            }
        }

        scroll.addView(col)
        return scroll
    }
}
