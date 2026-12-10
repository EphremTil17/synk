package aa.synk.ui

import aa.synk.PairingInfo
import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.security.BiometricGate
import aa.synk.service.SynkForegroundService
import aa.synk.trackpad.Buttons
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import aa.synk.ui.views.DevicesView
import aa.synk.ui.views.PairingSheet
import aa.synk.ui.views.SettingsView
import aa.synk.ui.views.TrackpadScreen
import android.Manifest
import android.app.Activity
import android.app.Dialog
import android.content.pm.PackageManager
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Handler
import android.os.Looper
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import org.json.JSONObject
import java.util.Locale

/**
 * Root activity: edge-to-edge shell, unlock gate, tab navigation between Devices, Trackpad and
 * Settings, and the pairing dialog. It is driven by engine events (no polling except a
 * once-per-second latency read while the trackpad is on screen) and handles configuration
 * changes itself, so rotation or a theme change keeps the current tab and the pairing dialog.
 */
class MainActivity : Activity() {

    private lateinit var app: SynkApp
    private lateinit var contentContainer: FrameLayout
    private lateinit var navBar: LinearLayout
    private lateinit var statusDot: View
    private lateinit var pageTitle: TextView
    private lateinit var telemetryPill: TextView
    private lateinit var tabDevices: TextView
    private lateinit var tabTrackpad: TextView
    private lateinit var tabSettings: TextView

    private val main = Handler(Looper.getMainLooper())
    private var engineReady = false
    private var resumed = false
    private var currentTab = Tab.DEVICES
    private var tabBuilt = false
    private var latestRttUs = 0L
    private var latencyText = LATENCY_PLACEHOLDER
    private var pairingDialog: Dialog? = null
    private var shownPairing: PairingInfo? = null
    private var ipField: EditText? = null
    private var promptSignal: CancellationSignal? = null
    private var prompting = false

    private val latencyPoll = object : Runnable {
        override fun run() {
            readLatency()
            main.postDelayed(this, LATENCY_POLL_MS)
        }
    }

    private enum class Tab(val label: String) {
        DEVICES("Devices"),
        TRACKPAD("Trackpad"),
        SETTINGS("Settings"),
    }

    companion object {
        private const val LATENCY_POLL_MS = 1000L
        private const val LATENCY_PLACEHOLDER = "-- / -- ms"
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        app = application as SynkApp
        @Suppress("DEPRECATION") // still needed below API 35; edge-to-edge is the default from 35
        window.setDecorFitsSystemWindows(false)
        requestRuntimePermissions()

        engineReady = app.ensureEngine()
        if (engineReady) {
            SynkForegroundService.start(this)
            setContentView(buildShellLayout())
        } else {
            setContentView(engineFailureView())
        }
    }

    override fun onResume() {
        super.onResume()
        if (!engineReady) return
        resumed = true
        SynkForegroundService.uiEventListener = { onEngineEvent(it) }
        // Closes a dialog whose prompt ended while paused, even if the unlock prompt comes first.
        showPendingPairing()
        if (app.isSessionUnlocked) {
            revealContent()
        } else {
            contentContainer.visibility = View.INVISIBLE
            syncVisibility()
            promptUnlock()
        }
    }

    override fun onPause() {
        super.onPause()
        if (!engineReady) return
        resumed = false
        promptSignal?.cancel()
        promptSignal = null
        Buttons.state.releaseAll()
        SynkForegroundService.uiEventListener = null
        syncVisibility()
    }

    override fun onDestroy() {
        pairingDialog?.dismiss()
        super.onDestroy()
    }

    private fun requestRuntimePermissions() {
        val perms = mutableListOf<String>()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            perms.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        if (Build.VERSION.SDK_INT >= 37) {
            perms.add("android.permission.ACCESS_LOCAL_NETWORK")
        }

        val missing = perms.filter { checkSelfPermission(it) != PackageManager.PERMISSION_GRANTED }
        if (missing.isNotEmpty()) {
            requestPermissions(missing.toTypedArray(), 42)
        }
    }

    private fun engineFailureView(): View = TextView(this).apply {
        text = "Synk could not start its engine. Restart the app, or clear its storage if this repeats."
        textSize = 15f
        setTextColor(SynkTheme.TEXT_PRIMARY)
        setBackgroundColor(SynkTheme.BG_CANVAS)
        gravity = Gravity.CENTER
        setPadding(SynkTheme.dp(this@MainActivity, 24), 0, SynkTheme.dp(this@MainActivity, 24), 0)
    }

    private fun promptUnlock() {
        if (prompting) return
        prompting = true
        promptSignal = BiometricGate.ensureUnlocked(
            activity = this,
            onUnlocked = {
                prompting = false
                promptSignal = null
                revealContent()
            },
            onUserCancelled = {
                prompting = false
                finish()
            },
            onInterrupted = { prompting = false },
        )
    }

    private fun revealContent() {
        contentContainer.visibility = View.VISIBLE
        if (!tabBuilt || (app.uiStale && currentTab == Tab.DEVICES)) {
            showTab(currentTab)
        }
        app.uiStale = false
        updateHeaderStatus()
        showPendingPairing()
        syncVisibility()
    }

    // Wi-Fi locks and the latency poll follow what is actually on screen.
    private fun syncVisibility() {
        val visible = resumed && app.isSessionUnlocked
        val onTrackpad = visible && currentTab == Tab.TRACKPAD
        app.netLocks.setTrackpadVisible(onTrackpad)
        app.netLocks.setDevicesVisible(visible && currentTab == Tab.DEVICES)

        main.removeCallbacks(latencyPoll)
        if (onTrackpad) {
            readLatency()
            main.postDelayed(latencyPoll, LATENCY_POLL_MS)
        }
    }

    private fun buildShellLayout(): View {
        val root = LinearLayout(this).apply {
            orientation = LinearLayout.VERTICAL
            setBackgroundColor(SynkTheme.BG_CANVAS)
            layoutParams = ViewGroup.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.MATCH_PARENT,
            )
        }

        // Respect status bar, gesture nav, and the soft keyboard (IME) insets.
        root.setOnApplyWindowInsetsListener { v, insets ->
            val sysBars = insets.getInsets(WindowInsets.Type.systemBars())
            val ime = insets.getInsets(WindowInsets.Type.ime())
            val imeVisible = insets.isVisible(WindowInsets.Type.ime())
            val hPad = SynkTheme.dp(this, 20)
            val bottomInset = maxOf(sysBars.bottom, ime.bottom)

            v.setPadding(
                hPad,
                sysBars.top + SynkTheme.dp(this, 10),
                hPad,
                bottomInset + SynkTheme.dp(this, 10),
            )
            if (::navBar.isInitialized) {
                // Step the bottom nav out of the way while typing so the key bar sits flush above the keyboard.
                navBar.visibility = if (imeVisible) View.GONE else View.VISIBLE
            }
            insets
        }

        // Top brand bar: `Synk`, live status dot, latency pill.
        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, 0, 0, SynkTheme.dp(this@MainActivity, 10))
        }
        val brandRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        brandRow.addView(TextView(this).apply {
            text = "Synk"
            textSize = 15f
            typeface = SynkTheme.fontBold(this@MainActivity)
            setTextColor(SynkTheme.TEXT_PRIMARY)
        })
        statusDot = View(this).apply {
            val size = SynkTheme.dp(this@MainActivity, 7)
            layoutParams = LinearLayout.LayoutParams(size, size).apply {
                marginStart = SynkTheme.dp(this@MainActivity, 8)
            }
            background = GradientDrawable().apply {
                shape = GradientDrawable.OVAL
                setColor(SynkTheme.STATUS_IDLE)
            }
        }
        brandRow.addView(statusDot)
        topBar.addView(brandRow)

        // Fixed width so a text change never re-measures the window.
        telemetryPill = SynkRows.monoPill(this, "IDLE").apply {
            gravity = Gravity.CENTER
            layoutParams = LinearLayout.LayoutParams(
                SynkTheme.dp(this@MainActivity, 116),
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
        }
        topBar.addView(telemetryPill)
        root.addView(topBar)

        pageTitle = TextView(this).apply {
            text = currentTab.label
            textSize = 26f
            typeface = SynkTheme.fontBold(this@MainActivity)
            setTextColor(SynkTheme.TEXT_PRIMARY)
            setPadding(0, 0, 0, SynkTheme.dp(this@MainActivity, 14))
        }
        root.addView(pageTitle)

        // Hidden until the unlock gate passes.
        contentContainer = FrameLayout(this).apply {
            visibility = View.INVISIBLE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                0,
                1f,
            )
        }
        root.addView(contentContainer)

        navBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            val pad = SynkTheme.dp(this@MainActivity, 4)
            setPadding(pad, pad, pad, pad)
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_SURFACE,
                strokeColor = SynkTheme.BORDER_HAIRLINE,
                radiusPx = SynkTheme.dp(this@MainActivity, 14).toFloat(),
                strokePx = SynkTheme.dp(this@MainActivity, 1),
            )
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                topMargin = SynkTheme.dp(this@MainActivity, 12)
            }
        }
        tabDevices = makeNavPill(Tab.DEVICES)
        tabTrackpad = makeNavPill(Tab.TRACKPAD)
        tabSettings = makeNavPill(Tab.SETTINGS)
        navBar.addView(tabDevices)
        navBar.addView(tabTrackpad)
        navBar.addView(tabSettings)
        root.addView(navBar)

        return root
    }

    private fun makeNavPill(tab: Tab): TextView {
        return TextView(this).apply {
            text = tab.label
            textSize = 13.5f
            gravity = Gravity.CENTER
            setPadding(0, SynkTheme.dp(this@MainActivity, 11), 0, SynkTheme.dp(this@MainActivity, 11))
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            isClickable = true
            isFocusable = true
            setOnClickListener { showTab(tab) }
            SynkTheme.attachPressFeedback(this)
        }
    }

    private fun showTab(tab: Tab) {
        currentTab = tab
        tabBuilt = true
        pageTitle.text = tab.label
        styleNavPill(tabDevices, tab == Tab.DEVICES)
        styleNavPill(tabTrackpad, tab == Tab.TRACKPAD)
        styleNavPill(tabSettings, tab == Tab.SETTINGS)

        // The address field outlives the screens: it is moved into each new Devices screen with its
        // text and cursor, and gets focus (and the keyboard) back if it had them.
        val ip = ipField ?: DevicesView.newIpField(this).also { ipField = it }
        val refocus = tab == Tab.DEVICES && ip.hasFocus()
        val keyboardUp = refocus && ip.rootWindowInsets?.isVisible(WindowInsets.Type.ime()) == true
        (ip.parent as? ViewGroup)?.removeView(ip)

        val view = when (tab) {
            Tab.DEVICES -> DevicesView.build(this, app, JSONObject(SynkNative.getSnapshotJson()), ip) { showTab(Tab.DEVICES) }
            Tab.TRACKPAD -> TrackpadScreen.build(this)
            Tab.SETTINGS -> SettingsView.build(this, app) {
                app.lockSession()
                contentContainer.visibility = View.INVISIBLE
                syncVisibility()
                promptUnlock()
            }
        }

        contentContainer.removeAllViews()
        contentContainer.addView(view)
        if (refocus) {
            ip.requestFocus()
            if (keyboardUp) getSystemService(InputMethodManager::class.java)?.showSoftInput(ip, 0)
        }
        updateHeaderStatus()
        syncVisibility()
    }

    private fun styleNavPill(pill: TextView, active: Boolean) {
        if (active) {
            pill.typeface = SynkTheme.fontSemiBold(this)
            pill.setTextColor(SynkTheme.ACCENT_DARK)
            pill.background = SynkTheme.roundedBox(
                fillColor = SynkTheme.ACCENT_WHITE,
                radiusPx = SynkTheme.dp(this, 10).toFloat(),
            )
        } else {
            pill.typeface = SynkTheme.fontMedium(this)
            pill.setTextColor(SynkTheme.TEXT_SECONDARY)
            pill.background = null
        }
    }

    // Engine events arrive on the main thread; the service has already updated SynkApp's link state.
    private fun onEngineEvent(ev: JSONObject) {
        when (ev.optString("type")) {
            "HostsChanged" -> refreshDevices()
            "PairingPrompt", "PairingResolved" -> showPendingPairing()
            "Connected" -> {
                Toast.makeText(this, "Connected to ${ev.optString("host_name")}", Toast.LENGTH_SHORT).show()
                refreshDevices()
                updateHeaderStatus()
            }
            "Disconnected" -> {
                latestRttUs = 0L
                refreshDevices()
                updateHeaderStatus()
            }
            "LatencySample" -> {
                latestRttUs = ev.optLong("rtt_us", 0L)
                updateHeaderStatus()
            }
        }
    }

    // The address field survives the rebuild (see showTab), so the list refreshes while the user types.
    private fun refreshDevices() {
        if (currentTab == Tab.DEVICES) showTab(Tab.DEVICES)
    }

    // The dialog always shows the prompt in app.pendingPairing: one that was resolved or replaced
    // while the activity was paused is closed, and an answer only goes to the prompt it was shown for.
    private fun showPendingPairing() {
        val pending = app.pendingPairing
        if (pending !== shownPairing) {
            pairingDialog?.dismiss()
            pairingDialog = null
            shownPairing = null
        }
        if (pending == null || !resumed || !app.isSessionUnlocked || pairingDialog?.isShowing == true) return
        shownPairing = pending
        pairingDialog = PairingSheet.show(
            ctx = this,
            hostName = pending.hostName,
            sasCode = pending.sasCode,
            fingerprintShort = pending.fingerprintShort,
        ) { approve ->
            pairingDialog = null
            shownPairing = null
            if (app.pendingPairing === pending) {
                app.pendingPairing = null
                SynkNative.respondPairing(approve)
            }
        }
    }

    private fun updateHeaderStatus() {
        val connected = app.connectedHost != null
        (statusDot.background as? GradientDrawable)?.setColor(
            if (connected) SynkTheme.STATUS_GREEN else SynkTheme.STATUS_IDLE,
        )
        setPill(
            when {
                !connected -> "IDLE"
                currentTab == Tab.TRACKPAD -> latencyText
                latestRttUs > 0 -> String.format(Locale.US, "%.1f ms", latestRttUs / 1000.0)
                else -> "LIVE"
            },
        )
    }

    // p50 / p99 touch-to-wire latency in ms, from the engine's histogram.
    private fun readLatency() {
        val telemetry = try {
            JSONObject(SynkNative.getSnapshotJson()).optJSONObject("telemetry")
        } catch (_: org.json.JSONException) {
            null
        }
        val p50 = telemetry?.optLong("touch_to_wire_p50_us", 0L) ?: 0L
        val p99 = telemetry?.optLong("touch_to_wire_p99_us", 0L) ?: 0L
        latencyText = if (p50 == 0L && p99 == 0L) {
            LATENCY_PLACEHOLDER
        } else {
            String.format(Locale.US, "%.1f / %.1f ms", p50 / 1000.0, p99 / 1000.0)
        }
        updateHeaderStatus()
    }

    private fun setPill(text: String) {
        if (telemetryPill.text.toString() != text) telemetryPill.text = text
    }
}
