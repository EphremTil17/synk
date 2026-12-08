package aa.synk.security

import aa.synk.SynkApp
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricPrompt
import androidx.core.content.ContextCompat
import androidx.fragment.app.FragmentActivity

/**
 * Smart BiometricPrompt gate for interactive UI (`MainActivity`) only.
 *
 * Headless background components (OTP extractor, PROCESS_TEXT, Share Sheet, ForegroundService)
 * bypass this gate intentionally so background sync and sharing stay zero-friction.
 */
object BiometricGate {

    private const val ALLOWED_AUTH =
        BiometricManager.Authenticators.BIOMETRIC_STRONG or
            BiometricManager.Authenticators.DEVICE_CREDENTIAL

    fun ensureUnlocked(
        activity: FragmentActivity,
        onUnlocked: () -> Unit,
        onCancelled: () -> Unit,
    ) {
        val app = activity.application as SynkApp
        if (app.isSessionUnlocked) {
            onUnlocked()
            return
        }

        val manager = BiometricManager.from(activity)
        if (manager.canAuthenticate(ALLOWED_AUTH) != BiometricManager.BIOMETRIC_SUCCESS) {
            // Device has no lock screen configured; avoid deadlocking the user.
            app.markUnlocked()
            onUnlocked()
            return
        }

        val executor = ContextCompat.getMainExecutor(activity)
        val prompt = BiometricPrompt(
            activity,
            executor,
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    app.markUnlocked()
                    onUnlocked()
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    onCancelled()
                }
            },
        )

        val info = BiometricPrompt.PromptInfo.Builder()
            .setTitle("Unlock Synk")
            .setSubtitle("Verify identity to access trackpad and device controls")
            .setAllowedAuthenticators(ALLOWED_AUTH)
            .build()

        prompt.authenticate(info)
    }
}
