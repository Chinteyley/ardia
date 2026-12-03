package com.ardia.browser

import androidx.media3.common.Player
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PageMediaPlayerCommandsTest {
    private fun view(canPrevious: Boolean = false, canNext: Boolean = false) =
        PageMediaSessionView("Song", null, null, 200_000, 3_000, true, 15_000, canPrevious, canNext)

    @Test
    fun thePlayerOffersReleaseWithAndWithoutSomethingToShowSoMedia3RunsItsRelease() {
        assertEquals(setOf(Player.COMMAND_RELEASE), PageMediaPlayerCommands.of(null))
        assertTrue(Player.COMMAND_RELEASE in PageMediaPlayerCommands.of(view()))
        assertTrue(Player.COMMAND_RELEASE in PageMediaPlayerCommands.of(view(canPrevious = true, canNext = true)))
    }

    @Test
    fun trackButtonsAreOfferedOnlyWhenThePageOffersThem() {
        val plain = PageMediaPlayerCommands.of(view())
        assertFalse(Player.COMMAND_SEEK_TO_NEXT in plain || Player.COMMAND_SEEK_TO_PREVIOUS in plain)
        val tracks = PageMediaPlayerCommands.of(view(canPrevious = true, canNext = true))
        assertTrue(Player.COMMAND_SEEK_TO_NEXT in tracks && Player.COMMAND_SEEK_TO_PREVIOUS in tracks)
        assertTrue(listOf(Player.COMMAND_PLAY_PAUSE, Player.COMMAND_SEEK_BACK, Player.COMMAND_SEEK_FORWARD, Player.COMMAND_STOP).all { it in plain })
    }

    @Test
    fun nothingFromTheControlsStartsPlaybackAndABareSoundingPageGetsPauseAndStopOnly() {
        val playing = PageMediaPlayerCommands.of(view(canPrevious = true, canNext = true))
        assertTrue(listOf(Player.COMMAND_PLAY_PAUSE, Player.COMMAND_STOP, Player.COMMAND_SEEK_FORWARD, Player.COMMAND_SEEK_TO_NEXT, Player.COMMAND_SEEK_TO_PREVIOUS).all { it in playing })
        val paused = PageMediaPlayerCommands.of(view(canPrevious = true, canNext = true).copy(playing = false))
        assertFalse(listOf(Player.COMMAND_PLAY_PAUSE, Player.COMMAND_SEEK_FORWARD, Player.COMMAND_SEEK_TO_NEXT).any { it in paused })
        assertTrue(Player.COMMAND_STOP in paused)
        val bare = PageMediaPlayerCommands.of(view().copy(bare = true))
        assertTrue(Player.COMMAND_PLAY_PAUSE in bare && Player.COMMAND_STOP in bare)
        assertFalse(listOf(Player.COMMAND_SEEK_BACK, Player.COMMAND_SEEK_FORWARD, Player.COMMAND_SEEK_TO_NEXT, Player.COMMAND_SEEK_TO_PREVIOUS).any { it in bare })
    }

    @Test
    fun aCommandForWhatThePlayerDisplayedDoesNothingOnceTheHubShowsAnotherFrameOrPlayback() {
        val sent = ArrayList<String>()
        val command = PageMediaSessionHub.command
        PageMediaSessionHub.command = { shown, name, _ -> sent += "${shown.frame}:${shown.playback}:$name"; true }
        fun item(frame: String, playback: Int) = PageMediaSessionItem("page", false, true, true, "", "", null, null, 0, 1f, 0.0, 1.0, false, false, playback = playback, frame = frame)
        try {
            PageMediaSessionHub.publish(item("aaaaaaaa", 1), 15)
            val displayed = PageMediaSessionHub.shown()!!
            assertTrue(PageMediaSessionHub.sendFor(displayed, "skip", 15.0))
            PageMediaSessionHub.publish(item("bbbbbbbb", 1), 15)
            assertFalse(PageMediaSessionHub.sendFor(displayed, "skip", 15.0))
            PageMediaSessionHub.publish(item("aaaaaaaa", 2), 15)
            assertFalse(PageMediaSessionHub.sendFor(displayed, "next"))
            assertEquals(listOf("aaaaaaaa:1:skip"), sent)
        } finally {
            PageMediaSessionHub.command = command
            PageMediaSessionHub.publish(null, 15)
        }
    }

    @Test
    fun theControlsPauseSendsTheRecordsPauseBeforeTheSoundPauseSoTheRecordStillSeesItsVideoPlaying() {
        val sent = ArrayList<String>()
        val command = PageMediaSessionHub.command
        val pauseAll = PageMediaSessionHub.pauseAll
        PageMediaSessionHub.command = { shown, name, _ -> sent += "${shown.frame}:$name"; true }
        PageMediaSessionHub.pauseAll = { sent += "sound:pause" }
        try {
            PageMediaSessionHub.publish(PageMediaSessionItem("page", false, true, true, "", "", null, null, 0, 1f, 0.0, 1.0, false, false, playback = 1, frame = "aaaaaaaa"), 15)
            PageMediaSessionHub.pauseEverywhere(PageMediaSessionHub.shown())
            PageMediaSessionHub.pauseEverywhere(null)
            assertEquals(listOf("aaaaaaaa:pause", "sound:pause", "sound:pause"), sent)
        } finally {
            PageMediaSessionHub.command = command
            PageMediaSessionHub.pauseAll = pauseAll
            PageMediaSessionHub.publish(null, 15)
        }
    }

    @Test
    fun theHubDropsAWatcherOnceItIsUnwatchedSoOnlyTheDeviceLogShowsMedia3CallsRelease() {
        val before = PageMediaSessionHub.watching
        repeat(50) {
            val watcher: () -> Unit = { }
            PageMediaSessionHub.watch(watcher)
            PageMediaSessionHub.unwatch(watcher)
        }
        assertEquals(before, PageMediaSessionHub.watching)
    }
}
