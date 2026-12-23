package aa.synk.ui

import aa.synk.PairingInfo
import aa.synk.R
import aa.synk.SynkApp
import aa.synk.files.TransferFilter
import aa.synk.files.TransferHub
import aa.synk.nativebridge.SynkNative
import aa.synk.security.BiometricGate
import aa.synk.service.SynkForegroundService
import aa.synk.trackpad.Buttons
import aa.synk.ui.components.GlideTabBar
import aa.synk.ui.components.HeaderCluster
import aa.synk.ui.components.SynkRows
import aa.synk.ui.components.SynkTheme
import aa.synk.ui.views.DevicesView
import aa.synk.ui.views.FilesView
import aa.synk.ui.views.PairingSheet
import aa.synk.ui.views.SettingsView
import aa.synk.ui.views.TrackpadScreen
import android.Manifest
import android.app.Activity
import android.app.Dialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.os.Bundle
import android.os.CancellationSignal
import android.os.Handler
import android.os.Looper
import android.provider.DocumentsContract
import android.text.TextUtils
import android.util.TypedValue
import android.view.Choreographer
import android.view.Gravity
import android.view.View
import android.view.ViewGroup
import android.view.WindowInsets
import android.view.inputmethod.InputMethodManager
import android.widget.EditText
import android.widget.FrameLayout
import android.widget.ImageView
import android.widget.LinearLayout
import android.widget.TextView
import org.json.JSONObject

/**
 * Root activity: edge-to-edge shell, unlock gate, tab navigation between Trackpad, Files, Devices
 * and Settings (opening on the trackpad once a PC is paired), the system pickers the Files tab and
 * Settings use, and the pairing dialog. It is driven by engine events (no polling except a
 * once-per-second latency read while the trackpad is on screen) and handles configuration
 * changes itself, so rotation or a theme change keeps the current tab and the pairing dialog.
 */
class MainActivity : Activity() {

    private lateinit var app: SynkApp
    private lateinit var contentContainer: FrameLayout
    private lateinit var crashBanner: View
    private lateinit var navBar: GlideTabBar
    private lateinit var pageTitle: TextView
    private lateinit var cluster: HeaderCluster

    private val main = Handler(Looper.getMainLooper())

    // A tap on the bar moves the pill at once; the heavy view switch follows two frames later, so
    // the first frame draws the tap's feedback before any build. Several taps in that time show
    // only the last.
    private val tabSwitch = DeferredCommit<Tab>(
        post = { run ->
            val choreographer = Choreographer.getInstance()
            choreographer.postFrameCallback { choreographer.postFrameCallback { run() } }
        },
        commit = { showTab(it) },
    )

    private val filesRequest = FilesRequest()
    private var engineReady = false
    private var resumed = false
    private var currentTab = Tab.TRACKPAD
    private var switchOnConnect = false
    private var trackpad: TrackpadScreen.Built? = null
    private var filesView: FilesView? = null

    // What the Files tab lists, kept until the app is opened afresh.
    private var filesFilter = TransferFilter.ALL
    private var tabBuilt = false
    private var refreshSaveTo: (() -> Unit)? = null
    private var refreshUpdate: (() -> Unit)? = null

    // Debug builds can stand a demo hub in for the engine's (see Demo); release builds never do.
    private var demoHub: TransferHub? = null
    private val hub: TransferHub get() = demoHub ?: app.transfers
    private var pairingDialog: Dialog? = null
    private var shownPairing: PairingInfo? = null
    private var ipField: EditText? = null
    private var promptSignal: CancellationSignal? = null
    private var prompting = false

    private val latencyPoll = object : Runnable {
        override fun run() {
            updateHeaderStatus()
            main.postDelayed(this, LATENCY_POLL_MS)
        }
    }

    companion object {
        private const val STATE_TAB = "tab"
        private const val BRAND_MARK_BOX_SP = 40
        private const val LATENCY_POLL_MS = 1000L
        private const val REQ_SEND_FILES = 1
        private const val REQ_SEND_FOLDER = 2
        private const val REQ_SAVE_TREE = 3
    }

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        app = application as SynkApp
        // The service keeps the process alive after the app is closed; a fresh open starts with
        // voice typing available again.
        if (savedInstanceState == null) app.privateKeyboard = false
        @Suppress("DEPRECATION") // still needed below API 35; edge-to-edge is the default from 35
        window.setDecorFitsSystemWindows(false)
        requestRuntimePermissions()

        filesRequest.launched(intent.action, intent.flags, recreated = savedInstanceState != null)
        demoHub = Demo.hub(intent)
        engineReady = app.ensureEngine()
        if (engineReady) {
            SynkForegroundService.start(this)
            val saved = savedInstanceState?.getString(STATE_TAB)?.let { name -> Tab.entries.firstOrNull { it.name == name } }
            val asked = if (filesRequest.take()) Tab.FILES else Demo.tab(intent)
            currentTab = Tab.start(app.connectedHost != null, pairedCount(), saved ?: asked)
            setContentView(buildShellLayout())
        } else {
            setContentView(engineFailureView())
        }
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        filesRequest.launched(intent.action, intent.flags)
        val demo = Demo.hub(intent) ?: return
        demoHub = demo
        if (engineReady) showTab(Demo.tab(intent) ?: currentTab)
    }

    // Back ends selecting on the Files tab before it leaves the app.
    @Suppress("OVERRIDE_DEPRECATION")
    override fun onBackPressed() {
        if (::contentContainer.isInitialized && (contentContainer.getChildAt(0) as? FilesView)?.endSelection() == true) return
        @Suppress("DEPRECATION")
        super.onBackPressed()
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        outState.putString(STATE_TAB, currentTab.name)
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
            updateCrashBanner()
            syncVisibility()
            promptUnlock()
        }
    }

    override fun onPause() {
        super.onPause()
        if (!engineReady) return
        resumed = false
        switchOnConnect = false
        promptSignal?.cancel()
        promptSignal = null
        Buttons.state.releaseAll()
        SynkForegroundService.uiEventListener = null
        syncVisibility()
    }

    override fun onDestroy() {
        tabSwitch.cancel()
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
        textSize = 16f
        setTextColor(SynkTheme.TEXT_PRIMARY)
        setBackgroundColor(SynkTheme.BG_CANVAS)
        gravity = Gravity.CENTER
        setPadding(SynkTheme.dp(this@MainActivity, 24), 0, SynkTheme.dp(this@MainActivity, 24), 0)
    }

    private fun promptUnlock() {
        if (prompting) return
        prompting = true
        var signal: CancellationSignal? = null
        signal = BiometricGate.ensureUnlocked(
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
            onInterrupted = {
                prompting = false
                // A relaunch (launcher, notification) pauses the activity and cancels the prompt,
                // but the cancel can report back only after the next onResume, which skipped
                // prompting while this one was in flight: prompt again, or the content stays hidden.
                if (resumed && signal?.isCanceled == true) promptUnlock()
            },
        )
        promptSignal = signal
    }

    private fun revealContent() {
        contentContainer.visibility = View.VISIBLE
        if (filesRequest.take()) {
            // The tab changes as if the user had tapped it; with no tab built yet, Files is simply the first.
            filesFilter = TransferFilter.ALL
            filesView?.restartVisit()
            if (tabBuilt) navBar.userSelect(Tab.FILES.ordinal) else currentTab = Tab.FILES
        }
        if (Tab.shouldRebuild(tabBuilt, app.uiStale, currentTab)) {
            showTab(currentTab)
        }
        app.uiStale = false
        updateCrashBanner()
        updateHeaderStatus()
        showPendingPairing()
        syncVisibility()
    }

    private fun updateCrashBanner() {
        if (::crashBanner.isInitialized) {
            crashBanner.visibility = if (CrashPrompt.shouldShow(app.pendingCrashReport != null, app.isSessionUnlocked)) {
                View.VISIBLE
            } else {
                View.GONE
            }
        }
    }

    // Wi-Fi locks, the latency poll and what counts as viewed follow what is actually on screen.
    private fun syncVisibility() {
        val visible = resumed && app.isSessionUnlocked
        val onTrackpad = visible && currentTab == Tab.TRACKPAD
        app.netLocks.setTrackpadVisible(onTrackpad)
        // The trackpad holds the multicast lock too, so the devices list is already filled when the user opens it.
        app.netLocks.setDiscoveryWanted(visible && (currentTab == Tab.TRACKPAD || currentTab == Tab.DEVICES))

        filesView?.setOnScreen(visible)
        updateNewDot()

        main.removeCallbacks(latencyPoll)
        if (onTrackpad) {
            updateHeaderStatus()
            main.postDelayed(latencyPoll, LATENCY_POLL_MS)
        }
    }

    private fun updateNewDot() {
        val viewedAt = hub.viewedAt
        navBar.setNew(Tab.FILES.ordinal, currentTab != Tab.FILES && hub.rows().any { it.isNew(viewedAt) })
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

        // Respect status bar, gesture nav, a side navigation bar or camera cutout in landscape, and
        // the soft keyboard (IME) insets. A side inset is applied to both sides, so the screen's
        // left and right gaps stay equal with the camera on one side.
        root.setOnApplyWindowInsetsListener { v, insets ->
            val sysBars = insets.getInsets(WindowInsets.Type.systemBars() or WindowInsets.Type.displayCutout())
            val ime = insets.getInsets(WindowInsets.Type.ime())
            val imeVisible = insets.isVisible(WindowInsets.Type.ime())
            val hPad = SynkTheme.dp(this, SynkTheme.SCREEN_PAD_DP) + maxOf(sysBars.left, sysBars.right)
            val bottomInset = maxOf(sysBars.bottom, ime.bottom)

            v.setPadding(
                hPad,
                sysBars.top + SynkTheme.dp(this, 12),
                hPad,
                bottomInset + SynkTheme.dp(this, 12),
            )
            if (::navBar.isInitialized) {
                // Step the bottom nav out of the way while typing so the key bar sits flush above the keyboard.
                navBar.visibility = if (imeVisible) View.GONE else View.VISIBLE
            }
            insets
        }

        // Top bar: the Synk mark and wordmark, and the header cluster (link status and the trackpad page's switches).
        val topBar = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            setPadding(0, 0, 0, SynkTheme.dp(this@MainActivity, 8))
        }
        val brandRow = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            gravity = Gravity.CENTER_VERTICAL
            layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
        }
        // The mark's strokes sit inside a padded 108-unit canvas; the margins pull the visible
        // glyph flush with the page edge and a normal gap from the wordmark. Sized in sp, like
        // the wordmark, so the two scale together with the font size.
        brandRow.addView(
            ImageView(this).apply {
                setImageResource(R.drawable.ic_synk_mark)
                importantForAccessibility = View.IMPORTANT_FOR_ACCESSIBILITY_NO
                val box = sp(BRAND_MARK_BOX_SP)
                layoutParams = LinearLayout.LayoutParams(box, box).apply {
                    marginStart = -sp(9)
                    marginEnd = -sp(2)
                }
            },
        )
        // At large font sizes the header cluster keeps its room and the mark stands alone.
        val wordmark = TextView(this).apply {
            text = "Synk"
            textSize = 30f
            typeface = SynkTheme.fontBold(this@MainActivity)
            includeFontPadding = false
            setTextColor(SynkTheme.TEXT_PRIMARY)
            maxLines = 1
            ellipsize = TextUtils.TruncateAt.END
        }
        brandRow.addView(wordmark)
        brandRow.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ ->
            if ((wordmark.layout?.getEllipsisCount(0) ?: 0) > 0) wordmark.post { wordmark.visibility = View.GONE }
        }
        topBar.addView(brandRow)

        val choices = app.choices
        cluster = HeaderCluster(
            this,
            onOpenDevices = { if (currentTab != Tab.DEVICES) showTab(Tab.DEVICES) },
            onMediaChange = {
                choices.showMediaControls = it
                trackpad?.setRows(choices.showMediaControls, choices.showMouseButtons)
            },
            onMouseChange = {
                choices.showMouseButtons = it
                trackpad?.setRows(choices.showMediaControls, choices.showMouseButtons)
            },
        ).apply {
            setChoices(choices.showMediaControls, choices.showMouseButtons)
        }
        topBar.addView(cluster)
        root.addView(topBar)

        // End-aligned, under the latency pill, so the title stays clear of the brand mark.
        pageTitle = SynkTheme.text(this, currentTab.label, 21f, SynkTheme.fontSemiBold(this), SynkTheme.TEXT_PRIMARY, 1.2f).apply {
            gravity = Gravity.END
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            )
            setPadding(0, 0, 0, SynkTheme.dp(this@MainActivity, 16))
        }
        root.addView(pageTitle)

        crashBanner = buildCrashBanner()
        root.addView(crashBanner)

        // Hidden until the unlock gate passes. It reaches into the screen padding on both sides so a
        // screen whose rows are tappable edge to edge (Files) can be; every other screen is inset
        // by the padding again (see showTab).
        contentContainer = FrameLayout(this).apply {
            visibility = View.INVISIBLE
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                0,
                1f,
            ).apply {
                marginStart = -SynkTheme.dp(this@MainActivity, SynkTheme.SCREEN_PAD_DP)
                marginEnd = -SynkTheme.dp(this@MainActivity, SynkTheme.SCREEN_PAD_DP)
            }
        }
        root.addView(contentContainer)

        navBar = GlideTabBar(this, Tab.entries.map { it.label }, Tab.entries.map { it.icon }).apply {
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                topMargin = SynkTheme.dp(this@MainActivity, 12)
            }
            moveTo(currentTab.ordinal)
            onUserSelect = { index ->
                switchOnConnect = false
                // A tab picked while the content was still locked wins over an earlier notification.
                filesRequest.take()
                currentTab = Tab.entries[index]
                tabSwitch.request(currentTab)
            }
        }
        root.addView(navBar)

        return root
    }

    private fun buildCrashBanner(): View {
        val card = SynkRows.surfaceCard(this).apply {
            visibility = View.GONE
            accessibilityLiveRegion = View.ACCESSIBILITY_LIVE_REGION_POLITE
            background = SynkTheme.roundedBox(
                fillColor = SynkTheme.BG_SURFACE,
                strokeColor = SynkTheme.BORDER_SUBTLE,
                radiusPx = SynkTheme.dp(this@MainActivity, SynkTheme.RADIUS_CARD_DP).toFloat(),
                strokePx = SynkTheme.dp(this@MainActivity, 1),
            )
            layoutParams = LinearLayout.LayoutParams(
                ViewGroup.LayoutParams.MATCH_PARENT,
                ViewGroup.LayoutParams.WRAP_CONTENT,
            ).apply {
                bottomMargin = SynkTheme.dp(this@MainActivity, 12)
            }
        }
        card.addView(SynkTheme.text(this, CrashPrompt.TITLE, 16f, SynkTheme.fontSemiBold(this), SynkTheme.TEXT_PRIMARY, 1.25f))
        card.addView(
            SynkTheme.text(this, CrashPrompt.SUBTITLE, 14f, SynkTheme.fontMedium(this), SynkTheme.TEXT_SECONDARY, 1.4f).apply {
                setPadding(0, SynkTheme.dp(this@MainActivity, 4), 0, 0)
            },
        )
        val actions = LinearLayout(this).apply {
            orientation = LinearLayout.HORIZONTAL
            setPadding(0, SynkTheme.dp(this@MainActivity, 12), 0, 0)
        }
        actions.addView(
            SynkRows.secondaryButton(this, CrashPrompt.DISMISS_LABEL) {
                app.dismissCrashReport()
                updateCrashBanner()
            }.apply {
                contentDescription = CrashPrompt.DISMISS_DESCRIPTION
                ellipsize = TextUtils.TruncateAt.END
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f).apply {
                    marginEnd = SynkTheme.dp(this@MainActivity, 12)
                }
            },
        )
        actions.addView(
            SynkRows.primaryButton(this, CrashPrompt.SHARE_LABEL) {
                if (!app.shareCrashReport()) Toasts.show(this, "Could not share crash report")
            }.apply {
                contentDescription = CrashPrompt.SHARE_DESCRIPTION
                ellipsize = TextUtils.TruncateAt.END
                layoutParams = LinearLayout.LayoutParams(0, ViewGroup.LayoutParams.WRAP_CONTENT, 1f)
            },
        )
        card.addView(actions)
        return card
    }

    private fun sp(value: Int): Int =
        TypedValue.applyDimension(TypedValue.COMPLEX_UNIT_SP, value.toFloat(), resources.displayMetrics).toInt()

    private fun showTab(tab: Tab) {
        tabSwitch.cancel()
        currentTab = tab
        tabBuilt = true
        pageTitle.text = tab.label
        // Files has its choices in the title's place.
        pageTitle.visibility = if (tab == Tab.FILES) View.GONE else View.VISIBLE
        navBar.moveTo(tab.ordinal)
        trackpad = null
        filesView = null
        refreshSaveTo = null
        refreshUpdate = null

        // The address field outlives the screens: it is moved into each new Devices screen with its
        // text and cursor, and gets focus (and the keyboard) back if it had them.
        val ip = ipField ?: DevicesView.newIpField(this).also { ipField = it }
        val refocus = tab == Tab.DEVICES && ip.hasFocus()
        val keyboardUp = refocus && ip.rootWindowInsets?.isVisible(WindowInsets.Type.ime()) == true
        if (tab != Tab.DEVICES && ip.hasFocus()) {
            ip.clearFocus()
            getSystemService(InputMethodManager::class.java)?.hideSoftInputFromWindow(ip.windowToken, 0)
        }
        (ip.parent as? ViewGroup)?.removeView(ip)

        val view = when (tab) {
            Tab.DEVICES -> DevicesView.build(this, app, JSONObject(SynkNative.getSnapshotJson()), ip) { showTab(Tab.DEVICES) }
            Tab.TRACKPAD -> TrackpadScreen.build(
                this,
                app.connectedHost != null,
                app.privateKeyboard,
                app.choices.showMediaControls,
                app.choices.showMouseButtons,
                app.hostNotice,
                app.notepadTip,
                { app.privateKeyboard = it },
            ) { showTab(Tab.DEVICES) }
                .also { trackpad = it }
                .view
            Tab.FILES -> FilesView(
                this,
                hub,
                saveRootLabel = { SettingsView.saveToLabel(this, hub.saveTree) },
                filter = filesFilter,
                onFilter = { filesFilter = it },
                onSendFiles = { pick(REQ_SEND_FILES) },
                onSendFolder = { pick(REQ_SEND_FOLDER) },
            ).also { filesView = it }
            Tab.SETTINGS -> SettingsView.build(this, app, hub, onPickSaveTo = { pick(REQ_SAVE_TREE) }) {
                app.lockSession()
                contentContainer.visibility = View.INVISIBLE
                updateCrashBanner()
                syncVisibility()
                promptUnlock()
            }.also {
                refreshSaveTo = it.refreshSaveTo
                refreshUpdate = it.refreshUpdate
            }.view
        }

        val inset = if (tab == Tab.FILES) 0 else SynkTheme.dp(this, SynkTheme.SCREEN_PAD_DP)
        view.layoutParams = FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT).apply {
            marginStart = inset
            marginEnd = inset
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

    private fun pick(request: Int) {
        val intent = when (request) {
            REQ_SEND_FILES -> Intent(Intent.ACTION_OPEN_DOCUMENT).apply {
                addCategory(Intent.CATEGORY_OPENABLE)
                type = "*/*"
                putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)
            }
            REQ_SAVE_TREE -> Intent(Intent.ACTION_OPEN_DOCUMENT_TREE).apply {
                hub.saveTree?.let { putExtra(DocumentsContract.EXTRA_INITIAL_URI, it) }
            }
            else -> Intent(Intent.ACTION_OPEN_DOCUMENT_TREE)
        }
        try {
            startActivityForResult(intent, request)
        } catch (_: ActivityNotFoundException) {
            Toasts.show(this, "This phone has no file picker")
        }
    }

    // Sends work while disconnected: the hub queues them until the PC is back.
    override fun onActivityResult(requestCode: Int, resultCode: Int, data: Intent?) {
        super.onActivityResult(requestCode, resultCode, data)
        if (resultCode != RESULT_OK || data == null) return
        when (requestCode) {
            REQ_SEND_FILES -> {
                val clip = data.clipData
                val uris = if (clip != null) List(clip.itemCount) { clip.getItemAt(it).uri } else listOfNotNull(data.data)
                if (uris.isNotEmpty()) hub.sendDocuments(uris)
            }
            REQ_SEND_FOLDER -> data.data?.let { hub.sendFolder(it) }
            REQ_SAVE_TREE -> data.data?.let { tree ->
                // Received files keep landing there after a restart, so the access must outlive this run.
                try {
                    contentResolver.takePersistableUriPermission(
                        tree,
                        Intent.FLAG_GRANT_READ_URI_PERMISSION or Intent.FLAG_GRANT_WRITE_URI_PERMISSION,
                    )
                } catch (_: SecurityException) {
                    Toasts.show(this, "That folder cannot keep files from Synk; pick another")
                    return
                }
                // The hub gives the old folder's access back once nothing waiting to resume is in it.
                hub.saveTree = tree
                refreshSaveTo?.invoke()
            }
        }
    }

    // Engine events arrive on the main thread; the service has already updated SynkApp's link state.
    private fun onEngineEvent(ev: JSONObject) {
        when (ev.optString("type")) {
            "HostsChanged", SynkApp.CONNECT_HELP_CHANGED, SynkApp.HOST_STATUS_CHANGED -> refreshDevices()
            SynkApp.HOST_NOTICE_CHANGED -> showHostNotice()
            "TransferStatus" -> updateNewDot()
            "PairingPrompt", "PairingResolved" -> showPendingPairing()
            "Connected" -> {
                Toasts.show(this, "Connected to ${ev.optString("host_name")}")
                // Only the connection that completes a pairing the user just approved moves them on.
                if (switchOnConnect) {
                    switchOnConnect = false
                    showTab(Tab.TRACKPAD)
                } else {
                    refreshDevices()
                    refreshUpdate?.invoke()
                }
                updateHeaderStatus()
            }
            "Error" -> switchOnConnect = false
            "Disconnected" -> {
                switchOnConnect = false
                refreshDevices()
                refreshUpdate?.invoke()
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
                switchOnConnect = approve
                app.pendingPairing = null
                SynkNative.respondPairing(approve)
            }
        }
    }

    private fun pairedCount(): Int = try {
        JSONObject(SynkNative.getSnapshotJson()).optJSONArray("trusted_hosts")?.length() ?: 0
    } catch (_: org.json.JSONException) {
        0
    }

    private fun showHostNotice() {
        val connected = app.connectedHost != null
        trackpad?.setHostNotice(if (connected) app.hostNotice else null, connected && app.notepadTip)
    }

    // The delay is read from the snapshot on every update, so each tab shows the current figure.
    private fun updateHeaderStatus() {
        val connected = app.connectedHost != null
        trackpad?.setConnected(connected)
        showHostNotice()
        val delayUs = if (connected) LinkStatus.delayUs(telemetryValue()) else 0L
        cluster.setLink(LinkStatus.of(connected, delayUs))
    }

    private fun telemetryValue(): (String) -> Long? {
        val telemetry = try {
            JSONObject(SynkNative.getSnapshotJson()).optJSONObject("telemetry")
        } catch (_: org.json.JSONException) {
            null
        }
        return { key -> telemetry?.takeIf { it.has(key) }?.optLong(key) }
    }
}
