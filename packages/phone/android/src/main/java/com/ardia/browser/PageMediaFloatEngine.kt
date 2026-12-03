package com.ardia.browser

internal val DevelopmentWebViewEngine.mediaSettingsNow: PageMediaSettings get() = mediaSettings.current

internal fun DevelopmentWebViewEngine.floatChanged(floating: String?) {
    if (floating == null) return mediaAway.cameBack()
    mediaAway.left(sparing = floating)
    if (!mediaKeepsPlaying()) roster.allPages.filter { it.id != floating }.forEach { it.pauseSound() }
}
