package com.ardia.browser

import android.view.View
import android.webkit.WebView

internal fun WebViewPage.holdWindow(held: Boolean) {
    (webViewOrNull as? PageMediaWebView)?.holdsWindowVisible = held
    mutableFullscreen.value?.held = held
}

internal fun heldFullscreenVideo(web: WebView?, view: View, onExit: () -> Unit): FullscreenVideo =
    FullscreenVideo(view, onExit).also { it.held = (web as? PageMediaWebView)?.holdsWindowVisible == true }
