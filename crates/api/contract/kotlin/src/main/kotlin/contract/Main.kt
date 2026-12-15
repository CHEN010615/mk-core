package contract

import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import java.nio.file.Files
import java.nio.file.Path
import kotlin.io.path.extension
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.mkcore.CoreException
import uniffi.mkcore.FakeOptions

private val fixtures = Path.of("crates/api/fixtures").toAbsolutePath().normalize()

private enum class Outcome {
    PASSED,
    KNOWN_FAILURE,
    FAILED,
}

private suspend fun runCase(case: JsonObject, scale: Float): Outcome {
    case.checkKeys("id", "scenario", "speed", "persist", "fake_only", "adapters", "steps")
    val id = case.string("id")
    require(id.isNotEmpty()) { "Empty case ID" }
    case.bool("fake_only")
    val speed = case.required("speed")
    require(speed.isJsonPrimitive && speed.asJsonPrimitive.isNumber) { "Expected a number for $id speed" }
    val options = FakeOptions(
        case.string("scenario"),
        speed.asFloat * scale,
        case.has("persist") && case.bool("persist"),
    )
    val steps = case.required("steps").asJsonArray
    require(steps.size() > 0) { "No steps in case $id" }
    val references = References(fixtures)
    val adapterSpec = references.resolve(case.get("adapters") ?: JsonObject()).asJsonObject
    val adapters = Adapters(adapterSpec, fixtures)
    val work = Files.createTempDirectory("mk-contract-kotlin-")
    try {
        Calls(work, adapters, options).use { calls ->
            for ((index, entry) in steps.withIndex()) {
                val step = entry.asJsonObject
                val call = step.string("call")
                val context = "$id step ${index + 1} ($call)"
                try {
                    val outcome = runStep(calls, references, step, call, context, index == steps.size() - 1)
                    if (outcome != Outcome.PASSED) return outcome
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    throw IllegalStateException("$context: ${error.message}", error)
                }
            }
        }
    } finally {
        check(work.toFile().deleteRecursively()) { "Could not remove temporary directory $work" }
    }
    println("PASS $id")
    return Outcome.PASSED
}

private suspend fun runStep(
    calls: Calls,
    references: References,
    step: JsonObject,
    call: String,
    context: String,
    lastStep: Boolean,
): Outcome {
    step.checkKeys("call", "args", "expect", "events", "save", "known_failure")
    val expect = step.get("expect")?.let(references::resolve)?.also(::validatePattern)
    val eventSpec = step.get("events")?.let(references::resolve)?.asJsonObject
    val events = eventSpec?.let(::Events)
    require((expect == null) != (events == null)) { "Provide exactly one of expect and events" }
    val known = step.getAsJsonObject("known_failure")
    val accepted = known?.let {
        it.checkKeys("section", "reason", "actual")
        require(lastStep && it.string("section").isNotEmpty() && it.string("reason").isNotEmpty()) {
            "known_failure must be last and name its contract section and reason"
        }
        references.resolve(it.required("actual")).also(::validatePattern)
    }
    val args = Arguments(references.resolve(step.get("args") ?: JsonArray()).asJsonArray)
    val actual = withTimeoutOrNull(15_000) {
        try {
            json(calls.invoke(call, args))
        } catch (error: CoreException.Failure) {
            obj("error" to error.status)
        }
    } ?: error("Timed out waiting for $call")
    args.verifyConsumed()

    val expected = expect ?: checkNotNull(eventSpec)
    val matched = events?.matches(actual) ?: matches(expected, actual)
    if (!matched) {
        if (known != null && matches(checkNotNull(accepted), actual)) {
            println("KNOWN FAILURE $context [${known.string("section")}] ${known.string("reason")}")
            println("  expected $expected\n  actual   $actual")
            return Outcome.KNOWN_FAILURE
        }
        System.err.println("FAIL $context\n  expected $expected\n  actual   $actual")
        return Outcome.FAILED
    }
    if (known != null) {
        System.err.println("UNEXPECTED PASS $context [${known.string("section")}] ${known.string("reason")}")
        return Outcome.FAILED
    }
    step.getAsJsonObject("save")?.entrySet()?.forEach { (name, pointer) ->
        references.save(name, actual.pointer(pointer.string()))
    }
    return Outcome.PASSED
}

fun main() = runBlocking {
    val directory = Path.of(System.getenv("MK_CONTRACT_CASES_DIR") ?: "crates/api/contract/cases")
    val scale = System.getenv("MK_CONTRACT_SPEED")?.toFloat() ?: 1.0f
    require(scale.isFinite() && scale > 0) { "MK_CONTRACT_SPEED must be a positive finite number" }
    val cases = Files.list(directory).use { files ->
        files.filter { it.extension == "json" }.sorted().toList().flatMap { path ->
            readJson(path).asJsonArray.map(JsonElement::getAsJsonObject)
        }
    }
    check(cases.isNotEmpty()) { "No contract cases in $directory" }
    val ids = cases.map { it.string("id") }
    check(ids.size == ids.toSet().size) { "Duplicate contract case ID" }
    val selected = if (System.getenv("MK_CORE_VARIANT") == "real") {
        cases.filterNot { it.bool("fake_only") }.also {
            println("Kotlin real: ${cases.size - it.size} fake_only excluded")
        }
    } else {
        cases
    }
    val counts = selected.map { runCase(it, scale) }.groupingBy { it }.eachCount()
    println(
        "Kotlin contract: ${counts.getOrDefault(Outcome.PASSED, 0)} passed, " +
            "${counts.getOrDefault(Outcome.KNOWN_FAILURE, 0)} known failures, " +
            "${counts.getOrDefault(Outcome.FAILED, 0)} failed",
    )
    check(Outcome.FAILED !in counts) { "Kotlin contract failed" }
}
