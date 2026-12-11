package aa.synk.clipboard

/**
 * One-time-code detector for message text (a selection, a share or the clipboard).
 *
 * A code is only taken next to a verification keyword ("code ... 482910", "482910 is your ...",
 * "Use 482910 to ..."). A 4-digit year, a number glued to letters or currency, a number
 * introduced by a currency or card marker ("INR 15000", "card ending 4321", "XX1234"), and a
 * number inside a longer hyphenated or decimal number are rejected; of the rest, the number
 * nearest after the keyword wins. This heuristic can still miss or misread unusual messages
 * (an amount with no marker in front of it, for instance).
 *
 * Text that is nothing but 6 or 8 digits is a bare authenticator code ([isBareCode]).
 */
object OtpExtractor {

    // A 3+3 code followed by another digit group is a phone number ("555 123 4567"), not a code.
    private const val CODE = """(\d{4,8}|\d{3}[ -]\d{3}(?!\s\d))"""

    // Not glued to a word character or currency/number sign before the code ...
    private const val BEFORE = """(?<![\w$€£\u20B9#])"""

    // Currency and card markers that introduce an amount or card digits, never a code.
    private const val MARKER = """(?:\b(?:inr|rs\.?|usd|eur|gbp|amt|amount|card|ending|a/c|acct|account|x{1,8})|[$€£\u20B9])"""

    // ... and not introduced by such a marker ("INR 15000", "card ending 4321").
    private const val NOT_AMOUNT = """(?<!$MARKER\s{0,2})"""

    // Lets the gap after a keyword step over a whole amount or card number.
    private const val AMOUNT = """$MARKER\s{0,2}[\d,.]+"""

    // ... and not followed by one, a percent sign, or a decimal/hyphenated continuation.
    private const val AFTER = """(?![\w%]|[.,\-]\d)"""

    // "zip code", "promo code" and similar are codes of another kind.
    private const val NOT_OTHER_CODE =
        """(?<!\b(?:zip|postal|post|promo|promotional|coupon|discount|voucher|gift|referral|invite|invitation|area|country|dialing|dialling|sort|tax|error|status|product|item|source)\s)"""

    private const val KEYWORD = """\b(?:code|otp|passcode|pin|verification|verify|authentication|one[- ]time|2fa)\b"""

    private val CONTEXT = Regex(
        """(?i)\b(?:code|otp|passcode|pin|verification|verify|security|sign[- ]?in|log[- ]?in|2fa|two[- ]factor|authenticat\w*|one[- ]time)\b""",
    )

    // "... code is 482910"
    private val KEYWORD_THEN_CODE =
        Regex("""(?i)$NOT_OTHER_CODE$KEYWORD(?:[^\d]|$AMOUNT){0,40}?$BEFORE$NOT_AMOUNT$CODE$AFTER""")

    // "482910 is your ..."
    private val CODE_THEN_IS_YOUR = Regex("""(?i)$BEFORE$CODE$AFTER\s+(?:is|as)\s+(?:your|the)\b""")

    // "Use 482910 to ..."
    private val USE_CODE_TO = Regex("""(?i)\b(?:use|enter|type|input)\s+(?:the\s+)?(?:code\s+)?$BEFORE$CODE$AFTER\s+(?:to|for|as)\b""")

    // An authenticator code copied on its own: exactly 6 or 8 digits.
    private val BARE_CODE = Regex("""\d{6}|\d{8}""")

    fun extract(body: String?): String? {
        val text = body?.trim().orEmpty()
        if (text.isEmpty()) return null
        if (!CONTEXT.containsMatchIn(text)) return null

        firstCode(KEYWORD_THEN_CODE, text, allowYear = false)?.let { return it }
        firstCode(CODE_THEN_IS_YOUR, text, allowYear = true)?.let { return it }
        firstCode(USE_CODE_TO, text, allowYear = false)?.let { return it }
        return null
    }

    /** True when [text] reads like a message carrying a one-time code, or is a bare code. */
    fun looksLikeOtp(text: String): Boolean = isBareCode(text) || extract(text) != null

    /** True when [text], trimmed, is exactly 6 or 8 digits (the usual TOTP lengths). */
    fun isBareCode(text: String): Boolean = BARE_CODE.matches(text.trim())

    private fun firstCode(pattern: Regex, text: String, allowYear: Boolean): String? {
        for (match in pattern.findAll(text)) {
            val code = match.groupValues[1].replace(" ", "").replace("-", "")
            if (!allowYear && isYear(code)) continue
            return code
        }
        return null
    }

    private fun isYear(code: String): Boolean =
        code.length == 4 && (code.startsWith("19") || code.startsWith("20"))
}
