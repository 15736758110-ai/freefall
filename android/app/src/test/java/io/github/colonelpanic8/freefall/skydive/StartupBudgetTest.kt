@file:OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)

package io.github.colonelpanic8.freefall.skydive

import kotlinx.coroutines.delay
import kotlinx.coroutines.test.runTest
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test
import java.io.IOException

class StartupBudgetTest {
    @Test
    fun `a late synchronous return cannot report successful startup after a suspend`() =
        runTest {
            var elapsed = 0L
            val budget = StartupBudget({ elapsed }, { _, _ -> }, 100L)
            val result =
                runCatching {
                    budget.run("Connecting", 100L) {
                        elapsed = 200L
                        "late"
                    }
                }
            assertTrue(result.exceptionOrNull() is SkydiveFailure)
        }

    @Test
    fun `stages share one deadline and report the stage that consumed it`() =
        runTest {
            val stages = mutableListOf<Pair<String, Long>>()
            val budget = StartupBudget({ testScheduler.currentTime }, { stage, elapsed -> stages += stage to elapsed }, 100)
            budget.run("Display", 90) { delay(70) }
            val error = runCatching { budget.run("Network", 80) { delay(50) } }.exceptionOrNull()
            assertTrue(error is SkydiveFailure && error.message!!.contains("Network"))
            assertEquals(100L, testScheduler.currentTime)
            assertEquals(listOf("Display" to 0L, "Network" to 70L), stages)
            assertEquals(0L, budget.remainingMillis)
            budget.restart()
            assertEquals(100L, budget.remainingMillis)
        }

    @Test
    fun `only an offer known to be unsent is retried once`() =
        runTest {
            var attempts = 0
            val result =
                retryUnsentOffer {
                    if (++attempts == 1) throw OfferNotSent()
                    "ready"
                }
            assertEquals("ready", result)
            assertEquals(2, attempts)
            attempts = 0
            val failed =
                runCatching {
                    retryUnsentOffer<Unit> {
                        attempts++
                        throw OfferNotSent()
                    }
                }
            assertTrue(failed.exceptionOrNull() is OfferNotSent)
            assertEquals(2, attempts)
            attempts = 0
            val uncertain =
                runCatching {
                    retryUnsentOffer<Unit> {
                        attempts++
                        throw IOException("connection lost")
                    }
                }
            assertTrue(uncertain.exceptionOrNull() is IOException)
            assertEquals(1, attempts)
        }
}
