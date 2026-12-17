package io.github.colonelpanic8.freefall.control

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class VirtualDisplayLeaseTest {
    private var now = 0L
    private val lease = VirtualDisplayLease<String>({ now }, idleMillis = 100)

    @Test
    fun `close before open or while preparing cannot resurrect the display`() {
        lease.retire(1)
        assertThrows(IllegalStateException::class.java) { lease.begin(1) }
        lease.begin(2)
        lease.retire(2)
        assertFalse(lease.attach(2, "late"))
        assertThrows(IllegalStateException::class.java) { lease.acquire(2) }
    }

    @Test
    fun `late close and delayed expiry leave a replacement alone`() {
        lease.begin(1)
        assertTrue(lease.attach(1, "old"))
        now = 80
        assertEquals("old", lease.begin(2))
        assertTrue(lease.attach(2, "new"))
        assertNull(lease.retire(1))
        assertThrows(IllegalStateException::class.java) { lease.acquire(1) }
        now = 110
        assertNull(lease.expire())
        assertEquals("new", lease.acquire(2))
        now = 202
        assertNull(lease.expire())
        now = 210
        assertThrows(IllegalStateException::class.java) { lease.acquire(2) }
        assertEquals("new", lease.expire())
        assertNull(lease.expire())
    }

    @Test
    fun `work completing after expiry cannot attach before the reaper runs`() {
        lease.begin(1)
        now = 101
        assertFalse(lease.attach(1, "late"))
    }
}
