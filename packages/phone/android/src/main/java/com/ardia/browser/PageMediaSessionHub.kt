package com.ardia.browser

import java.util.concurrent.CopyOnWriteArraySet

object PageMediaSessionHub {
    @Volatile
    var item: PageMediaSessionItem? = null
        private set

    @Volatile
    var skipSeconds: Int = PageMediaSettingsStore.STANDARD_SKIP
        private set

    @Volatile
    var host: (String) -> String = { "" }

    @Volatile
    var pageTitle: (String) -> String = { "" }

    @Volatile
    var command: (shown: PageMediaShown, name: String, seconds: Double?) -> Boolean = { _, _, _ -> false }

    @Volatile
    var pauseAll: () -> Unit = { }

    @Volatile
    var serviceChanged: () -> Unit = { }

    @Volatile
    private var serviceForeground: () -> Boolean = { false }

    @Volatile
    private var servicePromote: () -> Unit = { }

    @Volatile
    private var serviceExists = false

    @Volatile
    var mediaId: String = "ardia-media-0"
        private set

    private var mediaCount = 0

    private val watchers = CopyOnWriteArraySet<() -> Unit>()

    fun publish(next: PageMediaSessionItem?, skip: Int) {
        if (next == item && skip == skipSeconds) return
        if (next != null && next.pageId != item?.pageId) {
            mediaCount = if (mediaCount >= Int.MAX_VALUE - 1) 1 else mediaCount + 1
            mediaId = "ardia-media-$mediaCount"
        }
        item = next
        skipSeconds = skip
        for (watcher in watchers) watcher()
    }

    val watching: Int get() = watchers.size

    fun watch(watcher: () -> Unit) {
        watchers += watcher
    }

    fun unwatch(watcher: () -> Unit) {
        watchers -= watcher
    }

    fun view(nowWallMs: Double): PageMediaSessionView? = item?.let { PageMediaSessionView.of(it, skipSeconds, host, pageTitle, nowWallMs) }

    fun serviceUp(foreground: () -> Boolean, promote: () -> Unit) {
        serviceForeground = foreground
        servicePromote = promote
        serviceExists = true
        serviceChanged()
    }

    fun serviceDown() {
        serviceExists = false
        serviceForeground = { false }
        servicePromote = { }
        serviceChanged()
    }

    fun serviceState(): PageMediaServiceState = PageMediaServiceState(serviceExists, serviceExists && serviceForeground())

    fun promoteService() {
        if (serviceExists) servicePromote()
    }

    fun shown(): PageMediaShown? = item?.let { PageMediaShown(it.pageId, it.frame, it.playback) }

    fun sendFor(shown: PageMediaShown, name: String, seconds: Double? = null): Boolean {
        if (shown() != shown) return false
        return command(shown, name, seconds)
    }

    fun pauseEverywhere(shown: PageMediaShown?) {
        shown?.let { sendFor(it, "pause") }
        pauseAll()
    }
}

data class PageMediaShown(val pageId: String, val frame: String, val playback: Int)
