package com.ardia.blocking

import java.io.File
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.runBlocking
import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ScriptletTableTest {
    private val adShieldCondition = "/error-report|adShieldError/"
    private val adShieldFilter = "allrecipes.com,people.com##+js(trusted-replace-argument, Element.prototype.setAttribute, 1, , condition, '$adShieldCondition')"
    private val adShieldBody = listOf("trusted-replace-argument", "Element.prototype.setAttribute", "1", "", "condition", adShieldCondition)

    private fun table(text: String, id: String = "ublock-filters") = FilterParser.parse(text, id).scriptlets

    @Test
    fun readsUBlockOriginsArgumentsAndQuotes() {
        assertEquals(listOf("a", "b, c", "d\"e", "f,g", "", "h"), ScriptletTable.arguments("a, 'b, c', \"d\\\"e\", f\\,g ,  , `h`"))
        assertEquals(emptyList<String>(), ScriptletTable.arguments(""))
        assertNull(ScriptletTable.arguments("a, 'open"))
        assertNull(ScriptletTable.arguments("'a' b"))
    }

    @Test
    fun trustedScriptletsComeOnlyFromUBlockOriginsOwnLists() {
        val trusted = FilterParser.parse(adShieldFilter, "ublock-filters")
        assertEquals(1, trusted.convertedLines)
        assertEquals(listOf(adShieldBody), trusted.scriptlets.bodies("www.allrecipes.com"))
        assertEquals(listOf(adShieldBody), trusted.scriptlets.bodies("people.com"))
        for (id in listOf("easylist", "adguard-mobile", "custom-0123456789ab", FilterLists.MY_FILTERS_ID)) {
            val list = FilterParser.parse(adShieldFilter, id)
            assertTrue("$id must not run trusted scriptlets", list.scriptlets.isEmpty)
            assertEquals(1, list.skippedLines)
        }
    }

    @Test
    fun keepsOnlyScopedScriptletsArdiaRunsAndHonoursExceptions() {
        val text = """
            ##+js(trusted-replace-argument, foo, 0, x)
            example.com##+js(nobab)
            shop.example,~other.example##+js(trusted-ra.js, Element.prototype.setAttribute, 1, )
            google.*##+js(trusted-replace-argument, a, 0, b)
            shop.example##+js(trusted-replace-argument, 'unclosed)
            sub.shop.example#@#+js(trusted-replace-argument, Element.prototype.setAttribute, 1, )
            quiet.example#@#+js()
            quiet.example##+js(trusted-replace-argument, a, 0, b)
            babla.*,mixed.example##+js(trusted-replace-argument, a.b, 0, x)
            wide.example,~shop.wide.example##+js(trusted-replace-argument, a.b, 1, x)
            this.example##+js(trusted-replace-argument, a.b, this, x)
            repl.example##+js(trusted-replace-argument, a.b, 0, repl:/a/b/)
            as.example##+js(trusted-ra, Promise.resolve, 0, true, as, function)
            odd.example##+js(trusted-ra, Promise.resolve, 0, true, condition)
        """.trimIndent()
        val list = FilterParser.parse(text, "ublock-filters")
        val scriptlets = list.scriptlets
        assertEquals(8, list.skippedLines)
        assertTrue(scriptlets.bodies("as.example").isEmpty())
        assertTrue(scriptlets.bodies("odd.example").isEmpty())
        assertEquals(listOf(listOf("trusted-replace-argument", "a.b", "0", "x")), scriptlets.bodies("mixed.example"))
        assertEquals(listOf(listOf("trusted-replace-argument", "a.b", "1", "x")), scriptlets.bodies("www.wide.example"))
        assertTrue(scriptlets.bodies("shop.wide.example").isEmpty())
        assertTrue(scriptlets.bodies("this.example").isEmpty())
        assertTrue(scriptlets.bodies("repl.example").isEmpty())
        assertEquals(listOf(listOf("trusted-replace-argument", "Element.prototype.setAttribute", "1", "")), scriptlets.bodies("shop.example"))
        assertEquals(listOf(listOf("trusted-replace-argument", "Element.prototype.setAttribute", "1", "")), scriptlets.bodies("www.shop.example"))
        assertTrue(scriptlets.bodies("sub.shop.example").isEmpty())
        assertTrue(scriptlets.bodies("quiet.example").isEmpty())
        assertTrue(scriptlets.bodies("other.example").isEmpty())
        assertTrue(scriptlets.bodies(null).isEmpty())
    }

    @Test
    fun exceptionsFromOneListLiftAnothersScriptlets() {
        val merged = ScriptletTable()
        merged.merge(table(adShieldFilter))
        merged.merge(table("people.com#@#+js(trusted-replace-argument, Element.prototype.setAttribute, 1, , condition, '$adShieldCondition')", FilterLists.MY_FILTERS_ID))
        assertTrue(merged.bodies("people.com").isEmpty())
        assertEquals(listOf(adShieldBody), merged.bodies("allrecipes.com"))
    }

    @Test
    fun aDocumentExceptionStopsEveryScriptletOnTheSite() {
        val merged = ScriptletTable()
        merged.merge(table(adShieldFilter))
        merged.merge(table("@@||allrecipes.com^\$document", "easylist"))
        assertTrue(merged.bodies("www.allrecipes.com").isEmpty())
        assertEquals(listOf(adShieldBody), merged.bodies("people.com"))
    }

    @Test
    fun onlyTheBlocksUBlockOriginOnChromiumWouldReadApply() {
        val text = """
            !#if env_safari
            safari.example##+js(trusted-replace-argument, a.b, 0, x)
            !#else
            notsafari.example##+js(trusted-replace-argument, a.b, 0, x)
            !#endif
            !#if env_chromium && env_mobile
            chromium.example##+js(trusted-replace-argument, RegExp.prototype.test, 0, x)
            !#if env_firefox
            nested.example##+js(trusted-replace-argument, a.b, 0, x)
            !#endif
            !#else
            firefox.example##+js(trusted-replace-argument, a.b, 0, x)
            !#endif
            !#if env_chromium &&
            broken.example##+js(trusted-replace-argument, a.b, 0, x)
            !#endif
            after.example##+js(trusted-replace-argument, a.b, 0, x)
            ||still-blocked-everywhere.example^
        """.trimIndent()
        val list = FilterParser.parse(text, "ublock-filters")
        val hosts = listOf("safari.example", "notsafari.example", "chromium.example", "nested.example", "firefox.example", "broken.example", "after.example")
        assertEquals(listOf("notsafari.example", "chromium.example", "after.example"), hosts.filter { list.scriptlets.bodies(it).isNotEmpty() })
        assertEquals(1, list.network.size)
    }

    @Test
    fun deepOrLongPreparserExpressionsAreFalseNotACrash() {
        assertFalse(Preparser.holds("!".repeat(100_000) + "env_chromium"))
        assertFalse(Preparser.holds("(".repeat(100_000) + "env_chromium" + ")".repeat(100_000)))
        assertTrue(Preparser.holds("(".repeat(8) + "env_chromium" + ")".repeat(8)))
        assertTrue(Preparser.holds("!!env_chromium"))
        assertFalse(Preparser.holds("!".repeat(20) + "env_chromium"))
        val text = "!#if " + "(".repeat(50_000) + "\ninside.example##+js(trusted-ra, a.b, 0, x)\n!#endif\noutside.example##+js(trusted-ra, a.b, 0, x)"
        val scriptlets = table(text)
        assertTrue(scriptlets.bodies("inside.example").isEmpty())
        assertEquals(1, scriptlets.bodies("outside.example").size)
    }

    @Test
    fun replacementValuesMustBeOnesTheRuntimeCanUse() {
        val text = """
            good.example##+js(trusted-replace-argument, a.b, 0, 'json:{"x":[1,2]}')
            broken.example##+js(trusted-replace-argument, a.b, 0, 'json:{"x":')
            object.example##+js(trusted-replace-argument, a.b, 0, '{"value":"y"}')
            badobject.example##+js(trusted-replace-argument, a.b, 0, '{"value":}')
        """.trimIndent()
        val list = FilterParser.parse(text, "ublock-filters")
        assertEquals(4, list.skippedLines)
        for (host in listOf("good.example", "broken.example", "object.example", "badobject.example")) assertTrue(host, list.scriptlets.bodies(host).isEmpty())
        assertEquals(listOf(listOf("trusted-replace-argument", "a.b", "0", "{\"value\":")), table("plain.example##+js(trusted-replace-argument, a.b, 0, '{\"value\":')").bodies("plain.example"))
    }

    @Test
    fun aTableWithAMissingBodyOrABodyArdiaDoesNotRunIsRefused() {
        val good = table(adShieldFilter)
        assertTrue(good.isWellFormed)
        assertNotNull(ScriptletTable.restore(good.bodies, good.hosts, good.exceptions))
        assertNull(ScriptletTable.restore(good.bodies, mapOf("allrecipes.com" to listOf(7)), emptyMap()))
        assertNull(ScriptletTable.restore(listOf(listOf("set-constant", "a", "1")), mapOf("a.example" to listOf(0)), emptyMap()))
        assertNull(ScriptletTable.restore(listOf(adShieldBody, adShieldBody), mapOf("a.example" to listOf(0)), emptyMap()))
        assertNotNull(ScriptletTable.restore(listOf(emptyList()), emptyMap(), mapOf("a.example" to listOf(0))))
    }

    @Test
    fun theCompiledListKeepsItsScriptlets() {
        TempDirectory().use { directory ->
            val file = File(directory.file, "list.bin")
            val original = FilterParser.parse("$adShieldFilter\npeople.com#@#+js()\n@@||quiet.example^\$document", "ublock-filters")
            CompiledListFile.write(file, original, 1, 2)
            val restored = CompiledListFile.read(file, "ublock-filters", 1, 2)!!
            assertEquals(original.scriptlets, restored.scriptlets)
            assertEquals(listOf(adShieldBody), restored.scriptlets.bodies("allrecipes.com"))
            assertTrue(restored.scriptlets.bodies("people.com").isEmpty())
        }
    }

    @Test
    fun anEmptyTableHasNoScriptAndTheSharedSourceLoads() {
        assertNull(ScriptletTable().script(ScriptletTable.source))
        val source = ScriptletTable.source
        assertNotNull(source)
        assertTrue(source!!.startsWith("((table) => {"))
        assertFalse(source.endsWith("\n"))
    }

    @Test
    fun scriptletsFollowTheSwitchesAndTrustedSites() = runBlocking {
        val catalog = FilterListCatalog("test", listOf(Fixture.entry("ublock-filters"), Fixture.entry("easylist")))
        Fixture(catalog).use { fixture ->
            fixture.downloader.serve("https://lists.test/ublock-filters.txt", "! Title: uBlock filters\n$adShieldFilter")
            fixture.downloader.serve("https://lists.test/easylist.txt", "! Title: EasyList\n||ads.example^\n$adShieldFilter")
            val settings = BlockingSettings(fixture.store)
            val blocker = ContentBlocker(settings, fixture.lists(), fixture.scope)
            blocker.refreshIfDue(fixture.clock.now)
            val page = "https://www.allrecipes.com/recipe/1"
            val script = blocker.scriptletsAtDocumentStart(page, isPrivate = false)
            assertNotNull(script)
            assertTrue(script!!.contains("Element.prototype.setAttribute"))
            assertEquals(script, blocker.scriptletsAtDocumentStart("https://example.org/", isPrivate = false))
            assertTrue(blocker.hasScriptlets(page, isPrivate = false))
            assertFalse(blocker.hasScriptlets("https://example.org/", isPrivate = false))

            val relaunched = ContentBlocker(settings, fixture.lists(), fixture.scope)
            relaunched.prepare()
            assertEquals(script, relaunched.scriptletsAtDocumentStart(page, isPrivate = false))

            settings.setExempt("allrecipes.com", true)
            assertNull(blocker.scriptletsAtDocumentStart(page, isPrivate = false))
            assertFalse(blocker.hasScriptlets(page, isPrivate = false))
            assertNotNull(blocker.scriptletsAtDocumentStart("https://people.com/", isPrivate = false))
            settings.setExempt("allrecipes.com", false)
            assertTrue(blocker.hasScriptlets(page, isPrivate = false))

            settings.blocksAds = false
            assertNull(blocker.scriptletsAtDocumentStart(page, isPrivate = false))
            assertFalse(blocker.hasScriptlets(page, isPrivate = false))
        }
    }

    @Test
    fun theSharedScriptReplacesOnlyTheMatchingArgumentOnListedSites() {
        val scriptlets = table(adShieldFilter)
        scriptlets.add(listOf("trusted-replace-argument", "Box", "0", "kept", "condition", "ads.example"), listOf("allrecipes.com"))
        val listed = runPage(scriptlets, "www.allrecipes.com", emptyList())
        assertEquals("", listed.getString("load"))
        assertEquals("plain value", listed.getString("keep"))
        assertTrue(listed.getBoolean("native"))
        assertEquals("kept,news.example", listed.getString("constructed"))
        assertEquals("fetch(url).then(adShieldError)", runPage(scriptlets, "example.org", emptyList()).getString("load"))
        assertEquals("fetch(url).then(adShieldError)", runPage(scriptlets, "allrecipes.com.evil.example", emptyList()).getString("load"))
        listOf("/^(a+)+$/" to "nested", "/(/" to "invalid", "/^(?:a|b)c+$/" to "choice").forEach { (condition, value) ->
            scriptlets.add(listOf("trusted-replace-argument", "Element.prototype.setAttribute", "1", value, "condition", condition), listOf("slow.example"))
        }
        val probes = runPage(scriptlets, "slow.example", listOf("aaaa", "(", "bcc")).getJSONArray("probes")
        assertEquals(listOf("aaaa", "(", "choice"), List(probes.length()) { probes.getString(it) })
    }

    private fun runPage(scriptlets: ScriptletTable, host: String, probes: List<String>): JSONObject {
        TempDirectory().use { directory ->
            val script = File(directory.file, "page.js").apply { writeText(scriptlets.script(ScriptletTable.source)!!, Charsets.UTF_8) }
            val inputs = File(directory.file, "probes.json").apply { writeText(JSONArray(probes).toString(), Charsets.UTF_8) }
            val driver = File(directory.file, "driver.js").apply { writeText(PAGE_DRIVER, Charsets.UTF_8) }
            val out = File(directory.file, "out.txt")
            val process = ProcessBuilder("node", driver.path, script.path, inputs.path, host).redirectErrorStream(true).redirectOutput(out).start()
            if (!process.waitFor(30, TimeUnit.SECONDS)) {
                process.destroyForcibly()
                error("node did not finish within 30 s")
            }
            val output = out.readText()
            assertEquals(output, 0, process.exitValue())
            return JSONObject(output.trim().lines().last())
        }
    }

    private companion object {
        val PAGE_DRIVER = """
const vm = require("vm");
const fs = require("fs");
const [scriptPath, probesPath, hostname] = process.argv.slice(2);
const context = { location: { hostname } };
context.window = context;
vm.createContext(context);
vm.runInContext("globalThis.Element = class Element { setAttribute(name, value) { this.attributes = this.attributes || {}; this.attributes[name] = String(value); } getAttribute(name) { return (this.attributes || {})[name]; } }; globalThis.Box = class Box { constructor(value) { this.value = value; } };", context);
vm.runInContext(fs.readFileSync(scriptPath, "utf8"), context);
const page = vm.runInContext("(probes) => { const read = (name, value) => { const node = new Element(); node.setAttribute(name, value); return node.getAttribute(name); }; return { load: read('data-load', 'fetch(url).then(adShieldError)'), keep: read('data-keep', 'plain value'), native: Function.prototype.toString.call(Element.prototype.setAttribute).includes('[native code]'), constructed: [new Box('https://ads.example/x').value, new Box('news.example').value].join(), probes: probes.map((text) => read('data-x', text)), ran: globalThis.__ran !== undefined }; }", context);
console.log(JSON.stringify(page(JSON.parse(fs.readFileSync(probesPath, "utf8")))));
""".trimIndent()
    }
}
