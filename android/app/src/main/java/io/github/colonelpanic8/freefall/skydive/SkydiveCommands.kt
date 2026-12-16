package io.github.colonelpanic8.freefall.skydive

import io.github.colonelpanic8.freefall.auth.obj
import io.github.colonelpanic8.freefall.auth.str
import io.github.colonelpanic8.freefall.control.PortalCommand
import io.github.colonelpanic8.freefall.control.ScreenPoint
import io.github.colonelpanic8.freefall.control.ScreenPrimitives
import kotlinx.serialization.json.JsonArray
import kotlinx.serialization.json.JsonElement
import kotlinx.serialization.json.JsonObject
import kotlinx.serialization.json.JsonPrimitive
import kotlinx.serialization.json.doubleOrNull
import kotlinx.serialization.json.intOrNull
import kotlin.math.abs
import kotlin.math.roundToInt

internal sealed interface ScreenCommand {
    data class Draw(
        val ink: SkydiveInk,
    ) : ScreenCommand

    data class Input(
        val command: PortalCommand,
        val detail: String,
        val count: Int = 1,
        val visual: InputVisual? = null,
    ) : ScreenCommand

    data class Wait(
        val millis: Long,
    ) : ScreenCommand

    data object Move : ScreenCommand

    /** The model has finished acting on a request. The session stays open. */
    data object Finished : ScreenCommand

    data object Hangup : ScreenCommand

    data object Inspect : ScreenCommand
}

/**
 * Translate desktop Skydive commands in transmitted video pixels into Android screen primitives.
 * An [IllegalArgumentException] rejects one command and leaves the session running.
 */
internal class SkydiveCommands(
    private val display: SkydiveDisplay,
) {
    private val ink = SkydiveInkDecoder(display)
    private var cursor = ScreenPoint(display.width / 2, display.height / 2)
    private var dragStart: ScreenPoint? = null
    private val held = linkedSetOf<String>()

    fun releaseModifiers() = held.clear()

    val x get() = cursor.x
    val y get() = cursor.y

    val heldModifiers: List<String> get() = held.toList()

    fun discardDrag() {
        dragStart = null
    }

    fun parse(command: JsonObject): ScreenCommand =
        with(command) {
            val type = str("type")
            if (type.isSkydiveDrawing()) {
                return if (type?.endsWith(".clear") == true) clearInk() else ScreenCommand.Draw(ink.decode(this))
            }
            if ("modifiers" in this) require((this["modifiers"] as? JsonArray)?.isEmpty() == true)
            if (held.isNotEmpty() && type in CHORDED) throw SkydiveRejected("a modifier key is held")
            when (type) {
                "computer.move" -> {
                    require("x" in this || "y" in this)
                    cursor = point(this, cursor)
                    ScreenCommand.Move
                }

                "computer.click" -> {
                    cursor = optionalPoint(this, cursor)
                    val count = (this["count"] ?: this["clicks"])?.let { (it as? JsonPrimitive)?.intOrNull ?: invalid() } ?: 1
                    val button = if ("button" in this) str("button") ?: invalid() else "left"
                    if (held.isNotEmpty()) throw SkydiveRejected("a modifier key is held")
                    val point = screen(cursor)
                    when (button) {
                        "left" -> {
                            require(count in 1..3)
                            ScreenCommand.Input(
                                ScreenPrimitives.tap(point),
                                "Tap (${point.x}, ${point.y})",
                                count,
                                visual = InputVisual.Tap(point),
                            )
                        }

                        "right" -> {
                            require(count == 1)
                            ScreenCommand.Input(
                                ScreenPrimitives.swipe(point, point, ScreenPrimitives.LONG_PRESS_MS),
                                "Long press",
                                visual = InputVisual.Tap(point, longPress = true),
                            )
                        }

                        else -> {
                            invalid()
                        }
                    }
                }

                "computer.drag" -> {
                    require("button" !in this || str("button") == "left")
                    val start = if ("from" in this) explicitPoint(obj("from") ?: invalid(), cursor) else cursor
                    if ("to" !in this && "x" !in this && "y" !in this) {
                        screen(start)
                        dragStart = start
                        cursor = start
                        ScreenCommand.Move
                    } else {
                        discardDrag()
                        val end = explicitPoint(if ("to" in this) obj("to") ?: invalid() else this, start)
                        drag(start, end)
                    }
                }

                "computer.hold" -> {
                    val key = (str("key") ?: str("button") ?: invalid()).lowercase()
                    require(key.isNotBlank() && key !in OTHER_BUTTONS)
                    if (key == "left") {
                        screen(cursor)
                        dragStart = cursor
                    } else {
                        held += key
                    }
                    ScreenCommand.Move
                }

                "computer.release" -> {
                    val key = (str("key") ?: str("button"))?.lowercase()
                    if (key == null) held.clear() else held -= key
                    val start = dragStart?.takeIf { key == null || key == "left" } ?: return ScreenCommand.Move
                    discardDrag()
                    if (start == cursor) ScreenCommand.Move else drag(start, cursor)
                }

                "computer.scroll" -> {
                    val dx = (this["dx"] ?: this["delta_x"])?.number() ?: 0.0
                    val dy = (this["dy"] ?: this["delta_y"] ?: this["y"])?.number() ?: 0.0
                    require(dx != 0.0 || dy != 0.0)
                    val (sx, ex) = scroll(x, dx, display.width)
                    val (sy, ey) = scroll(y, dy, display.height)
                    val startPoint = screen(ScreenPoint(sx, sy))
                    val endPoint = screen(ScreenPoint(ex, ey))
                    ScreenCommand.Input(
                        ScreenPrimitives.swipe(startPoint, endPoint, 300),
                        "Scroll",
                        visual = InputVisual.Swipe(startPoint, endPoint, 300),
                    )
                }

                "computer.text" -> {
                    text(str("text") ?: invalid())
                }

                "computer.press" -> {
                    val character = str("character")
                    if (!character.isNullOrEmpty()) text(character) else key(str("key") ?: invalid())
                }

                "computer.hotkey" -> {
                    val keys = this["keys"] as? JsonArray
                    val name = str("name") ?: (keys?.singleOrNull() as? JsonPrimitive)?.content ?: invalid()
                    key(name)
                }

                "computer.sleep", "computer.wait" -> {
                    val duration = this["ms"]?.number() ?: (this["duration"] ?: this["seconds"])?.number()?.times(1000) ?: 250.0
                    require(duration >= 0.0 && duration.isFinite())
                    ScreenCommand.Wait(duration.toLong())
                }

                "computer.inspect" -> {
                    ScreenCommand.Inspect
                }

                "computer.confirm.cancel" -> {
                    ScreenCommand.Move
                }

                "computer.stop" -> {
                    ScreenCommand.Finished
                }

                "computer.hangup" -> {
                    ScreenCommand.Hangup
                }

                "computer.confirm" -> {
                    throw SkydiveFailure(
                        "Skydive asked for confirmation before continuing. Freefall cannot relay that yet, so the session stopped. " +
                            "Check the phone.",
                    )
                }

                else -> {
                    invalid()
                }
            }
        }

    private fun text(value: String): ScreenCommand.Input {
        require(value.isNotEmpty())
        return ScreenCommand.Input(ScreenPrimitives.inputCommand(value, clear = false), "Type text")
    }

    fun clearInk() = ScreenCommand.Draw(ink.clear())

    private fun drag(
        start: ScreenPoint,
        end: ScreenPoint,
    ): ScreenCommand.Input {
        val startScreen = screen(start)
        val endScreen = screen(end)
        val swipe = ScreenPrimitives.swipe(startScreen, endScreen, 350)
        cursor = end
        return ScreenCommand.Input(swipe, "Drag", visual = InputVisual.Swipe(startScreen, endScreen, 350))
    }

    private fun key(name: String): ScreenCommand.Input {
        val (action, detail) =
            when (name.lowercase()) {
                "return", "enter" -> ScreenPrimitives.key(ScreenPrimitives.KEYCODE_ENTER) to "Enter"
                "escape", "esc", "back" -> ScreenPrimitives.global(ScreenPrimitives.GLOBAL_BACK) to "Back"
                "show_desktop", "home", "spotlight", "spotlight_window" -> ScreenPrimitives.global(ScreenPrimitives.GLOBAL_HOME) to "Home"
                "space" -> return text(" ")
                "delete", "backspace" -> ScreenPrimitives.key(67) to "Backspace"
                "tab" -> ScreenPrimitives.key(61) to "Tab"
                "up", "arrowup" -> ScreenPrimitives.key(19) to "Up"
                "down", "arrowdown" -> ScreenPrimitives.key(20) to "Down"
                "left", "arrowleft" -> ScreenPrimitives.key(21) to "Left"
                "right", "arrowright" -> ScreenPrimitives.key(22) to "Right"
                else -> if (name.length == 1) return text(name) else invalid()
            }
        return ScreenCommand.Input(action, detail)
    }

    private fun screen(point: ScreenPoint) =
        ScreenPoint(
            (point.x.toLong() * display.screenWidth / display.width).toInt(),
            (point.y.toLong() * display.screenHeight / display.height).toInt(),
        )

    private fun scroll(
        at: Int,
        delta: Double,
        size: Int,
    ): Pair<Int, Int> {
        if (delta == 0.0) return at to at
        val distance = abs(delta).coerceIn(size * 0.1, size * 0.65).roundToInt()
        val low = (at - distance / 2).coerceIn(size / 10, size - size / 10 - distance)
        // Negative wheel delta moves down the page, so the finger swipes up.
        return if (delta < 0) low + distance to low else low to low + distance
    }

    private fun optionalPoint(
        command: JsonObject,
        base: ScreenPoint,
    ): ScreenPoint = if ("x" in command || "y" in command) explicitPoint(command, base) else base

    private fun explicitPoint(
        command: JsonObject,
        base: ScreenPoint,
    ): ScreenPoint {
        require("x" in command && "y" in command)
        return point(command, base)
    }

    private fun point(
        command: JsonObject,
        base: ScreenPoint,
    ) = ScreenPoint(
        axis(command["x"], base.x, display.width),
        axis(command["y"], base.y, display.height),
    )

    private fun axis(
        value: JsonElement?,
        previous: Int,
        size: Int,
    ): Int {
        if (value == null) return previous
        val number =
            if (value is JsonObject) {
                require(("absolute" in value) != ("relative" in value))
                value["absolute"]?.number() ?: (previous + value.getValue("relative").number()).coerceIn(0.0, size - 1.0)
            } else {
                value.number()
            }
        require(number >= 0 && number < size)
        return number.roundToInt().coerceAtMost(size - 1)
    }

    private fun JsonElement.number(): Double = (this as? JsonPrimitive)?.doubleOrNull?.takeIf { it.isFinite() } ?: invalid()

    private fun invalid(): Nothing = throw IllegalArgumentException("Unsupported or incomplete Skydive gesture")

    private companion object {
        val OTHER_BUTTONS = setOf("right", "middle")
        val CHORDED = setOf("computer.drag", "computer.scroll", "computer.text", "computer.press", "computer.hotkey")
    }
}
