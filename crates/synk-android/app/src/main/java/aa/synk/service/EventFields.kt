package aa.synk.service

import org.json.JSONObject

/**
 * Reads named top-level fields of one engine event or snapshot, by the names the engine's
 * serializer writes (crates/synk-ffi/src/events.rs, engine.rs). [JsonFields] in the app; JVM
 * tests read the same JSON text without Android's `org.json`.
 */
interface EventFields {
    /** The field as text, "" when absent. */
    fun string(name: String): String

    fun int(name: String, fallback: Int): Int

    /** The field as a boolean, false when absent. */
    fun bool(name: String): Boolean

    /** The field as a whole number, null when absent. */
    fun long(name: String): Long?
}

class JsonFields(private val json: JSONObject) : EventFields {
    override fun string(name: String): String = json.optString(name)

    override fun int(name: String, fallback: Int): Int = json.optInt(name, fallback)

    override fun bool(name: String): Boolean = json.optBoolean(name)

    override fun long(name: String): Long? = if (json.has(name)) json.optLong(name) else null
}
