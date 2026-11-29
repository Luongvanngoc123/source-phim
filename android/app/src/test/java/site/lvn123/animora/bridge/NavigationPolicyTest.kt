package site.lvn123.animora.bridge

import org.junit.Assert.assertEquals
import org.junit.Test

class NavigationPolicyTest {
    @Test
    fun siteCdnAndDiscordStayInTheApp() {
        assertEquals(NavigationTarget.IN_APP, NavigationPolicy.classify("https", "phim.lvn123.site"))
        assertEquals(NavigationTarget.IN_APP, NavigationPolicy.classify("https", "cdn1.lvn123.site"))
        assertEquals(NavigationTarget.IN_APP, NavigationPolicy.classify("https", "discord.com"))
        assertEquals(NavigationTarget.IN_APP, NavigationPolicy.classify("https", "canary.discord.com"))
        assertEquals(NavigationTarget.IN_APP, NavigationPolicy.classify("HTTPS", "PHIM.LVN123.SITE"))
    }

    @Test
    fun otherWebsitesOpenInTheBrowser() {
        assertEquals(NavigationTarget.BROWSER, NavigationPolicy.classify("https", "example.com"))
        assertEquals(NavigationTarget.BROWSER, NavigationPolicy.classify("https", "lvn123.site"))
        assertEquals(NavigationTarget.BROWSER, NavigationPolicy.classify("https", "evildiscord.com"))
        assertEquals(NavigationTarget.BROWSER, NavigationPolicy.classify("https", "discord.com.evil.example"))
        assertEquals(NavigationTarget.BROWSER, NavigationPolicy.classify("http", null))
    }

    @Test
    fun appSchemesGoToApps() {
        assertEquals(NavigationTarget.EXTERNAL_APP, NavigationPolicy.classify("intent", null))
        assertEquals(NavigationTarget.EXTERNAL_APP, NavigationPolicy.classify("discord", "-"))
        assertEquals(NavigationTarget.EXTERNAL_APP, NavigationPolicy.classify("animora-rpc", "link"))
    }

    @Test
    fun localSchemesAreBlocked() {
        assertEquals(NavigationTarget.BLOCK, NavigationPolicy.classify("file", null))
        assertEquals(NavigationTarget.BLOCK, NavigationPolicy.classify("content", "x"))
        assertEquals(NavigationTarget.BLOCK, NavigationPolicy.classify("javascript", null))
        assertEquals(NavigationTarget.BLOCK, NavigationPolicy.classify("data", null))
        assertEquals(NavigationTarget.BLOCK, NavigationPolicy.classify(null, null))
    }

    @Test
    fun webViewInternalSchemesStay() {
        assertEquals(NavigationTarget.IN_APP, NavigationPolicy.classify("about", null))
        assertEquals(NavigationTarget.IN_APP, NavigationPolicy.classify("blob", null))
    }
}
