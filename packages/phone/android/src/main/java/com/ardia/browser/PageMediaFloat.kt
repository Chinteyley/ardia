package com.ardia.browser

import kotlin.math.roundToInt

data class PageMediaFloatParams(val aspectWidth: Int, val aspectHeight: Int, val autoEnter: Boolean, val playing: Boolean, val skipSeconds: Int)

class PageMediaFloat(
    private val supported: () -> Boolean,
    private val automatic: () -> Boolean,
    private val skipSeconds: () -> Int,
    private val systemEntersByItself: Boolean,
    private val io: Io,
) {
    interface Io {
        fun enter(params: PageMediaFloatParams): Boolean

        fun params(params: PageMediaFloatParams): Boolean

        fun exitFullscreen(pageId: String)

        fun pause(pageId: String)

        fun closeWindow()

        fun returned(pageId: String)

        fun outcome(outcome: Outcome, isPrivate: Boolean)

        fun floatingChanged(pageIds: Set<String>)
    }

    enum class Outcome(val wire: String) {
        Floated("floated"),
        Started("pictureInPictureStarted"),
        Refused("pictureInPictureRefused"),
        Returned("returnedToTab"),
    }

    enum class Stage { Resumed, Started, Stopped }

    data class Video(val playing: Boolean, val aspect: Double, val isPrivate: Boolean)

    private val videos = HashMap<String, Video>()
    private var fullscreenPage: String? = null
    private var manualEntry: String? = null
    private var floating: String? = null
    private var ending: String? = null
    private var exitsOnReturn: String? = null
    private var leaveHinted = false
    private var offeredOnLeave: Pair<String, Boolean>? = null
    private var lastParams: PageMediaFloatParams? = null

    val floatingPage: String? get() = floating

    fun canFloat(pageId: String): Boolean = fullscreenPage == pageId && videos.containsKey(pageId) && supported()

    fun media(pageId: String, video: Video?) {
        if (video == null) videos.remove(pageId) else videos[pageId] = video
        settleParams()
    }

    fun forget(pageId: String) {
        videos.remove(pageId)
        if (exitsOnReturn == pageId) exitsOnReturn = null
        if (fullscreenPage == pageId) fullscreenPage = null
        if (floating == pageId) io.closeWindow()
        settleParams()
    }

    fun request(pageId: String): Boolean {
        if (floating == pageId) return true
        if (!canFloat(pageId)) return false
        return enter(pageId, manual = true)
    }

    fun leave(pageId: String): Boolean {
        if (floating != pageId) return false
        io.exitFullscreen(pageId)
        return true
    }

    fun fullscreenShown(pageId: String) {
        fullscreenPage = pageId
        settleParams()
    }

    fun fullscreenEnded(pageId: String) {
        if (exitsOnReturn == pageId) exitsOnReturn = null
        if (fullscreenPage != pageId) return
        fullscreenPage = null
        if (floating == pageId) io.closeWindow()
        settleParams()
    }

    fun layoutChanged() {
        val shown = lastParams ?: return
        if (!io.params(shown)) lastParams = null
    }

    fun settingsChanged() = settleParams()

    fun leaving() {
        leaveHinted = true
        offeredOnLeave = autoCandidate()?.takeIf { lastParams?.autoEnter == true }?.let { it to privacyOf(it) }
        if (systemEntersByItself) return
        val pageId = autoCandidate() ?: return
        if (!enter(pageId, manual = false)) io.outcome(Outcome.Refused, privacyOf(pageId))
    }

    fun resumed() {
        leaveHinted = false
        exitsOnReturn?.let {
            exitsOnReturn = null
            io.exitFullscreen(it)
        }
        val pageId = ending ?: return
        ending = null
        expanded(pageId)
    }

    fun stopped(inPictureInPicture: Boolean) {
        val pageId = ending
        if (pageId != null) {
            ending = null
            closed(pageId)
            return
        }
        val offered = offeredOnLeave.takeIf { systemEntersByItself && leaveHinted && !inPictureInPicture && floating == null }
        leaveHinted = false
        offeredOnLeave = null
        if (offered != null) io.outcome(Outcome.Refused, offered.second)
    }

    fun modeChanged(inPictureInPicture: Boolean, stage: Stage) {
        if (inPictureInPicture) {
            val pageId = fullscreenPage ?: return io.closeWindow()
            val manual = manualEntry == pageId
            manualEntry = null
            leaveHinted = false
            floating = pageId
            io.outcome(Outcome.Floated, privacyOf(pageId))
            if (!manual) io.outcome(Outcome.Started, privacyOf(pageId))
            io.floatingChanged(setOf(pageId))
            settleParams()
            return
        }
        manualEntry = null
        val pageId = floating ?: return
        floating = null
        io.floatingChanged(setOf(pageId))
        when (stage) {
            Stage.Resumed -> expanded(pageId)
            Stage.Stopped -> closed(pageId)
            Stage.Started -> ending = pageId
        }
    }

    fun detached() {
        val pageId = floating
        fullscreenPage = null
        manualEntry = null
        floating = null
        ending = null
        exitsOnReturn = null
        leaveHinted = false
        offeredOnLeave = null
        lastParams = null
        if (pageId != null) io.floatingChanged(setOf(pageId))
    }

    private fun expanded(pageId: String) {
        io.exitFullscreen(pageId)
        io.returned(pageId)
        io.outcome(Outcome.Returned, privacyOf(pageId))
        settleParams()
    }

    private fun closed(pageId: String) {
        io.pause(pageId)
        exitsOnReturn = pageId
        settleParams()
    }

    private fun enter(pageId: String, manual: Boolean): Boolean {
        manualEntry = if (manual) pageId else null
        val entered = io.enter(params(pageId, autoEnter = autoCandidate() != null))
        if (!entered) manualEntry = null
        return entered
    }

    private fun autoCandidate(): String? {
        if (!automatic() || !supported() || floating != null) return null
        val pageId = fullscreenPage ?: return null
        return pageId.takeIf { videos[it]?.playing == true }
    }

    private fun settleParams() {
        if (!supported()) return
        if (!systemEntersByItself && floating == null) return
        val pageId = floating ?: fullscreenPage
        val next = params(pageId, autoEnter = autoCandidate() != null)
        if (next == lastParams) return
        lastParams = if (io.params(next)) next else null
    }

    private fun params(pageId: String?, autoEnter: Boolean): PageMediaFloatParams {
        val video = pageId?.let { videos[it] }
        val (width, height) = aspect(video?.aspect ?: 0.0)
        return PageMediaFloatParams(width, height, autoEnter, video?.playing == true, skipSeconds())
    }

    private fun privacyOf(pageId: String): Boolean = videos[pageId]?.isPrivate ?: true

    companion object {
        const val NARROWEST = 419
        const val WIDEST = 2_390
        const val ASPECT_BASE = 1_000

        fun aspect(ratio: Double): Pair<Int, Int> {
            if (!ratio.isFinite() || ratio <= 0.0) return 16 to 9
            val width = (ratio * ASPECT_BASE).coerceIn(NARROWEST.toDouble(), WIDEST.toDouble()).roundToInt()
            return width to ASPECT_BASE
        }
    }
}
