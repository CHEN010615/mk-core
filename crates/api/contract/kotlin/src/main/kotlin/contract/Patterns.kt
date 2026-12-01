package contract

import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonNull
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import com.google.gson.JsonPrimitive
import com.google.gson.Strictness
import com.google.gson.stream.JsonReader
import com.google.gson.stream.JsonToken
import java.nio.file.Files
import java.nio.file.Path

private val upperBoundary = Regex("([a-z0-9])([A-Z])")

private fun String.snakeCase() = upperBoundary.replace(this, "$1_$2").lowercase()

internal fun String.pascalCase() = lowercase().split('_').joinToString("") { word ->
    word.replaceFirstChar(Char::uppercaseChar)
}

// UniFFI returns records and tagged enums as generated Kotlin classes. Only
// instance fields in that package represent the values transferred over FFI.
internal fun json(value: Any?): JsonElement = when (value) {
    null, Unit -> JsonNull.INSTANCE
    is JsonElement -> value
    is String -> JsonPrimitive(value)
    is Number -> JsonPrimitive(value)
    is Boolean -> JsonPrimitive(value)
    is Enum<*> -> JsonPrimitive(value.name.pascalCase())
    is Iterable<*> -> JsonArray().apply { value.forEach { add(json(it)) } }
    else -> {
        val type = value.javaClass
        check(type.packageName == "uniffi.mkcore" && value !is Throwable) {
            "Cannot encode Kotlin value ${type.name}"
        }
        val fields = JsonObject()
        type.declaredFields
            .filterNot { it.isSynthetic || java.lang.reflect.Modifier.isStatic(it.modifiers) }
            .forEach {
                it.isAccessible = true
                fields.add(it.name.snakeCase(), json(it.get(value)))
            }
        when {
            type.enclosingClass == null -> fields
            fields.size() == 0 -> JsonPrimitive(type.simpleName)
            else -> obj(type.simpleName to fields)
        }
    }
}

internal fun obj(vararg properties: Pair<String, Any?>) = JsonObject().apply {
    properties.forEach { (name, value) -> add(name, json(value)) }
}

internal fun JsonElement.string(): String {
    require(isJsonPrimitive && asJsonPrimitive.isString) { "Expected string, got $this" }
    return asString
}

internal fun JsonElement.int(): Int {
    require(isJsonPrimitive && asJsonPrimitive.isNumber) { "Expected integer, got $this" }
    return asBigDecimal.intValueExact()
}

internal fun readJson(path: Path): JsonElement = Files.newBufferedReader(path).use { reader ->
    val input = JsonReader(reader).apply { strictness = Strictness.STRICT }
    JsonParser.parseReader(input).also {
        require(input.peek() == JsonToken.END_DOCUMENT) { "Extra JSON data in $path" }
    }
}

internal fun JsonObject.checkKeys(vararg allowed: String) {
    val unexpected = keySet().filter { it !in allowed }
    require(unexpected.isEmpty()) { "Unknown properties $unexpected" }
}

internal fun JsonObject.required(key: String): JsonElement =
    requireNotNull(get(key)) { "Missing property $key" }

internal fun JsonObject.string(key: String) = required(key).string()

internal fun JsonObject.optString(key: String): String? =
    get(key)?.takeUnless(JsonElement::isJsonNull)?.string()

internal fun JsonObject.bool(key: String): Boolean {
    val value = required(key)
    require(value.isJsonPrimitive && value.asJsonPrimitive.isBoolean) {
        "Expected boolean at $key, got $value"
    }
    return value.asBoolean
}

internal fun JsonElement.pointer(path: String): JsonElement {
    if (path.isEmpty()) return this
    require(path.startsWith('/')) { "Invalid JSON pointer $path" }
    return path.drop(1).split('/').fold(this) { node, part ->
        val key = part.replace("~1", "/").replace("~0", "~")
        when {
            node.isJsonObject -> node.asJsonObject.get(key)
            node.isJsonArray -> key.toIntOrNull()?.takeIf {
                it in 0 until node.asJsonArray.size() && it.toString() == key
            }?.let { node.asJsonArray[it] }
            else -> null
        } ?: error("Missing JSON pointer $path")
    }
}

internal class References(private val fixtures: Path) {
    private val variables = mutableMapOf<String, JsonElement>()
    private val documents = mutableMapOf<String, JsonElement>()

    fun save(name: String, value: JsonElement) {
        check(variables.putIfAbsent(name, value) == null) { "Duplicate variable $name" }
    }

    fun resolve(node: JsonElement): JsonElement = when {
        node.isJsonArray -> JsonArray().apply { node.asJsonArray.forEach { add(resolve(it)) } }
        node.isJsonObject -> {
            val objectValue = node.asJsonObject
            when {
                objectValue.has("\$var") -> {
                    objectValue.checkKeys("\$var")
                    variables.getValue(objectValue.string("\$var"))
                }
                objectValue.has("\$fixture") -> {
                    objectValue.checkKeys("\$fixture")
                    val reference = objectValue.string("\$fixture").split('#', limit = 2)
                    require(reference.size == 2) { "Fixture reference requires filename#pointer" }
                    val (filename, path) = reference
                    val contents = documents.getOrPut(filename) {
                        readJson(fixturePath(fixtures, filename))
                    }
                    contents.pointer(path)
                }
                else -> JsonObject().apply {
                    objectValue.entrySet().forEach { (key, value) -> add(key, resolve(value)) }
                }
            }
        }
        else -> node
    }
}

internal fun fixturePath(fixtures: Path, filename: String): Path {
    val relative = Path.of(filename)
    require(filename.isNotEmpty() && !relative.isAbsolute &&
        relative.none { it.toString() == "." || it.toString() == ".." }
    ) { "Invalid relative fixture path $filename" }
    return fixtures.resolve(relative)
}

internal fun matches(expected: JsonElement, actual: JsonElement): Boolean {
    if (expected.isJsonObject) {
        val properties = expected.asJsonObject
        if (properties.size() == 1) {
            val (key, pattern) = properties.entrySet().single()
            val primitive = actual.takeIf(JsonElement::isJsonPrimitive)?.asJsonPrimitive
            val text = primitive?.takeIf(JsonPrimitive::isString)?.asString
            when (key) {
                "\$any" -> return pattern == JsonPrimitive(true)
                "\$nonempty" -> return pattern == JsonPrimitive(true) && (
                    (text != null && text.isNotEmpty()) ||
                        (actual.isJsonArray && actual.asJsonArray.size() > 0)
                    )
                "\$excludes" -> return text != null && pattern.asJsonArray.none { it.string() in text }
                "\$starts_with" -> return text != null && text.startsWith(pattern.string())
                "\$not" -> return !matches(pattern, actual)
            }
        }
        return actual.isJsonObject && properties.entrySet().all { (key, pattern) ->
            actual.asJsonObject.get(key)?.let { matches(pattern, it) } == true
        }
    }
    if (expected.isJsonArray) {
        return actual.isJsonArray && expected.asJsonArray.size() == actual.asJsonArray.size() &&
            expected.asJsonArray.zip(actual.asJsonArray).all { (pattern, event) -> matches(pattern, event) }
    }
    if (expected.isJsonPrimitive && expected.asJsonPrimitive.isNumber &&
        actual.isJsonPrimitive && actual.asJsonPrimitive.isNumber
    ) {
        return expected.asBigDecimal.compareTo(actual.asBigDecimal) == 0
    }
    return expected == actual
}

internal fun validatePattern(pattern: JsonElement) {
    if (pattern.isJsonArray) {
        pattern.asJsonArray.forEach(::validatePattern)
    } else if (pattern.isJsonObject) {
        val fields = pattern.asJsonObject
        val operator = fields.entrySet().firstOrNull { it.key.startsWith('$') }
        if (operator == null) {
            fields.entrySet().forEach { validatePattern(it.value) }
        } else {
            val (key, argument) = operator
            require(fields.size() == 1) { "Invalid pattern $pattern" }
            when (key) {
                "\$any", "\$nonempty" -> require(argument == JsonPrimitive(true)) { "Invalid pattern $pattern" }
                "\$starts_with" -> argument.string()
                "\$excludes" -> argument.asJsonArray.forEach { it.string() }
                "\$not" -> validatePattern(argument)
                else -> error("Unknown pattern $pattern")
            }
        }
    }
}

private fun JsonElement.repeatPattern(): JsonElement? =
    takeIf { isJsonObject && asJsonObject.size() == 1 }?.asJsonObject?.get("\$one_or_more")

internal class Events(expectation: JsonObject) {
    private val mode = expectation.string("mode")
    private val sequence = expectation.required("sequence").asJsonArray.toList()

    init {
        expectation.checkKeys("mode", "sequence")
        require(mode == "exact" || mode == "ordered") { "Unknown event match mode $mode" }
        for ((index, token) in sequence.withIndex()) {
            val repeated = token.repeatPattern()
            val pattern = repeated ?: token
            require(!pattern.isJsonNull || (repeated == null && index == sequence.lastIndex)) {
                "EOF must be a single final null token"
            }
            validatePattern(pattern)
        }
    }

    fun matches(actualValue: JsonElement): Boolean {
        if (!actualValue.isJsonArray) return false
        val actual = actualValue.asJsonArray.toList()
        return if (mode == "exact") exact(actual) else ordered(actual)
    }

    private fun exact(actual: List<JsonElement>): Boolean {
        var reachable = BooleanArray(actual.size + 1)
        reachable[0] = true
        for (token in sequence) {
            val repeated = token.repeatPattern()
            val pattern = repeated ?: token
            val next = BooleanArray(reachable.size)
            actual.forEachIndexed { index, value ->
                next[index + 1] = (reachable[index] || (repeated != null && next[index])) &&
                    matches(pattern, value)
            }
            reachable = next
        }
        return reachable.last()
    }

    private fun ordered(actual: List<JsonElement>): Boolean {
        var values = actual
        var expected = sequence
        if (expected.lastOrNull()?.isJsonNull == true) {
            if (values.lastOrNull()?.isJsonNull != true) return false
            values = values.dropLast(1)
            expected = expected.dropLast(1)
            val terminal = expected.lastOrNull()
            if (terminal != null) {
                val last = values.lastOrNull() ?: return false
                if (!matches(terminal.repeatPattern() ?: terminal, last)) return false
                values = values.dropLast(1)
                expected = expected.dropLast(1)
            }
        }
        val candidates = values.filterNot(JsonElement::isJsonNull).iterator()
        return expected.all { token ->
            val pattern = token.repeatPattern() ?: token
            candidates.asSequence().any { matches(pattern, it) }
        }
    }
}
