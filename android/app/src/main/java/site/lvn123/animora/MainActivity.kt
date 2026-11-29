package site.lvn123.animora

import android.annotation.SuppressLint
import android.content.ActivityNotFoundException
import android.content.Intent
import android.graphics.Bitmap
import android.graphics.Color
import android.net.Uri
import android.os.Bundle
import android.view.View
import android.webkit.CookieManager
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import androidx.activity.ComponentActivity
import androidx.activity.OnBackPressedCallback
import androidx.activity.SystemBarStyle
import androidx.activity.enableEdgeToEdge
import androidx.core.content.ContextCompat
import androidx.core.view.ViewCompat
import androidx.core.view.WindowInsetsCompat
import site.lvn123.animora.bridge.AnimoraBridge
import site.lvn123.animora.bridge.BridgeProtocol
import site.lvn123.animora.bridge.NavigationPolicy
import site.lvn123.animora.bridge.NavigationTarget

/** The site in a full-screen WebView, with `window.AnimoraNative` handing playback to the app. */
class MainActivity : ComponentActivity() {
    private lateinit var webView: WebView
    private lateinit var loadingView: View
    private lateinit var errorView: View
    private lateinit var bridge: AnimoraBridge

    /** The last main-frame load failed; cleared by "Thử lại". */
    private var mainFrameFailed = false

    override fun onCreate(savedInstanceState: Bundle?) {
        val background = ContextCompat.getColor(this, R.color.animora_background)
        enableEdgeToEdge(
            statusBarStyle = SystemBarStyle.dark(Color.TRANSPARENT),
            navigationBarStyle = SystemBarStyle.dark(background),
        )
        super.onCreate(savedInstanceState)
        setContentView(R.layout.activity_main)

        webView = findViewById(R.id.web_view)
        loadingView = findViewById(R.id.loading)
        errorView = findViewById(R.id.error_view)
        findViewById<View>(R.id.retry).setOnClickListener { retry() }

        val root = findViewById<View>(R.id.root)
        ViewCompat.setOnApplyWindowInsetsListener(root) { view, insets ->
            val bars = insets.getInsets(
                WindowInsetsCompat.Type.systemBars() or WindowInsetsCompat.Type.displayCutout() or
                    WindowInsetsCompat.Type.ime(),
            )
            view.setPadding(bars.left, bars.top, bars.right, bars.bottom)
            WindowInsetsCompat.CONSUMED
        }

        bridge = AnimoraBridge(this, BuildConfig.SITE_ORIGIN, BuildConfig.VERSION_NAME)
        configureWebView()
        bridge.attach(webView)

        onBackPressedDispatcher.addCallback(this, object : OnBackPressedCallback(true) {
            override fun handleOnBackPressed() {
                if (webView.canGoBack()) webView.goBack() else finish()
            }
        })

        if (savedInstanceState == null || webView.restoreState(savedInstanceState) == null) {
            webView.loadUrl(BuildConfig.SITE_ORIGIN)
        }
    }

    @SuppressLint("SetJavaScriptEnabled")
    private fun configureWebView() {
        // Debug builds can be inspected from chrome://inspect; release builds cannot.
        WebView.setWebContentsDebuggingEnabled(BuildConfig.DEBUG)
        webView.setBackgroundColor(ContextCompat.getColor(this, R.color.animora_background))
        webView.settings.apply {
            javaScriptEnabled = true
            domStorageEnabled = true
            mediaPlaybackRequiresUserGesture = false
            allowFileAccess = false
            allowContentAccess = false
            mixedContentMode = WebSettings.MIXED_CONTENT_NEVER_ALLOW
            userAgentString = userAgentString + BridgeProtocol.userAgentSuffix(BuildConfig.VERSION_NAME)
        }
        CookieManager.getInstance().apply {
            setAcceptCookie(true)
            setAcceptThirdPartyCookies(webView, false)
        }
        webView.webViewClient = ShellClient()
    }

    private fun retry() {
        mainFrameFailed = false
        errorView.visibility = View.GONE
        loadingView.visibility = View.VISIBLE
        if (webView.url.isNullOrEmpty()) webView.loadUrl(BuildConfig.SITE_ORIGIN) else webView.reload()
    }

    /** Hands a link the shell does not keep to the browser or an app; nothing else happens to it. */
    private fun openOutside(uri: Uri, target: NavigationTarget) {
        when (target) {
            NavigationTarget.BROWSER -> startSafely(
                Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE),
            )
            NavigationTarget.EXTERNAL_APP -> openApp(uri)
            NavigationTarget.IN_APP, NavigationTarget.BLOCK -> Unit
        }
    }

    private fun openApp(uri: Uri) {
        val isIntentUri = uri.scheme.equals("intent", ignoreCase = true)
        val intent = if (isIntentUri) {
            val parsed = try {
                Intent.parseUri(uri.toString(), Intent.URI_INTENT_SCHEME)
            } catch (ignored: Exception) {
                return
            }
            // A page may only reach browsable activities, never a named component.
            parsed.addCategory(Intent.CATEGORY_BROWSABLE)
            parsed.component = null
            parsed.selector = null
            parsed
        } else {
            Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE)
        }
        if (!startSafely(intent) && isIntentUri) {
            // `intent:` links name a web fallback for when no app handles them.
            val fallback = intent.getStringExtra("browser_fallback_url")?.let(Uri::parse) ?: return
            when (val fallbackTarget = NavigationPolicy.classify(fallback.scheme, fallback.host)) {
                NavigationTarget.IN_APP ->
                    if (fallback.scheme == "https" || fallback.scheme == "http") webView.loadUrl(fallback.toString())
                NavigationTarget.BROWSER -> openOutside(fallback, fallbackTarget)
                NavigationTarget.EXTERNAL_APP, NavigationTarget.BLOCK -> Unit
            }
        }
    }

    private fun startSafely(intent: Intent): Boolean =
        try {
            startActivity(intent)
            true
        } catch (ignored: ActivityNotFoundException) {
            false
        } catch (ignored: SecurityException) {
            false
        }

    override fun onSaveInstanceState(outState: Bundle) {
        super.onSaveInstanceState(outState)
        webView.saveState(outState)
    }

    override fun onResume() {
        super.onResume()
        webView.onResume()
    }

    override fun onPause() {
        webView.onPause()
        CookieManager.getInstance().flush()
        super.onPause()
    }

    override fun onDestroy() {
        webView.destroy()
        super.onDestroy()
    }

    private inner class ShellClient : WebViewClient() {
        override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
            val uri = request.url
            val target = NavigationPolicy.classify(uri.scheme, uri.host)
            if (!request.isForMainFrame) {
                // Embeds load what they like over http(s), but never launch apps.
                return target != NavigationTarget.IN_APP && target != NavigationTarget.BROWSER
            }
            if (target == NavigationTarget.IN_APP) return false
            openOutside(uri, target)
            return true
        }

        override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
            // Each load gets a fresh verdict; onReceivedError follows for one that fails.
            mainFrameFailed = false
        }

        override fun onPageCommitVisible(view: WebView, url: String?) {
            if (!mainFrameFailed) loadingView.visibility = View.GONE
        }

        override fun onPageFinished(view: WebView, url: String?) {
            loadingView.visibility = View.GONE
            errorView.visibility = if (mainFrameFailed) View.VISIBLE else View.GONE
        }

        override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) {
            if (!request.isForMainFrame) return
            mainFrameFailed = true
            loadingView.visibility = View.GONE
            errorView.visibility = View.VISIBLE
        }
    }
}
