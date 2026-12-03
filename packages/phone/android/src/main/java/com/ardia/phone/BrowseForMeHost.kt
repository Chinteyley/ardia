package com.ardia.phone

import android.app.Activity
import android.content.Context
import android.content.res.Configuration
import android.view.ViewGroup
import android.view.WindowManager
import androidx.activity.ComponentDialog
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.ui.platform.ComposeView
import androidx.compose.ui.platform.ViewCompositionStrategy
import androidx.core.view.WindowCompat
import com.ardia.design.LocalArdiaDarkTheme
import com.ardia.talk.TalkToMe
import com.ardia.talk.TalkToMeVoice
import com.ardia.talk.TalkVoiceFolder
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.launch

internal class BrowseForMeHost private constructor(context: Context) {
    private val app = context.applicationContext
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    val account = ChatGPTAccount(app)
    var sink: EventSink? = null
    private var session: ResearchSession? = null
    private var dialog: ComponentDialog? = null
    val talk = TalkToMeHost.get(app)

    init {
        talk.onCount = { count -> send(mapOf("name" to "talkToMe", "count" to count)) }
        scope.launch {
            talk.talk.settings.drop(1).collect { send(mapOf("name" to "talkToMeState", "state" to talkToMePayload())) }
        }
        account.onDisconnected = { session?.chatGPTDisconnected() }
        scope.launch {
            account.state.drop(1).collect { state ->
                send(mapOf("name" to "account", "connected" to state.isConnected, "account" to accountPayload()))
            }
        }
    }

    fun open(activity: Activity, query: String) {
        val trimmed = query.trim()
        if (trimmed.isEmpty()) return
        session?.let {
            session = null
            talk.talk.close(it.id)
            it.cancel()
        }
        dialog?.let {
            it.setOnDismissListener(null)
            it.dismiss()
        }
        val filter = if (PhonePages.hasEngine()) PhonePages.blocking.pageFilter(isPrivate = true) else null
        val made = ResearchSession(activity, trimmed, chatGPT = account, filter = filter)
        made.onSettled = { report(it) }
        session = made
        made.start()
        dialog = present(activity, made)
    }

    private fun present(activity: Activity, made: ResearchSession): ComponentDialog {
        val shown = ComponentDialog(activity, android.R.style.Theme_DeviceDefault_NoActionBar)
        val dark = (activity.resources.configuration.uiMode and Configuration.UI_MODE_NIGHT_MASK) == Configuration.UI_MODE_NIGHT_YES
        val view = ComposeView(activity).apply {
            setViewCompositionStrategy(ViewCompositionStrategy.DisposeOnDetachedFromWindow)
            setContent {
                CompositionLocalProvider(LocalArdiaDarkTheme provides dark) { ResearchScreen(made, this@BrowseForMeHost) }
            }
        }
        shown.setContentView(view, ViewGroup.LayoutParams(ViewGroup.LayoutParams.MATCH_PARENT, ViewGroup.LayoutParams.MATCH_PARENT))
        shown.window?.let { window ->
            window.setLayout(WindowManager.LayoutParams.MATCH_PARENT, WindowManager.LayoutParams.MATCH_PARENT)
            WindowCompat.setDecorFitsSystemWindows(window, false)
            window.statusBarColor = android.graphics.Color.TRANSPARENT
            window.navigationBarColor = android.graphics.Color.TRANSPARENT
            WindowCompat.getInsetsController(window, view).apply {
                isAppearanceLightStatusBars = !dark
                isAppearanceLightNavigationBars = !dark
            }
        }
        shown.setOnDismissListener { closed(made) }
        shown.show()
        return shown
    }

    fun dismiss() {
        dialog?.dismiss()
    }

    fun openSource(url: String) = leave(mapOf("name" to "openSource", "url" to url))

    fun searchWeb(query: String) = leave(mapOf("name" to "searchWeb", "query" to query))

    fun openLink(url: String) = send(mapOf("name" to "openLink", "url" to url))

    private fun closed(ended: ResearchSession) {
        talk.talk.close(ended.id)
        ended.cancel()
        if (session !== ended) return
        session = null
        dialog = null
        send(mapOf("name" to "closed"))
    }

    private fun leave(event: Map<String, Any?>) {
        session?.let { talk.talk.close(it.id) }
        session?.cancel()
        send(event)
        dismiss()
    }

    private fun report(settled: ResearchSession) {
        if (settled !== session) return
        send(mapOf("name" to "settled", "outcome" to outcome(settled), "chatGPTFellBack" to settled.chatGPTFellBack, "geminiNanoMissing" to settled.geminiNanoMissing, "rewroteAfterGeminiNanoDownload" to settled.rewroteAfterGeminiNanoDownload, "refusedPrivateAddress" to settled.refusedPrivateAddress))
    }

    private fun outcome(settled: ResearchSession): String {
        if (settled.phase is ResearchSession.Phase.NeedsChatGPT) return "needs_chatgpt"
        if (settled.phase is ResearchSession.Phase.Failed) return "failed"
        return when (settled.writer) {
            ResearchSession.Writer.ChatGPT -> "chatgpt"
            ResearchSession.Writer.OnDevice -> "on_device"
            null -> "failed"
        }
    }

    fun accountPayload(): Map<String, Any?> {
        val state = account.state.value
        val connection = state.connection
        val model = connection?.model
        return mapOf(
            "connected" to state.isConnected,
            "label" to state.accountLabel,
            "signingIn" to state.isSigningIn,
            "problem" to state.problem,
            "model" to model?.slug,
            "effort" to connection?.effort,
            "models" to connection?.models.orEmpty().map { mapOf("slug" to it.slug, "name" to it.displayName, "efforts" to it.efforts, "defaultEffort" to it.defaultEffort) },
        )
    }

    fun talkToMePayload(): Map<String, Any?> {
        val settings = talk.talk.settings.value
        val download = when (val state = settings.download) {
            TalkToMeVoice.State.Checking -> mapOf("kind" to "checking")
            is TalkToMeVoice.State.Absent -> mapOf("kind" to "absent", "bytes" to state.bytes.toDouble())
            is TalkToMeVoice.State.Downloading -> mapOf("kind" to "downloading", "fraction" to state.fraction)
            is TalkToMeVoice.State.Ready -> mapOf("kind" to "ready", "bytes" to state.bytes.toDouble())
            is TalkToMeVoice.State.Failed -> mapOf("kind" to "failed", "message" to state.message)
        }
        return mapOf(
            "on" to settings.on,
            "voice" to settings.voice,
            "speed" to settings.speed,
            "sampling" to settings.sampling,
            "download" to download,
            "voices" to TalkVoiceFolder.VOICES.map { mapOf("name" to it, "accent" to TalkToMe.ACCENTS[it]) },
            "speeds" to TalkToMe.SPEEDS,
        )
    }

    private fun send(event: Map<String, Any?>) {
        sink?.invoke(event)
    }

    companion object {
        @Volatile private var shared: BrowseForMeHost? = null

        fun get(context: Context): BrowseForMeHost = shared ?: synchronized(this) { shared ?: BrowseForMeHost(context).also { shared = it } }
    }
}
