package aa.synk.clipboard

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class OtpExtractorTest {

    private class Case(val body: String?, val expected: String?)

    private fun hit(body: String, code: String) = Case(body, code)
    private fun miss(body: String?) = Case(body, null)

    private val corpus = listOf(
        // Codes that must be found.
        hit("G-482910 is your Google verification code.", "482910"),
        hit("Your verification code is 482910", "482910"),
        hit("Use code 7733 to sign in", "7733"),
        hit("Your Uber code is 4829", "4829"),
        hit("Your one-time password: 912 345", "912345"),
        hit("482-910 is your Facebook code", "482910"),
        hit("Enter 665544 to verify your Microsoft account", "665544"),
        hit("Use 123456 to verify your Netflix account", "123456"),
        hit("Your PIN is 7733.", "7733"),
        hit("Verification code: 889900. Valid for 10 minutes.", "889900"),
        hit("Your code is 123456. Do not share it. Order 99887.", "123456"),
        hit("Amazon: Your OTP is 556677. Don't share it with anyone.", "556677"),
        hit("<#> 482910 is your verification code for Acme", "482910"),
        hit("Your Apple ID Code is: 654321. Don't share it with anyone.", "654321"),
        hit("Your security code is 12345678", "12345678"),
        hit("Code: 482 910", "482910"),
        hit("Please use 2468 as your login code", "2468"),
        hit("2024 is your verification code", "2024"),
        hit("Hi Sam,\nYour verification code is\n551122\nThanks", "551122"),
        hit("Your Microsoft account security code is 392847", "392847"),
        hit("OTP 884422 for txn of Rs.1,500.00. Do not share.", "884422"),
        hit("Txn of INR 5000 on card ending 4321. Your OTP is 774411", "774411"),
        hit("Your WhatsApp code: 123-456", "123456"),
        hit("Use 987654 as your Instagram verification code", "987654"),
        hit("[Acme] Login code 3355. Expires soon.", "3355"),
        hit("Enter code 224466 on the site", "224466"),

        // Bank formats with an amount or card digits around the code.
        hit("OTP for txn of INR 15000 on card XX1234 is 482910", "482910"),
        hit("482910 is your OTP for txn of INR 15000 at AMAZON", "482910"),
        hit("OTP for card ending 4321 is 556677", "556677"),
        hit("OTP for transaction of Rs 2500 at FLIPKART is 739201", "739201"),
        hit("OTP for INR 10000 on ICICI Bank Card XX4321 is 112233", "112233"),
        hit("Your OTP for card 4321 is 998877", "998877"),
        hit("Dear User, Your OTP for online txn of Rs 1250.00 at AMAZON is 827361. Valid for 10 min.", "827361"),
        hit("Use OTP 551234 to authorise INR 5,000 spent on Card no. XX9876", "551234"),
        hit("Dear Customer, 482910 is the OTP for your transaction of Rs.2,500.00 on Card ending 1234.", "482910"),
        hit("Your OTP for payment of \$ 2500 is 112358", "112358"),
        hit("OTP for \u20B92500 payment to Swiggy is 334455", "334455"),
        hit("OTP for \u20B9 2500 payment to Swiggy is 334455", "334455"),
        hit("OTP to pay EUR 4000 is 667788", "667788"),
        hit("OTP for USD 1500 on card XX1234 is 482910", "482910"),
        hit("Your OTP is 774411 for A/c 123456 txn of INR 9000", "774411"),

        // Things that look like codes but are not.
        miss("Hey, are you coming tonight?"),
        miss("Security alert: new sign-in on Dec 8, 2026"),
        miss("Your balance is \$4,999 after the security deposit"),
        miss("Use promo code 2024SALE at checkout"),
        miss("Hurry! Use code SAVE20 for 20% off orders over \$1000"),
        miss("Your zip code is 94107"),
        miss("Shipping to zip code 94107, arrives Friday"),
        miss("Call 800-555-0199 about your code"),
        miss("Scan the barcode 123456 at the kiosk"),
        miss("Decode this: 482910"),
        miss("Order #48291 has shipped. Track with code 1Z999AA10123456784"),
        miss("Verification code expires in 10 minutes"),
        miss("Your code is 2024"),
        miss("Your verification code is ready, call 555 123 4567"),
        miss("Verify your account by Dec 8, 2026"),
        miss("Your PIN 12345678901 is too long"),
        miss("Your code gives 2500% off"),
        miss("Your code review #123456 is merged"),
        miss("Your PIN deposit of £5000 cleared"),
        miss("Pi code 12345.67 is a constant"),
        miss(""),
        miss(null),
        miss("Txn of INR 15000 on card XX1234. Your OTP will follow shortly"),
        miss("OTP for card ending 4321 is not shared"),
    )

    @Test
    fun corpusIsLargeEnough() {
        assertTrue(corpus.size >= 30)
    }

    @Test
    fun everyCorpusCaseGivesTheExpectedResult() {
        val failures = corpus.mapNotNull { case ->
            val actual = OtpExtractor.extract(case.body)
            if (actual == case.expected) null else "body=${case.body} expected=${case.expected} actual=$actual"
        }
        assertEquals("Wrong results:\n" + failures.joinToString("\n"), 0, failures.size)
    }

    @Test
    fun spaceSeparatedGroupsAreOneCode() {
        assertEquals("123456", OtpExtractor.extract("Your code is 123 456"))
        assertEquals("123456", OtpExtractor.extract("Your code is 123-456"))
    }

    @Test
    fun yearsPricesAndZipCodesAreNotCodes() {
        assertNull(OtpExtractor.extract("Security alert: new sign-in on Dec 8, 2026"))
        assertNull(OtpExtractor.extract("Your security deposit of \$4,999 is due"))
        assertNull(OtpExtractor.extract("promo code 2024SALE"))
        assertNull(OtpExtractor.extract("zip code 94107"))
    }

    @Test
    fun theAmountIsNeverTheCodeEvenWhenItComesFirst() {
        assertEquals("482910", OtpExtractor.extract("OTP for txn of INR 15000 on card XX1234 is 482910"))
        assertEquals("739201", OtpExtractor.extract("OTP for transaction of Rs 2500 at FLIPKART is 739201"))
        assertNull(OtpExtractor.extract("OTP for txn of INR 15000 on card XX1234"))
    }

    @Test
    fun bareSixAndEightDigitCodesAreFlaggedAsOtp() {
        assertTrue(OtpExtractor.looksLikeOtp("482910"))
        assertTrue(OtpExtractor.looksLikeOtp(" 12345678\n"))
        assertTrue(OtpExtractor.isBareCode("000000"))
    }

    @Test
    fun otherDigitStringsAreNotBareCodes() {
        for (text in listOf("2026", "94107", "1234567", "123456789", "12 34 56", "123456a", "12345.6", "")) {
            assertFalse(text, OtpExtractor.isBareCode(text))
            assertFalse(text, OtpExtractor.looksLikeOtp(text))
        }
    }

    @Test
    fun looksLikeOtpOnlyForMessagesThatCarryACode() {
        assertTrue(OtpExtractor.looksLikeOtp("Your code is 482910"))
        assertFalse(OtpExtractor.looksLikeOtp("2026"))
        assertFalse(OtpExtractor.looksLikeOtp("zip code 94107"))
        assertFalse(OtpExtractor.looksLikeOtp("just some copied text"))
    }
}
