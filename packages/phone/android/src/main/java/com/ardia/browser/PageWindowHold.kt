package com.ardia.browser

internal fun WebViewPage.holdWindow(held: Boolean) {
    (webViewOrNull as? PageMediaWebView)?.holdsWindowVisible = held
    mutableFullscreen.value?.held = held
}
