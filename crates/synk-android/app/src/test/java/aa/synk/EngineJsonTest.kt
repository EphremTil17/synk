package aa.synk

import aa.synk.service.ErrorText
import aa.synk.service.EventFields
import aa.synk.service.FakeTicker
import aa.synk.service.PairingRetry
import aa.synk.service.ReconnectPolicy
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * Feeds exact JSON strings produced by `crates/synk-ffi` (`events.rs`, `engine.rs`, `telemetry.rs`)
 * through a real JSON reader implementing [EventFields], so Android's stub `org.json` cannot mask
 * field-name or nesting mismatches.
 */
class EngineJsonTest {

    @Test
    fun hostNoticeEventJsonUpdatesAndClampsThroughOnHostNotice() {
        val link = LinkFacts("0.5.0")

        val admin = TestJson.parse("""{"type":"HostNotice","input_block":1,"helper_on":false}""")
        assertTrue(link.onHostNotice(admin.int("input_block", HostNotice.UAC_PROMPT), admin.bool("helper_on")))
        assertEquals(HostNotice(1, false), link.hostNotice)

        val same = TestJson.parse("""{"type":"HostNotice","input_block":1,"helper_on":false}""")
        assertFalse(link.onHostNotice(same.int("input_block", HostNotice.UAC_PROMPT), same.bool("helper_on")))

        val locked = TestJson.parse("""{"type":"HostNotice","input_block":3,"helper_on":true}""")
        assertTrue(link.onHostNotice(locked.int("input_block", HostNotice.UAC_PROMPT), locked.bool("helper_on")))
        assertEquals(HostNotice(3, true), link.hostNotice)

        val inputOff = TestJson.parse("""{"type":"HostNotice","input_block":4,"helper_on":false}""")
        assertTrue(link.onHostNotice(inputOff.int("input_block", HostNotice.UAC_PROMPT), inputOff.bool("helper_on")))
        assertEquals(HostNotice(4, false), link.hostNotice)

        val unknown = TestJson.parse("""{"type":"HostNotice","input_block":9,"helper_on":false}""")
        assertTrue(link.onHostNotice(unknown.int("input_block", HostNotice.UAC_PROMPT), unknown.bool("helper_on")))
        assertEquals(HostNotice(HostNotice.UAC_PROMPT, false), link.hostNotice)
    }

    @Test
    fun theNotepadTipFollowsThePcAndADisconnectClearsIt() {
        val link = LinkFacts("0.5.0")
        fun event(json: String) = TestJson.parse(json).let { link.onEvent(it.string("type"), it) }

        assertTrue(event("""{"type":"NotepadTip","open":true}"""))
        assertTrue(link.notepadTip)
        assertFalse(event("""{"type":"NotepadTip","open":true}"""))
        assertTrue(event("""{"type":"NotepadTip","open":false}"""))
        assertFalse(link.notepadTip)

        event("""{"type":"NotepadTip","open":true}""")
        assertTrue(event("""{"type":"Disconnected","reason":"gone","code":"timeout"}"""))
        assertFalse(link.notepadTip)
    }

    @Test
    fun connectedAndDisconnectedEventJsonManageHostAppVersionAndNotice() {
        val link = LinkFacts("0.4.0")

        val connected = TestJson.parse(
            """{"type":"Connected","host_name":"PC","host_ip":"10.0.0.2","host_app_version":"0.5.0"}""",
        )
        assertFalse(link.onEvent(connected.string("type"), connected))
        assertEquals("0.5.0", link.hostAppVersion)
        assertTrue(link.pcIsNewer)

        val notice = TestJson.parse("""{"type":"HostNotice","input_block":2,"helper_on":false}""")
        assertTrue(link.onHostNotice(notice.int("input_block", HostNotice.UAC_PROMPT), notice.bool("helper_on")))

        val disconnected = TestJson.parse("""{"type":"Disconnected","reason":"gone","code":"timeout"}""")
        assertTrue(link.onEvent(disconnected.string("type"), disconnected))
        assertNull(link.hostNotice)
        assertNull(link.hostAppVersion)
        assertFalse(link.pcIsNewer)
    }

    @Test
    fun errorEventJsonForPairingClosedAndHandshakeRejected() {
        val pairingClosed = TestJson.parse(
            """{"type":"Error","code":"pairing_closed","message":"Your PC isn't accepting new phones yet. In Synk on the PC, click Pair new phone."}""",
        )
        assertEquals("Error", pairingClosed.string("type"))
        val closedErr = ErrorText.read(pairingClosed)
        assertEquals("pairing_closed", closedErr.code)
        assertEquals(ErrorText.PAIRING_CLOSED, ErrorText.describe(closedErr.code, closedErr.message))
        assertNull(ReconnectPolicy().onAttemptFailed(closedErr.code))

        val ticker = FakeTicker()
        var retries = 0
        val retry = PairingRetry(ticker, connect = { retries++ }, onChange = {}, onExpired = {})
        retry.start(PairingRetry.Target("10.0.0.2", 41721, "PC"))
        ticker.advance(PairingRetry.RETRY_MS)
        assertEquals(1, retries)
        assertTrue(retry.attemptInFlight)
        retry.onAttemptEnded(closedErr.code)
        assertFalse(retry.attemptInFlight)
        assertEquals(ConnectHelp.PairingClosed("PC"), retry.state)

        val rejected = TestJson.parse(
            """{"type":"Error","code":"handshake_rejected","message":"This PC no longer trusts this phone. Pair again."}""",
        )
        assertEquals("Error", rejected.string("type"))
        val rejectedErr = ErrorText.read(rejected)
        assertEquals("handshake_rejected", rejectedErr.code)
        assertEquals(ErrorText.NO_LONGER_TRUSTED, ErrorText.describe(rejectedErr.code, rejectedErr.message))
        assertNull(ReconnectPolicy().onAttemptFailed(rejectedErr.code))
        ticker.advance(PairingRetry.RETRY_MS)
        assertTrue(retry.attemptInFlight)
        retry.onAttemptEnded(rejectedErr.code)
        assertNull(retry.state)
    }

    @Test
    fun errorEventJsonForHostBusyAndDisconnectedReplaced() {
        val busy = TestJson.parse(
            """{"type":"Error","code":"host_busy","message":"Studio PC is connected to Pixel 9. Tap Connect to switch."}""",
        )
        val err = ErrorText.read(busy)
        assertEquals("host_busy", err.code)
        assertEquals("Studio PC is connected to Pixel 9. Tap Connect to switch.", err.message)
        assertEquals(err.message, ErrorText.describe(err.code, err.message))

        val replaced = TestJson.parse(
            """{"type":"Disconnected","code":"replaced","reason":"replaced by Pixel 9"}""",
        )
        assertEquals("replaced", replaced.string("code"))
        assertEquals("Studio PC is now used by another phone", ErrorText.replaced("Studio PC"))
    }

    @Test
    fun snapshotJsonMatchesRustSerializerForBuildCommit() {
        val snapshot = TestJson.parse(
            """{"device_id":"d1","device_name":"Pixel","connected_host":"PC","connected_ip":"10.0.0.2","discovered_hosts":[],"trusted_hosts":[],"telemetry":{"touch_to_wire_p50_us":850,"touch_to_wire_p99_us":3200,"packets_sent":120,"send_errors":0,"rtt_us":2400,"rtt_min_us":1800},"app_version":"0.5.0","build_commit":"a1b2c3d4e"}""",
        )
        assertEquals("a1b2c3d4e", SynkApp.readBuildCommit(snapshot))

        val initial = TestJson.parse(
            """{"device_id":"d1","device_name":"Pixel","connected_host":null,"connected_ip":null,"discovered_hosts":[],"trusted_hosts":[],"telemetry":{"touch_to_wire_p50_us":0,"touch_to_wire_p99_us":0,"packets_sent":0,"send_errors":0,"rtt_us":0,"rtt_min_us":0},"app_version":"0.4.0","build_commit":""}""",
        )
        assertEquals("", SynkApp.readBuildCommit(initial))
    }

    @Test
    fun misspelledSerializerFieldNamesDoNotMatch() {
        val link = LinkFacts("0.5.0")
        val badNotice = TestJson.parse("""{"type":"HostNotice","inputBlock":1,"helperOn":true}""")
        link.onHostNotice(badNotice.int("input_block", HostNotice.UAC_PROMPT), badNotice.bool("helper_on"))
        assertEquals(HostNotice(HostNotice.UAC_PROMPT, false), link.hostNotice)

        val badConnected = TestJson.parse("""{"type":"Connected","hostAppVersion":"0.6.0"}""")
        link.onEvent(badConnected.string("type"), badConnected)
        assertNull(link.hostAppVersion)

        val badSnapshot = TestJson.parse("""{"appVersion":"0.5.0","buildCommit":"deadbeef1"}""")
        assertEquals("", SynkApp.readBuildCommit(badSnapshot))
    }

    /** Minimal RFC 8259 parser so JVM tests exercise exact Rust JSON text without `org.json`. */
    internal class TestJson private constructor(private val map: Map<String, Any?>) : EventFields {

        override fun string(name: String): String = map[name] as? String ?: ""

        override fun int(name: String, fallback: Int): Int =
            (map[name] as? Number)?.toInt() ?: fallback

        override fun bool(name: String): Boolean = map[name] as? Boolean ?: false

        override fun long(name: String): Long? = (map[name] as? Number)?.toLong()

        companion object {
            fun parse(raw: String): EventFields {
                val parser = Parser(raw)
                val obj = parser.readObject()
                parser.skipWs()
                check(parser.atEnd()) { "Trailing characters at ${parser.pos}" }
                return TestJson(obj)
            }
        }

        private class Parser(private val s: String) {
            var pos = 0

            fun atEnd(): Boolean = pos >= s.length

            fun skipWs() {
                while (pos < s.length && s[pos].isWhitespace()) pos++
            }

            fun readObject(): Map<String, Any?> {
                skipWs()
                expect('{')
                val out = LinkedHashMap<String, Any?>()
                skipWs()
                if (peek('}')) {
                    pos++
                    return out
                }
                while (true) {
                    skipWs()
                    val key = readString()
                    skipWs()
                    expect(':')
                    out[key] = readValue()
                    skipWs()
                    if (peek(',')) {
                        pos++
                    } else {
                        expect('}')
                        return out
                    }
                }
            }

            private fun readValue(): Any? {
                skipWs()
                check(!atEnd()) { "Unexpected end of JSON" }
                return when (val ch = s[pos]) {
                    '{' -> readObject()
                    '[' -> readArray()
                    '"' -> readString()
                    't' -> readLiteral("true", true)
                    'f' -> readLiteral("false", false)
                    'n' -> readLiteral("null", null)
                    '-', in '0'..'9' -> readNumber()
                    else -> error("Unexpected '$ch' at $pos")
                }
            }

            private fun readArray(): List<Any?> {
                expect('[')
                val out = ArrayList<Any?>()
                skipWs()
                if (peek(']')) {
                    pos++
                    return out
                }
                while (true) {
                    out.add(readValue())
                    skipWs()
                    if (peek(',')) {
                        pos++
                    } else {
                        expect(']')
                        return out
                    }
                }
            }

            private fun readString(): String {
                expect('"')
                val sb = StringBuilder()
                while (pos < s.length) {
                    val ch = s[pos++]
                    when (ch) {
                        '"' -> return sb.toString()
                        '\\' -> {
                            check(pos < s.length) { "Unterminated escape" }
                            when (val esc = s[pos++]) {
                                '"', '\\', '/' -> sb.append(esc)
                                'b' -> sb.append('\b')
                                'f' -> sb.append('\u000C')
                                'n' -> sb.append('\n')
                                'r' -> sb.append('\r')
                                't' -> sb.append('\t')
                                'u' -> {
                                    val hex = s.substring(pos, pos + 4)
                                    pos += 4
                                    sb.append(hex.toInt(16).toChar())
                                }
                                else -> error("Unknown escape '\\$esc'")
                            }
                        }
                        else -> sb.append(ch)
                    }
                }
                error("Unterminated string")
            }

            private fun readNumber(): Number {
                val start = pos
                if (s[pos] == '-') pos++
                while (pos < s.length && s[pos] in '0'..'9') pos++
                var isDouble = false
                if (pos < s.length && s[pos] == '.') {
                    isDouble = true
                    pos++
                    while (pos < s.length && s[pos] in '0'..'9') pos++
                }
                if (pos < s.length && (s[pos] == 'e' || s[pos] == 'E')) {
                    isDouble = true
                    pos++
                    if (pos < s.length && (s[pos] == '+' || s[pos] == '-')) pos++
                    while (pos < s.length && s[pos] in '0'..'9') pos++
                }
                val text = s.substring(start, pos)
                return if (isDouble) text.toDouble() else text.toLong()
            }

            private fun <T> readLiteral(literal: String, value: T): T {
                check(s.startsWith(literal, pos)) { "Expected '$literal' at $pos" }
                pos += literal.length
                return value
            }

            private fun peek(expected: Char): Boolean = pos < s.length && s[pos] == expected

            private fun expect(expected: Char) {
                check(pos < s.length && s[pos] == expected) { "Expected '$expected' at $pos" }
                pos++
            }
        }
    }
}
