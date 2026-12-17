package io.github.colonelpanic8.freefall.skydive

import org.junit.Assert.assertEquals
import org.junit.Test

class BargeInDetectorTest {
    @Test
    fun `ignores loud frames during grace window and brief spikes then triggers on sustained speech`() {
        var now = 1_000L
        var triggers = 0
        val detector = BargeInDetector(clockMs = { now })

        detector.arm(thresholdRms = 900.0, graceMs = 150L, requiredFrames = 4) {
            triggers++
        }

        // Loud frames during the grace window must not trigger.
        repeat(6) {
            now += 20L
            detector.observeRms(2500.0)
        }
        assertEquals(0, triggers)

        // Past grace window: a brief 3-frame spike followed by quiet resets the streak.
        now = 1_200L
        repeat(3) { detector.observeRms(1400.0) }
        detector.observeRms(200.0)
        assertEquals(0, triggers)

        // 4 consecutive loud frames fire once and auto-disarm.
        repeat(4) { detector.observeRms(1400.0) }
        assertEquals(1, triggers)

        repeat(6) { detector.observeRms(3000.0) }
        assertEquals(1, triggers)
    }

    @Test
    fun `disarm prevents triggering`() {
        var triggers = 0
        val detector = BargeInDetector(clockMs = { 5_000L })

        detector.arm(thresholdRms = 500.0, graceMs = 0L, requiredFrames = 2) {
            triggers++
        }
        detector.observeRms(1200.0)
        detector.disarm()
        detector.observeRms(1200.0)
        detector.observeRms(1200.0)

        assertEquals(0, triggers)
    }
}
