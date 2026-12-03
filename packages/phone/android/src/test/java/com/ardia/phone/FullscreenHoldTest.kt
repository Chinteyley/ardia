package com.ardia.phone

import android.app.Activity
import android.content.Context
import android.view.View
import com.ardia.browser.FullscreenVideo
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
