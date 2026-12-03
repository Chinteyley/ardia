package com.ardia.phone

import android.app.Activity
import android.content.pm.ActivityInfo
import android.graphics.Color
import android.view.View
import android.view.ViewGroup
import android.view.ViewTreeObserver
import android.widget.FrameLayout
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import com.ardia.browser.FullscreenVideo

internal object FullscreenRotation {
    fun whileShowing(held: Int): Int? = if (held == ActivityInfo.SCREEN_ORIENTATION_PORTRAIT) ActivityInfo.SCREEN_ORIENTATION_FULL_USER else null
}

class FullscreenHost {
    private var shown: FullscreenVideo? = null
    private var shownPage: String? = null
    private var leftBehind: Pair<FullscreenVideo, String?>? = null
    private var exitOnceResized: ViewTreeObserver.OnPreDrawListener? = null
    private var frame: FrameLayout? = null
    private var activity: Activity? = null
    private var heldOrientation: Int? = null

    var onLayout: (() -> Unit)? = null
    var onChanged: ((String, Boolean) -> Unit)? = null

    val isShowing: Boolean get() = shown != null

    fun exitShown(pageId: String) {
        if (shownPage == pageId) shown?.exit()
    }

    fun exitOnceResized(pageId: String) {
        val holder = frame?.takeIf { shownPage == pageId } ?: return
        stopExitOnceResized()
        val closedWidth = holder.width
        val closedHeight = holder.height
        val listener = object : ViewTreeObserver.OnPreDrawListener {
            override fun onPreDraw(): Boolean {
                if (holder.width == closedWidth && holder.height == closedHeight) return true
                stopExitOnceResized()
                exitShown(pageId)
                return true
            }
        }
        exitOnceResized = listener
        holder.viewTreeObserver.addOnPreDrawListener(listener)
    }

    private fun stopExitOnceResized() {
        val listener = exitOnceResized ?: return
        exitOnceResized = null
        frame?.viewTreeObserver?.takeIf { it.isAlive }?.removeOnPreDrawListener(listener)
    }

    fun show(activity: Activity?, video: FullscreenVideo, pageId: String? = null) {
        if (shown === video) return
        hide()
        activity ?: return
        val decor = activity.window.decorView as? ViewGroup ?: return
        val holder = FrameLayout(activity).apply { setBackgroundColor(Color.BLACK) }
        holder.addOnLayoutChangeListener { _, _, _, _, _, _, _, _, _ -> onLayout?.invoke() }
        (video.view.parent as? ViewGroup)?.removeView(video.view)
        holder.addView(video.view, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        decor.addView(holder, FrameLayout.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        InsetHold.fullscreenStarts()
        bars(activity, holder).run {
            systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
            hide(WindowInsetsCompat.Type.systemBars())
        }
        shown = video
        shownPage = pageId
        frame = holder
        this.activity = activity
        FullscreenRotation.whileShowing(activity.requestedOrientation)?.let { turning ->
            heldOrientation = activity.requestedOrientation
            activity.requestedOrientation = turning
        }
        pageId?.let { onChanged?.invoke(it, true) }
        if (PhoneLab.isOn) android.util.Log.i("PAGELAB", "PAGELAB fullscreen starts, in ${if (activity.resources.configuration.orientation == android.content.res.Configuration.ORIENTATION_LANDSCAPE) "landscape" else "portrait"}")
    }

    fun hide(reason: String = "replaced") {
        stopExitOnceResized()
        val holder = frame
        val activity = activity
        val held = heldOrientation
        val page = shownPage
        shown = null
        shownPage = null
        frame = null
        this.activity = null
        heldOrientation = null
        if (activity != null && held != null) activity.requestedOrientation = held
        holder ?: return
        if (PhoneLab.isOn) {
            val turned = activity?.resources?.configuration?.orientation?.let { if (it == android.content.res.Configuration.ORIENTATION_LANDSCAPE) "landscape" else "portrait" } ?: "unknown"
            android.util.Log.i("PAGELAB", "PAGELAB fullscreen ends: $reason, in $turned")
        }
        holder.removeAllViews()
        (holder.parent as? ViewGroup)?.removeView(holder)
        activity?.let { bars(it, it.window.decorView).show(WindowInsetsCompat.Type.systemBars()) }
        InsetHold.fullscreenEnds()
        page?.let { onChanged?.invoke(it, false) }
    }

    fun leaveBehind(activity: Activity) {
        val video = shown?.takeIf { this.activity === activity } ?: return
        val page = shownPage
        hide("the activity detached")
        leftBehind = video to page
    }

    fun ended(video: FullscreenVideo?, reason: String) {
        if (video == null) return
        if (shown === video) hide(reason) else if (leftBehind?.first === video) leftBehind = null
    }

    fun showLeftBehind(activity: Activity?) {
        val (video, page) = leftBehind ?: return
        activity ?: return
        leftBehind = null
        show(activity, video, page)
    }

    fun contentRect(aspect: Double): android.graphics.Rect? {
        val holder = frame ?: return null
        val shownAt = android.graphics.Rect()
        if (!holder.getGlobalVisibleRect(shownAt) || shownAt.isEmpty) return null
        if (!aspect.isFinite() || aspect <= 0.0) return shownAt
        val width = shownAt.width()
        val height = shownAt.height()
        return if (width.toDouble() / height > aspect) {
            val fitted = (height * aspect).toInt()
            android.graphics.Rect(shownAt.left + (width - fitted) / 2, shownAt.top, shownAt.left + (width + fitted) / 2, shownAt.bottom)
        } else {
            val fitted = (width / aspect).toInt()
            android.graphics.Rect(shownAt.left, shownAt.top + (height - fitted) / 2, shownAt.right, shownAt.top + (height + fitted) / 2)
        }
    }

    private fun bars(activity: Activity, view: View) = WindowCompat.getInsetsController(activity.window, view)
}
