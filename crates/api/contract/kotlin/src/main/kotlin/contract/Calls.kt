package contract

import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import java.nio.file.Path
import uniffi.mkcore.ApiFormat
import uniffi.mkcore.BackgroundWork
import uniffi.mkcore.ChatConfig
import uniffi.mkcore.ChatTarget
import uniffi.mkcore.Core
import uniffi.mkcore.CoreConfig
import uniffi.mkcore.DeviceProfile
import uniffi.mkcore.DocumentQuery
import uniffi.mkcore.DocumentSort
import uniffi.mkcore.FakeOptions
import uniffi.mkcore.HistoryItem
import uniffi.mkcore.MemberSelection
import uniffi.mkcore.ModelRef
import uniffi.mkcore.PageRequest
import uniffi.mkcore.openCore

internal class Arguments(private val values: JsonArray) {
    private var index = 0

    fun next(): JsonElement {
        require(index < values.size()) { "Missing argument ${index + 1}" }
        return values[index++]
    }

    fun string() = next().string()
    fun int() = next().int()
    fun strings() = next().asJsonArray.map(JsonElement::string)
    fun nullableString() = next().takeUnless(JsonElement::isJsonNull)?.string()
    fun record() = next().asJsonObject

    fun verifyConsumed() {
        require(index == values.size()) { "Unexpected argument ${index + 1}" }
    }
}

private inline fun <reified T : Enum<T>> parseEnum(name: String): T =
    enumValues<T>().firstOrNull { it.name.pascalCase() == name }
        ?: error("Unknown ${T::class.simpleName} $name")

private fun JsonObject.modelRef() = ModelRef(string("provider_id"), string("model_id"))

private fun JsonObject.page() = PageRequest(optString("cursor"), required("limit").int())

private fun JsonObject.documentQuery() = DocumentQuery(
    optString("group_id"),
    optString("name_contains"),
    parseEnum<DocumentSort>(string("sort")),
)

private fun JsonObject.chatTarget() = ChatTarget(
    string("base_url"),
    parseEnum<ApiFormat>(string("api_format")),
    string("model_name"),
)

private fun JsonObject.chatConfig() = ChatConfig(
    required("model_ref").asJsonObject.modelRef(),
    required("target").asJsonObject.chatTarget(),
    required("context_window").int(),
    required("max_output").int(),
)

private fun Arguments.selection(): List<MemberSelection> = next().asJsonArray.map { entry ->
    val (type, value) = entry.asJsonObject.entrySet().single()
    val id = value.asJsonObject.string("id")
    when (type) {
        "Group" -> MemberSelection.Group(id)
        "Document" -> MemberSelection.Document(id)
        else -> error("Unknown member selection $type")
    }
}

private suspend fun scan(
    limit: Int,
    load: suspend (PageRequest) -> Pair<List<String>, String?>,
): JsonObject {
    val cursors = mutableSetOf<String>()
    val unique = mutableSetOf<String>()
    var cursor: String? = null
    var total = 0
    var pages = 0
    do {
        val (ids, next) = load(PageRequest(cursor, limit))
        total += ids.size
        pages++
        unique.addAll(ids)
        if (next != null) check(cursors.add(next)) { "Cursor repeated while scanning: $next" }
        cursor = next
    } while (cursor != null)
    return obj("total" to total, "unique" to unique.size, "pages" to pages)
}

internal class Calls(
    private val work: Path,
    private val adapters: Adapters,
    private val options: FakeOptions,
) : AutoCloseable {
    private data class Stream(
        val native: AutoCloseable,
        val cancel: () -> Unit,
        val next: suspend () -> Any?,
    )

    private var opened: Core? = null
    private val streams = mutableMapOf<String, Stream>()
    private var nextStream = 0
    private val core: Core
        get() = checkNotNull(opened) { "core.open must succeed before calling services" }

    private fun track(
        native: AutoCloseable,
        cancel: () -> Unit,
        next: suspend () -> Any?,
    ): String = "stream-${++nextStream}".also { streams[it] = Stream(native, cancel, next) }

    private suspend fun open() {
        val config = CoreConfig(
            work.resolve(adapters.dataDirName).toString(),
            work.resolve("cache").toString(),
            DeviceProfile(4, 512, 16),
            options,
        )
        val result = openCore(config, adapters.scheduler, adapters.resolver)
        if (opened == null) opened = result else result.close()
    }

    private suspend fun groupId(id: String?): String =
        id ?: core.groups().use { service -> service.listGroups().single { it.isDefault }.id }

    private suspend fun drain(stream: Stream): JsonArray {
        val events = JsonArray()
        do {
            val event = stream.next()
            events.add(json(event))
        } while (event != null)
        return events
    }

    private suspend fun takeUntil(stream: Stream, pattern: JsonElement): JsonElement {
        validatePattern(pattern)
        val observed = JsonArray()
        while (true) {
            val event = stream.next() ?: error("Expected $pattern before EOF, actual $observed")
            val tree = json(event)
            if (matches(pattern, tree)) return tree
            observed.add(tree)
        }
    }

    suspend fun invoke(method: String, args: Arguments): Any? = when (method) {
        "core.open" -> open()
        "core.watch_changes" -> core.watchChanges().let { track(it, it::cancel, it::next) }
        "file.await_read" -> adapters.awaitRead(args.string())
        "file.release" -> adapters.release(args.string())
        "stream.next" -> streams.getValue(args.string()).next()
        "stream.cancel" -> streams.getValue(args.string()).cancel()
        "stream.drop" -> {
            val handle = args.string()
            checkNotNull(streams.remove(handle)) { "Unknown stream $handle" }.native.close()
        }
        "stream.take_until" -> takeUntil(streams.getValue(args.string()), args.next())
        "stream.drain" -> drain(streams.getValue(args.string()))
        "groups.list_groups" -> core.groups().use { it.listGroups() }
        "groups.create_group" -> core.groups().use { it.createGroup(args.string()) }
        "groups.rename_group" -> core.groups().use { it.renameGroup(args.string(), args.string()) }
        "groups.delete_group" -> core.groups().use { it.deleteGroup(args.string()) }
        "documents.import_files" -> core.documents().use { service ->
            service.importFiles(args.strings().map(adapters::file), groupId(args.nullableString()))
        }
        "documents.import_folder" -> core.documents().use { service ->
            service.importFolder(adapters.folder(args.string()), groupId(args.nullableString()))
        }
        "documents.list_documents" -> core.documents().use {
            it.listDocuments(args.record().documentQuery(), args.record().page())
        }
        "documents.scan" -> {
            val query = args.record().documentQuery()
            core.documents().use { service ->
                scan(args.int()) { page ->
                    val result = service.listDocuments(query, page)
                    result.items.map { it.id } to result.nextCursor
                }
            }
        }
        "documents.get_document" -> core.documents().use { it.getDocument(args.string()) }
        "documents.delete_documents" -> core.documents().use { it.deleteDocuments(args.strings()) }
        "libraries.list_libraries" -> core.libraries().use { it.listLibraries() }
        "libraries.get_library" -> core.libraries().use { it.getLibrary(args.string()) }
        "libraries.create_library" -> core.libraries().use {
            it.createLibrary(args.string(), args.selection())
        }
        "libraries.add_members" -> core.libraries().use { it.addMembers(args.string(), args.selection()) }
        "libraries.remove_members" -> core.libraries().use { it.removeMembers(args.string(), args.strings()) }
        "libraries.delete_library" -> core.libraries().use { it.deleteLibrary(args.string()) }
        "libraries.retry_failed" -> core.libraries().use { it.retryFailed(args.string()) }
        "search.search" -> core.search().use { it.search(args.string(), args.string(), args.int()) }
        "chats.create_chat" -> core.chats().use {
            it.createChat(args.string(), args.record().modelRef())
        }
        "chats.switch_model" -> core.chats().use { it.switchModel(args.string(), args.record().modelRef()) }
        "chats.get_chat" -> core.chats().use { it.getChat(args.string()) }
        "chats.ask" -> core.chats().use {
            it.ask(args.string(), args.string(), args.record().chatConfig(), args.string()).let { stream -> track(stream, stream::cancel, stream::next) }
        }
        "chats.retry_last" -> core.chats().use {
            it.retryLast(args.string(), args.record().chatConfig(), args.string()).let { stream -> track(stream, stream::cancel, stream::next) }
        }
        "chats.stop" -> core.chats().use { it.stop(args.string()) }
        "chats.watch_active_turn" -> core.chats().use {
            it.watchActiveTurn(args.string())?.let { stream -> track(stream, stream::cancel, stream::next) }
        }
        "history.list_history" -> core.history().use { it.listHistory(args.record().page()) }
        "history.get_search" -> core.history().use { it.getSearch(args.string()) }
        "history.scan" -> core.history().use { service ->
            scan(args.int()) { page ->
                val result = service.listHistory(page)
                result.items.map {
                    when (it) {
                        is HistoryItem.Chat -> it.chat.id
                        is HistoryItem.Search -> it.search.id
                    }
                } to result.nextCursor
            }
        }
        "chats.acknowledge_privacy_notice" -> core.chats().use { it.acknowledgePrivacyNotice() }
        "chats.privacy_notice_acknowledged" -> core.chats().use { it.privacyNoticeAcknowledged() }
        "chats.test_connection" -> core.chats().use { it.testConnection(args.record().chatTarget(), args.string()) }
        "chats.fits_rag" -> core.chats().use { it.fitsRag(args.int(), args.int()) }
        "embedding_models.current_model" -> core.embeddingModels().use { it.currentModel() }
        "embedding_models.switch_model" -> core.embeddingModels().use { it.switchModel(args.string()) }
        "jobs.get_job" -> core.jobs().use { it.getJob(args.string()) }
        "jobs.list_jobs" -> core.jobs().use { it.listJobs() }
        "jobs.watch_job" -> core.jobs().use {
            it.watchJob(args.string()).let { stream -> track(stream, stream::cancel, stream::next) }
        }
        "jobs.job_result" -> core.jobs().use { it.jobResult(args.string()) }
        "jobs.cancel_job" -> core.jobs().use { it.cancelJob(args.string()) }
        "jobs.dismiss_job" -> core.jobs().use { it.dismissJob(args.string()) }
        "jobs.enter_background" -> core.jobs().use { it.enterBackground() }
        "jobs.enter_foreground" -> core.jobs().use { it.enterForeground() }
        "jobs.run_in_background" -> core.jobs().use { it.runInBackground(parseEnum<BackgroundWork>(args.string())) }
        else -> error("Unsupported call $method")
    }

    override fun close() {
        adapters.releaseAll()
        streams.values.forEach { it.native.close() }
        opened?.close()
    }
}
