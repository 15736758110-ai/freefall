@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.skydive

import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class IceGatheringTest {
    @Test
    fun `late candidates can arrive after Android's only complete event`() =
        runTest {
            val ice = IceGathering()
            ice.complete()
            val ready = async { ice.await() }
            delay(500)
            assertFalse(ready.isCompleted)
            ice.candidate()
            delay(40)
            ice.candidate()
            assertTrue(ready.await())
            assertTrue(testScheduler.currentTime in 540L..1000L)
        }

    @Test
    fun `normal gathering has no added wait, an empty result has a deadline`() =
        runTest {
            val normal = IceGathering()
            normal.candidate()
            normal.complete()
            assertTrue(normal.await())
            assertEquals(0L, testScheduler.currentTime)
            val empty = IceGathering()
            empty.complete()
            assertFalse(empty.await())
            assertEquals(3_000L, testScheduler.currentTime)
        }

    @Test
    fun `disconnect also ends the wait for a late address`() =
        runTest {
            val ice = IceGathering()
            val failure = SkydiveDisconnected()
            ice.complete()
            val result = async { runCatching { ice.await() } }
            delay(25)
            ice.fail(failure)
            assertTrue(result.await().exceptionOrNull() is SkydiveDisconnected)
            assertEquals(25L, testScheduler.currentTime)
        }
}
