package app.linkall

import org.junit.Assert.assertEquals
import org.junit.Test

class PublicDownloadsTest {
    @Test fun freeNameIsKept() = assertEquals("a.jpg", PublicDownloads.uniqueName("a.jpg") { false })

    @Test fun clashGetsANumberBeforeTheExtension() {
        val taken = setOf("a.jpg")
        assertEquals("a (2).jpg", PublicDownloads.uniqueName("a.jpg") { it in taken })
    }

    @Test fun numbersKeepCounting() {
        val taken = setOf("a.jpg", "a (2).jpg", "a (3).jpg")
        assertEquals("a (4).jpg", PublicDownloads.uniqueName("a.jpg") { it in taken })
    }

    @Test fun nameWithoutExtensionAndHiddenName() {
        assertEquals("notes (2)", PublicDownloads.uniqueName("notes") { it == "notes" })
        assertEquals(".bashrc (2)", PublicDownloads.uniqueName(".bashrc") { it == ".bashrc" })
    }
}
