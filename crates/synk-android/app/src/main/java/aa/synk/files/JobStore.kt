package aa.synk.files

/**
 * The saved form of the transfer list: one tab-separated line per job and per entry, with `%`,
 * tab and newline escaped and `%N` for a missing value. In-flight ids and speeds are not saved.
 */
object JobStore {

    private const val HEADER = "synk-jobs 1"

    fun encode(jobs: List<Job>, nextRow: Long): String = buildString {
        append(HEADER).append('\n')
        line("next", nextRow.toString())
        for (job in jobs) {
            line(
                "job", job.id, flag(job.outgoing), job.state.name, job.category.name, job.files.toString(),
                job.totalBytes.toString(), job.startedAt.toString(), job.finishedAt?.toString(), job.groupKey,
                job.name, job.peer, job.reason, job.uri, job.source, job.note, job.place, job.location,
                job.pendingAsk, flag(job.replaced),
            )
            for (e in job.entries) {
                line(
                    "entry", flag(e.done), e.failed, e.progress.toString(), e.size.toString(), e.mtimeMs.toString(),
                    flag(e.directory), flag(e.transient), e.fileKey, e.name, e.uri, flag(e.toClipboard), e.saved, e.stamp,
                )
            }
        }
    }

    /**
     * The jobs and the next row number in [text]; nothing for text in another format. A damaged
     * line is skipped, and so are the entries of a damaged job.
     */
    fun decode(text: String): Pair<List<Job>, Long> {
        val lines = text.split('\n')
        if (lines.firstOrNull() != HEADER) return emptyList<Job>() to 1L
        val jobs = ArrayList<Job>()
        var current: Job? = null
        var next = 1L
        for (line in lines.drop(1)) {
            if (line.isEmpty()) continue
            val f = line.split('\t').map(::unescape)
            try {
                when (f[0]) {
                    "next" -> next = f[1]!!.toLong()
                    "job" -> {
                        current = null
                        current = Job(
                            id = f[1]!!,
                            outgoing = f[2] == "1",
                            name = f[10]!!,
                            category = Category.valueOf(f[4]!!),
                            groupKey = f[9]!!,
                            files = f[5]!!.toInt(),
                            totalBytes = f[6]!!.toLong(),
                            peer = f[11]!!,
                            startedAt = f[7]!!.toLong(),
                        ).apply {
                            state = TransferState.valueOf(f[3]!!)
                            finishedAt = f[8]?.toLong()
                            reason = f[12]
                            uri = f[13]
                            source = f[14]!!
                            note = f[15]
                            place = f[16]!!
                            location = f[17]
                            pendingAsk = f.getOrNull(18)
                            replaced = f.getOrNull(19) == "1"
                        }.also { jobs += it }
                    }
                    "entry" -> current?.add(
                        Entry(
                            name = f[9]!!,
                            uri = f[10]!!,
                            size = f[4]!!.toLong(),
                            mtimeMs = f[5]!!.toLong(),
                            directory = f[6] == "1",
                            fileKey = f[8]!!,
                            transient = f[7] == "1",
                            toClipboard = f.getOrNull(11) == "1",
                        ).apply {
                            done = f[1] == "1"
                            failed = f[2]
                            progress = f[3]!!.toLong()
                            saved = f.getOrNull(12)
                            stamp = f.getOrNull(13)
                        },
                    )
                }
            } catch (_: RuntimeException) {
                // A damaged line is skipped; the rest of the list still loads.
            }
        }
        return jobs to next
    }

    private fun StringBuilder.line(vararg fields: String?) {
        fields.joinTo(this, "\t") { escape(it) }
        append('\n')
    }

    private fun flag(value: Boolean) = if (value) "1" else "0"

    private fun escape(value: String?): String =
        value?.replace("%", "%25")?.replace("\t", "%09")?.replace("\n", "%0A") ?: "%N"

    private fun unescape(value: String): String? {
        if (value == "%N") return null
        val out = StringBuilder(value.length)
        var i = 0
        while (i < value.length) {
            val code = if (value[i] == '%' && i + 2 < value.length) value.substring(i + 1, i + 3) else null
            when (code) {
                "25" -> out.append('%')
                "09" -> out.append('\t')
                "0A" -> out.append('\n')
                else -> {
                    out.append(value[i])
                    i++
                    continue
                }
            }
            i += 3
        }
        return out.toString()
    }
}
