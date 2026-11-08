package app.linkall

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class NsdNamesTest {
    @Test
    fun `service name carries the id prefix and a safe device name`() {
        assertEquals("linkall-1a2b3c4d-Pixel-8", NsdNames.serviceName("1a2b3c4d", "Pixel 8"))
    }

    @Test
    fun `service name cuts the device name to 16 characters and drops trailing dashes`() {
        assertEquals(
            "linkall-1a2b3c4d-AAAAAAAAAAAAAAAA",
            NsdNames.serviceName("1a2b3c4d", "AAAAAAAAAAAAAAAAZZZZ"),
        )
        assertEquals("linkall-1a2b3c4d-Phone", NsdNames.serviceName("1a2b3c4d", "Phone !!!"))
    }

    @Test
    fun `an advertisement is ours by its registered name or by the id prefix`() {
        assertTrue(NsdNames.isOwn("linkall-1a2b3c4d-Phone (2)", "linkall-1a2b3c4d-Phone (2)", "1a2b3c4d"))
        assertTrue(NsdNames.isOwn("linkall-1A2B3C4D-Phone", null, "1a2b3c4d"))
        assertFalse(NsdNames.isOwn("linkall-ffffffff-Mac", "linkall-1a2b3c4d-Phone", "1a2b3c4d"))
        assertFalse(NsdNames.isOwn("linkall-ffffffff-Mac", null, null))
    }

    @Test
    fun `loopback and link-local addresses are not dialled`() {
        assertFalse(NsdNames.isDialable("127.0.0.1"))
        assertFalse(NsdNames.isDialable("::1"))
        assertFalse(NsdNames.isDialable("fe80::1"))
        assertFalse(NsdNames.isDialable("FE80::1"))
        assertTrue(NsdNames.isDialable("192.168.1.20"))
        assertTrue(NsdNames.isDialable("fd00::5"))
    }
}
