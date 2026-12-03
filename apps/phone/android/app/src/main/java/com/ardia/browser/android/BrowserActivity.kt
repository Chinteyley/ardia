package com.ardia.browser.android

import android.content.Intent
import android.content.res.Configuration
import android.os.Bundle
import androidx.core.splashscreen.SplashScreen.Companion.installSplashScreen
import androidx.lifecycle.Lifecycle
import com.ardia.browser.PageMediaFloat
import com.ardia.phone.AppIcons
import com.ardia.phone.FirstScreenDrawn
import com.ardia.phone.InsetHold
import com.ardia.phone.InsetsLab
import com.ardia.phone.JsProfiler
import com.ardia.phone.LaunchSplash
import com.ardia.phone.LookBudget
import com.ardia.phone.PhoneSystemLinks
import com.ardia.phone.PictureInPicture
import com.ardia.phone.ReactBack
import com.ardia.phone.RestorableState
import com.ardia.phone.SystemBars
import com.ardia.talk.TalkLab
import com.facebook.react.ReactActivity
import com.facebook.react.ReactActivityDelegate
import com.facebook.react.defaults.DefaultNewArchitectureEntryPoint.fabricEnabled
import com.facebook.react.defaults.DefaultReactActivityDelegate
import expo.modules.ReactActivityDelegateWrapper

class BrowserActivity : ReactActivity() {
    @Suppress("DEPRECATION")
    private val reactBack = ReactBack { onBackPressed() }

    @Volatile
    private var away = false

    override fun onCreate(savedInstanceState: Bundle?) {
        val splashScreen = installSplashScreen()
        LaunchSplash.begin()
        splashScreen.setKeepOnScreenCondition { LaunchSplash.shouldKeepOnScreen(this) }
        JsProfiler.profileStart(this)
        RestorableState.restore(savedInstanceState)
        super.onCreate(null)
        onBackPressedDispatcher.addCallback(this, reactBack)
        FirstScreenDrawn.watch(this)
        InsetsLab.watch(this)
        InsetHold.install(this)
        SystemBars.apply(window)
        PhoneSystemLinks.activityStarted(intent, restored = savedInstanceState != null)
        if (savedInstanceState == null) TalkLab.startIfAsked(this)
        AppIcons.markTask(this)
        PictureInPicture.created(this)
    }

    override fun onConfigurationChanged(newConfig: Configuration) {
        InsetHold.window.configurationChanged(newConfig)
        LookBudget.configurationChanged(newConfig)
        super.onConfigurationChanged(newConfig)
    }

    override fun onStart() {
        away = false
        super.onStart()
    }

    override fun onResume() {
        super.onResume()
        SystemBars.apply(window)
        PictureInPicture.resumed(this)
    }

    override fun onStop() {
        super.onStop()
        if (isChangingConfigurations) return
        PictureInPicture.stopped(isInPictureInPictureMode)
        away = true
        AppIcons.applyWanted(this) { away }
    }

    override fun onUserLeaveHint() {
        super.onUserLeaveHint()
        PictureInPicture.userLeaving()
    }

    override fun onPictureInPictureModeChanged(isInPictureInPictureMode: Boolean, newConfig: Configuration) {
        super.onPictureInPictureModeChanged(isInPictureInPictureMode, newConfig)
        val stage = when {
            lifecycle.currentState.isAtLeast(Lifecycle.State.RESUMED) -> PageMediaFloat.Stage.Resumed
            lifecycle.currentState.isAtLeast(Lifecycle.State.STARTED) -> PageMediaFloat.Stage.Started
            else -> PageMediaFloat.Stage.Stopped
        }
        PictureInPicture.modeChanged(this, isInPictureInPictureMode, stage)
    }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        RestorableState.save(outState)
    }

    override fun onNewIntent(intent: Intent) {
        super.onNewIntent(intent)
        setIntent(intent)
        PhoneSystemLinks.receive(intent)
        TalkLab.startIfAsked(this)
    }

    override fun getMainComponentName(): String = "main"

    override fun createReactActivityDelegate(): ReactActivityDelegate = ReactActivityDelegateWrapper(
        this,
        BuildConfig.IS_NEW_ARCHITECTURE_ENABLED,
        object : DefaultReactActivityDelegate(this, mainComponentName, fabricEnabled) {},
    )

    override fun invokeDefaultOnBackPressed() {
        if (ReactBack.leaveToTheBackground(this)) return
        reactBack.bypassed { super.invokeDefaultOnBackPressed() }
    }
}
