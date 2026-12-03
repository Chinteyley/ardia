package com.ardia.browser

class PageMediaPublisher<R : Any>(
    private val pageId: String,
    private val isPrivate: Boolean,
    private val clock: () -> Long,
    private val wallClock: () -> Double,
    private val timers: (timer: Timer, at: Long?) -> Unit,
    private val post: (reply: R, message: String) -> Boolean,
    private val heardBy: (pageId: String, heard: PageMediaIntake.Heard<*>) -> Unit,
    private val emit: (Map<String, Any?>) -> Unit,
    private val keepsPlaying: () -> Boolean = { false },
    private val documentStarting: () -> Unit = { },
) {
    enum class Timer { Settle, AskAgain, Event, Departure }

    private val intake = PageMediaIntake<R>()
    private val away = PageMediaAway(intake.frames)
    private val events = PageMediaEvents<Map<String, Any?>>()
    private var generation = 0
    private var shownState: Any? = PageMediaState.None.wire

    val currentGeneration: Int get() = generation

    fun heard(data: String?, reply: R, from: Int): Boolean {
        if (data == null || !data.startsWith(PageMediaScript.PREFIX)) return false
        if (from != generation || data.length > PageMediaMessage.LONGEST_MESSAGE + PageMediaScript.PREFIX.length) return true
        deliver(intake.offer(reply, data, clock(), wallClock()))
        return true
    }

    fun fire(timer: Timer) {
        val now = clock()
        when (timer) {
            Timer.Settle -> deliver(intake.settle(now))
            Timer.AskAgain -> {
                for (order in intake.owedOrders(now)) post(order.reply, order.message)
                scheduleIntake()
            }
            Timer.Event -> {
                events.due(now)?.let(::show)
                timers(Timer.Event, events.dueAt)
            }
            Timer.Departure -> run(away.answersDue(now))
        }
    }

    val isAway: Boolean get() = away.isAway

    fun leave(departure: Int, keepsPlaying: Boolean, spares: (R) -> Int = { 0 }): Boolean {
        val step = away.leave(departure, keepsPlaying, spares, clock(), clock())
        run(step)
        return step.orders.isNotEmpty()
    }

    fun returned() = run(away.returned(clock()))

    fun settingChanged(keepsPlaying: Boolean) = run(away.settingChanged(keepsPlaying, clock()))

    private fun run(step: PageMediaAway.Step<R>) {
        for (order in step.orders) post(order.reply, order.message)
        for (outcome in step.outcomes) emit(outcomeEvent(outcome))
        timers(Timer.Departure, away.dueAt)
    }

    fun outcomeEvent(outcome: PageMediaAway.Outcome): Map<String, Any?> = mapOf("name" to WEB_VIDEO_EVENT, "outcome" to outcome.wire, "isPrivate" to isPrivate)

    fun transferring() {
        intake.frames.transferring(clock() + TRANSFER_MS)
    }

    fun command(name: String, seconds: Double?, playback: Int? = null, frame: String? = null): Boolean {
        val order = intake.frames.order(name, seconds, playback, frame) ?: return false
        intake.answerExpected(clock() + ANSWER_WINDOW_MS)
        return post(order.reply, order.message)
    }

    fun refresh(): Boolean {
        val order = intake.frames.refreshOrder() ?: return false
        return post(order.reply, order.message)
    }

    fun ended() {
        generation += 1
        documentChanged()
    }

    fun documentChanged() {
        documentStarting()
        away.forget()
        events.clear()
        for (timer in Timer.values()) timers(timer, null)
        val heard = intake.end()
        if (heard.publish) heardBy(pageId, heard)
        if (shownState != PageMediaState.None.wire) show(payload(pageId, isPrivate, null))
    }

    private fun show(event: Map<String, Any?>) {
        emit(event)
        shownState = event["state"]
    }

    private fun deliver(result: PageMediaIntake.Heard<R>?) {
        scheduleIntake()
        result ?: return
        result.message?.let { message ->
            val owner = intake.frames.ownerOf(message.token)
            if (owner != null) run(if (message is PageMediaMessage.Answer) away.answered(owner, message) else away.heard(owner, message, keepsPlaying(), clock()))
        }
        if (!result.publish && !result.renewed) return
        heardBy(pageId, result)
        if (!result.publish) return
        events.offer(payload(pageId, isPrivate, result.frame), clock())?.let(::show)
        timers(Timer.Event, events.dueAt)
    }

    private fun scheduleIntake() {
        timers(Timer.Settle, intake.settleAt)
        timers(Timer.AskAgain, intake.owedAt(clock()))
    }

    companion object {
        const val EVENT = "pages.media"
        const val WEB_VIDEO_EVENT = "pages.webVideo"
        const val ANSWER_WINDOW_MS = 3_000L
        const val TRANSFER_MS = 600L

        fun payload(pageId: String, isPrivate: Boolean, frame: PageMediaFrames.Frame<*>?): Map<String, Any?> {
            val report = frame?.report ?: return mapOf("name" to EVENT, "pageId" to pageId, "state" to PageMediaState.None.wire, "isPrivate" to isPrivate)
            return mapOf(
                "name" to EVENT,
                "pageId" to pageId,
                "state" to report.state.wire,
                "isPrivate" to isPrivate,
                "hasVideo" to report.hasVideo,
                "title" to report.title,
                "artist" to report.artist,
                "artworkUrl" to report.artworkUrl,
                "duration" to report.duration,
                "position" to report.position,
                "rate" to report.rate,
                "at" to frame.updatedWallMs,
                "startedAt" to frame.startedWallMs,
                "canPrevious" to report.canPrevious,
                "canNext" to report.canNext,
                "playback" to report.playback,
                "frame" to report.token,
                "ended" to report.ended,
                "canPictureInPicture" to false,
                "inPictureInPicture" to false,
                "isFullscreen" to report.isFullscreen,
                "aspect" to report.aspect,
            )
        }
    }
}
