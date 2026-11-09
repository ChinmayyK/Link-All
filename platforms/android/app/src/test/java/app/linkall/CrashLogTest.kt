package app.linkall

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class CrashLogTest {
    @Test
    fun `a crash report names the exception and its frames but not its message`() {
        val text = CrashLog.describe(IllegalStateException("/storage/emulated/0/Secret plans.pdf"), "main", 42L)
        assertTrue(text.contains("java.lang.IllegalStateException"))
        assertTrue(text.contains("CrashLogTest"))
        assertTrue(text.contains("thread \"main\""))
        assertFalse(text.contains("Secret plans"))
    }

    @Test
    fun `causes are listed and the depth and frame count are bounded`() {
        var e: Throwable = RuntimeException("root")
        repeat(10) { e = RuntimeException("wrap $it", e) }
        val text = CrashLog.describe(e, "t", 0L)
        assertTrue(text.lines().count { it.startsWith("Caused by") } <= 3)
        assertTrue(text.lines().size < 4 * 27 + 2)
    }
}
