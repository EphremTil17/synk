package aa.synk.security

import aa.synk.SynkApp
import android.app.Activity
import android.hardware.biometrics.BiometricManager
import android.hardware.biometrics.BiometricPrompt
import android.os.CancellationSignal

/**
 * Unlock gate for the interactive UI (`MainActivity`) only, using the platform prompt.
 *
 * The session counts as unlocked after the keyguard is passed (`SynkApp` marks it on
 * ACTION_USER_PRESENT) and relocks on screen-off, so the prompt only appears when the app is
 * opened without a recent keyguard unlock. Headless components (OTP listener, PROCESS_TEXT,
 * share sheet, tile, foreground service) bypass the gate on purpose so they stay zero-friction.
 */
object BiometricGate {

    private const val ALLOWED_AUTH =
        BiometricManager.Authenticators.BIOMETRIC_STRONG or BiometricManager.Authenticators.DEVICE_CREDENTIAL

    /**
     * Calls [onUnlocked] now if the session is already unlocked (or the device has no lock
     * screen), otherwise shows the prompt. [onUserCancelled] is only for a deliberate cancel;
     * any other failure (prompt dismissed by the system, lockout, activity paused) calls
     * [onInterrupted], which should keep the content hidden and prompt again on the next resume.
     * Returns the signal that cancels a visible prompt, or null if none was shown.
     */
    fun ensureUnlocked(
        activity: Activity,
        onUnlocked: () -> Unit,
        onUserCancelled: () -> Unit,
        onInterrupted: () -> Unit,
    ): CancellationSignal? {
        val app = activity.application as SynkApp
        if (app.isSessionUnlocked) {
            onUnlocked()
            return null
        }

        val manager = activity.getSystemService(BiometricManager::class.java)
        if (manager == null || manager.canAuthenticate(ALLOWED_AUTH) != BiometricManager.BIOMETRIC_SUCCESS) {
            // No lock screen configured; avoid locking the user out.
            app.markUnlocked()
            onUnlocked()
            return null
        }

        val prompt = BiometricPrompt.Builder(activity)
            .setTitle("Unlock Synk")
            .setSubtitle("Verify identity to access trackpad and device controls")
            .setAllowedAuthenticators(ALLOWED_AUTH)
            .build()

        val signal = CancellationSignal()
        prompt.authenticate(
            signal,
            activity.mainExecutor,
            object : BiometricPrompt.AuthenticationCallback() {
                override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
                    app.markUnlocked()
                    onUnlocked()
                }

                override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
                    if (errorCode == BiometricPrompt.BIOMETRIC_ERROR_USER_CANCELED) onUserCancelled() else onInterrupted()
                }
            },
        )
        return signal
    }
}
