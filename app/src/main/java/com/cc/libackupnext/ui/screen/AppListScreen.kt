package com.cc.libackupnext.ui.screen

import android.app.Application
import androidx.activity.compose.BackHandler
import androidx.compose.animation.AnimatedContent
import androidx.compose.animation.AnimatedVisibility
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.pager.HorizontalPager
import androidx.compose.foundation.pager.rememberPagerState
import androidx.compose.material3.ContainedLoadingIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.input.nestedscroll.NestedScrollConnection
import androidx.compose.ui.input.nestedscroll.NestedScrollSource
import androidx.compose.ui.input.nestedscroll.nestedScroll
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.ViewModelProvider.AndroidViewModelFactory.Companion.APPLICATION_KEY
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.viewmodel.compose.viewModel
import androidx.lifecycle.viewmodel.initializer
import androidx.lifecycle.viewmodel.viewModelFactory
import com.cc.libackupnext.data.AppInfo
import com.cc.libackupnext.data.BackupBatchMode
import com.cc.libackupnext.data.BackupTarget
import com.cc.libackupnext.data.BatchOrigin
import com.cc.libackupnext.data.FolderPickerLauncher
import com.cc.libackupnext.data.MediaPath
import com.cc.libackupnext.service.target.TargetListing
import com.cc.libackupnext.ui.AppBottomBar
import com.cc.libackupnext.ui.AppTopBar
import com.cc.libackupnext.ui.HomeTab
import com.cc.libackupnext.ui.MainViewModel
import com.cc.libackupnext.ui.SortMenuExtra
import com.cc.libackupnext.ui.component.countText
import com.cc.libackupnext.ui.di.LocalAppTags
import com.cc.libackupnext.ui.di.LocalBackupTargets
import com.cc.libackupnext.ui.di.LocalBlocklist
import com.cc.libackupnext.ui.di.LocalDeviceGateway
import com.cc.libackupnext.ui.di.LocalPendingBatchStore
import com.cc.libackupnext.ui.di.LocalRepoDisplay
import com.cc.libackupnext.ui.di.LocalRepoReader
import com.cc.libackupnext.ui.di.LocalViewPrefs
import com.cc.libackupnext.ui.dialog.PendingRetryDialog
import com.cc.libackupnext.ui.dialog.TagFilterDialog
import com.cc.libackupnext.ui.theme.BottomBarEnter
import com.cc.libackupnext.ui.theme.BottomBarExit
import com.cc.libackupnext.ui.theme.TabScrollSpec
import com.cc.libackupnext.ui.theme.pageTransitionSpec
import com.cc.libackupnext.ui.util.sortTimeLabel
import com.cc.libackupnext.util.AppLog
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlin.math.abs
import kotlin.math.roundToInt

/**
 * nestedScroll 里「往下滑列表」的方向系数：内容向下滚（手指向上滑）时 available.y 为负。
 * 若设备上底栏的显隐方向相反，只改这一个数（1f / -1f）。
 */
private const val SCROLL_DOWN_SIGN = -1f

/**
 * 列表页 ViewModel 的工厂：把只读仓库接口注入进去。
 */
@Composable
private fun appListViewModel(): MainViewModel {
    val reader = LocalRepoReader.current
    val viewPrefs = LocalViewPrefs.current
    val pendingBatch = LocalPendingBatchStore.current
    val repoDisplay = LocalRepoDisplay.current
    val device = LocalDeviceGateway.current
    val blocklist = LocalBlocklist.current
    val appTags = LocalAppTags.current
    return viewModel(
        factory = viewModelFactory {
            initializer {
                val application = this[APPLICATION_KEY] as Application
                MainViewModel(
                    application, reader, viewPrefs, pendingBatch, repoDisplay, device,
                    blocklist, appTags
                )
            }
        }
    )
}

@OptIn(ExperimentalMaterial3Api::class, ExperimentalMaterial3ExpressiveApi::class)
@Composable
fun AppListScreen(
    viewModel: MainViewModel = appListViewModel(),
    /** 崩溃续命后重建时直接落到设置 tab，保证导出日志立刻可达。 */
    initialTab: HomeTab = HomeTab.APPS,
    /** 打开通用文件夹选择弹窗（窗口由 MainActivity 顶层持有）。 */
    onOpenFolderPicker: (FolderPickerLauncher) -> Unit = {}
) {
    // 本地配置：仓库信息（不含密码）、界面偏好、备份目标
    val repoDisplay = LocalRepoDisplay.current
    val device = LocalDeviceGateway.current
    val backupTargets = LocalBackupTargets.current
    val blocklist = LocalBlocklist.current

    val displayApps by viewModel.displayApps.collectAsState()
    val blockedApps by viewModel.blockedApps.collectAsState()
    val backupSummaries by viewModel.backupSummaries.collectAsState()
    val sortType by viewModel.sortType.collectAsState()
    val isReverse by viewModel.isReverse.collectAsState()
    val isLoading by viewModel.isLoading.collectAsState()
    val isRefreshing by viewModel.isRefreshing.collectAsState()
    val loadError by viewModel.loadError.collectAsState()
    val isSearching by viewModel.isSearching.collectAsState()
    val searchQueryText by viewModel.searchQuery.collectAsState()
    // 标签筛选：当前条件（同时具备）+ 每个标签命中多少应用
    val tagFilter by viewModel.tagFilter.collectAsState()
    val tagCounts by viewModel.tagCounts.collectAsState()
    var showTagFilter by remember { mutableStateOf(false) }
    val scrollTrigger by viewModel.scrollToTopTrigger.collectAsState()
    val pendingBatch by viewModel.pendingBatch.collectAsState()
    val pendingRetryCount = pendingBatch?.items?.size ?: 0
    // 点「继续未完成」先弹确认窗，不立刻开跑
    var showPendingRetryDialog by remember { mutableStateOf(false) }

    // ==================== 页面栈 ====================
    var route by rememberSaveable { mutableStateOf(AppRoute.LIST) }
    // 仓库清单 / 当前仓库位置：初始化、切换、编辑、删除后自增，触发重读 RepoDisplay
    var repoRevision by rememberSaveable { mutableStateOf(0) }
    val savedRepos = remember(repoRevision) { repoDisplay.savedRepos }
    // 业务比较用逻辑标识，展示 / 复制用真实地址，两者别混
    val currentRepoLocation = remember(repoRevision) { repoDisplay.location }
    val currentRepoAddress = remember(repoRevision) { repoDisplay.currentAddress }
    // 批量页的两个参数：模式 + 从哪个页签进来的（页签决定要列哪些目标）。
    // 以前是「一种组合一个布尔」，四种组合四个变量
    var batchMode by rememberSaveable { mutableStateOf(BackupBatchMode.CREATE) }
    var batchTab by rememberSaveable { mutableStateOf(HomeTab.APPS) }
    // 详情页是从批量页进来的吗？决定返回时回批量页还是列表页
    var detailFromBatch by rememberSaveable { mutableStateOf(false) }

    var selectedApp by remember { mutableStateOf<AppInfo?>(null) }
    // 记住打开的是哪个包，进程被回收后还能回到这个页面
    var selectedPackage by rememberSaveable { mutableStateOf<String?>(null) }
    // 批量页列表的滚动位置：页面被重建时还能回到原来的位置
    val batchListState = rememberLazyListState()

    // 底栏：应用 / 文件 / 设置。不持久化，每次进应用都先落在「应用」页
    var tab by remember { mutableStateOf(initialTab) }
    // 页签的横向 Pager：手势、跟手、相邻页都由它负责
    val pagerState = rememberPagerState(initialPage = tab.ordinal) { HomeTab.entries.size }
    // 顶栏标题：就是页签的名字，四页走同一套算法 —— 由顶栏按位置在相邻两页之间交叉淡化
    val tabTitles = remember { HomeTab.entries.map { it.label } }

    /**
     * 页面的连续位置：0 = 应用，1 = 文件……
     *
     * 不能用 `currentPage + currentPageOffsetFraction`：这个版本的 `currentPage` 要等滚动
     * 停下来才更新，拖动过程中一直是旧值，顶栏就只能在松手后才变。
     * 拿「第一个可见页的偏移」算才是准的，而且拖动、惯性、程序化滚动都适用。
     */
    val pagerPosition by remember(pagerState) {
        derivedStateOf {
            val info = pagerState.layoutInfo
            val first = info.visiblePagesInfo.minByOrNull { it.index }
                ?: return@derivedStateOf 0f
            // 页面没有 contentPadding，所以视口宽度就是每页宽度
            val pageSize = (info.viewportEndOffset - info.viewportStartOffset).toFloat()
            if (pageSize <= 0f) return@derivedStateOf first.index.toFloat()
            first.index + (-first.offset.toFloat() / pageSize).coerceIn(0f, 1f)
        }
    }

    // 顶栏 / 底栏跟手渐变用的权重。
    // 都是 lambda：读 pagerPosition 的地方在顶栏自己的组合里，不会让整页每帧重组。
    val settingsWeight: () -> Float = {
        (1f - abs(pagerPosition - HomeTab.SETTINGS.ordinal)).coerceIn(0f, 1f)
    }
    // 系统数据页也没有排序按钮：和设置页一样，中间按钮跟着手指收起
    val othersWeight: () -> Float = {
        (1f - abs(pagerPosition - HomeTab.OTHERS.ordinal)).coerceIn(0f, 1f)
    }
    // 「按标签筛选」按钮只有应用页有：从应用页滑走时跟着手指收起，和其他按钮同一套擦除
    val appsWeight: () -> Float = {
        (1f - pagerPosition).coerceIn(0f, 1f)
    }

    // 点底栏切页签 → 滚到对应页。
    // 这段时间里不能用位置回写 tab：跨页动画会掠过中间页，页签会闪一路
    var programmaticScroll by remember { mutableStateOf(false) }
    LaunchedEffect(tab) {
        if (pagerState.currentPage != tab.ordinal) {
            programmaticScroll = true
            try {
                pagerState.animateScrollToPage(
                    tab.ordinal,
                    animationSpec = TabScrollSpec
                )
            } finally {
                programmaticScroll = false
            }
        }
    }

    // 手滑过半页就同步回 tab：顶栏的标题 / 按钮动画跟着页面一起走，
    // 而不是等松手 settle 完才开始
    LaunchedEffect(pagerState) {
        snapshotFlow { pagerPosition.roundToInt() }
            .distinctUntilChanged()
            .collect { page ->
                if (programmaticScroll) return@collect
                val target = HomeTab.entries[page]
                if (target != tab) {
                    if (isSearching) viewModel.toggleSearch()
                    // 切到没有排序按钮的页时，别让展开的菜单留在状态里
                    viewModel.isSortMenuExpanded.value = false
                    tab = target
                }
            }
    }
    // 文件页要备份的目录：订阅 service 层的备份目标，界面不再自己缓存一份
    val extraDirs by backupTargets.dirs.collectAsState()
    // 仓库里有备份的目录（已按当前用户筛过）
    val backedUpDirs by viewModel.backedUpDirs.collectAsState()
    val fileListState = rememberLazyListState()
    val othersListState = rememberLazyListState()
    // 文件页的刷新信号：回到前台 / 主动刷新时递增，让它重新判断哪些目录还在硬盘上
    val dirRefreshTick by viewModel.dirRefreshTick.collectAsState()

    val allApps by viewModel.allApps.collectAsState()
    val currentUserId by viewModel.currentUserId.collectAsState()

    // 别的用户空间里的目录存在性（root 探的）；表变了行要重算
    val dirExistsMap by viewModel.dirExistsMap.collectAsState()

    // 文件页的候选路径：备份目标和备份过的目录都展开到当前用户的空间
    val dirCandidates = remember(extraDirs, backedUpDirs, currentUserId) {
        (extraDirs.map { MediaPath.forUser(it, currentUserId) } +
                backedUpDirs.map { MediaPath.forUser(it, currentUserId) }).distinct()
    }
    // 只探别的用户空间的路径：主用户的空间和 SD 卡普通进程同步就判准了
    LaunchedEffect(dirCandidates, dirRefreshTick) { viewModel.probeDirs(dirCandidates) }

    // 行 = 备份目标和有备份的目录的并集，再去掉「不存在、也没备份」的
    val fileRows = remember(dirCandidates, dirRefreshTick, dirExistsMap) {
        TargetListing.dirRows(extraDirs, backedUpDirs, currentUserId, viewModel::dirExists)
    }
    val systemCounts by viewModel.systemDataCounts.collectAsState()

    // 切换用户 / 进程恢复时，保持当前打开的页面，只把 userId 换成新用户
    LaunchedEffect(currentUserId, allApps, selectedPackage) {
        val pkg = selectedPackage ?: return@LaunchedEffect
        if (selectedApp?.packageName == pkg && selectedApp?.userId == currentUserId) {
            return@LaunchedEffect
        }

        val found = allApps.firstOrNull { it.packageName == pkg && it.userId == currentUserId }
        val next = found ?: selectedApp?.takeIf { it.packageName == pkg }?.let { current ->
            // 文件夹的身份是「用户无关的路径」：换用户 = 换到那个空间里的同一个文件夹，
            // 所以路径要跟着重算，否则备份 / 恢复会落到切换前的那个用户
            if (BackupTarget.of(current) == BackupTarget.DIR) {
                current.copy(
                    packageName = MediaPath.forUser(current.packageName, currentUserId),
                    userId = currentUserId
                )
            } else {
                current.copy(userId = currentUserId)
            }
        }
        selectedApp = next
        // 文件夹的路径变了，比对用的 key 也要跟着换，否则下次进来永远对不上
        next?.let { if (it.packageName != pkg) selectedPackage = it.packageName }
    }

    /**
     * 回到前台时统一刷一遍。
     *
     * 三块数据（应用列表 / 目录存在性 / 「其他」页条数）的数据源不同，但触发时机一样，
     * 所以统一收在 ViewModel 的 [MainViewModel.refreshOnForeground] 里。
     */
    val lifecycleOwner = LocalLifecycleOwner.current
    DisposableEffect(lifecycleOwner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) {
                viewModel.refreshOnForeground()
            }
        }
        lifecycleOwner.lifecycle.addObserver(observer)
        onDispose { lifecycleOwner.lifecycle.removeObserver(observer) }
    }

    val pageBackground = MaterialTheme.colorScheme.surfaceContainer
    val searchBarBackground = MaterialTheme.colorScheme.surfaceContainerHighest

    // LazyColumn 状态，用于滚动控制
    val listState = rememberLazyListState()

    // 底栏显隐
    val hideThreshold = with(LocalDensity.current) { 24.dp.toPx() }
    var barVisible by remember { mutableStateOf(true) }
    val barScrollConnection = remember(tab, hideThreshold) {
        object : NestedScrollConnection {
            private var accumulated = 0f

            override fun onPreScroll(available: Offset, source: NestedScrollSource): Offset {
                accumulated += available.y * SCROLL_DOWN_SIGN
                when {
                    accumulated >= hideThreshold -> {
                        barVisible = false
                        accumulated = 0f
                    }

                    accumulated <= -hideThreshold -> {
                        barVisible = true
                        accumulated = 0f
                    }
                }
                return Offset.Zero
            }
        }
    }
    // 切页时把底栏叫回来，并让累计量归零（connection 以 tab 为 key 重建）
    LaunchedEffect(tab) { barVisible = true }

    // 切到「其他」页、或者从详情页退回来时重新数一遍：
    // 条数是别的应用随时会改的数据，不能只信进应用时那次
    LaunchedEffect(tab, route) {
        if (tab == HomeTab.OTHERS && route == AppRoute.LIST) {
            viewModel.refreshSystemData()
        }
    }

    // 滚动触发器变化 → 回到顶部
    LaunchedEffect(scrollTrigger) {
        if (scrollTrigger > 0) {
            listState.scrollToItem(0)
        }
    }

    // ==================== 导航 ====================
    /** 仓库清单变化：重读仓库信息，并让备份列表按新仓库重新加载。 */
    fun onRepoChanged() {
        repoRevision++
        // 换了仓库，旧的 operationId / 快照 id 不通用，未完成批次直接作废
        viewModel.clearPending()
        viewModel.loadList(scrollToTop = false)
    }

    fun openBatch(mode: BackupBatchMode, from: HomeTab) {
        if (isSearching) viewModel.toggleSearch()
        batchMode = mode
        batchTab = from
        route = AppRoute.BATCH
    }

    fun openDetail(app: AppInfo, fromBatch: Boolean) {
        selectedApp = app
        selectedPackage = app.packageName
        detailFromBatch = fromBatch
        route = AppRoute.DETAIL
    }

    fun closeDetail() {
        selectedApp = null
        selectedPackage = null
        route = if (detailFromBatch) AppRoute.BATCH else AppRoute.LIST
        detailFromBatch = false
    }

    /** 确认窗点「继续」：跳回发起操作的页面，由那边的 LaunchedEffect 自动续跑。 */
    fun resumePending() {
        viewModel.pendingBatch.value?.let { batch ->
            if (isSearching) viewModel.toggleSearch()

            // 批次冻的是发起时的用户：切回去，界面才和要执行的内容对齐（执行用的是已冻结的
            // batch.items，这里只影响显示；切值后的重查由 MainViewModel / 各页面自己响应）。
            batch.userId?.let { userId ->
                if (viewModel.currentUserId.value != userId) {
                    viewModel.currentUserId.value = userId
                }
            }

            when (batch.origin) {
                BatchOrigin.BATCH -> {
                    batch.batchMode?.let { batchMode = it }
                    batch.batchTab?.let { name ->
                        HomeTab.entries.firstOrNull { it.name == name }?.let { batchTab = it }
                    }
                    route = AppRoute.BATCH
                }

                BatchOrigin.DETAIL -> {
                    batch.detailApp?.let { app ->
                        selectedApp = app
                        selectedPackage = app.packageName
                    }
                    detailFromBatch = batch.detailFromBatch
                    route = AppRoute.DETAIL
                }
            }
            viewModel.resumeRequested.value = true
        }
    }

    // 搜索优先响应返回
    BackHandler(enabled = isSearching) {
        viewModel.toggleSearch()
    }

    // 批量页：返回列表页。详情页自己处理返回（onBack）
    BackHandler(enabled = route == AppRoute.BATCH) {
        route = AppRoute.LIST
    }

    // 黑名单页：返回列表
    BackHandler(enabled = route == AppRoute.BLOCKLIST) {
        route = AppRoute.LIST
    }

    // 仓库列表 / 关于页：返回列表
    BackHandler(enabled = route == AppRoute.REPOS || route == AppRoute.ABOUT) {
        route = AppRoute.LIST
    }

    // 开源软件声明页：返回关于页
    BackHandler(enabled = route == AppRoute.OPEN_SOURCE) {
        route = AppRoute.ABOUT
    }

    // 设置页返回键回应用页
    BackHandler(enabled = route == AppRoute.LIST && tab == HomeTab.SETTINGS) {
        tab = HomeTab.APPS
    }

    // 页面内容单独记一份：切用户时 AppInfo 变了但页面不变，避免重放进入动画
    var pageApp by remember { mutableStateOf<AppInfo?>(null) }
    LaunchedEffect(selectedApp) {
        if (selectedApp != null) pageApp = selectedApp
    }

    AnimatedContent(
        targetState = route,
        // 层级越深越靠右：进入时从右滑入，返回时反向
        transitionSpec = pageTransitionSpec { it.depth },
        label = "PageTransition"
    ) { target ->
        when (target) {
            AppRoute.ABOUT -> AboutScreen(
                onBack = { route = AppRoute.LIST },
                onOpenOpenSource = { route = AppRoute.OPEN_SOURCE }
            )

            AppRoute.OPEN_SOURCE -> OpenSourceScreen(
                onBack = { route = AppRoute.ABOUT }
            )

            AppRoute.REPOS -> RepoListScreen(
                repos = savedRepos,
                currentLocation = currentRepoLocation,
                onBack = { route = AppRoute.LIST },
                onOpenFolderPicker = onOpenFolderPicker,
                onRepoChanged = ::onRepoChanged
            )

            AppRoute.BLOCKLIST -> BlocklistScreen(
                apps = blockedApps,
                summaries = backupSummaries,
                onRemove = { app ->
                    // 语义在 service 层；这里只发命令 + 提示
                    blocklist.remove(app.packageName)
                    AppLog.toastOnMain("已从黑名单移除「${app.name}」")
                },
                onClear = { blocklist.clear() },
                onBackupsDeleted = {
                    // 备份数变了；只在备份里存在的应用删完要消失，整表重读
                    viewModel.refreshBackupInfo()
                    viewModel.loadList(scrollToTop = false)
                },
                onBack = {
                    route = AppRoute.LIST
                }
            )

            AppRoute.BATCH -> BackupBatchScreen(
                viewModel = viewModel,
                mode = batchMode,
                tab = batchTab,
                onBack = { route = AppRoute.LIST },
                onSwitchMode = {
                    batchMode = if (batchMode == BackupBatchMode.CREATE) {
                        BackupBatchMode.MANAGE
                    } else {
                        BackupBatchMode.CREATE
                    }
                },
                onOpenAppDetail = { app -> openDetail(app, fromBatch = true) },
                listState = batchListState,
                // 筛选弹窗挂在列表页这一层，批量页只负责发信号
                onOpenTagFilter = { showTagFilter = true }
            )

            AppRoute.DETAIL -> pageApp?.let { current ->
                AppBackupScreen(
                    viewModel = viewModel,
                    app = current,
                    target = BackupTarget.of(current),
                    // 移除 = 只退出备份目标：仓库里的备份保留，列表行继续显示（划线置灰）。
                    // 已经移除过的目录不再给这个入口，再点一次没有任何意义。
                    onRemoveDir = if (BackupTarget.of(current) == BackupTarget.DIR &&
                        !current.onlyInBackup
                    ) {
                        {
                            // 语义在 service 层；这里只发起 + 提示
                            backupTargets.removeDir(current.packageName)
                            closeDetail()
                            AppLog.toastOnMain("已移除「${current.name}」，备份已保留")
                        }
                    } else {
                        null
                    },
                    onBack = { closeDetail() },
                    // 从「管理备份」页进来时，点一条备份 = 选中它并返回原页面
                    onSelectBackup = if (detailFromBatch && batchMode == BackupBatchMode.MANAGE) {
                        { entry ->
                            viewModel.pendingSingleSelection =
                                current.packageName to entry.availableKinds.toSet()
                            viewModel.selectedEntries[current.packageName] = entry
                            closeDetail()
                        }
                    } else {
                        null
                    },
                    fromBatch = detailFromBatch
                )
            }

            AppRoute.LIST -> Scaffold(
                containerColor = pageBackground,

                topBar = {
                    AppTopBar(
                        viewModel = viewModel,
                        title = tab.label,
                        // 每页的标题就是页签名，相邻两页的交叉淡化交给顶栏自己做
                        pageTitles = tabTitles,
                        pagePosition = {
                            // 点底栏跨页跳转时不跟位置走：直接显示目标页的名字，
                            // 否则 300ms 掠过 3 页会把中间页的名字挨个闪一遍
                            if (programmaticScroll) tab.ordinal.toFloat() else pagerPosition
                        },
                        // 用户切换和应用、文件夹有关（系统数据 / 设置没有「属于谁」）
                        showUserButton = tab == HomeTab.APPS || tab == HomeTab.FILES,
                        // 设置页没有可搜的东西；系统数据页是固定三行，没有可排序的内容
                        showSearch = tab != HomeTab.SETTINGS,
                        showSortMenu = tab != HomeTab.SETTINGS && tab != HomeTab.OTHERS,
                        // 文件夹页的排序菜单只剩「倒序」，且最后一项不该出现「显示系统应用」
                        showSortTypes = tab == HomeTab.APPS,
                        sortMenuExtra = if (tab == HomeTab.APPS) {
                            SortMenuExtra.SYSTEM_APPS
                        } else {
                            SortMenuExtra.NONE
                        },
                        // 标签是应用概念：文件夹页没有可筛的标签
                        onFilterByTag = if (tab == HomeTab.APPS) {
                            { showTagFilter = true }
                        } else {
                            null
                        },
                        filterWeight = appsWeight,
                        // 连续权重：拖动时按钮宽度跟着手指走，而不是过半才补一段动画
                        searchWeight = { 1f - settingsWeight() },
                        userWeight = { (HomeTab.OTHERS.ordinal - pagerPosition).coerceIn(0f, 1f) },
                        middleWeight = { 1f - (settingsWeight() + othersWeight()).coerceIn(0f, 1f) },
                        moreWeight = { 1f - settingsWeight() },
                        searchPlaceholder = tab.searchHint,
                        pageBackground = pageBackground,
                        searchBarBackground = searchBarBackground,
                        // 备份入口只给「备份目标列表」页
                        onCreateBackup = if (tab.isTargetList) {
                            { openBatch(BackupBatchMode.CREATE, tab) }
                        } else {
                            null
                        },
                        onManageBackup = if (tab.isTargetList) {
                            { openBatch(BackupBatchMode.MANAGE, tab) }
                        } else {
                            null
                        },
                        // 黑名单是应用概念，只挂在应用页
                        onOpenBlocklist = if (tab == HomeTab.APPS) {
                            { route = AppRoute.BLOCKLIST }
                        } else {
                            null
                        },
                        createBackupLabel = tab.createLabel,
                        manageBackupLabel = tab.manageLabel,
                        // 文件页的「重新加载」重算目录列表，顺手刷新备份数量
                        onReload = when (tab) {
                            HomeTab.FILES -> {
                                {
                                    viewModel.refreshDirs()
                                    viewModel.loadList()
                                }
                            }

                            HomeTab.OTHERS -> {
                                {
                                    viewModel.refreshSystemData()
                                    viewModel.loadList(scrollToTop = false)
                                }
                            }

                            HomeTab.APPS -> {
                                {
                                    viewModel.loadList()
                                }
                            }

                            // 设置页没有可刷新的内容
                            HomeTab.SETTINGS -> null
                        },
                        pendingRetryCount = pendingRetryCount,
                        onRetryPending = if (pendingRetryCount > 0) {
                            { showPendingRetryDialog = true }
                        } else null
                    )
                }
            ) { paddingValues ->
                Box(
                    modifier = Modifier
                        .fillMaxSize()
                        .nestedScroll(barScrollConnection)
                ) {
                    // 页签用 Pager：拖动时当前页跟着手指走，相邻页同时露出来
                    HorizontalPager(
                        state = pagerState,
                        modifier = Modifier.fillMaxSize(),
                        // 预组合左右各一页，慢速拖动时不会先看到白底
                        beyondViewportPageCount = 1
                    ) { page ->
                        // 必须用「本页」的 tab，不能用外层的 tab：外层 tab 是「过半才更新」的，
                        // 滑入过程中它可能还是旧页，拿 tab.targets 会让这一页是空的
                        val pageTab = HomeTab.entries[page]
                        when (pageTab) {
                            HomeTab.FILES -> FileListScreen(
                                dirs = fileRows,
                                reverse = isReverse,
                                refreshTick = dirRefreshTick,
                                query = searchQueryText,
                                summaries = backupSummaries,
                                listState = fileListState,
                                // 行本身就带着 onlyInBackup，详情页据此决定要不要给「移除」/「备份」
                                onOpen = { app -> openDetail(app, fromBatch = false) },
                                onAdd = { path -> backupTargets.addDir(path) },
                                onOpenFolderPicker = onOpenFolderPicker,
                                modifier = Modifier.padding(paddingValues),
                                isRefreshing = isRefreshing,
                                onRefresh = {
                                    // 目录可能在别处被删了：重算一遍存在性，再刷新备份数
                                    viewModel.refreshDirs()
                                    viewModel.refresh()
                                },
                                // 存在性要按当前用户算：别的用户的目录只有 root 判得准
                                exists = viewModel::dirExists,
                                // + 号打开的文件夹选择器也跟着看当前用户的空间
                                currentUserId = currentUserId
                            )

                            HomeTab.OTHERS -> TargetListScreen(
                                // 固定目标永远各出一行，和系统里有没有数据无关
                                rows = pageTab.targets.flatMap { target ->
                                    TargetListing.rows(
                                        target = target,
                                        apps = emptyList(),
                                        create = true,
                                        hasBackup = { false },
                                        extraDirs = extraDirs
                                    ).map { app -> TargetRow(target, app) }
                                },
                                summaries = backupSummaries,
                                listState = othersListState,
                                onOpen = { app -> openDetail(app, fromBatch = false) },
                                modifier = Modifier.padding(paddingValues),
                                isRefreshing = isRefreshing,
                                onRefresh = {
                                    viewModel.refresh()
                                    viewModel.refreshSystemData()
                                },
                                // 副标题是条数：已保存 12 个 / 共 123 个 / 短信 22 · 彩信 2
                                subtitleOf = { row ->
                                    row.target.countText(systemCounts)
                                }
                            )

                            HomeTab.SETTINGS -> SettingsContent(
                                modifier = Modifier
                                    .fillMaxSize()
                                    .padding(paddingValues),
                                repoAddress = currentRepoAddress,
                                repoLocation = currentRepoLocation,
                                onSettingChanged = {
                                    viewModel.loadList(scrollToTop = false)
                                    // 恢复配置会整体换掉已保存仓库清单，清单是 remember(repoRevision) 的
                                    repoRevision++
                                },
                                onOpenRepoList = { route = AppRoute.REPOS },
                                onOpenAbout = { route = AppRoute.ABOUT }
                            )

                            HomeTab.APPS -> when {
                                displayApps.isEmpty() && isLoading -> LoadingState(
                                    Modifier
                                        .fillMaxSize()
                                        .padding(paddingValues)
                                )

                                displayApps.isEmpty() && loadError != null -> ErrorState(
                                    modifier = Modifier
                                        .fillMaxSize()
                                        .padding(paddingValues),
                                    message = loadError.orEmpty(),
                                    onRetry = { viewModel.loadList() }
                                )

                                else -> TargetListScreen(
                                    rows = displayApps.map { TargetRow(BackupTarget.APP, it) },
                                    summaries = backupSummaries,
                                    listState = listState,
                                    onOpen = { app -> openDetail(app, fromBatch = false) },
                                    modifier = Modifier.padding(paddingValues),
                                    isRefreshing = isRefreshing,
                                    onRefresh = { viewModel.refresh() },
                                    // 跟着排序方式显示对应时间：安装/更新/备份；按名称排不显示
                                    extraBottomText = { app ->
                                        sortTimeLabel(
                                            sortType,
                                            app,
                                            backupSummaries[app.packageName]?.latest?.time
                                        )
                                    }
                                )
                            }
                        }
                    }

                    AnimatedVisibility(
                        visible = barVisible,
                        enter = BottomBarEnter,
                        exit = BottomBarExit,
                        modifier = Modifier.align(Alignment.BottomCenter)
                    ) {
                        AppBottomBar(
                            selected = tab,
                            onSelect = {
                                if (isSearching) viewModel.toggleSearch()
                                tab = it
                            },
                            containerColor = pageBackground,
                            // 选中块跟着页面滑：拖动 / 惯性滚动时都读这个连续位置
                            position = { pagerPosition }
                        )
                    }
                }
            }
        }
    }

    // 按标签筛选：点标签即时生效；确定保留、取消 / 点空白清除
    if (showTagFilter) {
        TagFilterDialog(
            counts = tagCounts,
            selected = tagFilter,
            countFor = viewModel::countForTags,
            onSelect = { viewModel.setTagFilter(it) },
            onConfirm = { showTagFilter = false },
            onClear = {
                viewModel.setTagFilter(emptySet())
                showTagFilter = false
            }
        )
    }

    // 确认窗放在页面栈之外：切页签 / 转场都不影响它
    if (showPendingRetryDialog) {
        PendingRetryDialog(
            count = pendingRetryCount,
            onDiscard = {
                showPendingRetryDialog = false
                viewModel.clearPending()
            },
            onCancel = { showPendingRetryDialog = false },
            onContinue = {
                showPendingRetryDialog = false
                resumePending()
            }
        )
    }
}

/**
 * 主页面的页面栈。
 *
 * 底栏的三个页签都在这一个 route 里（[LIST]），切页签不算换页；
 * 仓库 / 关于 / 开源声明 / 详情 / 批量备份才是压在上面的页面。
 *
 * @param depth 转场方向：越深越靠右
 */
private enum class AppRoute(val depth: Int) {
    LIST(0),
    REPOS(1),
    ABOUT(1),
    OPEN_SOURCE(2),
    BATCH(1),
    BLOCKLIST(1),
    DETAIL(2)
}

@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
private fun LoadingState(modifier: Modifier = Modifier) {
    Box(modifier = modifier, contentAlignment = Alignment.Center) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center
        ) {
            ContainedLoadingIndicator()
            Spacer(modifier = Modifier.height(16.dp))
            Text(
                text = "正在读取应用列表…",
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
        }
    }
}

@Composable
private fun ErrorState(
    modifier: Modifier = Modifier,
    message: String,
    onRetry: () -> Unit
) {
    Box(modifier = modifier, contentAlignment = Alignment.Center) {
        Column(
            horizontalAlignment = Alignment.CenterHorizontally,
            verticalArrangement = Arrangement.Center
        ) {
            Text(
                text = "读取应用列表失败",
                style = MaterialTheme.typography.titleMedium,
                color = MaterialTheme.colorScheme.onSurface
            )
            Spacer(modifier = Modifier.height(8.dp))
            Text(
                text = message,
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
        }
    }
}
