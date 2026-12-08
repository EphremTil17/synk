package aa.synk.ui

import aa.synk.SynkApp
import aa.synk.nativebridge.SynkNative
import aa.synk.security.BiometricGate
import aa.synk.service.SynkForegroundService
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import aa.synk.ui.views.DevicesView
import aa.synk.ui.views.PairingSheet
import aa.synk.ui.views.SettingsView
import aa.synk.ui.views.TrackpadScreen
import android.Manifest
import android.app.Dialog
import android.content.pm.PackageManager
import android.graphics.drawable.GradientDrawable
import android.os.Build
import android.os.Bundle
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.widget.FrameLayout
import android.widget.LinearLayout
import android.widget.TextView
import android.widget.Toast
import androidx.appcompat.app.AppCompatActivity
import androidx.core.app.ActivityCompat
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import org.json.JSONObject

/**
 * Thin tree-branch root activity coordinating:
 * - Edge-to-edge WindowInsets & matte-black Outfit chrome
 * - Smart BiometricGate unlock flow
 * - Event-driven Rust engine updates (zero polling timers)
 * - Clean tab navigation across Devices, Trackpad, and Settings views
 */
class MainActivity : AppCompatActivity() {

    private lateinit var contentContainer: FrameLayout
    private lateinit var navBar: LinearLayout
    private lateinit var statusDot: View
    private lateinit var pageTitle: TextView
    private lateinit var telemetryPill: TextView
    private lateinit var tabDevices: TextView
    private lateinit var tabTrackpad: TextView
    private lateinit var tabSettings: TextView

    private var currentTab = Tab.DEVICES
    private var latestRttUs: Long = 0L
    private var liveTrackpadHz: Int = 0
    private var pairingDialog: Dialog? = null

    private enum class Tab(val label: String) {
        DEVICES("Devices"),
        TRACKPAD("Trackpad"),
        SETTINGS("Settings"),
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        requestRuntimePermissions()
        SynkForegroundService.start(this)

        setContentView(buildShellLayout())
        SynkForegroundService.uiEventListener = { ev -> runOnUiThread { onEngineEvent(ev) } }
    }

    override fun onResume() {
        super.onResume()
        BiometricGate.ensureUnlocked(
            activity = this,
            onUnlocked = {
                contentContainer.visibility = View.VISIBLE
                showTab(currentTab)
                updateHeaderStatus()
            },
            onCancelled = { finish() },
        )
    }

    override fun onPause() {
        super.onPause()
        SynkForegroundService.setLowLatencyMode(this, false)
    }

    override fun onDestroy() {
        SynkForegroundService.uiEventListener = null
        pairingDialog?.dismiss()
        super.onDestroy()
    }

    private fun requestRuntimePermissions() {
        val perms = mutableListOf<String>()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            perms.add(Manifest.permission.POST_NOTIFICATIONS)
        }
        perms.add("android.permission.ACCESS_LOCAL_NETWORK")

        val missing = perms.filter {
            ContextCompat.checkSelfPermission(this, it) != PackageManager.PERMISSION_GRANTED
        }
        if (missing.isNotEmpty()) {
            ActivityCompat.requestPermissions(this, missing.toTypedArray(), 42)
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

        // Respect Pixel 10 Pro XL status bar, gesture nav, AND soft keyboard (IME) insets cleanly.
        ViewCompat.setOnApplyWindowInsetsListener(root) { v, insets ->
            val sysBars = insets.getInsets(WindowInsetsCompat.Type.systemBars())
            val ime = insets.getInsets(WindowInsetsCompat.Type.ime())
            val imeVisible = insets.isVisible(WindowInsetsCompat.Type.ime())
            val hPad = SynkTheme.dp(this, 20)
            val bottomInset = maxOf(sysBars.bottom, ime.bottom)

            v.setPadding(
                hPad,
                sysBars.top + SynkTheme.dp(this, 10),
                hPad,
                bottomInset + SynkTheme.dp(this, 10),
            )
            if (::navBar.isInitialized) {
                // Step bottom nav out of the way while typing/dictating so the live bar sits flush above Gboard.
                navBar.visibility = if (imeVisible) View.GONE else View.VISIBLE
            }
            insets
        }

        // Top brand bar (matches Windows titlebar: `Synk` + live status dot + telemetry pill)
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

        telemetryPill = SynkRows.monoPill(this, "IDLE")
        topBar.addView(telemetryPill)
        root.addView(topBar)

        // Large WhisperDoc-style section heading
        pageTitle = TextView(this).apply {
            text = currentTab.label
            textSize = 26f
            typeface = SynkTheme.fontBold(this@MainActivity)
            setTextColor(SynkTheme.TEXT_PRIMARY)
            setPadding(0, 0, 0, SynkTheme.dp(this@MainActivity, 14))
        }
        root.addView(pageTitle)

        // Dynamic view host (hidden until BiometricGate succeeds)
        contentContainer = FrameLayout(this).apply {
            visibility = View.INVISIBLE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                0,
                1f,
            )
        }
        root.addView(contentContainer)

        // Bottom segmented matte pill navigation bar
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
        pageTitle.text = tab.label
        styleNavPill(tabDevices, tab == Tab.DEVICES)
        styleNavPill(tabTrackpad, tab == Tab.TRACKPAD)
        styleNavPill(tabSettings, tab == Tab.SETTINGS)

        SynkForegroundService.setLowLatencyMode(this, tab == Tab.TRACKPAD)

        val view = when (tab) {
            Tab.DEVICES -> {
                val snap = JSONObject(SynkNative.getSnapshotJson())
                DevicesView.build(this, snap) { showTab(Tab.DEVICES) }
            }
            Tab.TRACKPAD -> TrackpadScreen.build(this) { hz ->
                liveTrackpadHz = hz
                updateHeaderStatus()
            }
            Tab.SETTINGS -> SettingsView.build(this, application as SynkApp) {
                val app = application as SynkApp
                app.lockSession()
                contentContainer.visibility = View.INVISIBLE
                BiometricGate.ensureUnlocked(
                    activity = this,
                    onUnlocked = { contentContainer.visibility = View.VISIBLE },
                    onCancelled = { finish() },
                )
            }
        }

        contentContainer.removeAllViews()
        contentContainer.addView(view)
        updateHeaderStatus()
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

    private fun onEngineEvent(ev: JSONObject) {
        when (ev.optString("type")) {
            "HostDiscovered" -> {
                if (currentTab == Tab.DEVICES) showTab(Tab.DEVICES)
            }
            "PairingPrompt" -> {
                pairingDialog?.dismiss()
                pairingDialog = PairingSheet.show(
                    ctx = this,
                    hostName = ev.optString("host_name", "Windows PC"),
                    sasCode = ev.optString("sas_code", "------"),
                    fingerprintShort = ev.optString("fingerprint_short", ""),
                ) { approve ->
                    SynkNative.respondPairing(approve)
                }
            }
            "Connected" -> {
                Toast.makeText(this, "Connected to ${ev.optString("host_name")}", Toast.LENGTH_SHORT).show()
                if (currentTab == Tab.DEVICES) showTab(Tab.DEVICES)
                updateHeaderStatus()
            }
            "Disconnected" -> {
                if (currentTab == Tab.DEVICES) showTab(Tab.DEVICES)
                updateHeaderStatus()
            }
            "LatencySample" -> {
                latestRttUs = ev.optLong("rtt_us", 0L)
                updateHeaderStatus()
            }
            "Error" -> {
                Toast.makeText(this, ev.optString("message"), Toast.LENGTH_LONG).show()
            }
        }
    }

    private fun updateHeaderStatus() {
        val snap = JSONObject(SynkNative.getSnapshotJson())
        val host = snap.optString("connected_host", "")
        val connected = host.isNotEmpty() && host != "null"

        (statusDot.background as? GradientDrawable)?.setColor(
            if (connected) SynkTheme.STATUS_GREEN else SynkTheme.STATUS_IDLE,
        )

        telemetryPill.text = when {
            !connected -> "IDLE"
            currentTab == Tab.TRACKPAD && liveTrackpadHz > 0 -> "$liveTrackpadHz Hz"
            latestRttUs > 0 -> String.format("%.1f ms", latestRttUs / 1000.0)
            else -> "LIVE"
        }
    }
}
