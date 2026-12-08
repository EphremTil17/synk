package aa.synk.clipboard

/**
 * Strict, conservative OTP code extractor for SMS & email notifications.
 *
 * Requires verification context keywords alongside a 4-8 digit code so ordinary
 * numbers (prices, order IDs, phone numbers) are never pushed to Windows by accident.
 */
object OtpExtractor {

    private val CONTEXT_KEYWORDS = listOf(
        "code",
        "otp",
        "passcode",
        "verification",
        "verify",
        "security",
        "sign-in",
        "sign in",
        "login",
        "log in",
        "2fa",
        "two-factor",
        "authenticate",
        "one-time",
    )

    // Matches standalone 4-8 digit codes (or 3-3 hyphenated codes like 482-910).
    private val CODE_REGEX = Regex("""(?<!\d)(\d{4,8}|\d{3}-\d{3})(?!\d)""")

    fun extract(title: String?, body: String?): String? {
        val combined = listOfNotNull(title, body).joinToString(" ").trim()
        if (combined.isEmpty()) return null

        val lower = combined.lowercase()
        if (CONTEXT_KEYWORDS.none { lower.contains(it) }) {
            return null
        }

        val match = CODE_REGEX.find(combined) ?: return null
        return match.groupValues[1].replace("-", "")
    }
}
