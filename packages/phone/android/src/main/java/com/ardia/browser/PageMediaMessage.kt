package com.ardia.browser

import java.net.URI
import org.json.JSONObject

enum class PageMediaState(val wire: String) {
    Playing("playing"),
    Paused("paused"),
    None("none"),
}

data class PageMediaReport(
    val token: String,
    val state: PageMediaState,
    val hasVideo: Boolean = false,
    val title: String = "",
    val artist: String = "",
    val artworkUrl: String? = null,
    val duration: Double? = null,
    val position: Double = 0.0,
    val rate: Double = 1.0,
    val canPrevious: Boolean = false,
    val canNext: Boolean = false,
    val plays: Int = 0,
    val ended: Boolean = false,
    val playback: Int = 0,
    val isFullscreen: Boolean = false,
    val aspect: Double = 0.0,
)

enum class PageMediaLeaveOutcome(val wire: String) {
    Held("held"),
    Resumed("resumed"),
    Refused("refused"),
}

sealed interface PageMediaMessage {
    val token: String

    data class Report(val report: PageMediaReport, val keepsPlaying: Boolean? = null) : PageMediaMessage {
        override val token: String get() = report.token
    }

    data class Hello(override val token: String, val keepsPlaying: Boolean? = null) : PageMediaMessage

    data class Gone(override val token: String) : PageMediaMessage

    data class Left(override val token: String, val outcome: PageMediaLeaveOutcome, val departure: Int = 0) : PageMediaMessage

    data class Undone(override val token: String, val generation: Int, val resumed: Int, val refused: Int) : PageMediaMessage

    data class Answer(override val token: String, val asked: Int, val value: Int) : PageMediaMessage

    companion object {
        const val LONGEST_MESSAGE = 16_384
        const val LONGEST_TEXT = 200
        const val LONGEST_ARTWORK_URL = 2048
        const val LONGEST_DURATION = 7.0 * 24 * 3600
        const val FASTEST_RATE = 16.0
        const val MOST_PLAYS = 1_000_000
        const val MOST_COUNTED = 1_000
        const val NARROWEST_ASPECT = 0.01
        const val WIDEST_ASPECT = 100.0

        private const val FIRST_REPORT_HEAD = PageMediaScript.PREFIX + "{\"type\":\"media\",\"token\":\""
        private const val SHORTEST_TOKEN = 6
        private const val LONGEST_TOKEN = 16

        fun firstReportToken(data: String): String? {
            if (!data.startsWith(FIRST_REPORT_HEAD)) return null
            val start = FIRST_REPORT_HEAD.length
            var end = start
            while (end < data.length && end - start <= LONGEST_TOKEN && isTokenChar(data[end])) end += 1
            if (end >= data.length || data[end] != '"' || end - start < SHORTEST_TOKEN || end - start > LONGEST_TOKEN) return null
            return data.substring(start, end)
        }

        private fun isTokenChar(char: Char): Boolean = char in '0'..'9' || char in 'a'..'z'

        fun parse(data: String?): PageMediaMessage? {
            if (data == null || !data.startsWith(PageMediaScript.PREFIX) || data.length > LONGEST_MESSAGE + PageMediaScript.PREFIX.length) return null
            val fields = runCatching { JSONObject(data.substring(PageMediaScript.PREFIX.length)) }.getOrNull() ?: return null
            val token = token(fields.opt("token")) ?: return null
            return when (fields.opt("type")) {
                "hello" -> Hello(token, setting(fields.opt("keepsPlaying")))
                "gone" -> Gone(token)
                "media" -> report(token, fields)?.let { Report(it, setting(fields.opt("keepsPlaying"))) }
                "left" -> PageMediaLeaveOutcome.entries.firstOrNull { it.wire == fields.opt("outcome") }?.let { Left(token, it, exactCount(fields.opt("departure"))) }
                "undone" -> undone(token, fields)
                "answer" -> answer(token, fields)
                else -> null
            }
        }

        private fun undone(token: String, fields: JSONObject): Undone? {
            val generation = wholeCount(fields.opt("generation"), Int.MAX_VALUE)
            val resumed = wholeCount(fields.opt("resumed"), MOST_COUNTED)
            val refused = wholeCount(fields.opt("refused"), MOST_COUNTED)
            if (generation <= 0 || resumed + refused <= 0) return null
            return Undone(token, generation, resumed, refused)
        }

        private fun answer(token: String, fields: JSONObject): Answer? {
            val asked = wholeCount(fields.opt("answer"), Int.MAX_VALUE)
            if (asked <= 0) return null
            return Answer(token, asked, wholeCount(fields.opt("value"), MOST_COUNTED))
        }

        fun exactCount(value: Any?): Int {
            val number = finite(value) ?: return 0
            return if (number >= 1 && number <= Int.MAX_VALUE && number == kotlin.math.floor(number)) number.toInt() else 0
        }

        fun wholeCount(value: Any?, most: Int): Int {
            val number = finite(value) ?: return 0
            if (number < 1) return 0
            return minOf(kotlin.math.floor(number), most.toDouble()).toInt()
        }

        private fun setting(value: Any?): Boolean? = value as? Boolean

        private fun report(token: String, fields: JSONObject): PageMediaReport? {
            val state = PageMediaState.entries.firstOrNull { it.wire == fields.opt("state") } ?: return null
            val duration = finite(fields.opt("duration"))?.takeIf { it > 0 && it <= LONGEST_DURATION }
            return PageMediaReport(
                token = token,
                state = state,
                hasVideo = flag(fields.opt("hasVideo")),
                title = cleanText(fields.opt("title")),
                artist = cleanText(fields.opt("artist")),
                artworkUrl = artwork(fields.opt("artwork")),
                duration = duration,
                position = (finite(fields.opt("position")) ?: 0.0).coerceIn(0.0, duration ?: LONGEST_DURATION),
                rate = (finite(fields.opt("rate")) ?: 1.0).coerceIn(0.0, FASTEST_RATE),
                canPrevious = flag(fields.opt("canPrevious")),
                canNext = flag(fields.opt("canNext")),
                plays = (finite(fields.opt("plays")) ?: 0.0).coerceIn(0.0, MOST_PLAYS.toDouble()).toInt(),
                ended = state == PageMediaState.Paused && flag(fields.opt("ended")),
                playback = exactCount(fields.opt("playback")),
                isFullscreen = flag(fields.opt("isFullscreen")),
                aspect = (finite(fields.opt("aspect")) ?: 0.0).takeIf { it >= NARROWEST_ASPECT && it <= WIDEST_ASPECT } ?: 0.0,
            )
        }

        fun token(value: Any?): String? {
            val text = value as? String ?: return null
            return text.takeIf { it.length in SHORTEST_TOKEN..LONGEST_TOKEN && it.all(::isTokenChar) }
        }

        fun cleanText(value: Any?): String {
            val text = value as? String ?: return ""
            val kept = StringBuilder()
            var lastWasSpace = true
            var index = 0
            var seen = 0
            while (index < text.length && seen < LONGEST_TEXT * 4) {
                val point = text.codePointAt(index)
                index += Character.charCount(point)
                seen += 1
                val joins = point == 0x200D && !lastWasSpace
                if (!joins && isSpace(point)) {
                    if (!lastWasSpace) kept.append(' ')
                    lastWasSpace = true
                } else {
                    kept.appendCodePoint(point)
                    lastWasSpace = false
                }
            }
            val trimmed = kept.toString().trim()
            val count = trimmed.codePointCount(0, trimmed.length)
            return if (count > LONGEST_TEXT) trimmed.substring(0, trimmed.offsetByCodePoints(0, LONGEST_TEXT)).trimEnd() else trimmed
        }

        private fun isSpace(point: Int): Boolean {
            if (Character.isWhitespace(point) || Character.isSpaceChar(point)) return true
            return when (Character.getType(point).toByte()) {
                Character.CONTROL, Character.FORMAT, Character.LINE_SEPARATOR, Character.PARAGRAPH_SEPARATOR, Character.SURROGATE, Character.PRIVATE_USE, Character.UNASSIGNED -> true
                else -> false
            }
        }

        fun artwork(value: Any?): String? {
            val text = value as? String ?: return null
            if (text.isEmpty() || text.length > LONGEST_ARTWORK_URL || text.any { it <= ' ' || it > '~' }) return null
            val uri = runCatching { URI(text) }.getOrNull() ?: return null
            if (!uri.scheme.equals("https", ignoreCase = true) || uri.host.isNullOrEmpty() || uri.rawUserInfo != null) return null
            return text
        }

        private fun finite(value: Any?): Double? {
            if (value !is Number) return null
            return value.toDouble().takeIf { it.isFinite() }
        }

        private fun flag(value: Any?): Boolean = value == true
    }
}
