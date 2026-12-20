package com.cc.libackupnext.data.prefs

import com.cc.libackupnext.data.BackupGroup
import com.cc.libackupnext.data.BackupTarget
import com.cc.libackupnext.data.RemoteRepo
import com.cc.libackupnext.data.SavedRepo
import kotlinx.coroutines.flow.StateFlow

/**
 * 本地配置的四个面。
 *
 * 列表页拿 [ViewPrefs]，仓库网关拿 [RepoPrefs]，备份编排拿 [BackupPrefs]。
 *
 * 四个接口都只有 getter / setter 和少量派生方法，没有业务逻辑 ——
 * 「怎么用这些值」在 usecase 里。
 */

/**
 * 仓库信息里**可以给界面看**的部分：位置、地址、清单。
 *
 * 刻意不含密码和 options：UI 需要显示「当前是哪个仓库」「有哪些已保存仓库」，
 * 但没有任何理由能读到密码。单独一个接口，让 UI 层在类型上就拿不到凭据。
 */
interface RepoDisplay {

    /** 已初始化成功的仓库位置：本地文件系统路径，或逻辑标识 `remote:<id>:<path>`。 */
    val location: String

    /** 已添加过的仓库（本地 / 远程），按 location 去重。 */
    val savedRepos: List<SavedRepo>

    /** 页面展示用的当前仓库地址：远程显示真实地址，业务仍用 [location]。 */
    val currentAddress: String

    /** 指定仓库的最大备份数；`0` 表示不限，找不到也按 0（不清理）。 */
    fun retentionLimitAt(location: String): Int =
        savedRepos.firstOrNull { it.location == location }?.retentionLimit ?: 0

    /**
     * 日志导出用的脱敏地址：远程只留协议和主机，不含凭据。
     *
     * 脱敏规则收在实现里 —— 日志模块只需要一个「能安全写进文件」的字符串，
     * 不该自己判断哪里是密码、哪里是 token。
     */
    val redactedLocation: String
}

/**
 * 仓库位置与凭据。**只有 service 层该拿到它**。
 *
 * 仓库位置和密码由用户决定，产品不代选；这里只负责存取，不做任何默认值推断。
 */
interface RepoPrefs : RepoDisplay {

    val password: String

    /** 透传给 BackendOptions.options 的 JSON；本地仓库是 "{}"。 */
    val options: String

    /** 当前仓库是不是远程的。 */
    val isRemote: Boolean

    /** 已保存的远程服务，按「名称」便捷切换用。 */
    val remoteRepos: List<RemoteRepo>

    fun hasRepository(): Boolean = location.isNotBlank()

    /**
     * 按逻辑标识找远程配置。
     *
     * 有了它，调用方不用自己 `location.startsWith("remote:${repo.id}:")` ——
     * 那个字符串格式是存储细节，不该漏到 service 层。
     */
    fun remoteConfigFor(location: String): RemoteRepo?

    fun save(location: String, password: String, options: String)

    fun setRemoteRepos(repos: List<RemoteRepo>)

    /**
     * 整体替换已保存的仓库清单（导入配置用）。
     */
    fun setSavedRepos(repos: List<SavedRepo>)

    /** 初始化成功：同位置的老记录先删掉，再追加最新的（密码可能改过）。 */
    fun addSavedRepo(record: SavedRepo)

    /** 编辑保存：旧位置和新位置都不能留下重复项。 */
    fun replaceSavedRepo(oldLocation: String, record: SavedRepo)

    /** 只移除应用里的记录（含密码），不动仓库里的备份数据。 */
    fun removeSavedRepo(location: String)

    /** 设置某个已保存仓库的最大备份数；`0` 表示不限。 */
    fun setRetentionLimit(location: String, limit: Int)
}

/**
 * 界面偏好：排序、筛选、外观、更新检查、日志开关。
 *
 * 这些改了只影响「怎么显示」，不影响仓库里有什么 —— 所以 UI 页面可以放心拿到。
 */
interface ViewPrefs {

    var sortType: String
    var sortReverse: Boolean
    var showSystemApps: Boolean

    /** 种子色："system" 跟随系统壁纸，否则是 6 位 RRGGBB。 */
    var colorSeed: String

    /** PaletteStyle 的名字，例如 TonalSpot / Vibrant。 */
    var colorStyle: String

    /** ColorSpec.SpecVersion 的名字：SPEC_2025 / SPEC_2021。 */
    var colorSpec: String

    /** 每次启动应用时查询最新 Release。 */
    var checkUpdateOnLaunch: Boolean

    /** 打开后 DEBUG 级日志也写进文件。 */
    var verboseLog: Boolean
}

/**
 * 恢复之后的附加动作开关。
 *
 * 单独一个接口而不是塞进 [BackupPrefs]：恢复编排只关心这一件事，
 * 不该为了一个开关去依赖「备份怎么做」的整个面。
 */
interface RestorePrefs {

    /**
     * 恢复完文件夹后是否重建媒体索引。
     *
     * 默认关闭：恢复本身已经完成，这一步是额外的扫描（相册 / 播放器才看得见恢复出来的
     * 文件），要不要付这个代价交给用户决定。
     */
    var rescanMediaAfterRestore: Boolean

    /**
     * 恢复应用数据时，是否把 SSAID（设备标识）一起写回系统。
     *
     * 默认关闭：它改的是系统文件、要重启才生效，不该在用户不知情时发生。
     * 备份端不受它影响 —— 备份是只读的，有没有开关都会带上。
     */
    var restoreSsaid: Boolean
}

/**
 * 备份行为与运行期状态：是否备份自身、常亮、图标来源、暂停列表、目录列表。
 *
 * 最大备份数按仓库保存在 `SavedRepo.retentionLimit`。
 */
interface BackupPrefs : RestorePrefs {

    /** 备份时是否把本程序自己的安装包复制到仓库根目录。 */
    var backupSelf: Boolean

    /** 备份 / 恢复期间是否保持屏幕常亮。 */
    var keepScreenOn: Boolean

    /** 是否从仓库里取「没有安装的应用」的图标。 */
    var fetchIconFromRepo: Boolean

    /** 备份目录（绝对路径），默认的几个也在里面；读出来已按字母序排好。 */
    var extraDirs: Set<String>

    /**
     * [extraDirs] 的可观察版本。
     *
     * 界面 collect 它就够了，不要再自己缓存一份 —— 恢复成功后 usecase 会把目录加回来，
     * 缓存的那份不会跟着变。
     */
    val extraDirsFlow: StateFlow<Set<String>>

    /**
     * 记下被 SIGSTOP 暂停的应用（`包名|userId`）。
     *
     * 备份结束会立刻清掉；万一进程被系统杀掉，下次启动据此恢复，
     * 避免应用一直卡在暂停状态（用户看到的就是「应用打不开了」）。
     */
    fun addPausedApp(key: String)
    fun removePausedApp(key: String)
    fun pausedApps(): Set<String>
    fun clearPausedApps()
}

/**
 * 黑名单：排除在列表和备份之外的应用，只按包名记，不分用户。
 *
 * 单独一个接口而不是塞进 [ViewPrefs]：语义比界面偏好重，备份侧也要看它。
 */
interface BlocklistPrefs {

    /** 被排除的包名。改了就发新值，列表据此当场收窄。 */
    val keys: StateFlow<Set<String>>

    /** 批量加入；一次写盘，不按个循环。 */
    fun addAll(packageNames: Collection<String>)

    /**
     * 整体替换（导入配置用）。
     */
    fun replace(packageNames: Set<String>)

    fun remove(packageName: String)

    /** 清空整个黑名单。 */
    fun clear()
}

/**
 * 标签：包名 -> 用户自己起的分类词，只按包名记。
 */
interface AppTagsPrefs {

    /** 包名 -> 标签集合。没有标签的应用不在表里。 */
    val tags: StateFlow<Map<String, Set<String>>>

    /** 整体替换；空集合的包名会被丢掉，表里不留空行。 */
    fun replace(tags: Map<String, Set<String>>)
}

/**
 * 上次备份时的勾选范围，按备份目标分片存，用户维度落在 key 上。
 *
 * 分片是因为各页互不相干：文件页备份一次不该动到应用页的记忆。
 */
interface KindsMemoryPrefs {

    /** 这几个目标上次的勾选（键是包名 / 路径 / 固定 id）。没记过的目标不出现。 */
    fun read(userId: Int, targets: List<BackupTarget>): Map<String, Set<BackupGroup>>

    /** 只覆盖这一个目标，别的目标原样不动。 */
    fun write(userId: Int, target: BackupTarget, values: Map<String, Set<BackupGroup>>)
}

/**
 * 未完成批次（跨应用重启保留）。
 *
 * 单独一个接口而不是塞进 [BackupPrefs]：它是**缓存**不是配置，
 * 语义上是「上次没跑完的活」，将来可能换成数据库或文件，不该和用户设置混在一起。
 */
interface PendingBatchStore {

    /** 未完成批次的 JSON 快照；空串表示没有。 */
    var json: String
}
