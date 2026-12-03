package com.ardia.browser

import java.net.URI
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class PageMediaMessageTest {
    private val fields = listOf("type", "token", "state", "title", "artist", "artwork", "duration", "position", "rate", "plays", "hasVideo", "canPrevious", "canNext", "canPictureInPicture", "inPictureInPicture")
    private val good = JSONObject()
        .put("type", "media").put("token", "abcdef0123").put("state", "playing").put("title", "Song").put("artist", "Band")
        .put("artwork", "https://img.example/a.jpg").put("duration", 200).put("position", 12.5).put("rate", 1).put("plays", 1)
        .put("hasVideo", true).put("canPrevious", false).put("canNext", true).put("canPictureInPicture", true).put("inPictureInPicture", true)

    private fun sink(text: String): Map<String, Any?>? {
        val message = PageMediaMessage.parse(text) ?: return null
        val frames = PageMediaFrames<String>()
        frames.heard(message, "frame", 1, 1_700_000_000_000.0)
        return PageMediaPublisher.payload("page-1", isPrivate = true, frame = frames.best())
    }

    private fun assertCleanAtTheSink(id: String, payload: Map<String, Any?>?) {
        payload ?: return
        assertEquals(id, "pages.media", payload["name"])
        assertEquals(id, "page-1", payload["pageId"])
        assertEquals(id, true, payload["isPrivate"])
        assertTrue(id, payload["state"] in setOf("playing", "paused", "none"))
        if (payload["state"] == "none") return
        for (key in listOf("title", "artist")) {
            val text = payload[key] as String
            assertFalse("$id $key", text.any { it < ' ' || it in '\u007f'..'\u009f' || it == ' ' || it == ' ' })
            assertFalse("$id $key", text.any { Character.getType(it) == Character.FORMAT.toInt() && it != '‍' })
            assertFalse("$id $key", SharedHostileInputs.hasLoneSurrogate(text))
            assertEquals("$id $key", text.trim(), text)
            assertTrue("$id $key", text.codePointCount(0, text.length) <= PageMediaMessage.LONGEST_TEXT)
        }
        (payload["artworkUrl"] as String?)?.let { url ->
            assertTrue("$id artwork $url", Regex("https://[!-~]+").matches(url))
            val parsed = URI(url)
            assertFalse("$id artwork $url", parsed.host.isNullOrEmpty())
            assertNull("$id artwork $url", parsed.rawUserInfo)
        }
        val duration = payload["duration"] as Double?
        duration?.let { assertTrue("$id duration $it", it > 0 && it <= PageMediaMessage.LONGEST_DURATION) }
        val position = payload["position"] as Double
        assertTrue("$id position $position", position.isFinite() && position >= 0 && position <= (duration ?: PageMediaMessage.LONGEST_DURATION))
        val rate = payload["rate"] as Double
        assertTrue("$id rate $rate", rate.isFinite() && rate in 0.0..PageMediaMessage.FASTEST_RATE)
        for (key in listOf("hasVideo", "canPrevious", "canNext")) assertTrue("$id $key", payload[key] is Boolean)
        assertEquals(id, false, payload["canPictureInPicture"])
        assertEquals(id, false, payload["inPictureInPicture"])
    }

    @Test
    fun everySharedHostileValueReachesTheMediaEventCleanOrNotAtAll() {
        val strings = SharedHostileInputs.strings()
        val values = SharedHostileInputs.jsonValues()
        assertTrue("the shared lists loaded", strings.size > 50 && values.size > strings.size)
        for ((id, value) in strings) {
            assertNull("raw/$id", PageMediaMessage.parse(PageMediaScript.PREFIX + value))
            for (field in fields) assertCleanAtTheSink("$field/$id", sink(PageMediaScript.PREFIX + JSONObject(good.toString()).put(field, value)))
            assertCleanAtTheSink("artwork-path/$id", sink(PageMediaScript.PREFIX + JSONObject(good.toString()).put("artwork", "https://img.example/$value")))
            assertCleanAtTheSink("artwork-host/$id", sink(PageMediaScript.PREFIX + JSONObject(good.toString()).put("artwork", "https://$value/a.jpg")))
        }
        for ((id, json) in values) {
            for (field in fields) {
                val text = good.toString().replace(Regex("\"$field\":(\"[^\"]*\"|[^,}]*)"), Regex.escapeReplacement("\"$field\":$json"))
                assertCleanAtTheSink("$field/$id", sink(PageMediaScript.PREFIX + text))
            }
        }
        assertNull(PageMediaMessage.parse(PageMediaScript.PREFIX + JSONObject(good.toString()).put("title", "x".repeat(PageMediaMessage.LONGEST_MESSAGE))))
        assertNull(PageMediaMessage.parse(good.toString()))
        val control = sink(PageMediaScript.PREFIX + good)!!
        assertEquals("playing", control["state"])
        assertEquals("Song", control["title"])
        assertEquals("Band", control["artist"])
        assertEquals("https://img.example/a.jpg", control["artworkUrl"])
        assertEquals(200.0, control["duration"])
        assertEquals(12.5, control["position"])
        assertEquals(true, control["canNext"])
        assertEquals(1_700_000_000_000.0, control["startedAt"])
        assertEquals("Line one two", PageMediaMessage.cleanText("  Line one\u0000‮two\n"))
        assertNull(PageMediaMessage.artwork("http://img.example/a.jpg"))
        assertNull(PageMediaMessage.artwork("https://user:pw@img.example/a.jpg"))
        assertNull(PageMediaMessage.artwork("javascript:alert(1)"))
    }

    private fun assertSettledMessage(id: String, message: PageMediaMessage?) {
        message ?: return
        assertTrue(id, PageMediaMessage.token(message.token) == message.token)
        when (message) {
            is PageMediaMessage.Left -> assertTrue(id, message.outcome in PageMediaLeaveOutcome.entries && message.departure >= 0)
            is PageMediaMessage.Report -> {
                assertTrue(id, !message.report.ended || message.report.state == PageMediaState.Paused)
                assertTrue("$id aspect", message.report.aspect == 0.0 || message.report.aspect in PageMediaMessage.NARROWEST_ASPECT..PageMediaMessage.WIDEST_ASPECT)
                val (width, height) = PageMediaFloat.aspect(message.report.aspect)
                assertTrue("$id window", width.toDouble() / height in (1 / 2.39)..2.39)
            }
            is PageMediaMessage.Undone -> {
                assertTrue("$id generation", message.generation in 1..Int.MAX_VALUE)
                assertTrue("$id counts", message.resumed in 0..PageMediaMessage.MOST_COUNTED && message.refused in 0..PageMediaMessage.MOST_COUNTED && message.resumed + message.refused > 0)
            }
            is PageMediaMessage.Answer -> {
                assertTrue("$id asked", message.asked >= 1)
                assertTrue("$id value", message.value in 0..PageMediaMessage.MOST_COUNTED)
            }
            is PageMediaMessage.Hello -> assertTrue(id, message.keepsPlaying == null || message.keepsPlaying is Boolean)
            else -> Unit
        }
    }

    @Test
    fun everySharedHostileValueInTheLeaveAndDepartureMessagesSettlesCleanOrNotAtAll() {
        val shapes = mapOf(
            "left" to JSONObject().put("type", "left").put("token", "abcdef0123").put("outcome", "refused").put("departure", 2),
            "media" to JSONObject().put("type", "media").put("token", "abcdef0123").put("state", "paused").put("plays", 1).put("ended", true).put("aspect", 1.5).put("isFullscreen", true),
            "undone" to JSONObject().put("type", "undone").put("token", "abcdef0123").put("generation", 3).put("resumed", 1).put("refused", 0),
            "answer" to JSONObject().put("type", "answer").put("token", "abcdef0123").put("answer", 4).put("value", 2),
            "hello" to JSONObject().put("type", "hello").put("token", "abcdef0123").put("keepsPlaying", true),
        )
        for ((shape, good) in shapes) assertNotNull(shape, PageMediaMessage.parse(PageMediaScript.PREFIX + good))
        val values = SharedHostileInputs.jsonValues() + SharedHostileInputs.strings().map { (id, text) -> id to JSONObject.quote(text) }
        var checked = 0
        for ((shape, good) in shapes) {
            for (key in good.keys().asSequence().toList()) {
                for ((id, value) in values) {
                    val text = PageMediaScript.PREFIX + good.toString().replace(Regex("\"" + key + "\":(\"[^\"]*\"|[^,}]+)"), "\"" + key + "\":" + Regex.escapeReplacement(value))
                    assertSettledMessage("$shape.$key $id", PageMediaMessage.parse(text))
                    checked += 1
                }
            }
        }
        assertTrue(checked > 100)
        assertEquals(PageMediaMessage.Undone("abcdef0123", 3, 1000, 0), PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"undone","token":"abcdef0123","generation":3.9,"resumed":5000,"refused":-1}"""))
        assertNull(PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"undone","token":"abcdef0123","generation":0,"resumed":1,"refused":0}"""))
        assertNull(PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"undone","token":"abcdef0123","generation":1,"resumed":true,"refused":0}"""))
        assertNull(PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"left","token":"abcdef0123","outcome":"Refused"}"""))
        assertEquals(PageMediaMessage.Left("abcdef0123", PageMediaLeaveOutcome.Refused, 0), PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"left","token":"abcdef0123","outcome":"refused","departure":2.5}"""))
        assertEquals(PageMediaMessage.Left("abcdef0123", PageMediaLeaveOutcome.Refused, 7), PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"left","token":"abcdef0123","outcome":"refused","departure":7}"""))
        for ((state, raw, expected) in listOf(Triple("paused", "\"true\"", false), Triple("paused", "1", false), Triple("playing", "true", false), Triple("paused", "true", true))) {
            val parsed = PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"media","token":"abcdef0123","state":"$state","plays":1,"ended":$raw}""") as PageMediaMessage.Report
            assertEquals("$state $raw", expected, parsed.report.ended)
        }
        assertNull(PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"answer","token":"abcdef0123","answer":0,"value":1}"""))
        assertEquals(PageMediaMessage.Hello("abcdef0123", null), PageMediaMessage.parse(PageMediaScript.PREFIX + """{"type":"hello","token":"abcdef0123","keepsPlaying":"yes"}"""))
    }
}
