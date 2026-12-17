package io.github.colonelpanic8.freefall.service

import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class ForegroundServiceGateTest {
    private val gate = ForegroundServiceGate()
    private val fallback = ServiceBinding(ServiceCoverage.LONG_RUNNING, microphone = false)
    private val voice = ServiceBinding(ServiceCoverage.LONG_RUNNING, microphone = true)

    @Test
    fun `stopping during promotion waits for the delayed service start`() {
        val old = gate.starting(1)
        assertFalse(gate.stop(1))
        assertTrue(old.promoted.isCancelled)
        assertFalse(gate.canStop)
        gate.delivered(1, voice)
        assertTrue(gate.canStop)
        assertNull(gate.current)
    }

    @Test
    fun `stale promotion and stop cannot change actual coverage for a replacement`() =
        runTest {
            val old = gate.starting(1)
            val current = gate.starting(2)
            assertTrue(old.promoted.isCancelled)
            gate.delivered(1, voice)
            assertFalse(current.promoted.isCompleted)
            assertFalse(gate.stop(1))
            gate.delivered(2, fallback)
            assertEquals(fallback, current.promoted.await())
            gate.delivered(2, voice)
            assertFalse(checkNotNull(gate.current?.binding).microphone)
            assertTrue(gate.stop(2))
        }

    @Test
    fun `out of order delivery does not drop an outstanding Android start`() {
        gate.starting(1)
        gate.starting(2)
        gate.delivered(2, voice)
        assertFalse(gate.stop(2))
        assertFalse(gate.canStop)
        gate.delivered(1, fallback)
        assertTrue(gate.canStop)
    }
}
