package com.cc.libackupnext.service.profile

import android.content.Context
import android.net.Uri
import com.cc.libackupnext.BuildConfig
import com.cc.libackupnext.data.RemoteRepo
import com.cc.libackupnext.data.SavedRepo
import com.cc.libackupnext.data.json.ProfileDto
import com.cc.libackupnext.data.json.ProfileRepoDto
import com.cc.libackupnext.data.json.ProfileSettingsDto
import com.cc.libackupnext.data.prefs.AppTagsPrefs
import com.cc.libackupnext.data.prefs.BackupPrefs
import com.cc.libackupnext.data.prefs.BlocklistPrefs
import com.cc.libackupnext.data.prefs.RepoPrefs
import com.cc.libackupnext.data.prefs.ViewPrefs
import com.cc.libackupnext.data.protocol.LocalProtocol
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.text.SimpleDateFormat
import java.util.Date
import java.util.Locale

/** 导出文件的名字与类型：和日志导出同一套写法，只是内容是可读的 JSON。 */
object ProfileFiles {

    const val MIME_TYPE = "application/json"

    /** `LiBackupNext-config-20251210004003.json` */
    fun suggestedFileName(): String =
        "LiBackupNext-config-" +
                SimpleDateFormat("yyyyMMddHHmmss", Locale.US).format(Date()) + ".json"
}

/** 读取结果：要么是解出来的配置，要么是失败原因。 */
sealed interface ProfileRead {

    data class Ok(val profile: ProfileDto) : ProfileRead

    data class Failed(val error: ProfileError) : ProfileRead
}

/**
 * 配置的导出与恢复。
 *
 * 恢复是**覆盖**：标签、黑名单、设置全部整体替换。
 */
interface ProfileTransfer {

    /** 把当前配置用 [password] 加密后写到用户选定的 [uri]。 */
    suspend fun export(uri: Uri, password: CharArray): Result<Unit>

    /** 解密并解析用户选定的文件；不写任何数据。 */
    suspend fun read(uri: Uri, password: CharArray): ProfileRead

    /** 覆盖写入。调用方负责在成功后同步主题 / 列表 / 日志级别。 */
    suspend fun apply(profile: ProfileDto): Result<Unit>
}

/**
 * SharedPreferences 实现。
 *
 * 直接依赖两个 prefs 接口（service -> data，符合分层）：它们的 `replace` 就是
 * 「整体替换」，不需要在 service 层再包一层 `AppTags` / `Blocklist`，
 * 也就不会为了这个功能把存储接口对外暴露出去。
 */
class PrefsProfileTransfer(
    private val context: Context,
    private val appTagsPrefs: AppTagsPrefs,
    private val blocklistPrefs: BlocklistPrefs,
    private val viewPrefs: ViewPrefs,
    private val backupPrefs: BackupPrefs,
    private val repoPrefs: RepoPrefs
) : ProfileTransfer {

    override suspend fun export(uri: Uri, password: CharArray): Result<Unit> = runCatching {
        withContext(Dispatchers.IO) {
            val profile = ProfileDto(
                schema = BuildConfig.VERSION_CODE,
                exportedAt = isoNow(),
                tags = appTagsPrefs.tags.value,
                blocklist = blocklistPrefs.keys.value,
                settings = readSettings(),
                repos = repoPrefs.savedRepos.map { it.toProfileDto() }
            )
            // 整份加密：明文只在内存里存在一下，落盘的是信封 + 密文
            val bytes = ProfileCipher.encrypt(ProfileCodec.encode(profile), password)
                .toByteArray(Charsets.UTF_8)
            val output = context.contentResolver.openOutputStream(uri, "w")
                ?: error("系统没有返回可写的输出流")
            output.use { it.write(bytes) }
        }
    }

    override suspend fun read(uri: Uri, password: CharArray): ProfileRead =
        withContext(Dispatchers.IO) {
            val text = runCatching {
                val input = context.contentResolver.openInputStream(uri)
                    ?: error("无法读取该文件")
                input.use { it.readBytes().toString(Charsets.UTF_8) }
            }.getOrElse { return@withContext ProfileRead.Failed(ProfileError.UNREADABLE) }

            val plaintext = when (val decrypted = ProfileCipher.decrypt(text, password)) {
                is ProfileDecrypt.Failed -> return@withContext ProfileRead.Failed(decrypted.error)
                is ProfileDecrypt.Ok -> decrypted.plaintext
            }

            when (val decoded = ProfileCodec.decode(plaintext, BuildConfig.VERSION_CODE)) {
                is ProfileDecode.Failed -> ProfileRead.Failed(decoded.error)
                is ProfileDecode.Ok -> ProfileRead.Ok(decoded.profile)
            }
        }

    override suspend fun apply(profile: ProfileDto): Result<Unit> = runCatching {
        withContext(Dispatchers.IO) {
            // 两个 replace 都是一次写盘、一次发值：不会先清空再涨回来
            appTagsPrefs.replace(profile.tags)
            blocklistPrefs.replace(profile.blocklist)
            writeSettings(profile.settings)

            val legacy = profile.settings.retentionLimit
            val restored = profile.repos.map { it.toSavedRepo(legacy) }
            repoPrefs.setSavedRepos(restored)
            repoPrefs.setRemoteRepos(restored.mapNotNull { it.remote })
        }
    }

    private fun readSettings() = ProfileSettingsDto(
        sortType = viewPrefs.sortType,
        sortReverse = viewPrefs.sortReverse,
        showSystemApps = viewPrefs.showSystemApps,
        colorSeed = viewPrefs.colorSeed,
        colorStyle = viewPrefs.colorStyle,
        colorSpec = viewPrefs.colorSpec,
        backupSelf = backupPrefs.backupSelf,
        keepScreenOn = backupPrefs.keepScreenOn,
        // 旧版全局字段，新版本按仓库保存
        retentionLimit = 0,
        fetchIconFromRepo = backupPrefs.fetchIconFromRepo,
        restoreSsaid = backupPrefs.restoreSsaid,
        rescanMediaAfterRestore = backupPrefs.rescanMediaAfterRestore,
        checkUpdateOnLaunch = viewPrefs.checkUpdateOnLaunch,
        verboseLog = viewPrefs.verboseLog
    )

    private fun writeSettings(settings: ProfileSettingsDto) {
        viewPrefs.sortType = settings.sortType
        viewPrefs.sortReverse = settings.sortReverse
        viewPrefs.showSystemApps = settings.showSystemApps
        viewPrefs.colorSeed = settings.colorSeed
        viewPrefs.colorStyle = settings.colorStyle
        viewPrefs.colorSpec = settings.colorSpec
        viewPrefs.checkUpdateOnLaunch = settings.checkUpdateOnLaunch
        viewPrefs.verboseLog = settings.verboseLog

        backupPrefs.backupSelf = settings.backupSelf
        backupPrefs.keepScreenOn = settings.keepScreenOn
        backupPrefs.fetchIconFromRepo = settings.fetchIconFromRepo
        backupPrefs.restoreSsaid = settings.restoreSsaid
        backupPrefs.rescanMediaAfterRestore = settings.rescanMediaAfterRestore
    }

    private fun isoNow(): String =
        SimpleDateFormat("yyyy-MM-dd'T'HH:mm:ssXXX", Locale.US).format(Date())
}

// ==================== 仓库清单 <-> DTO ====================

private fun SavedRepo.toProfileDto(): ProfileRepoDto {
    val form = remote ?: RemoteRepo(
        id = id,
        name = name,
        protocolKey = LocalProtocol.key,
        path = location
    )
    return ProfileRepoDto(
        id = id,
        name = name,
        protocol = form.protocolKey,
        path = form.path,
        values = form.values,
        password = password,
        retentionLimit = retentionLimit
    )
}

private fun ProfileRepoDto.form(): RemoteRepo =
    RemoteRepo(id = id, name = name, protocolKey = protocol, path = path, values = values)

private fun ProfileRepoDto.toSavedRepo(legacyLimit: Int): SavedRepo {
    val form = form()
    return SavedRepo(
        id = id,
        name = name.ifBlank { form.protocol.label },
        location = form.location,
        password = password,
        remote = form.takeIf { !it.protocol.isLocal },
        retentionLimit = retentionLimit ?: legacyLimit
    )
}
