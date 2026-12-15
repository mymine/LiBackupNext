package com.cc.libackupnext.ui

import android.app.Application
import android.os.SystemClock
import android.util.Log
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.snapshots.SnapshotStateMap
import androidx.lifecycle.AndroidViewModel
import androidx.lifecycle.viewModelScope
import com.cc.libackupnext.data.AppBackupSummary
import com.cc.libackupnext.data.AppInfo
import com.cc.libackupnext.data.BackupBatchMode
import com.cc.libackupnext.data.BackupGroup
import com.cc.libackupnext.data.BatchItem
import com.cc.libackupnext.data.MediaPath
import com.cc.libackupnext.data.PendingBatch
import com.cc.libackupnext.data.SnapshotKind
import com.cc.libackupnext.data.UserAccount
import com.cc.libackupnext.data.matchesQuery
import com.cc.libackupnext.data.prefs.PendingBatchStore
import com.cc.libackupnext.data.prefs.RepoDisplay
import com.cc.libackupnext.data.prefs.ViewPrefs
import com.cc.libackupnext.service.blocklist.Blocklist
import com.cc.libackupnext.service.browse.LocalVolumes
import com.cc.libackupnext.service.tags.AppTags
import com.cc.libackupnext.service.gateway.BackendErrors
import com.cc.libackupnext.service.gateway.DeviceGateway
import com.cc.libackupnext.service.gateway.RepoReader
import com.cc.libackupnext.service.json.encodePendingBatch
import com.cc.libackupnext.service.json.loadPendingBatch
import com.cc.libackupnext.service.target.TargetListing
import com.cc.libackupnext.ui.util.AppIconStore
import com.cc.libackupnext.util.AppLog
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.async
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.SharingStarted
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.drop
import kotlinx.coroutines.flow.stateIn
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import java.io.File

enum class SortType { NAME, INSTALL_TIME, UPDATE_TIME, BACKUP_TIME }

/**
 * 列表页的状态持有者。
 *
 * 只依赖 [RepoReader]（只读）而不是整个仓库访问面：这里没有任何写操作，
 * 拿不到写能力就不会误写。依赖由 `AppListScreen` 的工厂注入，不再是全局单例。
 */
class MainViewModel(
    application: Application,
    private val reader: RepoReader,
    private val viewPrefs: ViewPrefs,
    private val pendingStore: PendingBatchStore,
    private val repoDisplay: RepoDisplay,
    private val device: DeviceGateway,
    private val blocklist: Blocklist,
    private val appTags: AppTags,
) : AndroidViewModel(application) {

    // ==================== 应用数据 ====================
    private val _allApps = MutableStateFlow<List<AppInfo>>(emptyList())
    val allApps: StateFlow<List<AppInfo>> = _allApps.asStateFlow()

    private val _displayApps = MutableStateFlow<List<AppInfo>>(emptyList())
    val displayApps: StateFlow<List<AppInfo>> = _displayApps.asStateFlow()

    /**
     * 黑名单里的应用，供「管理黑名单」页渲染。
     *
     * 数据源是黑名单本身：卸载后的残留也要能看到，否则永远清不掉。
     */
    private val _blockedApps = MutableStateFlow<List<AppInfo>>(emptyList())
    val blockedApps: StateFlow<List<AppInfo>> = _blockedApps.asStateFlow()

    // ==================== 加载状态 ====================
    private val _isLoading = MutableStateFlow(true)
    val isLoading: StateFlow<Boolean> = _isLoading.asStateFlow()

    /** 下拉刷新中（只驱动顶部指示器，不盖全屏 loading）。 */
    private val _isRefreshing = MutableStateFlow(false)
    val isRefreshing: StateFlow<Boolean> = _isRefreshing.asStateFlow()

    /** 当前 [_allApps] 属于哪个用户，用于切换用户时判断数据是否已就绪。 */
    private val _loadedUserId = MutableStateFlow<Int?>(null)
    val loadedUserId: StateFlow<Int?> = _loadedUserId.asStateFlow()

    private val _loadError = MutableStateFlow<String?>(null)
    val loadError: StateFlow<String?> = _loadError.asStateFlow()

    private var loadJob: Job? = null
    private var sortJob: Job? = null

    // ==================== UI 状态 ====================
    var isSearching = MutableStateFlow(false)
    var searchQuery = MutableStateFlow("")
    var isSortMenuExpanded = MutableStateFlow(false)

    // ==================== 未完成批次 ====================
    /**
     * 中断 / 失败后剩下的待办。放在 ViewModel 里是因为入口在 tab 页的「更多」菜单，
     * 用户会先退出批量页 / 详情页，页面内的 remember 早就没了。
     */
    private val _pendingBatch =
        MutableStateFlow<PendingBatch?>(loadPendingBatch(pendingStore, repoDisplay.location))
    val pendingBatch: StateFlow<PendingBatch?> = _pendingBatch.asStateFlow()

    /** 点「继续未完成」后置 true；目标页面消费后复位。 */
    var resumeRequested = MutableStateFlow(false)

    /**
     * 写盘用 apply()（异步），不阻塞备份线程；每成功一项都写，
     * 中途被系统杀掉也不会丢掉已完成的项，重启后不会又备份一遍。
     */
    private fun persistPending(batch: PendingBatch?) {
        pendingStore.json = batch?.let { encodePendingBatch(it, repoDisplay.location) }.orEmpty()
    }

    /** 发起新操作：覆盖旧待办（同时换新的 operationId）。 */
    fun setPending(batch: PendingBatch) {
        _pendingBatch.value = batch
        persistPending(batch)
        resumeRequested.value = false
    }

    /** 每成功一项就划掉一项；全跑完自动清空。 */
    fun updatePendingItems(items: List<BatchItem>) {
        val next = if (items.isEmpty()) null else _pendingBatch.value?.copy(items = items)
        _pendingBatch.value = next
        persistPending(next)
    }

    /** 放弃未完成的内容。 */
    fun clearPending() {
        _pendingBatch.value = null
        pendingStore.json = ""
        resumeRequested.value = false
    }

    var sortType = MutableStateFlow(loadSortType())
    var isReverse = MutableStateFlow(viewPrefs.sortReverse)
    var showSystemApps = MutableStateFlow(viewPrefs.showSystemApps)

    /**
     * 批量页排序菜单的「置顶不同版本」：打开后把「备份时的版本 ≠ 当前安装的版本」
     * 的应用排到最前面，方便一眼找出备份过之后又更新过的。
     */
    var pinDifferentVersions = MutableStateFlow(false)

    // ==================== 标签 ====================
    /** 包名 -> 标签。列表、详情页、批量页的编辑弹窗共用这一份。 */
    val tagMap: StateFlow<Map<String, Set<String>>> get() = appTags.map

    /**
     * 当前生效的标签筛选条件：**同时具备**这些标签的应用才显示。空集 = 不过滤。
     */
    var tagFilter = MutableStateFlow<Set<String>>(emptySet())

    /**
     * 当前列表里出现过的标签 -> 命中应用数。
     *
     * 筛选用它而不是全量标签库：一个标签只挂在已卸载的应用上时，列出来只会得到 0 个结果。
     * 编辑弹窗才用全量库（`allTags()`）—— 那种标签还要能复用。
     */
    val tagCounts: StateFlow<Map<String, Int>> = combine(
        _allApps, blocklist.keys, showSystemApps, appTags.map
    ) { apps, blocked, system, _ ->
        val counts = HashMap<String, Int>()
        apps.asSequence()
            .filter { system || !it.isSystem }
            .filter { it.packageName !in blocked }
            .forEach { app ->
                appTags.tagsOf(app.packageName).forEach { tag ->
                    counts[tag] = (counts[tag] ?: 0) + 1
                }
            }
        counts
    }.stateIn(viewModelScope, SharingStarted.Eagerly, emptyMap())

    /** 标签库里的全部标签（编辑弹窗用），已按拼音序排好。 */
    fun allTags(): List<String> = appTags.allTags()

    /** 标签 -> 有多少应用在用，编辑弹窗建议 chip 上的小数字。 */
    fun tagUsage(): Map<String, Int> = appTags.usageCounts()

    /** 设 / 清标签筛选条件。 */
    fun setTagFilter(tags: Set<String>) {
        if (tagFilter.value == tags) return
        tagFilter.value = tags
        applyFiltersAndSort()
    }

    /** 这批应用的标签整体换成 [tags]（覆盖写）。 */
    fun setTags(packages: Collection<String>, tags: Set<String>) {
        appTags.set(packages, tags)
    }

    /** 同时具备 [tags] 的应用有多少个（筛选弹窗底部的实时数字）。 */
    fun countForTags(tags: Set<String>): Int {
        if (tags.isEmpty()) return 0
        val blocked = blocklist.keys.value
        val system = showSystemApps.value
        return _allApps.value.count { app ->
            (system || !app.isSystem) &&
                    app.packageName !in blocked &&
                    tags.all { it in appTags.tagsOf(app.packageName) }
        }
    }

    // ==================== 用户列表 ====================
    private val _users = MutableStateFlow<List<UserAccount>>(emptyList())
    val users: StateFlow<List<UserAccount>> = _users.asStateFlow()

    var currentUserId = MutableStateFlow(0)

    // ==================== 系统数据条数 ====================
    /**
     * Wi-Fi / 联系人 / 通话记录各有多少条，「其他」页的副标题用。
     * 由 root 进程查（它才读得到 provider），读不到的类型不在 map 里。
     */
    private val _systemDataCounts = MutableStateFlow<Map<SnapshotKind, Int>>(emptyMap())
    val systemDataCounts: StateFlow<Map<SnapshotKind, Int>> = _systemDataCounts.asStateFlow()

    // ==================== 滚动触发器 ====================
    private val _scrollToTopTrigger = MutableStateFlow(0)
    val scrollToTopTrigger: StateFlow<Int> = _scrollToTopTrigger.asStateFlow()

    fun requestScrollToTop() {
        _scrollToTopTrigger.update { it + 1 }
    }

    // ==================== 前台刷新 ====================
    /** 上次「回前台刷新」的时间（elapsedRealtime），用来节流。 */
    private var lastForegroundRefreshAt = 0L

    /** 文件页的刷新信号：值变了就让列表重新判断哪些目录还在硬盘上。 */
    private val _dirRefreshTick = MutableStateFlow(0)
    val dirRefreshTick: StateFlow<Int> = _dirRefreshTick.asStateFlow()

    /**
     * 回到前台统一刷一遍：应用列表 / 目录存在性 / 「其他」页条数。
     */
    fun refreshOnForeground() {
        val now = SystemClock.elapsedRealtime()
        if (now - lastForegroundRefreshAt < FOREGROUND_SKIP_INTERVAL_MS) return
        lastForegroundRefreshAt = now

        refreshApps()
        refreshDirs()
        refreshSystemData()
    }

    /** 应用列表：这期间可能装了新应用、卸了旧应用。 */
    private fun refreshApps() {
        // 已经有一次加载在跑（冷启动那次），别重复发一轮 IPC
        if (loadJob?.isActive == true) return

        val needsLoad = _allApps.value.isEmpty() || _loadError.value != null
        loadList(scrollToTop = false, silent = !needsLoad)
    }

    /** 文件页的目录存在性：tick 变了，列表就重新判断哪些目录还在硬盘上。 */
    fun refreshDirs() {
        _dirRefreshTick.update { it + 1 }
    }

    // ==================== 目录存在性 ====================

    /**
     * 普通进程判不准的目录存在性：物理路径 -> 是否存在。
     *
     * 主进程只看得见卷（自己用户的空间、SD 卡）里的目录，别的用户的空间和根目录下的
     * 系统目录只能由 root 判（[DeviceGateway.existingDirs]）。表里没有 = 还没探到，
     * [dirExists] 按「存在」处理 —— 灰是「确认没了」的强信号，不能因为一次没探到就把整页行刷成灰的。
     */
    private val _dirExistsMap = MutableStateFlow<Map<String, Boolean>>(emptyMap())
    val dirExistsMap: StateFlow<Map<String, Boolean>> = _dirExistsMap.asStateFlow()

    /**
     * 这个目录现在还在不在。传可见路径（`/storage/emulated/<n>/…`）或 SD 卡路径。
     *
     * 自己用户的空间和 SD 卡普通进程同步就能判准，不用等 IPC；别的用户、以及
     * 根目录下的系统目录才查 root 探到的缓存。
     */
    fun dirExists(path: String): Boolean {
        val owner = MediaPath.userOf(path)
        if (owner == null || owner == MediaPath.PRIMARY_USER_ID) {
            // 根目录下的 /data、/system …：普通进程读不到，File.isDirectory 一律 false，
            // 只能按 root 的结论算；还没探到就按「存在」处理
            if (LocalVolumes.needsRootStat(path)) return _dirExistsMap.value[path] ?: true
            return File(path).isDirectory
        }
        return _dirExistsMap.value[MediaPath.physical(path)] ?: true
    }

    /**
     * 探一批目录（传可见路径）。
     *
     * 只问普通进程看不准的路径：别的用户的空间、根目录下的系统目录；
     * 同一个路径重复调用无副作用 —— 界面按「候选路径集合」触发即可。
     */
    fun probeDirs(paths: Collection<String>) {
        val probes = paths
            .filter { path ->
                val owner = MediaPath.userOf(path)
                if (owner != null) owner != MediaPath.PRIMARY_USER_ID
                else LocalVolumes.needsRootStat(path)
            }
            .map { MediaPath.physical(it) }
            .distinct()
        if (probes.isEmpty()) return

        viewModelScope.launch {
            device.existingDirs(probes)
                .onSuccess { existing ->
                    // 合并而不是整体替换：详情页和列表页可能各探一批，谁也覆盖不了谁
                    _dirExistsMap.update { current ->
                        current + probes.associateWith { it in existing }
                    }
                }
                .onFailure { AppLog.w(TAG, "探测目录存在性失败", it) }
        }
    }

    /** 「其他」页条数：这几个数是别的应用随时会改的，不能只信进应用时那次。 */
    fun refreshSystemData() {
        viewModelScope.launch {
            _systemDataCounts.value = reader.systemDataCounts()
        }
    }

    // ==================== 仓库概况版本号 ====================
    // 声明在 init 之前：loadList() 在 init 里就会同步递增它
    private val _backupRevision = MutableStateFlow(0)

    /** 仓库概况版本号：写完成 / 重读概况时 +1，详情页据此重读快照列表。 */
    val backupRevision: StateFlow<Int> = _backupRevision.asStateFlow()

    // ==================== init ====================
    init {
        // 用户列表和「其他」页条数：和列表数据无关，进来就取
        loadUsers()
        refreshSystemData()
        loadList()

        // allApps 必须和 currentUserId 一致：这个不变量由持有两者的 ViewModel 守，界面只管写
        // currentUserId（漏转发就出现「切了用户还是旧列表」）。已加载过的不重查，来回切省一次 IPC。
        viewModelScope.launch {
            currentUserId.drop(1).collect { userId ->
                if (_loadedUserId.value != userId) loadList()
            }
        }

        // 黑名单变了：两份列表一起重算。drop(1) 跳过初始值，那份由 publishApps 发
        viewModelScope.launch {
            blocklist.keys.drop(1).collect { blocked ->
                _blockedApps.value = withContext(Dispatchers.Default) {
                    computeBlocked(_allApps.value, blocked)
                }
                applyFiltersAndSort()
            }
        }

        // 标签变了：列表要重算（可能正按标签筛选，改完标签结果就不同了）。
        // 详情页 / 批量页读的是同一个 flow，不用各自再订阅一遍。
        // 不回顶部：用户是在详情页里改标签，退回来要能接着看原来那一行。
        viewModelScope.launch {
            appTags.map.drop(1).collect { applyFiltersAndSort(scrollToTop = false) }
        }

        // 正在筛选的标签消失了（带它的应用全被卸载 / 全被拉黑）：从条件里摘掉。
        // 否则用户只看到一个永远空着的列表，还不知道为什么。
        viewModelScope.launch {
            tagCounts.collect { counts ->
                val current = tagFilter.value
                if (current.isEmpty()) return@collect
                val alive = current.filterTo(HashSet()) { it in counts }
                if (alive.size != current.size) setTagFilter(alive)
            }
        }
    }

    // ==================== 用户 ====================
    fun loadUsers() {
        viewModelScope.launch {
            val list = withContext(Dispatchers.IO) {
                try {
                    device.getUsers()
                } catch (t: Throwable) {
                    AppLog.e(TAG, "loadUsers failed", t)
                    emptyList()
                }
            }
            _users.value = list
        }
    }

    /**
     * 批量页的勾选状态：包名 -> 勾选的类型。
     *
     * 按「页签 + 模式」分开存。应用页和文件页勾的完全不是一回事，
     * 共用一个 map 会互相污染 —— 典型表现是先开「新建应用备份」（默认全选并置位
     * 「已初始化」），再开「新建文件备份」时一个都不勾。
     *
     * 放在 ViewModel 里，进出详情页不会丢。
     */
    private val batchSelections =
        mutableMapOf<Pair<HomeTab, BackupBatchMode>, SnapshotStateMap<String, Set<BackupGroup>>>()

    fun batchSelection(
        tab: HomeTab,
        mode: BackupBatchMode
    ): SnapshotStateMap<String, Set<BackupGroup>> =
        batchSelections.getOrPut(tab to mode) { mutableStateMapOf() }

    /**
     * 默认勾选只做一次：每个「页签 + 模式」各一次。
     *
     * 用户手动取消后，再进同一个页面不会又被全选。
     */
    private val batchSelectionInitialized = mutableSetOf<Pair<HomeTab, BackupBatchMode>>()

    fun isBatchSelectionInitialized(tab: HomeTab, mode: BackupBatchMode): Boolean =
        (tab to mode) in batchSelectionInitialized

    fun markBatchSelectionInitialized(tab: HomeTab, mode: BackupBatchMode) {
        batchSelectionInitialized += tab to mode
    }

    /** 从详情页选中某条备份返回管理页时，只勾这一个应用（消费一次就清掉）。 */
    var pendingSingleSelection: Pair<String, Set<BackupGroup>>? = null

    /** 批量页上次的备份概况缓存：返回页面时先拿它渲染，列表不会先空一帧。 */
    var batchOverviewCache: Map<String, com.cc.libackupnext.data.AppBackupSummary> = emptyMap()

    /** 包名 -> 用户在详情页里明确选中的那条备份；管理页展示它的时间和备注。 */
    val selectedEntries = androidx.compose.runtime.mutableStateMapOf<String, com.cc.libackupnext.data.BackupEntry>()

    // ==================== 应用 ====================
    /**
     * 读取列表。
     *
     * @param scrollToTop 读完后回到列表顶部
     * @param fromPullRefresh 下拉刷新：只用顶部指示器，不盖全屏 loading
     * @param silent 静默刷新：不碰 loading / 错误状态，数据没变时连列表都不重组（回前台用）
     */
    fun loadList(
        scrollToTop: Boolean = true,
        fromPullRefresh: Boolean = false,
        silent: Boolean = false
    ) {
        val userId = currentUserId.value
        loadJob?.cancel()
        // 先通知详情页重读快照，和概况刷新并行（loadList 里要查已装应用，很慢）
        _backupRevision.update { it + 1 }
        loadJob = viewModelScope.launch {
            if (!silent) {
                _loadError.value = null
                // 下拉刷新只用顶部指示器，不要盖住列表的全屏 loading
                _isLoading.value = !fromPullRefresh
                _isRefreshing.value = fromPullRefresh
            }
            // 下拉刷新是用户主动要最新数据：清掉图标失败记录（快照本来就是实时读的）
            if (fromPullRefresh) {
                AppIconStore.invalidateMissing()
            }

            try {
                // 已装应用和仓库里的备份同时查，省一次等待
                val installedDeferred = async(Dispatchers.IO) {
                    device.getInstalledApps(userId)
                }
                // 备份概况只查一次：既用来补「只在备份里」的应用，也用来算备份数
                val overviewDeferred = async(Dispatchers.IO) {
                    reader.repoOverview()
                }

                // 冷重启时先渲染已装应用，再获取快照中的数据。 静默、下拉刷新则和快照中的数据一块写入
                val installed = installedDeferred.await()
                Log.d(TAG, "loadApps: userId=$userId, count=${installed.size}, silent=$silent")
                if (userId != currentUserId.value) return@launch

                if (!silent) {
                    if (!fromPullRefresh) {
                        _allApps.value = installed
                        publishApps(installed)
                        if (scrollToTop) requestScrollToTop()
                    }
                    _loadedUserId.value = userId
                }

                val overviewResult = overviewDeferred.await()
                overviewResult.onFailure { t ->
                    if (BackendErrors.isConnectionLost(t)) {
                        AppLog.toastOnMain(
                            t.message ?: BackendErrors.REMOTE_INTERRUPTED_MESSAGE,
                            longToast = true
                        )
                    }
                }
                val overview = overviewResult.getOrElse { emptyList() }

                // 概况读到了就说明仓库连得通：顺手把索引读进内存。恢复要按包内偏移随机
                // 取块，必须先把**全部**索引读进来（实测 1.6 秒），否则那 1.6 秒就落在
                // 「点了恢复、进度条动之前」。失败忽略 —— 真恢复时会自己读一遍，只是慢点。
                if (overviewResult.isSuccess) {
                    viewModelScope.launch { runCatching { reader.warmUp() } }
                }
                val installedNames = installed.mapTo(HashSet()) { it.packageName }
                val merged = installed + reader.backupApps(userId, overview)
                    .filter { it.packageName !in installedNames }
                if (userId != currentUserId.value) return@launch

                if (silent) {
                    _loadedUserId.value = userId
                    // 只有当列表不一样的情况下才更新
                    if (merged != _allApps.value) {
                        _allApps.value = merged
                        publishApps(merged)
                    }
                    // 列表里要显示「x个备份」，顺便给「备份时间」排序准备数据
                    loadBackupSummaries(merged, overview)
                    return@launch
                }

                _allApps.value = merged
                publishApps(merged)

                // 列表里要显示「x个备份」，顺便给「备份时间」排序准备数据
                loadBackupSummaries(merged, overview)
            } catch (t: CancellationException) {
                // 被新的加载任务取代，正常流程
                throw t
            } catch (t: Throwable) {
                AppLog.e(TAG, "loadApps failed", t)
                // 静默刷新失败就保持原样，不弹错误页
                if (isActive && !silent) _loadError.value = t.message ?: "读取应用列表失败"
            } finally {
                // 被新的加载任务取代时不要覆盖它刚设置的 loading 状态
                if (isActive && !silent) {
                    _isLoading.value = false
                    _isRefreshing.value = false
                }
            }
        }
    }

    /** 下拉刷新：保留滚动位置，只用顶部指示器。 */
    fun refresh() = loadList(scrollToTop = false, fromPullRefresh = true)

    // ==================== 备份概况 ====================

    private val _backupSummaries = MutableStateFlow<Map<String, AppBackupSummary>>(emptyMap())

    /** 包名 -> 备份概况（备份次数 / 最近一次备份时间），列表里显示「x个备份」用。 */
    val backupSummaries: StateFlow<Map<String, AppBackupSummary>> = _backupSummaries

    private val _backedUpDirs = MutableStateFlow<Set<String>>(emptySet())

    /**
     * 仓库里有备份的目录（绝对路径）。
     *
     * 文件页的数据源是「备份目标」和「仓库里有备份的目录」的并集：移除一个文件夹只是让它退出备份目标，
     * 备份还在，这一行必须继续列出来（划线置灰），否则再也找不到恢复入口。
     */
    val backedUpDirs: StateFlow<Set<String>> = _backedUpDirs.asStateFlow()
    private suspend fun loadBackupSummaries(
        apps: List<AppInfo>,
        overview: List<com.cc.libackupnext.data.RepoOverview>? = null
    ) {
        val names = apps.associate { it.packageName to it.name }
        val summaries = if (overview != null) {
            runCatching { reader.backupOverview(names, overview) }
                .getOrDefault(emptyList())
        } else {
            reader.backupOverviewResult(names).onFailure { t ->
                if (BackendErrors.isConnectionLost(t)) {
                    AppLog.toastOnMain(
                        t.message ?: BackendErrors.REMOTE_INTERRUPTED_MESSAGE,
                        longToast = true
                    )
                }
            }.getOrElse { emptyList() }
        }.associateBy { it.packageName }

        if (summaries != _backupSummaries.value) {
            _backupSummaries.value = summaries
            // 正在按备份时间排序时，数据到了要重排一次
            if (sortType.value == SortType.BACKUP_TIME) {
                _displayApps.value =
                    withContext(Dispatchers.Default) { computeDisplay(_allApps.value) }
            }
        }
        // 「哪些 key 是目录」的判据在 service 层，界面只拿结果。
        // 目录的备份列表跨用户共享，所以这里和当前用户无关 —— 展开发生在列行的时候
        _backedUpDirs.value = TargetListing.backedUpDirs(summaries)
    }

    /**
     * 备份 / 覆盖之后刷新：只重读备份概况，不重新查询已安装应用。
     *
     * 重新 loadApps 会把 300+ 个应用的包名、名称、版本全量走一遍 IPC，
     * 而备份并不会改变「装了哪些应用」，没必要付这个成本。
     */
    fun refreshBackupInfo() {
        // 写操作已完成：立刻通知详情页重读快照，不等概况刷新
        _backupRevision.update { it + 1 }
        viewModelScope.launch {
            loadBackupSummaries(_allApps.value)
            _displayApps.value = withContext(Dispatchers.Default) { computeDisplay(_allApps.value) }
        }
    }

    // ==================== 过滤 / 搜索 / 排序 ====================
    /**
     * 按当前的排序 / 筛选 / 搜索条件重算列表。
     *
     * @param scrollToTop 重算后回到顶部。视图参数变了（排序、筛选、搜索）传 true —— 用户
     *   刚改了条件，要他从新列表的开头看起；数据自己变了（标签被编辑）传 false ——
     *   列表成员通常没变，变了也由 LazyColumn 的稳定 key 保住位置，主动抹掉位置只会
     *   让用户从详情页退回来时找不到刚才那一行。
     */
    fun applyFiltersAndSort(scrollToTop: Boolean = true) {
        persistSortOptions()
        sortJob?.cancel()
        sortJob = viewModelScope.launch {
            val filtered = withContext(Dispatchers.Default) { computeDisplay(_allApps.value) }
            _displayApps.value = filtered
            if (scrollToTop) requestScrollToTop()
        }
    }

    /** 记住排序按钮的勾选情况。 */
    private fun persistSortOptions() {
        viewPrefs.sortType = sortType.value.name
        viewPrefs.sortReverse = isReverse.value
        viewPrefs.showSystemApps = showSystemApps.value
    }

    private fun computeDisplay(source: List<AppInfo>): List<AppInfo> {
        var list = source

        if (!showSystemApps.value) {
            list = list.filter { !it.isSystem }
        }

        // 黑名单：应用页、新建备份、管理备份三处共用这个列表，过滤一次全生效
        val blocked = blocklist.keys.value
        if (blocked.isNotEmpty()) {
            list = list.filterNot { it.packageName in blocked }
        }

        // 标签筛选放在搜索**之前**：搜索只搜过滤后的内容，这是要的语义。
        // 也在黑名单之后 —— 被拉黑的应用不该因为带着标签又冒出来。
        val tags = tagFilter.value
        if (tags.isNotEmpty()) {
            list = list.filter { app -> tags.all { it in appTags.tagsOf(app.packageName) } }
        }

        val query = searchQuery.value
        if (query.isNotBlank()) {
            list = list.filter { it.matchesQuery(query) }
        }

        list = when (sortType.value) {
            SortType.NAME -> list.sortedBy { it.name.lowercase() }
            SortType.INSTALL_TIME -> list.sortedByDescending { it.installTime }
            SortType.UPDATE_TIME -> list.sortedByDescending { it.updateTime }
            SortType.BACKUP_TIME -> list.sortedByDescending {
                _backupSummaries.value[it.packageName]?.latest?.time ?: 0L
            }
        }
        if (isReverse.value) list = list.asReversed()

        return list
    }

    /**
     * 黑名单页的行：以黑名单为数据源，找不到已装应用就用包名兜底。
     */
    private fun computeBlocked(source: List<AppInfo>, blocked: Set<String>): List<AppInfo> {
        if (blocked.isEmpty()) return emptyList()
        val byPackage = source.associateBy { it.packageName }
        return blocked.map { packageName ->
            byPackage[packageName] ?: AppInfo(
                name = packageName,
                packageName = packageName,
                onlyInBackup = true
            )
        }.sortedBy { it.name.lowercase() }
    }

    /** 应用列表和黑名单页同时更新，避免两份数据短暂对不上。 */
    private suspend fun publishApps(source: List<AppInfo>) {
        val blocked = blocklist.keys.value
        val pair = withContext(Dispatchers.Default) {
            computeDisplay(source) to computeBlocked(source, blocked)
        }
        _displayApps.value = pair.first
        _blockedApps.value = pair.second
    }

    // ==================== 搜索操作 ====================
    fun updateSearchQuery(query: String) {
        searchQuery.value = query
        applyFiltersAndSort()
    }

    fun toggleSearch() {
        isSearching.value = !isSearching.value
        if (!isSearching.value) {
            searchQuery.value = ""
            applyFiltersAndSort()
        }
    }

    companion object {
        private const val TAG = "MainViewModel"

        /** 距上次加载不足这个时间就不再做前台刷新（进页面那一下的 ON_RESUME）。 */
        private const val FOREGROUND_SKIP_INTERVAL_MS = 1_000L
    }

    /** 排序方式从配置读；读不到（旧版本存了别的名字）回落到按名称。 */
    private fun loadSortType(): SortType =
        runCatching { SortType.valueOf(viewPrefs.sortType) }.getOrDefault(SortType.NAME)
}
