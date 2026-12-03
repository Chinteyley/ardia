package com.ardia.browser

import android.net.Uri
import android.os.Looper
import androidx.media3.common.MediaItem
import androidx.media3.common.MediaMetadata
import androidx.media3.common.PlaybackParameters
import androidx.media3.common.Player
import androidx.media3.common.SimpleBasePlayer
import com.google.common.util.concurrent.Futures
import com.google.common.util.concurrent.ListenableFuture

class PageMediaPlayer(looper: Looper) : SimpleBasePlayer(looper) {
    private val changed: () -> Unit = { invalidateState() }
    private var displayed: PageMediaShown? = null

    init {
        PageMediaSessionHub.watch(changed)
    }

    override fun getState(): State {
        val view = PageMediaSessionHub.view(System.currentTimeMillis().toDouble())
        displayed = view?.let { PageMediaSessionHub.shown() }
        if (view == null) {
            return State.Builder().setAvailableCommands(commandsOf(PageMediaPlayerCommands.of(null))).setPlaybackState(Player.STATE_IDLE).build()
        }
        val metadata = MediaMetadata.Builder()
            .setTitle(view.title)
            .setArtist(view.artist)
            .setArtworkUri(view.artworkUrl?.let(Uri::parse))
            .build()
        val mediaId = PageMediaSessionHub.mediaId
        val item = MediaItemData.Builder(mediaId).setMediaItem(MediaItem.Builder().setMediaId(mediaId).build()).setMediaMetadata(metadata)
        view.durationMs?.let { item.setDurationUs(it * 1000) }
        return State.Builder()
            .setAvailableCommands(commandsOf(PageMediaPlayerCommands.of(view)))
            .setPlaylist(listOf(item.build()))
            .setCurrentMediaItemIndex(0)
            .setPlaybackState(Player.STATE_READY)
            .setPlayWhenReady(view.playing, Player.PLAY_WHEN_READY_CHANGE_REASON_USER_REQUEST)
            .setPlaybackParameters(PlaybackParameters(view.speed))
            .setContentPositionMs(if (view.moving) PositionSupplier.getExtrapolating(view.positionMs, view.speed) else PositionSupplier.getConstant(view.positionMs))
            .setSeekBackIncrementMs(view.skipMs)
            .setSeekForwardIncrementMs(view.skipMs)
            .build()
    }

    private fun commandsOf(commands: Set<Int>): Player.Commands = Player.Commands.Builder().addAll(*commands.toIntArray()).build()

    override fun handleSetPlayWhenReady(playWhenReady: Boolean): ListenableFuture<*> {
        if (!playWhenReady) pauseEverywhere()
        return Futures.immediateVoidFuture()
    }

    override fun handleStop(): ListenableFuture<*> {
        pauseEverywhere()
        return Futures.immediateVoidFuture()
    }

    override fun handleSeek(mediaItemIndex: Int, positionMs: Long, seekCommand: Int): ListenableFuture<*> {
        val skip = PageMediaSessionHub.skipSeconds.toDouble()
        when (seekCommand) {
            Player.COMMAND_SEEK_BACK -> sendShown("skip", -skip)
            Player.COMMAND_SEEK_FORWARD -> sendShown("skip", skip)
            Player.COMMAND_SEEK_TO_NEXT, Player.COMMAND_SEEK_TO_NEXT_MEDIA_ITEM -> sendShown("next")
            Player.COMMAND_SEEK_TO_PREVIOUS, Player.COMMAND_SEEK_TO_PREVIOUS_MEDIA_ITEM -> sendShown("previous")
        }
        return Futures.immediateVoidFuture()
    }

    private fun pauseEverywhere() = PageMediaSessionHub.pauseEverywhere(displayed)

    private fun sendShown(name: String, seconds: Double? = null) {
        val shown = displayed ?: return
        PageMediaSessionHub.sendFor(shown, name, seconds)
    }

    override fun handleRelease(): ListenableFuture<*> {
        PageMediaSessionHub.unwatch(changed)
        return Futures.immediateVoidFuture()
    }
}
