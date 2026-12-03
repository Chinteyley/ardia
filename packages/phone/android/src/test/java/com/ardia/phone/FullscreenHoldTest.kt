package com.ardia.phone

import android.app.Activity
import android.content.Context
import android.view.View
import android.webkit.WebChromeClient
import com.ardia.browser.DevelopmentWebViewEngine
import com.ardia.browser.FullscreenVideo
import com.ardia.browser.PageMediaWebView
import com.ardia.browser.PageSetup
import com.ardia.browser.VisitKind
import com.ardia.browser.WebViewPage
import com.ardia.browser.WebViewPageChromeClient
import com.ardia.browser.holdWindow
import org.junit.Assert.assertEquals
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class FullscreenHoldTest {
    private class Seen(context: Context) : View(context) {
        val visibilities = ArrayList<Int>()

        override fun onWindowVisibilityChanged(visibility: Int) {
            super.onWindowVisibilityChanged(visibility)
            visibilities += visibility
        }
    }

    @Test
    fun aHeldFullscreenVideoIsToldItsWindowIsVisibleWhileTheActivityHidesAndTheRealStateOnceReleased() {
        val activity = Robolectric.buildActivity(Activity::class.java).setup().get()
        val view = Seen(activity)
        val video = FullscreenVideo(view) {}
        val host = FullscreenHost()
        host.show(activity, video)
        video.held = true
        activity.window.decorView.dispatchWindowVisibilityChanged(View.GONE)
        assertEquals(View.VISIBLE, view.visibilities.last())
        video.held = false
        assertEquals(View.GONE, view.visibilities.last())
        video.held = true
        assertEquals(View.VISIBLE, view.visibilities.last())
        host.hide("exited")
        val seen = view.visibilities.size
        video.held = false
        assertEquals(seen, view.visibilities.size)
    }

    private fun pageWith(activity: Activity, web: PageMediaWebView): WebViewPage {
        val page = WebViewPage(
            id = "tab-1",
            isPrivate = false,
            engine = DevelopmentWebViewEngine(activity.applicationContext),
            setup = PageSetup.fresh("https://example.com/", VisitKind.Typed),
            popup = null,
        )
        WebViewPage::class.java.getDeclaredField("webView").apply { isAccessible = true }.set(page, web)
        return page
    }

    private fun shownFullscreen(page: WebViewPage, view: View): FullscreenVideo {
        WebViewPageChromeClient(page).onShowCustomView(view, WebChromeClient.CustomViewCallback { })
        return page.mutableFullscreen.value!!
    }

    @Test
    fun aFullscreenViewTheChromeClientShowsWhileItsPageIsHeldIsHeldAtOnceAndFollowsThePagesHold() {
        val activity = Robolectric.buildActivity(Activity::class.java).setup().get()
        val page = pageWith(activity, PageMediaWebView(activity))
        page.holdWindow(true)
        val view = Seen(activity)
        val host = FullscreenHost()
        activity.window.decorView.dispatchWindowVisibilityChanged(View.GONE)
        host.show(activity, shownFullscreen(page, view))
        assertEquals(View.VISIBLE, view.visibilities.last())
        activity.window.decorView.dispatchWindowVisibilityChanged(View.GONE)
        assertEquals(View.VISIBLE, view.visibilities.last())
        page.holdWindow(false)
        assertEquals(View.GONE, view.visibilities.last())
        page.holdWindow(true)
        assertEquals(View.VISIBLE, view.visibilities.last())
        val unheldPage = pageWith(activity, PageMediaWebView(activity))
        val unheld = Seen(activity)
        host.show(activity, shownFullscreen(unheldPage, unheld))
        activity.window.decorView.dispatchWindowVisibilityChanged(View.GONE)
        assertEquals(View.GONE, unheld.visibilities.last())
    }

    @Test
    fun anUnheldFullscreenVideoSeesItsWindowHideAsUsual() {
        val activity = Robolectric.buildActivity(Activity::class.java).setup().get()
        val view = Seen(activity)
        val host = FullscreenHost()
        host.show(activity, FullscreenVideo(view) {})
        activity.window.decorView.dispatchWindowVisibilityChanged(View.GONE)
        assertEquals(View.GONE, view.visibilities.last())
    }
}
