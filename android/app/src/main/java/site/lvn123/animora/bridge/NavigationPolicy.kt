package site.lvn123.animora.bridge

enum class NavigationTarget {
    /** Let the WebView load it. */
    IN_APP,

    /** An http(s) page of another site: the external browser. */
    BROWSER,

    /** A non-web scheme (`intent:`, `discord:`, `animora-rpc:`, …): an app, when one resolves it. */
    EXTERNAL_APP,

    /** Never navigated to (`file:`, `content:`, `javascript:`, `data:`). */
    BLOCK,
}

/** Which top-level navigations stay inside the shell. */
object NavigationPolicy {
    private val IN_APP_HOSTS = setOf("phim.lvn123.site", "cdn1.lvn123.site", "discord.com")
    private val BLOCKED_SCHEMES = setOf("file", "content", "javascript", "data")
    private val WEBVIEW_SCHEMES = setOf("about", "blob")

    fun classify(scheme: String?, host: String?): NavigationTarget {
        val normalizedScheme = scheme?.lowercase() ?: return NavigationTarget.BLOCK
        return when (normalizedScheme) {
            "http", "https" ->
                if (isInAppHost(host)) NavigationTarget.IN_APP else NavigationTarget.BROWSER
            in WEBVIEW_SCHEMES -> NavigationTarget.IN_APP
            in BLOCKED_SCHEMES -> NavigationTarget.BLOCK
            "" -> NavigationTarget.BLOCK
            else -> NavigationTarget.EXTERNAL_APP
        }
    }

    fun isInAppHost(host: String?): Boolean {
        val normalized = host?.lowercase()?.trimEnd('.') ?: return false
        return normalized in IN_APP_HOSTS || normalized.endsWith(".discord.com")
    }
}
