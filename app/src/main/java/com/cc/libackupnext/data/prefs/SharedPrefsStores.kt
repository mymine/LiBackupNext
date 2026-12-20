package com.cc.libackupnext.data.prefs

import android.content.Context
import android.content.SharedPreferences
import androidx.core.content.edit
import com.cc.libackupnext.data.BackupGroup
import com.cc.libackupnext.data.BackupTarget
import com.cc.libackupnext.data.DefaultBackupDirs
import com.cc.libackupnext.data.MediaPath
import com.cc.libackupnext.data.RemoteRepo
import com.cc.libackupnext.data.SavedRepo
import com.cc.libackupnext.data.json.RemoteRepoDto
import com.cc.libackupnext.data.json.SavedRepoDto
import com.cc.libackupnext.data.json.toDto
import com.cc.libackupnext.data.json.toModel
import com.cc.libackupnext.service.json.parseJson
import com.cc.libackupnext.service.json.toJsonText
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow

/**
 * 四个配置接口的 SharedPreferences 实现。
 *
 * 四个类共用一个 [PrefsFile]：同一份 `app_prefs` 文件，只是按职责开了四个窗口。
 * 这样既不会出现「四份文件要同步」的问题，也不会让任何一方看到别人的字段。
 */
private object PrefsFile {

    private const val NAME = "app_prefs"

    @Volatile
    private var cached: SharedPreferences? = null

    fun of(context: Context): SharedPreferences =
        cached ?: context.applicationContext
            .getSharedPreferences(NAME, Context.MODE_PRIVATE)
            .also { cached = it }
}

/** 所有键名集中在这里，避免四个类各写一份字面量。 */
private object Keys {
    const val REPO_PATH = "repo_path"
    const val REPO_PASSWORD = "repo_password"
    const val REPO_OPTIONS = "repo_options"
    const val REMOTE_REPOS = "remote_repos"
    const val SAVED_REPOS = "saved_repos"
    const val SORT_TYPE = "sort_type"
    const val SORT_REVERSE = "sort_reverse"
    const val SHOW_SYSTEM = "show_system_apps"
    const val BACKUP_SELF = "backup_self"
    const val KEEP_SCREEN_ON = "keep_screen_on"
    const val RESCAN_MEDIA_AFTER_RESTORE = "rescan_media_after_restore"
    const val RESTORE_SSAID = "restore_ssaid"
    const val RETENTION_LIMIT = "retention_limit"
    const val FETCH_ICON_FROM_REPO = "fetch_icon_from_repo"
    const val PAUSED_APPS = "paused_apps"
    const val BLOCKLIST = "blocklist"
    const val APP_TAGS = "app_tags"
    const val KINDS_MEMORY_PREFIX = "kinds_"
    const val EXTRA_DIRS = "extra_dirs"
    const val CHECK_UPDATE_ON_LAUNCH = "check_update_on_launch"
    const val COLOR_SEED = "color_seed"
    const val COLOR_STYLE = "color_style"
    const val COLOR_SPEC = "color_spec"
    const val VERBOSE_LOG = "verbose_log"
    const val PENDING_BATCH = "pending_batch"

    const val EMPTY_OPTIONS = "{}"
    const val REMOTE_PREFIX = "remote:"
}

/** 默认最大备份数：0 表示不限。 */
const val DEFAULT_RETENTION_LIMIT = 0

internal class SharedRepoPrefs(context: Context) : RepoPrefs {

    private val prefs = PrefsFile.of(context)

    init {
        migrateLegacyRetentionLimit()
    }

    /** 旧版全局最大备份数落到所有已有仓库记录上，再删旧 key。 */
    private fun migrateLegacyRetentionLimit() {
        if (!prefs.contains(Keys.RETENTION_LIMIT)) return
        val legacy = prefs.getInt(Keys.RETENTION_LIMIT, DEFAULT_RETENTION_LIMIT)
        val repos = runCatching {
            prefs.getString(Keys.SAVED_REPOS, "[]").orEmpty()
                .parseJson<List<SavedRepoDto>>().map { it.toModel() }
        }.getOrNull() ?: return
        prefs.edit {
            putString(
                Keys.SAVED_REPOS,
                repos.map { it.copy(retentionLimit = legacy).toDto() }.toJsonText()
            )
            remove(Keys.RETENTION_LIMIT)
        }
    }

    override val location: String
        get() = prefs.getString(Keys.REPO_PATH, "").orEmpty()

    override val password: String
        get() = prefs.getString(Keys.REPO_PASSWORD, "").orEmpty()

    override val options: String
        get() = prefs.getString(Keys.REPO_OPTIONS, Keys.EMPTY_OPTIONS).orEmpty()

    override val isRemote: Boolean get() = location.startsWith(Keys.REMOTE_PREFIX)

    override val remoteRepos: List<RemoteRepo>
        get() = runCatching {
            prefs.getString(Keys.REMOTE_REPOS, "[]").orEmpty()
                .parseJson<List<RemoteRepoDto>>()
                .map { it.toModel() }
        }.getOrDefault(emptyList())

    override val savedRepos: List<SavedRepo>
        get() = runCatching {
            prefs.getString(Keys.SAVED_REPOS, "[]").orEmpty()
                .parseJson<List<SavedRepoDto>>()
                .map { it.toModel() }
        }.getOrDefault(emptyList())

    override val currentAddress: String
        get() = savedRepos.firstOrNull { it.location == location }?.address ?: location

    override val redactedLocation: String
        get() {
            if (!isRemote) return location
            val id = location.removePrefix(Keys.REMOTE_PREFIX).substringBefore(':')
            return remoteRepos.firstOrNull { it.id == id }?.redacted() ?: "远程仓库"
        }

    override fun remoteConfigFor(location: String): RemoteRepo? {
        if (!location.startsWith(Keys.REMOTE_PREFIX)) return null
        val id = location.removePrefix(Keys.REMOTE_PREFIX).substringBefore(':')
        return remoteRepos.firstOrNull { it.id == id }
    }

    override fun save(location: String, password: String, options: String) {
        prefs.edit {
            putString(Keys.REPO_PATH, location)
                .putString(Keys.REPO_PASSWORD, password)
                .putString(Keys.REPO_OPTIONS, options)
        }
    }

    override fun setRemoteRepos(repos: List<RemoteRepo>) {
        prefs.edit {
            putString(Keys.REMOTE_REPOS, repos.map { it.toDto() }.toJsonText())
        }
    }

    override fun setSavedRepos(repos: List<SavedRepo>) = writeSavedRepos(repos)

    override fun addSavedRepo(record: SavedRepo) {
        writeSavedRepos(savedRepos.upsertRepo(record))
    }

    override fun replaceSavedRepo(oldLocation: String, record: SavedRepo) {
        writeSavedRepos(savedRepos.upsertRepo(record, oldLocation))
    }

    override fun removeSavedRepo(location: String) {
        writeSavedRepos(savedRepos.filter { it.location != location })
    }

    override fun setRetentionLimit(location: String, limit: Int) {
        val next = limit.coerceAtLeast(0)
        val list = savedRepos
        if (list.none { it.location == location && it.retentionLimit != next }) return
        writeSavedRepos(list.map {
            if (it.location == location) it.copy(retentionLimit = next) else it
        })
    }

    private fun writeSavedRepos(list: List<SavedRepo>) {
        prefs.edit {
            putString(Keys.SAVED_REPOS, list.map { it.toDto() }.toJsonText())
        }
    }
}

/**
 * 仓库清单的唯一写入口：原位替换，新仓库追加到末尾。
 *
 * @param oldLocation 编辑前的旧位置：记录放回它原来的位置；不传（新增）或旧位置已不在
 *   清单里时，按 [record.location] 原位替换，都没有才追加。
 */
internal fun List<SavedRepo>.upsertRepo(
    record: SavedRepo,
    oldLocation: String? = null
): List<SavedRepo> {
    // 锚点：优先旧位置，旧位置不在清单里（新增 / 兜底）就按新位置
    val anchor = oldLocation?.takeIf { old -> any { it.location == old } } ?: record.location
    if (none { it.location == anchor }) return this + record
    return mapNotNull { item ->
        when (item.location) {
            anchor -> record
            // 与别的记录同位置（B 改成 A 的目录）：删掉重复项，结果占锚点的位置
            record.location -> null
            else -> item
        }
    }
}

internal class SharedViewPrefs(context: Context) : ViewPrefs {

    private val prefs = PrefsFile.of(context)

    override var sortType: String
        get() = prefs.getString(Keys.SORT_TYPE, "NAME").orEmpty()
        set(value) = prefs.edit { putString(Keys.SORT_TYPE, value) }

    override var sortReverse: Boolean
        get() = prefs.getBoolean(Keys.SORT_REVERSE, false)
        set(value) = prefs.edit { putBoolean(Keys.SORT_REVERSE, value) }

    override var showSystemApps: Boolean
        get() = prefs.getBoolean(Keys.SHOW_SYSTEM, false)
        set(value) = prefs.edit { putBoolean(Keys.SHOW_SYSTEM, value) }

    override var colorSeed: String
        get() = prefs.getString(Keys.COLOR_SEED, "system").orEmpty()
        set(value) = prefs.edit { putString(Keys.COLOR_SEED, value) }

    override var colorStyle: String
        get() = prefs.getString(Keys.COLOR_STYLE, "TonalSpot").orEmpty()
        set(value) = prefs.edit { putString(Keys.COLOR_STYLE, value) }

    override var colorSpec: String
        get() = prefs.getString(Keys.COLOR_SPEC, "SPEC_2025").orEmpty()
        set(value) = prefs.edit { putString(Keys.COLOR_SPEC, value) }

    override var checkUpdateOnLaunch: Boolean
        get() = prefs.getBoolean(Keys.CHECK_UPDATE_ON_LAUNCH, true)
        set(value) = prefs.edit { putBoolean(Keys.CHECK_UPDATE_ON_LAUNCH, value) }

    override var verboseLog: Boolean
        get() = prefs.getBoolean(Keys.VERBOSE_LOG, false)
        set(value) = prefs.edit { putBoolean(Keys.VERBOSE_LOG, value) }
}

internal class SharedBackupPrefs(context: Context) : BackupPrefs {

    private val prefs = PrefsFile.of(context)

    override var backupSelf: Boolean
        get() = prefs.getBoolean(Keys.BACKUP_SELF, true)
        set(value) = prefs.edit { putBoolean(Keys.BACKUP_SELF, value) }

    override var keepScreenOn: Boolean
        get() = prefs.getBoolean(Keys.KEEP_SCREEN_ON, false)
        set(value) = prefs.edit { putBoolean(Keys.KEEP_SCREEN_ON, value) }

    // 默认关闭：这是恢复之后的额外扫描动作，不是恢复本身的必需环节
    override var rescanMediaAfterRestore: Boolean
        get() = prefs.getBoolean(Keys.RESCAN_MEDIA_AFTER_RESTORE, false)
        set(value) = prefs.edit { putBoolean(Keys.RESCAN_MEDIA_AFTER_RESTORE, value) }

    // 默认关闭：要改系统文件、还要重启，用户明确需要时才打开
    override var restoreSsaid: Boolean
        get() = prefs.getBoolean(Keys.RESTORE_SSAID, false)
        set(value) = prefs.edit { putBoolean(Keys.RESTORE_SSAID, value) }

    override var fetchIconFromRepo: Boolean
        get() = prefs.getBoolean(Keys.FETCH_ICON_FROM_REPO, false)
        set(value) = prefs.edit { putBoolean(Keys.FETCH_ICON_FROM_REPO, value) }

    private val extraDirsState = MutableStateFlow(readExtraDirs())

    /**
     * 备份目录（绝对路径），默认的 4 个也在里面。
     *
     * 读出来就按字母序排好 —— 文件页直接拿它渲染，不用再排一次。
     * 写入时同步更新 [extraDirsFlow]：恢复成功把目录加回来这种后台改动，界面要能收到。
     */
    override var extraDirs: Set<String>
        get() = extraDirsState.value
        set(value) {
            val sorted = value.sorted().toSet()
            if (sorted == extraDirsState.value) return
            prefs.edit { putStringSet(Keys.EXTRA_DIRS, sorted) }
            extraDirsState.value = sorted
        }

    override val extraDirsFlow: StateFlow<Set<String>> = extraDirsState.asStateFlow()

    private fun readExtraDirs(): Set<String> =
        (prefs.getStringSet(Keys.EXTRA_DIRS, null) ?: DefaultBackupDirs.toSet())
            // 老版本可能存着 /storage/emulated/10/… 这种带真实用户的路径，读的时候归一，
            // 下次写入自然就落成规范形式了
            .map { MediaPath.normalize(it) }
            .sorted()
            .toSet()

    override fun addPausedApp(key: String) {
        val current = pausedApps()
        if (key in current) return
        prefs.edit { putStringSet(Keys.PAUSED_APPS, current + key) }
    }

    override fun removePausedApp(key: String) {
        val current = pausedApps()
        if (key !in current) return
        prefs.edit { putStringSet(Keys.PAUSED_APPS, current - key) }
    }

    override fun pausedApps(): Set<String> =
        prefs.getStringSet(Keys.PAUSED_APPS, emptySet())?.toSet() ?: emptySet()

    override fun clearPausedApps() {
        prefs.edit { remove(Keys.PAUSED_APPS) }
    }
}

internal class SharedBlocklistPrefs(context: Context) : BlocklistPrefs {

    private val prefs = PrefsFile.of(context)

    private val state = MutableStateFlow(read())

    override val keys: StateFlow<Set<String>> = state.asStateFlow()

    override fun addAll(packageNames: Collection<String>) {
        val cleaned = packageNames.filter { it.isNotBlank() }.toSet()
        if (cleaned.isEmpty()) return
        val next = state.value + cleaned
        // 没有新增就不写盘
        if (next == state.value) return
        prefs.edit { putStringSet(Keys.BLOCKLIST, next) }
        state.value = next
    }

    override fun replace(packageNames: Set<String>) {
        val cleaned = packageNames.filter { it.isNotBlank() }.toSet()
        // 没有变化就不写盘
        if (cleaned == state.value) return
        if (cleaned.isEmpty()) {
            prefs.edit { remove(Keys.BLOCKLIST) }
        } else {
            prefs.edit { putStringSet(Keys.BLOCKLIST, cleaned) }
        }
        state.value = cleaned
    }

    override fun remove(packageName: String) {
        val next = state.value - packageName
        if (next == state.value) return
        prefs.edit { putStringSet(Keys.BLOCKLIST, next) }
        state.value = next
    }

    override fun clear() {
        if (state.value.isEmpty()) return
        prefs.edit { remove(Keys.BLOCKLIST) }
        state.value = emptySet()
    }

    private fun read(): Set<String> =
        // 返回的可能是内部引用，拷贝一份
        prefs.getStringSet(Keys.BLOCKLIST, null)?.toSet() ?: emptySet()
}

internal class SharedAppTagsPrefs(context: Context) : AppTagsPrefs {

    private val prefs = PrefsFile.of(context)

    private val state = MutableStateFlow(read())

    override val tags: StateFlow<Map<String, Set<String>>> = state.asStateFlow()

    override fun replace(tags: Map<String, Set<String>>) {
        val cleaned = tags
            .mapValues { (_, value) -> value.filter { it.isNotBlank() }.toSet() }
            .filterValues { it.isNotEmpty() }
        // 没有变化就不写盘
        if (cleaned == state.value) return
        if (cleaned.isEmpty()) {
            prefs.edit { remove(Keys.APP_TAGS) }
        } else {
            prefs.edit {
                // Set 在 JSON 里没有原生表示，落成数组
                putString(
                    Keys.APP_TAGS,
                    cleaned.mapValues { (_, value) -> value.toList() }.toJsonText()
                )
            }
        }
        state.value = cleaned
    }

    private fun read(): Map<String, Set<String>> = runCatching {
        prefs.getString(Keys.APP_TAGS, null)
            ?.parseJson<Map<String, List<String>>>()
            ?.mapValues { (_, value) -> value.toSet() }
            .orEmpty()
    }.getOrDefault(emptyMap())
}

internal class SharedKindsMemoryPrefs(context: Context) : KindsMemoryPrefs {

    private val prefs = PrefsFile.of(context)

    override fun read(userId: Int, targets: List<BackupTarget>) = buildMap {
        targets.forEach { target ->
            // 坏一片不影响别的片
            runCatching {
                prefs.getString(key(target, userId), null)
                    ?.parseJson<Map<String, List<String>>>()
                    ?.forEach { (name, names) ->
                        // 空数组 = 整行没勾，要留；全是未知类型才丢
                        val groups = names.mapNotNullTo(HashSet()) { n ->
                            BackupGroup.entries.find { it.name == n }
                        }
                        if (names.isEmpty() || groups.isNotEmpty()) put(name, groups)
                    }
            }
        }
    }

    override fun write(userId: Int, target: BackupTarget, values: Map<String, Set<BackupGroup>>) {
        val k = key(target, userId)
        prefs.edit {
            // Set 在 JSON 里没有原生表示，落成数组
            if (values.isEmpty()) remove(k)
            else putString(k, values.mapValues { (_, groups) -> groups.map { it.name } }.toJsonText())
        }
    }

    private fun key(target: BackupTarget, userId: Int) =
        "${Keys.KINDS_MEMORY_PREFIX}${target.name}_$userId"
}

internal class SharedPendingBatchStore(context: Context) : PendingBatchStore {

    private val prefs = PrefsFile.of(context)

    override var json: String
        get() = prefs.getString(Keys.PENDING_BATCH, "").orEmpty()
        set(value) = prefs.edit {
            if (value.isBlank()) {
                remove(Keys.PENDING_BATCH)
            } else {
                putString(Keys.PENDING_BATCH, value)
            }
        }
}
