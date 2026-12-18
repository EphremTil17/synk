package aa.synk.ui.views

import aa.synk.ConnectHelp
import aa.synk.R
import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.service.ErrorText
import aa.synk.ui.LinkStatus
import aa.synk.ui.Part
import aa.synk.ui.Readout
import aa.synk.ui.SEP
import aa.synk.ui.Toasts
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import aa.synk.ui.num
import aa.synk.ui.word
import android.content.Context
import android.graphics.drawable.InsetDrawable
import android.os.SystemClock
import android.text.InputType
import android.text.SpannableString
import android.text.Spanned
import android.text.TextUtils
import android.text.style.DynamicDrawableSpan
import android.text.style.ImageSpan
import android.text.style.TypefaceSpan
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.EditText
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.ScrollView
import android.widget.TextView
import org.json.JSONObject

/**
 * The devices screen: why no PC can be paired or found ([SynkApp.connectHelp]), PCs nearby (to
 * pair, connect or disconnect), paired PCs, and connecting by address.
 */
object DevicesView {

    /** What a nearby PC's card offers. */
    enum class Action { PAIR, CONNECT, DISCONNECT, UPDATE_APP, NONE }

    const val UPDATE_URL = SettingsView.RELEASES_URL

    /** A nearby PC's second line and its button. */
    data class Nearby(val detail: String, val action: Action)

    /** Parts for the connected Nearby card's second line: `"Connected · <x.x> ms delay"` when [delayUs] > 0, else `"Connected"`. */
    fun connectedParts(delayUs: Long): List<Part> = if (delayUs > 0L) {
        listOf(word("Connected"), SEP, num("${LinkStatus.formatDelayMs(delayUs)} ms"), word(" delay"))
    } else {
        listOf(word("Connected"))
    }

    /** A paired PC row's subtitle and whether a Connect action should be shown. */
    data class Paired(val detail: String, val showConnect: Boolean)

    /** Copy and Connect visibility for a row under "Paired PCs". */
    fun paired(connected: Boolean, hasAddress: Boolean, statusMessage: String? = null): Paired = Paired(
        detail = statusMessage?.takeIf { !connected && it.isNotBlank() } ?: "Paired",
        showConnect = !connected && hasAddress,
    )

    /** The card for a PC found on this network: [updateNeeded] as the engine reports it, [connected] when it is the linked PC. */
    fun nearby(
        trusted: Boolean,
        updateNeeded: String,
        connected: Boolean,
        delayUs: Long = 0L,
        busyMessage: String? = null,
    ): Nearby {
        updateNotice(updateNeeded)?.let { notice ->
            val action = if (updateNeeded == "phone") Action.UPDATE_APP else Action.NONE
            return Nearby(notice, action)
        }
        return when {
            connected -> Nearby(Readout.plain(connectedParts(delayUs)), Action.DISCONNECT)
            !busyMessage.isNullOrBlank() -> Nearby(busyMessage, Action.CONNECT)
            trusted -> Nearby("On this network · paired", Action.CONNECT)
            else -> Nearby("On this network · not paired yet", Action.PAIR)
        }
    }

    /** What the connection-help card's one button does. */
    enum class HelpAction { CANCEL_RETRY, OPEN_HOTSPOT, ALLOW_LOCAL_NETWORK, NONE }

    /** The icon beside a not-detecting card's title; a refused pairing shows the PC's own head instead. */
    enum class HelpIcon { PC, NO_NETWORK, SHIELD }

    /**
     * The connection-help card: [title] over [detail], an optional [message] box with [bold] set
     * in bold inside it, one button ([action], [actionLabel]) and a quiet [note] under it.
     */
    data class Help(
        val icon: HelpIcon,
        val title: String,
        val detail: String,
        val message: String?,
        val bold: String?,
        val action: HelpAction,
        val actionLabel: String?,
        val note: String?,
        val openAdvanced: Boolean,
    )

    const val NO_HOTSPOT_SCREEN = "Turn on the hotspot in your phone's settings, then join it from the PC."
    private const val HOTSPOT_LABEL = "Use your phone's hotspot"
    private const val HOTSPOT_NOTE = "Turn it on, then join it from the PC. Synk finds the PC by itself."

    /**
     * The card for [help], or null for none. [hotspotOpens] is false once the hotspot button
     * opened no settings screen; the button then gives way to [NO_HOTSPOT_SCREEN].
     */
    fun help(help: ConnectHelp, hotspotOpens: Boolean): Help? = when (help) {
        ConnectHelp.None -> null
        is ConnectHelp.PairingClosed -> Help(
            HelpIcon.PC,
            help.pcName,
            "Pairing…",
            ErrorText.PAIRING_CLOSED,
            "Pair new phone",
            HelpAction.CANCEL_RETRY,
            "Cancel",
            "Trying again by itself",
            openAdvanced = false,
        )
        is ConnectHelp.NotDetecting -> when (help.reason) {
            ConnectHelp.Reason.NOTHING_FOUND -> if (help.hotspotOn) {
                Help(
                    HelpIcon.NO_NETWORK,
                    "Not detecting your PC on this network",
                    "Your hotspot is on, but no PC is reachable on it. If your PC is connected to this hotspot, set that " +
                        "network to Private on the PC: Settings > Network & internet > (your hotspot) > Private network.",
                    null,
                    null,
                    HelpAction.NONE,
                    null,
                    null,
                    openAdvanced = true,
                )
            } else {
                hotspotHelp(
                    "Not detecting your PC on this network",
                    "Make sure both are on the same private network.",
                    hotspotOpens,
                )
            }
            ConnectHelp.Reason.NO_LOCAL_NETWORK -> hotspotHelp(
                "This phone isn't on a local network",
                "Join the same Wi-Fi as your PC, or share this phone's hotspot with it.",
                hotspotOpens,
            )
            ConnectHelp.Reason.PERMISSION_DENIED -> Help(
                HelpIcon.SHIELD,
                "Synk can't look for your PC",
                "Android asks your permission before Synk can find devices near this phone.",
                null,
                null,
                HelpAction.ALLOW_LOCAL_NETWORK,
                "Allow local network access",
                null,
                openAdvanced = true,
            )
            ConnectHelp.Reason.VPN -> Help(
                HelpIcon.SHIELD,
                "A VPN may be hiding your PC",
                "Turn off the VPN on this phone, or allow local network access in the VPN app.",
                null,
                null,
                HelpAction.NONE,
                null,
                null,
                openAdvanced = true,
            )
        }
    }

    private fun hotspotHelp(title: String, detail: String, hotspotOpens: Boolean) = Help(
        HelpIcon.NO_NETWORK,
        title,
        detail,
        null,
        null,
        if (hotspotOpens) HelpAction.OPEN_HOTSPOT else HelpAction.NONE,
        if (hotspotOpens) HOTSPOT_LABEL else null,
        if (hotspotOpens) HOTSPOT_NOTE else NO_HOTSPOT_SCREEN,
        openAdvanced = true,
    )

    /** Set once the hotspot button opened no settings screen; it stays for the app's run. */
    private var hotspotOpens = true

    /** What a discovered PC's `update_needed` value says to the user; null when the versions match. */
    fun updateNotice(updateNeeded: String): String? = when (updateNeeded) {
        "pc" -> "Update Synk on the PC"
        "phone" -> "Update this app"
        else -> null
    }

    /** Extra guidance shown under a card whose PC runs an older protocol. */
    fun updateHint(updateNeeded: String): String? =
        if (updateNeeded == "pc") "Open Synk on the PC and click Update" else null

    /** Whether "Connect by address" is open; it outlives the rebuilds that engine events cause. */
    private var advancedOpen = false

    // The connection-help state that last opened "Connect by address".
    private var advancedOpenedFor: ConnectHelp? = null

    /**
     * The address field. The caller keeps one instance and passes it to every [build], so a
     * rebuild triggered by an engine event does not lose what the user is typing.
     */
    fun newIpField(ctx: Context): EditText = EditText(ctx).apply {
        hint = "e.g. 192.168.1.20"
        contentDescription = "PC address"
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

        val connectedHost = snapshot.optString("connected_host", "").takeUnless { snapshot.isNull("connected_host") }
        val telemetry = snapshot.optJSONObject("telemetry")
        val delayUs = if (connectedHost != null) {
            LinkStatus.delayUs { key -> telemetry?.takeIf { it.has(key) }?.optLong(key) }
        } else {
            0L
        }
        val disconnect = {
            SynkNative.disconnectHost()
            onRefreshRequested()
        }

        col.addView(SynkRows.sectionLabel(ctx, "Nearby", first = true))
        val connectHelp = app.connectHelp
        val help = help(connectHelp, hotspotOpens)
        if (help != null) col.addView(helpCard(ctx, app, help, onRefreshRequested))
        // The PC being paired is told about in the help card, not again in a card of its own.
        val pairingPc = (connectHelp as? ConnectHelp.PairingClosed)?.pcName
        val shown = mutableSetOf<String>()
        val discovered = snapshot.optJSONArray("discovered_hosts")
        for (i in 0 until (discovered?.length() ?: 0)) {
            val h = discovered?.optJSONObject(i) ?: continue
            val name = h.optString("device_name")
            if (name == pairingPc) continue
            val deviceId = h.optString("device_id").ifEmpty { null }
            val ip = h.optString("ip")
            val port = h.optInt("control_port", 41721)
            val status = app.hostStatus.messageFor(deviceId, ip, SystemClock.elapsedRealtime())
            val updateNeeded = h.optString("update_needed")
            val card = nearby(h.optBoolean("is_trusted", false), updateNeeded, name == connectedHost, delayUs, status)
            val button = when (card.action) {
                Action.PAIR -> SynkRows.primaryButton(ctx, "Pair with $name") {
                    app.connect(ip, port, true, deviceId = deviceId)
                    Toasts.show(ctx, "Pairing with $name…")
                }
                Action.CONNECT -> SynkRows.primaryButton(ctx, "Connect") {
                    app.connect(ip, port, false, deviceId = deviceId)
                    Toasts.show(ctx, "Connecting to $name…")
                }
                Action.DISCONNECT -> SynkRows.secondaryButton(ctx, "Disconnect", onClick = disconnect)
                Action.UPDATE_APP -> SynkRows.primaryButton(ctx, "Get the update") { SettingsView.openReleases(ctx) }
                Action.NONE -> null
            }
            val detail: CharSequence = if (card.action == Action.DISCONNECT && delayUs > 0L) {
                SynkTheme.readout(ctx, connectedParts(delayUs))
            } else {
                card.detail
            }
            val hint = when {
                card.action == Action.PAIR -> "You will check that a 6-digit code matches on both screens."
                else -> updateHint(updateNeeded)
            }
            col.addView(pcCard(ctx, name, detail, button, hint, spaced = help != null || shown.isNotEmpty()))
            shown.add(name)
        }
        // Connected by address, or before discovery saw it: the link still gets its card.
        if (connectedHost != null && connectedHost !in shown) {
            val card = nearby(trusted = true, updateNeeded = "", connected = true, delayUs = delayUs)
            val detail: CharSequence = if (delayUs > 0L) SynkTheme.readout(ctx, connectedParts(delayUs)) else card.detail
            val button = SynkRows.secondaryButton(ctx, "Disconnect", onClick = disconnect)
            col.addView(pcCard(ctx, connectedHost, detail, button, null, spaced = help != null || shown.isNotEmpty()))
            shown.add(connectedHost)
        }
        // The help card already says why no PC shows up.
        if (shown.isEmpty() && help == null) {
            col.addView(
                SynkTheme.text(
                    ctx,
                    "Open Synk on your PC. It shows up here when both are on the same network.",
                    14f,
                    SynkTheme.fontMedium(ctx),
                    SynkTheme.TEXT_SECONDARY,
                    1.4f,
                ),
            )
        }

        val trustedHosts = snapshot.optJSONArray("trusted_hosts")
        if (trustedHosts != null && trustedHosts.length() > 0) {
            col.addView(SynkRows.sectionLabel(ctx, "Paired PCs"))
            for (i in 0 until trustedHosts.length()) {
                val h = trustedHosts.optJSONObject(i) ?: continue
                val id = h.optString("device_id")
                val name = h.optString("device_name")
                val ip = h.optString("ip")
                val port = h.optInt("control_port", 41721)
                val status = app.hostStatus.messageFor(id.ifEmpty { null }, ip.ifEmpty { null }, SystemClock.elapsedRealtime())
                val row = paired(name == connectedHost, ip.isNotEmpty(), status)
                val forget = {
                    val isLast = if (app.lastHostId != null) id == app.lastHostId else ip == app.lastHostIp
                    if (isLast) app.forgetLastHost()
                    app.hostStatus.clear(id, ip)
                    SynkNative.forgetHost(id)
                    onRefreshRequested()
                }
                if (row.showConnect && status != null) {
                    val card = SynkRows.surfaceCard(ctx).apply {
                        if (i > 0) (layoutParams as LinearLayout.LayoutParams).topMargin = SynkTheme.dp(ctx, 12)
                    }
                    card.addView(pcHead(ctx, name, row.detail))
                    val actions = LinearLayout(ctx).apply {
                        orientation = LinearLayout.HORIZONTAL
                        setPadding(0, SynkTheme.dp(ctx, 14), 0, 0)
                    }
                    actions.addView(
                        SynkRows.secondaryButton(ctx, "Forget", onClick = forget).apply {
                            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                                marginEnd = SynkTheme.dp(ctx, 12)
                            }
                        },
                    )
                    actions.addView(
                        SynkRows.primaryButton(ctx, "Connect") {
                            app.connect(ip, port, false, deviceId = id.ifEmpty { null })
                            Toasts.show(ctx, "Connecting to $name…")
                        }.apply {
                            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                        },
                    )
                    card.addView(actions)
                    col.addView(card)
                } else {
                    val trailing: View = if (row.showConnect) {
                        LinearLayout(ctx).apply {
                            orientation = LinearLayout.HORIZONTAL
                            addView(
                                SynkRows.primaryButton(ctx, "Connect") {
                                    app.connect(ip, port, false, deviceId = id.ifEmpty { null })
                                    Toasts.show(ctx, "Connecting to $name…")
                                }.apply {
                                    layoutParams = LinearLayout.LayoutParams(
                                        ViewGroup.LayoutParams.WRAP_CONTENT,
                                        ViewGroup.LayoutParams.WRAP_CONTENT,
                                    ).apply { marginEnd = SynkTheme.dp(ctx, 8) }
                                },
                            )
                            addView(SynkRows.secondaryButton(ctx, "Forget", onClick = forget))
                        }
                    } else {
                        SynkRows.secondaryButton(ctx, "Forget", onClick = forget)
                    }
                    col.addView(SynkRows.row(ctx, R.drawable.ic_monitor, name, row.detail, trailing))
                }
            }
        }

        // A not-detecting state opens it once when it starts; the user can still close it.
        if (help?.openAdvanced == true && connectHelp != advancedOpenedFor) advancedOpen = true
        advancedOpenedFor = connectHelp.takeIf { help?.openAdvanced == true }
        col.addView(SynkRows.sectionLabel(ctx, "Advanced"))
        val manual = SynkRows.surfaceCard(ctx)
        val chevron = ImageView(ctx).apply {
            importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
            layoutParams = LinearLayout.LayoutParams(SynkTheme.dp(ctx, 22), SynkTheme.dp(ctx, 22))
        }
        val toggleRow = SynkRows.row(ctx, R.drawable.ic_link, "Connect by address", "If your PC does not show up here", chevron)
        fun showAdvanced() {
            manual.visibility = if (advancedOpen) View.VISIBLE else View.GONE
            chevron.setImageResource(if (advancedOpen) R.drawable.ic_chevron_up else R.drawable.ic_chevron_down)
            toggleRow.stateDescription = if (advancedOpen) "Expanded" else "Collapsed"
        }
        toggleRow.apply {
            isClickable = true
            isFocusable = true
            setOnClickListener {
                advancedOpen = !advancedOpen
                showAdvanced()
            }
            SynkTheme.attachPressFeedback(this)
        }
        col.addView(toggleRow)
        manual.addView(
            SynkTheme.text(ctx, "PC address", 13f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_SECONDARY, 1.4f).apply {
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                setPadding(0, 0, 0, SynkTheme.dp(ctx, 6))
            },
        )
        manual.addView(ipInput)
        val btnRow = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(ctx, 12), 0, 0)
        }
        btnRow.addView(
            SynkRows.secondaryButton(ctx, "Pair") {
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
        manual.addView(btnRow)
        col.addView(manual)
        showAdvanced()

        scroll.addView(col)
        return scroll
    }

    // A refused pairing: the PC head, the PC's answer in a box, the quiet retry and Cancel. Not
    // detecting: an icon beside the title and detail, one button, and a quiet note.
    private fun helpCard(ctx: Context, app: SynkApp, help: Help, onRefreshRequested: () -> Unit): LinearLayout {
        val card = SynkRows.surfaceCard(ctx)
        if (help.icon == HelpIcon.PC) {
            card.addView(pcHead(ctx, help.title, help.detail))
        } else {
            val head = LinearLayout(ctx).apply { orientation = LinearLayout.HORIZONTAL }
            head.addView(
                ImageView(ctx).apply {
                    setImageResource(if (help.icon == HelpIcon.SHIELD) R.drawable.ic_shieldalert else R.drawable.ic_wifioff)
                    setColorFilter(SynkTheme.TEXT_PRIMARY)
                    importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                    val size = SynkTheme.dp(ctx, 22)
                    layoutParams = LinearLayout.LayoutParams(size, size).apply {
                        marginEnd = SynkTheme.dp(ctx, 14)
                        topMargin = SynkTheme.dp(ctx, 2)
                    }
                },
            )
            head.addView(
                LinearLayout(ctx).apply {
                    orientation = LinearLayout.VERTICAL
                    layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                    addView(SynkTheme.text(ctx, help.title, 17f, SynkTheme.fontSemiBold(ctx), SynkTheme.TEXT_PRIMARY, 1.3f))
                    addView(
                        SynkTheme.text(ctx, help.detail, 14f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_SECONDARY, 1.4f).apply {
                            setPadding(0, SynkTheme.dp(ctx, 4), 0, 0)
                        },
                    )
                },
            )
            card.addView(head)
        }
        if (help.message != null) {
            val text = SpannableString(help.message)
            help.bold?.let { bold ->
                val start = help.message.indexOf(bold)
                if (start >= 0) text.setSpan(TypefaceSpan(SynkTheme.fontBold(ctx)), start, start + bold.length, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
            }
            card.addView(
                SynkTheme.text(ctx, text, 15f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_PRIMARY, 1.4f).apply {
                    background = SynkTheme.roundedBox(
                        fillColor = SynkTheme.BG_BADGE,
                        strokeColor = SynkTheme.BORDER_SUBTLE,
                        radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
                        strokePx = SynkTheme.dp(ctx, 1),
                    )
                    val p = SynkTheme.dp(ctx, 14)
                    setPadding(p, p, p, p)
                    layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                        topMargin = SynkTheme.dp(ctx, 16)
                    }
                },
            )
        }
        val button = when (help.action) {
            HelpAction.CANCEL_RETRY -> SynkRows.secondaryButton(ctx, help.actionLabel.orEmpty()) {
                app.cancelPairingRetry()
                onRefreshRequested()
            }
            HelpAction.OPEN_HOTSPOT -> SynkRows.primaryButton(ctx, help.actionLabel.orEmpty()) {
                if (!app.openHotspotSettings()) {
                    hotspotOpens = false
                    onRefreshRequested()
                }
            }.apply { text = withIcon(ctx, R.drawable.ic_hotspot, SynkTheme.ACCENT_DARK, help.actionLabel.orEmpty()) }
            HelpAction.ALLOW_LOCAL_NETWORK -> SynkRows.primaryButton(ctx, help.actionLabel.orEmpty()) { app.requestLocalNetworkPermission() }
            HelpAction.NONE -> null
        }
        // The retry note sits above Cancel; a not-detecting note explains its button from below.
        val note = help.note?.let { note ->
            val icon = help.action == HelpAction.CANCEL_RETRY
            SynkTheme.text(
                ctx,
                if (icon) withIcon(ctx, R.drawable.ic_refresh, SynkTheme.TEXT_SECONDARY, note) else note,
                14f,
                SynkTheme.fontMedium(ctx),
                SynkTheme.TEXT_SECONDARY,
                1.4f,
            ).apply { setPadding(0, SynkTheme.dp(ctx, if (icon) 12 else 10), 0, 0) }
        }
        if (help.action == HelpAction.CANCEL_RETRY) note?.let(card::addView)
        if (button != null) {
            button.ellipsize = TextUtils.TruncateAt.END
            button.layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = SynkTheme.dp(ctx, if (help.action == HelpAction.CANCEL_RETRY) 14 else 16)
            }
            card.addView(button)
        }
        if (help.action != HelpAction.CANCEL_RETRY) note?.let(card::addView)
        return card
    }

    // A small icon in [color] before [label], 8 dp apart, centred on the text.
    private fun withIcon(ctx: Context, iconRes: Int, color: Int, label: String): CharSequence {
        val icon = requireNotNull(ctx.getDrawable(iconRes)).mutate().apply {
            setTint(color)
            setBounds(0, 0, intrinsicWidth, intrinsicHeight)
        }
        val gap = InsetDrawable(icon, 0, 0, SynkTheme.dp(ctx, 8), 0).apply {
            setBounds(0, 0, icon.intrinsicWidth + SynkTheme.dp(ctx, 8), icon.intrinsicHeight)
        }
        return SpannableString("  $label").apply {
            setSpan(ImageSpan(gap, DynamicDrawableSpan.ALIGN_CENTER), 0, 1, Spanned.SPAN_EXCLUSIVE_EXCLUSIVE)
        }
    }

    // A PC tile and name over its status line, then the card's full-width button and an optional hint.
    private fun pcCard(ctx: Context, name: String, detail: CharSequence, button: TextView?, help: String?, spaced: Boolean): LinearLayout {
        val card = SynkRows.surfaceCard(ctx).apply {
            if (spaced) (layoutParams as LinearLayout.LayoutParams).topMargin = SynkTheme.dp(ctx, 12)
        }
        card.addView(pcHead(ctx, name, detail))
        if (button != null) {
            button.ellipsize = TextUtils.TruncateAt.END
            button.layoutParams = LinearLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.WRAP_CONTENT).apply {
                topMargin = SynkTheme.dp(ctx, 16)
            }
            card.addView(button)
        }
        if (help != null) {
            card.addView(
                SynkTheme.text(ctx, help, 14f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_SECONDARY, 1.4f).apply {
                    setPadding(0, SynkTheme.dp(ctx, 10), 0, 0)
                },
            )
        }
        return card
    }

    // The PC tile beside its name over a status line.
    private fun pcHead(ctx: Context, name: String, detail: CharSequence): LinearLayout {
        val head = LinearLayout(ctx).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
        }
        head.addView(
            ImageView(ctx).apply {
                setImageResource(R.drawable.ic_monitor)
                setColorFilter(SynkTheme.TEXT_PRIMARY)
                scaleType = ImageView.ScaleType.CENTER
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                background = SynkTheme.roundedBox(
                    fillColor = SynkTheme.BG_BADGE,
                    strokeColor = SynkTheme.BORDER_SUBTLE,
                    radiusPx = SynkTheme.dp(ctx, SynkTheme.RADIUS_CONTROL_DP).toFloat(),
                    strokePx = SynkTheme.dp(ctx, 1),
                )
                val size = SynkTheme.dp(ctx, PC_TILE_DP)
                layoutParams = LinearLayout.LayoutParams(size, size).apply { marginEnd = SynkTheme.dp(ctx, 14) }
            },
        )
        head.addView(
            LinearLayout(ctx).apply {
                orientation = LinearLayout.VERTICAL
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
                addView(
                    SynkTheme.text(ctx, name, 17f, SynkTheme.fontSemiBold(ctx), SynkTheme.TEXT_PRIMARY, 1.25f).apply {
                        maxLines = 2
                        ellipsize = TextUtils.TruncateAt.END
                    },
                )
                addView(SynkTheme.text(ctx, detail, 14f, SynkTheme.fontMedium(ctx), SynkTheme.TEXT_SECONDARY, 1.4f))
            },
        )
        return head
    }

    private const val PC_TILE_DP = 44
}
