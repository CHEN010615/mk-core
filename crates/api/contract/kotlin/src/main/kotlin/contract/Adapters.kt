package contract

import com.google.gson.JsonObject
import java.nio.file.Files
import java.nio.file.Path
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.CountDownLatch
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runInterruptible
import uniffi.mkcore.AdapterException
import uniffi.mkcore.BackgroundScheduler
import uniffi.mkcore.BackgroundWork
import uniffi.mkcore.FileSource
import uniffi.mkcore.FolderEntry
import uniffi.mkcore.FolderSource
import uniffi.mkcore.SecretStore
import uniffi.mkcore.SourceResolver

private fun adapterError(code: String): AdapterException = when (code) {
    "NotFound" -> AdapterException.NotFound()
    "PermissionDenied" -> AdapterException.PermissionDenied()
    "NotDownloaded" -> AdapterException.NotDownloaded()
    "Unavailable" -> AdapterException.Unavailable()
    "Io" -> AdapterException.Io(detail = "contract-private-adapter-message")
    "Unexpected" -> AdapterException.Unexpected(detail = "contract-private-adapter-message")
    else -> error("Unknown adapter error $code")
}

private class FileFixture(spec: JsonObject, fixtures: Path) {
    val name = spec.string("name")
    val token = spec.optString("token")
    private val bytes = when {
        spec.has("content") && !spec.has("pdf") -> spec.string("content").toByteArray()
        spec.has("pdf") && !spec.has("content") ->
            Files.readAllBytes(fixturePath(fixtures, spec.string("pdf")))
        else -> error("File $name requires exactly one of content and pdf")
    }
    private val readError = spec.optString("read_error")?.also(::adapterError)
    private val failAfter = spec.get("fail_after")?.int() ?: 0
    private val blockRead = spec.has("block_read") && spec.bool("block_read")
    private val entered = CountDownLatch(1)
    private val gate = CountDownLatch(if (blockRead) 1 else 0)

    init {
        spec.checkKeys("name", "content", "pdf", "read_error", "fail_after", "block_read", "token")
        require(failAfter in 0..bytes.size) { "Invalid fail_after in $name" }
        require(!spec.has("fail_after") || readError != null) { "fail_after requires read_error in $name" }
    }

    suspend fun awaitRead() {
        require(blockRead) { "File $name requires block_read" }
        runInterruptible(Dispatchers.IO) { entered.await() }
    }

    fun release() {
        require(blockRead) { "File $name requires block_read" }
        unblock()
    }

    fun unblock() = gate.countDown()

    fun open() = object : FileSource {
        private var offset = 0

        override fun name() = name

        override fun size() = bytes.size.toLong()

        @Synchronized
        override fun read(maxLen: Int): ByteArray {
            entered.countDown()
            gate.await()
            val end = if (readError != null) {
                if (offset >= failAfter) throw adapterError(readError)
                minOf(bytes.size, offset + maxLen, failAfter)
            } else {
                minOf(bytes.size, offset + maxLen)
            }
            return bytes.copyOfRange(offset, end).also { offset = end }
        }

        override fun persistentToken() = token

        override fun finish() = Unit
    }

    fun size() = bytes.size.toLong()
}

private class FolderFixture(
    spec: JsonObject,
    private val files: Map<String, FileFixture>,
) : FolderSource {
    private val name = spec.string("name")
    val token = spec.optString("token")
    private val entries = spec.required("entries").asJsonObject.entrySet().associate { (name, key) ->
        name to files.getValue(key.string())
    }.toSortedMap()

    init {
        spec.checkKeys("name", "entries", "token")
    }

    override fun name() = name

    override fun listEntries() = entries.map { (name, fixture) -> FolderEntry(name, fixture.size()) }

    override fun openFile(relativePath: String): FileSource =
        entries[relativePath]?.open() ?: throw AdapterException.NotFound()

    override fun persistentToken() = token

    override fun finish() = Unit
}

internal class Adapters(spec: JsonObject, fixtures: Path) {
    private val files = spec.getAsJsonObject("files")?.entrySet().orEmpty().associate { (key, item) ->
        key to FileFixture(item.asJsonObject, fixtures)
    }
    private val folders = spec.getAsJsonObject("folders")?.entrySet().orEmpty().associate { (key, item) ->
        key to FolderFixture(item.asJsonObject, files)
    }
    private val secretError = spec.optString("secret_error")?.also(::adapterError)
    private val secrets = ConcurrentHashMap<String, String>()
    private val scheduled = ConcurrentHashMap.newKeySet<BackgroundWork>()
    private val released = ConcurrentHashMap.newKeySet<String>()
    val dataDirName = spec.optString("data_dir_name") ?: "data"

    init {
        spec.checkKeys("files", "folders", "secret_error", "data_dir_name")
        val path = Path.of(dataDirName)
        require(dataDirName !in listOf("", ".", "..") && path.fileName == path) {
            "data_dir_name must be a single directory name"
        }
    }

    val secretStore = object : SecretStore {
        override fun get(key: String) = secrets[key]

        override fun set(key: String, value: String) {
            secrets[key] = value
        }

        override fun delete(key: String) {
            secrets.remove(key)
        }

        override fun listKeys(): List<String> {
            if (secretError != null) throw adapterError(secretError)
            return secrets.keys.sorted()
        }
    }

    val scheduler = object : BackgroundScheduler {
        override fun requestRun(work: BackgroundWork) {
            scheduled.add(work)
        }

        override fun cancel(work: BackgroundWork) {
            scheduled.remove(work)
        }
    }

    val resolver = object : SourceResolver {
        override fun resolveFile(token: String): FileSource {
            if (token in released) throw AdapterException.NotFound()
            return files.values.firstOrNull { it.token == token }?.open() ?: throw AdapterException.NotFound()
        }

        override fun resolveFolder(token: String): FolderSource {
            if (token in released) throw AdapterException.NotFound()
            return folders.values.firstOrNull { it.token == token } ?: throw AdapterException.NotFound()
        }

        override fun release(token: String) {
            released.add(token)
        }
    }

    fun file(key: String): FileSource = files.getValue(key).open()

    fun folder(key: String): FolderSource = folders.getValue(key)

    suspend fun awaitRead(key: String) = files.getValue(key).awaitRead()

    fun release(key: String) = files.getValue(key).release()

    fun releaseAll() = files.values.forEach(FileFixture::unblock)
}
