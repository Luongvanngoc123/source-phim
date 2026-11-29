package site.lvn123.animora.bridge

import android.content.ActivityNotFoundException
import android.net.Uri
import android.webkit.WebView
import androidx.activity.ComponentActivity
import androidx.webkit.JavaScriptReplyProxy
import androidx.webkit.WebMessageCompat
import androidx.webkit.WebViewCompat
import androidx.webkit.WebViewFeature
import site.lvn123.animora.R
import site.lvn123.animora.player.PlayerActivity

/**
 * `window.AnimoraNative`: answers `hello`, opens the native player for `play` and reports the
 * player's outcome back to the page that asked for it.
 *
 * Must be constructed during the activity's `onCreate` (it registers an activity result).
 */
class AnimoraBridge(
    private val activity: ComponentActivity,
    private val siteOrigin: String,
    private val versionName: String,
) : WebViewCompat.WebMessageListener {
    private val siteUri: Uri = Uri.parse(siteOrigin)

    /** Reply channels of the pages whose player sessions are still open, by request id. */
    private val pending = LinkedHashMap<String, JavaScriptReplyProxy>()

    private val launcher = activity.registerForActivityResult(PlayerContract(), ::onPlayerResult)

    /** Injects the bridge; returns false when this WebView cannot (the page then sees no bridge). */
    fun attach(webView: WebView): Boolean {
        if (!WebViewFeature.isFeatureSupported(WebViewFeature.WEB_MESSAGE_LISTENER)) return false
        WebViewCompat.addWebMessageListener(webView, BridgeProtocol.OBJECT_NAME, setOf(siteOrigin), this)
        return true
    }

    override fun onPostMessage(
        view: WebView,
        message: WebMessageCompat,
        sourceOrigin: Uri,
        isMainFrame: Boolean,
        replyProxy: JavaScriptReplyProxy,
    ) {
        if (!isMainFrame || !isSiteOrigin(sourceOrigin)) return
        if (message.type != WebMessageCompat.TYPE_STRING) return
        when (val parsed = BridgeProtocol.parseMessage(message.data, siteOrigin)) {
            BridgeMessage.Hello -> replyProxy.postMessage(BridgeProtocol.hello(versionName))
            is BridgeMessage.Play -> openPlayer(parsed, replyProxy)
            is BridgeMessage.Invalid -> replyProxy.postMessage(BridgeProtocol.playerError(parsed.requestId, parsed.message))
            BridgeMessage.Ignored -> Unit
        }
    }

    private fun openPlayer(play: BridgeMessage.Play, replyProxy: JavaScriptReplyProxy) {
        val requestId = play.request.requestId
        // A player left in picture-in-picture is replaced; it still reports its own close.
        PlayerActivity.finishActive()
        pending[requestId] = replyProxy
        try {
            launcher.launch(play.requestJson)
        } catch (ignored: ActivityNotFoundException) {
            pending.remove(requestId)
            replyProxy.postMessage(
                BridgeProtocol.playerError(requestId, activity.getString(R.string.bridge_player_unavailable)),
            )
            return
        }
        replyProxy.postMessage(BridgeProtocol.playerOpened(requestId))
    }

    private fun onPlayerResult(outcome: PlayerOutcome) {
        val requestId = outcome.requestId ?: pending.keys.singleOrNull() ?: return
        val replyProxy = pending.remove(requestId) ?: return
        val reply = if (outcome.error != null) {
            BridgeProtocol.playerError(requestId, outcome.error)
        } else {
            BridgeProtocol.playerClosed(requestId, outcome.positionSec, outcome.durationSec, outcome.ended, outcome.next)
        }
        replyProxy.postMessage(reply)
    }

    private fun isSiteOrigin(origin: Uri): Boolean =
        origin.scheme.equals(siteUri.scheme, ignoreCase = true) &&
            origin.host.equals(siteUri.host, ignoreCase = true) &&
            origin.port == siteUri.port
}
