package com.cc.libackupnext.ui.screen

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.Orientation
import androidx.compose.foundation.gestures.draggable
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.offset
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.filled.ArrowBack
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Scaffold
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.Shape
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.text.withStyle
import androidx.compose.ui.unit.IntOffset
import androidx.compose.ui.unit.dp
import com.cc.libackupnext.data.AppBackupSummary
import com.cc.libackupnext.data.AppInfo
import com.cc.libackupnext.data.matchesQuery
import com.cc.libackupnext.data.BackupBatchMode
import com.cc.libackupnext.data.BackupEntry
import com.cc.libackupnext.data.BackupGroup
import com.cc.libackupnext.data.BackupProgress
import com.cc.libackupnext.data.BackupStep
import com.cc.libackupnext.data.BackupTarget
import com.cc.libackupnext.data.BatchAction
import com.cc.libackupnext.data.BatchItem
import com.cc.libackupnext.data.BatchOrigin
import com.cc.libackupnext.data.MediaPath
import com.cc.libackupnext.data.PendingBatch
import com.cc.libackupnext.data.isVersionChangedFrom
import com.cc.libackupnext.data.kind
import com.cc.libackupnext.data.target.TargetSpecs
import com.cc.libackupnext.service.gateway.BackendErrors
import com.cc.libackupnext.service.progress.OperationOutcome
import com.cc.libackupnext.service.progress.OperationRunner
import com.cc.libackupnext.service.target.TargetListing
import com.cc.libackupnext.ui.AppTopBar
import com.cc.libackupnext.ui.HomeTab
import com.cc.libackupnext.ui.MainViewModel
import com.cc.libackupnext.ui.SortMenuExtra
import com.cc.libackupnext.ui.SortType
import com.cc.libackupnext.ui.component.AppListContainer
import com.cc.libackupnext.ui.component.RowTextBlock
import com.cc.libackupnext.ui.component.RowTextDensity
import com.cc.libackupnext.ui.component.RowTextLine
import com.cc.libackupnext.ui.component.RowTone
import com.cc.libackupnext.ui.component.TargetIconBox
import com.cc.libackupnext.ui.component.dimmedWhen
import com.cc.libackupnext.ui.component.isMissing
import com.cc.libackupnext.ui.component.rowTitleColor
import com.cc.libackupnext.ui.component.rememberDoubleClickGuard
import com.cc.libackupnext.ui.di.LocalBackupTargets
import com.cc.libackupnext.ui.di.LocalBackupUseCase
import com.cc.libackupnext.ui.di.LocalKindsMemory
import com.cc.libackupnext.ui.di.LocalOperationPlanner
import com.cc.libackupnext.ui.di.LocalRepoReader
import com.cc.libackupnext.ui.di.LocalRepoWriter
import com.cc.libackupnext.ui.di.LocalRestoreUseCase
import com.cc.libackupnext.ui.dialog.AddToBlocklistDialog
import com.cc.libackupnext.ui.dialog.BackupHelpDialog
import com.cc.libackupnext.ui.dialog.BackupProgressDialog
import com.cc.libackupnext.ui.dialog.EditTagsDialog
import com.cc.libackupnext.ui.dialog.ProgressSection
import com.cc.libackupnext.ui.theme.heighLightColor
import com.cc.libackupnext.ui.theme.rememberRowSelectionColor
import com.cc.libackupnext.ui.theme.rememberRowSwipeState
import com.cc.libackupnext.ui.theme.rowSelectedBackground
import com.cc.libackupnext.ui.util.AppIconStore
import com.cc.libackupnext.ui.util.formatShortDateTime
import com.cc.libackupnext.ui.util.sortTimeLabel
import com.cc.libackupnext.util.AppLog
import com.cc.libackupnext.util.BackupNotifier
import com.cc.libackupnext.util.NotifierSession
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlin.math.roundToInt

/** 勾选列的宽度：列头和数据行保持一致才能对齐。 */
private val KindColumnWidth = 34.dp

/** 勾选框本体尺寸（默认 48dp 太大，表格式排布用小的）。 */
private val KindCheckboxSize = 28.dp

/** 这一页的两种用途。 */
/**
 * 批量备份 / 批量管理页面。
 *
 * 两种模式共用同一套列表：勾选框、统计、底部操作按钮，
 * 区别只在数据来源（全部应用 / 有备份的应用）、默认勾选和底部按钮。
 *
 * @param tab 从哪个页签进来的：决定要列哪些目标（应用 / 文件各一个，其他页三个），
 *   也决定勾选状态存在哪一份 —— 应用页和文件页的勾选互不影响
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
fun BackupBatchScreen(
    viewModel: MainViewModel,
    mode: BackupBatchMode,
    tab: HomeTab,
    onBack: () -> Unit,
    onSwitchMode: () -> Unit,
    onOpenAppDetail: (AppInfo) -> Unit,
    listState: LazyListState,
    /** 打开「按标签筛选」弹窗；弹窗挂在列表页那一层，这里只发信号。 */
    onOpenTagFilter: (() -> Unit)? = null
) {
    val targets = tab.targets
    val context = LocalContext.current
    val scope = rememberCoroutineScope()

    // service 层能力：只依赖接口，不认识具体实现
    val reader = LocalRepoReader.current
    val writer = LocalRepoWriter.current
    val planner = LocalOperationPlanner.current
    val backupTargets = LocalBackupTargets.current
    val kindsMemory = LocalKindsMemory.current
    // 备份 / 恢复走编排层：暂停应用、清理过期都在里面
    val backupCase = LocalBackupUseCase.current
    val restoreCase = LocalRestoreUseCase.current
    // 一次操作的执行骨架：推进度、断连分类、失败标记。详情页共用同一份。
    val runner = remember(planner) { OperationRunner(planner) }
    val displayApps by viewModel.displayApps.collectAsState()
    val allApps by viewModel.allApps.collectAsState()
    // 仓库里有备份的目录：管理页要把「已移除备份目标」的目录也列出来（能恢复）
    val backedUpDirs by viewModel.backedUpDirs.collectAsState()
    // 备份目标：订阅 service 层，恢复成功把目录加回来时这一页也跟着变
    val extraDirs by backupTargets.dirs.collectAsState()
    val users by viewModel.users.collectAsState()
    val currentUserId by viewModel.currentUserId.collectAsState()
    // 标签：多选的「标签」菜单要拿全量 map 当草稿起点
    val tagMap by viewModel.tagMap.collectAsState()
    // 别的用户空间里的目录存在性（root 探的）；表变了行要重算
    val dirExistsMap by viewModel.dirExistsMap.collectAsState()

    // 当前用户名字，找不到就用「用户 id」
    val currentUserName = remember(users, currentUserId) {
        users.firstOrNull { it.id == currentUserId }
            ?.name
            ?.takeIf { it.isNotBlank() }
            ?: "用户 $currentUserId"
    }

    // 包名 -> 备份概况（备份次数 / 最近一次备份）
    // 先用上次缓存渲染，避免返回页面时列表先空一帧（空列表会把滚动位置归零）
    // 列头只在一个目标有多种内容时才有意义：应用页是 all + apk/user/data 四个勾选框，
    // 文件夹只有 dir 一个、其他页每个目标各一个 kind，都只留 all。
    // 所以「多目标 → 空列头」，每行的勾选框另按自己 target 的 kinds 画。
    val columnKinds = targets.singleOrNull()?.kinds.orEmpty()
    val unit = targets.singleOrNull()?.unit ?: "项"

    var overview by remember { mutableStateOf(viewModel.batchOverviewCache) }
    var reloadKey by remember { mutableStateOf(0) }

    // 包名 -> 勾选的类型；按「页签 + 模式」分开存，进出详情页不丢、页签之间互不影响
    val selected = viewModel.batchSelection(tab, mode)

    var running by remember { mutableStateOf(false) }
    var finished by remember { mutableStateOf(0) }
    var total by remember { mutableStateOf(0) }
    var progressTitle by remember { mutableStateOf("正在备份") }
    var progressDoneTitle by remember { mutableStateOf("备份成功") }
    var progressSubtitle by remember { mutableStateOf("") }
    var progressSections by remember { mutableStateOf<List<ProgressSection>>(emptyList()) }
    var progressRestore by remember { mutableStateOf(false) }
    var progressError by remember { mutableStateOf<String?>(null) }
    /** 失败的完整原文（多行），滚在弹窗步骤列表末尾 */
    var progressErrorDetail by remember { mutableStateOf<String?>(null) }
    var showProgress by remember { mutableStateOf(false) }
    /** 这一批自动清理掉的旧备份行数：只用于完成时的副标题，没清理就不提。 */
    var cleanedBackups by remember { mutableStateOf(0) }
    /** 远程仓库连接中断：弹窗改中断态，只留一行提示；错误原文走日志。 */
    var connectionInterrupted by remember { mutableStateOf(false) }
    /** 这一批恢复写了 SSAID：完成文案要补一句「重启后生效」。 */
    var ssaidRebootNeeded by remember { mutableStateOf(false) }

    // 删除 / 覆盖备份要双击确认
    val doubleClickGuard = rememberDoubleClickGuard()

    /**
     * 本次操作里已经删掉的类型：包名 -> 类型集合。
     *
     * 删完之后立刻把对应的复选框变灰（仓库里已经没有这个类型了），
     * 不用等备份概况重新加载。
     */
    var deletedKinds by remember { mutableStateOf<Map<String, Set<BackupGroup>>>(emptyMap()) }

    // ==================== 多选模式 ====================
    /** 多选模式：右滑动某一行进入。 */
    var multiSelect by remember { mutableStateOf(false) }

    /** 多选里的行（包名）。 */
    var multiSelected by remember { mutableStateOf<Set<String>>(emptySet()) }

    /** 多选锚点：最开始滑动的那一行。 */
    var anchorPackage by remember { mutableStateOf<String?>(null) }

    fun exitMultiSelect() {
        multiSelect = false
        multiSelected = emptySet()
        anchorPackage = null
    }

    // 倒序：应用行已经由 displayApps 排好，文件夹行要在这里单独反转
    val isReverse by viewModel.isReverse.collectAsState()

    // 这一页的候选路径：备份目标展开到当前用户的空间 + 当前用户备份过的目录。
    // 只探别的用户空间的路径，主用户的空间和 SD 卡同步就判准了。
    val dirCandidates = remember(extraDirs, backedUpDirs, currentUserId) {
        (extraDirs.map { MediaPath.forUser(it, currentUserId) } + backedUpDirs).distinct()
    }
    LaunchedEffect(dirCandidates) { viewModel.probeDirs(dirCandidates) }

    // 这一页的行：目标 + 展示数据。多目标页就是几个目标各自的行拼起来。
    // 管理页只显示仓库里有备份的。
    val rows = remember(
        displayApps, overview, mode, targets, isReverse, backedUpDirs, extraDirs,
        currentUserId, dirExistsMap
    ) {
        targets.flatMap { target ->
            val list = TargetListing.rows(
                target = target,
                apps = displayApps,
                create = mode == BackupBatchMode.CREATE,
                hasBackup = { overview.containsKey(MediaPath.backupKey(it)) },
                extraDirs = extraDirs,
                backedUpDirs = backedUpDirs,
                currentUserId = currentUserId,
                exists = viewModel::dirExists
            ).map { TargetRow(target, it) }
            // 应用行来自 displayApps（已经按 sortType + 倒序排过）；
            // 文件夹行来自「目标和有备份的并集」，已按路径排好，得在这里单独反转。
            if (isReverse && target == BackupTarget.DIR) list.asReversed() else list
        }
    }

    // 包名 -> 它属于哪个目标。选中状态都按包名索引，需要目标时查这张表
    // （应用是包名、目录是路径、「其他」是 wifi / calls / contacts，不会撞）
    val targetOf = remember(rows) { rows.associate { it.item.packageName to it.target } }

    val apps = remember(rows) { rows.map { it.item } }

    // 每个批量页用自己的搜索状态，不影响 applist
    var searchOpen by remember { mutableStateOf(false) }
    var searchQuery by remember { mutableStateOf("") }

    // 排序菜单的「置顶不同版本」：只影响这一页的显示顺序，不动主列表
    val pinDifferent by viewModel.pinDifferentVersions.collectAsState()
    val sortType by viewModel.sortType.collectAsState()

    val visibleApps = remember(apps, searchQuery, pinDifferent, overview) calc@{
        val query = searchQuery.trim()
        val filtered = if (query.isEmpty()) {
            apps
        } else {
            apps.filter { it.matchesQuery(query) }
        }
        if (!pinDifferent) return@calc filtered

        // 备份时的版本和现在装的不一致 → 排最前面，方便找出「备份过之后又更新过」的应用。
        filtered.sortedByDescending {
            it.isVersionChangedFrom(overview[it.packageName]?.latest?.version)
        }
    }

    // 置顶开关一变直接回到顶部，
    LaunchedEffect(pinDifferent) {
        if (visibleApps.isNotEmpty()) listState.scrollToItem(0)
    }

    // displayApps 为空时（应用列表还没加载完）也要重跑一次，否则默认全选选不到东西
    LaunchedEffect(reloadKey, displayApps.isEmpty()) {
        val names = allApps.associate { it.packageName to it.name }
        val result = reader.backupOverviewResult(names)
        result.onFailure { t ->
            if (BackendErrors.stopsBatch(t)) {
                AppLog.toastOnMain(
                    t.message ?: BackendErrors.REMOTE_INTERRUPTED_MESSAGE,
                    longToast = true
                )
            }
        }
        val list = result.getOrElse { emptyList() }
        overview = list.associateBy { it.packageName }
        viewModel.batchOverviewCache = overview
        // 概况已经是仓库的最新状态，临时记录可以清掉了
        deletedKinds = emptyMap()

        // 从详情页选了一条备份回来：把这条备份补进勾选，其它应用保持原样
        val pending = viewModel.pendingSingleSelection
        if (pending != null) {
            viewModel.pendingSingleSelection = null
            selected[pending.first] = pending.second
            viewModel.markBatchSelectionInitialized(tab, BackupBatchMode.MANAGE)
            return@LaunchedEffect
        }

        // 新建页：默认全选只做一次（用户取消后不会再被选上）
        if (mode == BackupBatchMode.CREATE && !viewModel.isBatchSelectionInitialized(tab, mode)) {
            val allRows = targets.flatMap { target ->
                TargetListing.rows(
                    target = target,
                    apps = displayApps,
                    create = true,
                    hasBackup = { overview.containsKey(MediaPath.backupKey(it)) },
                    extraDirs = extraDirs,
                    backedUpDirs = backedUpDirs,
                    currentUserId = currentUserId,
                    exists = viewModel::dirExists
                ).map { TargetRow(target, it) }
            }
            if (allRows.isEmpty()) return@LaunchedEffect

            // 默认全量：历史勾选只在「更多 → 恢复上次的勾选」里用。
            allRows.forEach { selected[it.item.packageName] = it.target.kinds.toSet() }
            viewModel.markBatchSelectionInitialized(tab, mode)
            return@LaunchedEffect
        }

        // 管理页：默认勾上「仓库里已有的类型」，同样只做一次
        if (mode == BackupBatchMode.MANAGE && !viewModel.isBatchSelectionInitialized(tab, mode)) {
            viewModel.markBatchSelectionInitialized(tab, mode)
            selected.clear()
            list.forEach { summary ->
                val kinds = summary.latest.availableKinds
                    .filter { it in targetOf[summary.packageName]?.kinds.orEmpty() }
                    .toSet()
                if (kinds.isNotEmpty()) selected[summary.packageName] = kinds
            }
        }
    }

    fun kindsOf(packageName: String): Set<BackupGroup> = selected[packageName].orEmpty()

    /** 这个应用要操作的那条备份：详情页里明确选过的优先，否则用最新的。 */
    fun entryOf(packageName: String): BackupEntry? =
        viewModel.selectedEntries[packageName]
            ?: overview[MediaPath.backupKey(packageName)]?.latest

    /** 这一行属于哪个目标。行是从 [rows] 来的，一定查得到。 */
    fun targetOfRow(packageName: String): BackupTarget =
        targetOf[packageName] ?: targets.first()

    /** 这个应用当前能勾哪些类型：管理页只有仓库里确实存在的类型可勾。 */
    fun availableKindsOf(packageName: String): Set<BackupGroup> {
        val kinds = targetOfRow(packageName).kinds
        return if (mode == BackupBatchMode.CREATE) {
            kinds.toSet()
        } else {
            entryOf(packageName)?.availableKinds
                .orEmpty()
                .filter { it in kinds }
                .filterNot { it in deletedKinds[packageName].orEmpty() }
                .toSet()
        }
    }

    fun setKinds(packageName: String, kinds: Set<BackupGroup>) {
        if (kinds.isEmpty()) {
            selected.remove(packageName)
            // 整行取消勾选后不再沿用详情页里选的那条备份
            viewModel.selectedEntries.remove(packageName)
        } else {
            selected[packageName] = kinds
        }
    }

    /**
     * 点「备份」时记下整页的勾选；勾选过程不写盘。
     * 取 `rows` 而不是 `targets()`：后者滤掉空集；系统页四个目标各写各的片。
     */
    fun commitKinds() {
        rows.groupBy { it.target }.forEach { (target, list) ->
            kindsMemory.remember(
                currentUserId,
                target,
                list.associate { it.item.packageName to kindsOf(it.item.packageName) }
            )
        }
    }

    fun toggleKind(app: AppInfo, group: BackupGroup) {
        if (group !in availableKindsOf(app.packageName)) return
        val current = kindsOf(app.packageName)
        setKinds(app.packageName, if (group in current) current - group else current + group)
    }

    fun toggleApp(app: AppInfo) {
        val available = availableKindsOf(app.packageName)
        val current = kindsOf(app.packageName)
        setKinds(app.packageName, if (current.containsAll(available)) emptySet() else available)
    }

    /** 多选模式下点一行：在 / 不在多选里切换。右边的三个勾选框保持原样。 */
    fun toggleInMultiSelect(app: AppInfo) {
        val packageName = app.packageName
        multiSelected = if (packageName in multiSelected) {
            multiSelected - packageName
        } else {
            multiSelected + packageName
        }
    }

    /**
     * 右滑某一行（只认右滑）。
     */
    fun onRowSwiped(app: AppInfo) {
        val anchorIndex = visibleApps.indexOfFirst { it.packageName == anchorPackage }
        val index = visibleApps.indexOfFirst { it.packageName == app.packageName }

        // 还没进多选，或者锚点已经不在当前列表里（换了搜索词等）：这一行当新锚点
        if (!multiSelect || anchorIndex < 0 || index < 0) {
            multiSelect = true
            multiSelected = multiSelected + app.packageName
            anchorPackage = app.packageName
            return
        }

        // 区间内（含两端）全部加入多选
        var next = multiSelected
        for (i in minOf(anchorIndex, index)..maxOf(anchorIndex, index)) {
            next = next + visibleApps[i].packageName
        }
        multiSelected = next
    }

    /** 列头勾选：整列全选 / 全不选（只影响 [targets] 里确实有这一列的应用）。 */
    fun toggleColumn(targets: List<AppInfo>, group: BackupGroup) {
        val rows = targets.filter { group in availableKindsOf(it.packageName) }
        val allChecked = rows.isNotEmpty() && rows.all { group in kindsOf(it.packageName) }
        rows.forEach { app ->
            val current = kindsOf(app.packageName)
            setKinds(app.packageName, if (allChecked) current - group else current + group)
        }
    }

    /** 整行勾选：[targets] 全勾 / 全不勾。全选一律全量，不读记忆。 */
    fun toggleAll(targets: List<AppInfo>) {
        val allChecked = targets.isNotEmpty() &&
                targets.all { kindsOf(it.packageName).containsAll(availableKindsOf(it.packageName)) }
        targets.forEach { app ->
            setKinds(app.packageName, if (allChecked) emptySet() else availableKindsOf(app.packageName))
        }
    }

    /** 按上次备份时的勾选重勾一遍；没记过的行回到全量。 */
    fun applyLastBackup() {
        val remembered = kindsMemory.snapshot(currentUserId, targets)
        rows.forEach { row ->
            val available = row.target.kinds.toSet()
            setKinds(
                row.item.packageName,
                remembered[row.item.packageName]?.intersect(available) ?: available
            )
        }
    }

    /** 多选：当前可见的应用全选；已经是全选就取消全选。 */
    fun selectAllVisible() {
        val visible = visibleApps.mapTo(HashSet()) { it.packageName }
        val allSelected = visible.isNotEmpty() && multiSelected.containsAll(visible)
        multiSelected = if (allSelected) multiSelected - visible else multiSelected + visible
    }

    /** 多选：按条件从当前可见列表里挑出一批，结果为空时只提示、不进多选模式。 */
    fun selectMatched(emptyMessage: String, predicate: (AppInfo) -> Boolean) {
        val matched = visibleApps.filter(predicate).mapTo(HashSet()) { it.packageName }

        if (matched.isEmpty()) {
            AppLog.toastOnMain(emptyMessage)
            return
        }

        multiSelect = true
        anchorPackage = null
        multiSelected = matched
    }

    /**
     * 多选：只勾选「有备份」或「没备份」的那些。
     *
     * 主要给新建备份页用：已备份的拿来覆盖，没备份的拿来补。
     */
    fun selectByBackup(backedUp: Boolean) {
        selectMatched(if (backedUp) "没有已备份的" else "没有未备份的") {
            overview.containsKey(it.packageName) == backedUp
        }
    }

    /**
     * 多选：只勾选「有备份，但备份时的版本和现在装的不一样」的那些。
     *
     * 用来快速找出「备份过之后又更新过」的应用：这些应用的备份还是旧版本。
     * 版本取最近一次备份的 tag（[BackupEntry.version]），备份时就是 AppInfo.version 原样写进去的。
     */
    fun selectUpdated() {
        selectMatched("没有已更新的应用") {
            it.isVersionChangedFrom(overview[it.packageName]?.latest?.version)
        }
    }

    /** 多选：当前可见的应用取反。 */
    fun invertSelection() {
        val visible = visibleApps.mapTo(HashSet()) { it.packageName }
        val inverted = visible.filterNot { it in multiSelected }
        multiSelected = (multiSelected - visible) + inverted
    }

    /** 这次操作的目标应用 + 类型：多选模式下只取选中的应用。 */
    fun targets(): List<Pair<AppInfo, Set<BackupGroup>>> = apps.mapNotNull { app ->
        if (multiSelect && app.packageName !in multiSelected) return@mapNotNull null
        val kinds = kindsOf(app.packageName)
        if (kinds.isEmpty()) null else app to kinds
    }

    /**
     * 把这次勾选的目标连同选中的那条备份一起冻结成 [BatchItem]。
     *
     * 重试必须用这份快照，不能重新读 current 的 selected / overview.latest：
     * 操作过程中勾选、deletedKinds、备份概况都会变，重算就会跑到别的项或别的版本上。
     */
    fun batchItems(): List<BatchItem> = targets().map { (app, kinds) ->
        BatchItem(app, kinds, entryOf(app.packageName))
    }

    /** 新操作生成新 operationId 并登记待办；重试沿用旧 operationId 和剩余清单。 */
    fun resolveBatch(action: BatchAction, resume: Boolean): Pair<List<BatchItem>, Long>? {
        if (resume) {
            return viewModel.pendingBatch.value?.let { it.items to it.operationId }
        }
        val items = batchItems()
        if (items.isEmpty()) return null
        val operationId = System.currentTimeMillis()
        viewModel.setPending(
            PendingBatch(
                action = action,
                items = items,
                operationId = operationId,
                origin = BatchOrigin.BATCH,
                batchMode = mode,
                batchTab = tab.name,
                userId = currentUserId
            )
        )
        return items to operationId
    }

    /**
     * 批量执行，逐个应用跑 [action]。
     *
     * 进度弹窗和应用详情页共用：显示当前应用的步骤，副标题是「3/10 应用名」。
     *
     * @param onFinished 整批跑完后调一次。用来做「一批只做一次」的收尾
     */
    fun runBatch(
        title: String,
        doneTitle: String,
        isRestore: Boolean,
        list: List<BatchItem>,
        stepsOf: (BatchItem) -> List<BackupStep>,
        onFinished: (suspend (successCount: Int) -> Unit)? = null,
        action: suspend (BatchItem, (BackupProgress) -> Unit) -> Result<Unit>
    ) {
        if (list.isEmpty()) {
            AppLog.toastOnMain("请先勾选要操作的内容")
            return
        }
        progressTitle = title
        progressDoneTitle = doneTitle
        progressRestore = isRestore
        progressError = null
        progressErrorDetail = null
        connectionInterrupted = false
        cleanedBackups = 0
        progressSubtitle = list.first().app.name.ifBlank { list.first().app.packageName }
        progressSections = emptyList()
        running = true
        showProgress = true
        total = list.size
        finished = 0

        val actionLabel = title.removePrefix("正在")
        BackupNotifier.start(
            context = context,
            action = actionLabel,
            appName = list.first().app.name,
            packageName = list.first().app.packageName,
            userId = list.first().app.userId,
            appIndex = 1,
            appTotal = list.size
        )

        scope.launch {
            var failed = 0
            var aborted = false
            // 未完成清单：每成功一项就划掉，失败和没跑到的原样留着
            val remaining = list.toMutableList()
            try {
                for (item in list) {
                    val app = item.app
                    val appSteps = stepsOf(item)
                    progressSubtitle = if (total > 1) {
                        "${finished + 1}/$total  ${app.name}"
                    } else {
                        app.name.ifBlank { app.packageName }
                    }
                    // 每个应用追加一段，之前成功的记录保留在窗口里
                    progressSections = progressSections + ProgressSection(
                        title = app.name,
                        steps = appSteps
                    )
                    // 通知会话绑定「本项 + 第几个 / 共几个」，进度上报只传进度本身
                    val session = NotifierSession(
                        context = context,
                        action = actionLabel,
                        app = app,
                        appIndex = finished + 1,
                        appTotal = total
                    )
                    session.updateApp(appSteps.size)

                    // runner 负责推进度、断连分类、失败标记；这里只管每项的业务调用
                    val outcome = runner.run(
                        steps = appSteps,
                        onSteps = { steps ->
                            val last = progressSections.last()
                            progressSections = progressSections.dropLast(1) +
                                    last.copy(steps = steps)
                        }
                    ) { onProgress ->
                        action(item) { progress ->
                            onProgress(progress)
                            session.update(
                                progress,
                                appSteps.indexOfFirst { it.kind.key == progress.stage },
                                appSteps.size
                            )
                        }
                    }

                    when (outcome) {
                        OperationOutcome.Success -> {
                            remaining.remove(item)
                            viewModel.updatePendingItems(remaining.toList())
                        }

                        is OperationOutcome.Failed -> {
                            failed++
                            AppLog.e(progressTitle, "${app.name} 失败", outcome.error)
                            progressError = outcome.error.message ?: "操作失败"
                            progressErrorDetail = BackendErrors.detailOf(outcome.error)
                            // 404 / 其他 4xx：后面每项也只会同样失败，停批但不算断连
                            if (outcome.stopBatch) aborted = true
                        }

                        is OperationOutcome.Interrupted -> {
                            // 断连：记一次失败并停批，后面的应用原样留在未完成清单里
                            failed++
                            AppLog.e(progressTitle, "${app.name} 失败", outcome.error)
                            connectionInterrupted = true
                            // 断连也要说清是哪一种：HTTP 500 / 连接被拒 / rclone 的原话
                            progressError = outcome.error.message
                            progressErrorDetail = BackendErrors.detailOf(outcome.error)
                            aborted = true
                        }
                    }
                    finished++
                    if (aborted) break
                }
            } finally {
                // 停批 / 页面销毁时也要把最终剩余清单写回，tab 页的「继续未完成」才能拿到
                viewModel.updatePendingItems(remaining.toList())
                // 宿主销毁（转屏 / 切深色模式）会把 scope 一起取消，
                // 已经备份成功的那些应用仍然需要这份 apk，收尾不能跟着丢
                if (onFinished != null) {
                    withContext(NonCancellable) { onFinished(finished - failed) }
                }
            }
            running = false
            // 停批后有应用没跑到，成功数不能用 total - failed 反推
            val succeeded = finished - failed
            val notRun = total - finished
            progressSubtitle = buildString {
                append("完成 $succeeded/$total")
                if (failed > 0) append("，失败 $failed 个")
                if (notRun > 0) append("，未执行 $notRun 个")
                // 自动清理是收尾动作，说一句就够，不另开弹窗
                if (cleanedBackups > 0) append("，清理 $cleanedBackups 条旧备份")
            }
            if (aborted) {
                BackupNotifier.abort(context, actionLabel)
            } else {
                BackupNotifier.finish(context, actionLabel, failed, total)
            }
            // 勾选保留，方便连续操作
            reloadKey++

            // 备份 / 覆盖不改应用集合，只刷新备份数；删除 / 恢复可能改变，需要整表重读
            if (actionLabel == "备份" || actionLabel == "覆盖备份") {
                viewModel.refreshBackupInfo()
            } else {
                // 恢复可能装上了应用：清掉图标的负缓存，否则还是首字母占位块
                if (actionLabel == "恢复") AppIconStore.invalidateMissing()
                viewModel.loadList(scrollToTop = false)
            }
        }
    }

    fun startCreate(resume: Boolean = false) {
        val (items, operationId) = resolveBatch(BatchAction.CREATE, resume) ?: return
        // 记忆只在这里写：用户真的点了备份，这次勾选才算数。重试不重复写。
        if (!resume) commitKinds()
        // 整批共用一个批次标识：仓库只打开一次（scrypt + 读索引 563ms）。
        // 重试沿用同一个值，中途已写入的快照和补齐的快照时间戳相同，不会多出一条备份。
        val batchId = operationId.toString()

        runBatch(
            title = "正在备份",
            doneTitle = "备份成功",
            isRestore = false,
            list = items,
            stepsOf = { item -> planner.backupSteps(item.kinds) },
            onFinished = { successCount ->
                if (successCount > 0) writer.exportSelfApk()
            }
        ) { item, onProgress ->
            // 图标有没有备份过，概况里已经带了，不用每个应用再查一次仓库
            val summary = overview[MediaPath.backupKey(item.app.packageName)]
            backupCase.backup(
                app = item.app,
                groups = item.kinds,
                onProgress = onProgress,
                operationId = operationId,
                batchId = batchId,
                iconAlreadyBackedUp = summary?.hasIcon,
                // 同类型最新快照的 id：给 rustic 当 parent，省掉它自己列一遍全部快照
                parentIds = summary?.latest?.snapshots
                    ?.mapNotNull { snapshot -> snapshot.kind()?.let { it to snapshot.id } }
                    ?.toMap(),
                // 概况里已经有备份次数：没到保留上限就不用为清理再查一次仓库
                knownBackupCount = summary?.count
            ).map { cleaned ->
                cleanedBackups += cleaned
            }
        }
    }

    fun startDelete(resume: Boolean = false) {
        val (items, _) = resolveBatch(BatchAction.DELETE, resume) ?: return
        // 锁定的删不掉：整项跳过，别让它以「失败」的样子出现在结果里
        val (locked, deletable) = items.partition { it.entry?.locked == true }
        if (locked.isNotEmpty()) {
            AppLog.toastOnMain("${locked.size} 个应用的备份已锁定，已跳过")
        }
        if (deletable.isEmpty()) return

        runBatch(
            title = "正在删除",
            doneTitle = "删除成功",
            isRestore = false,
            list = deletable,
            stepsOf = { emptyList() }
        ) { item, _ ->
            val entry = item.entry
                ?: return@runBatch Result.failure(IllegalStateException("没有可删除的备份"))

            writer.deleteSelected(entry, item.kinds).onSuccess {
                // 删掉的类型立刻取消勾选并禁止再勾：仓库里已经没有它们了
                selected[item.app.packageName] = kindsOf(item.app.packageName) - item.kinds
                deletedKinds = deletedKinds +
                        (item.app.packageName to deletedKinds[item.app.packageName].orEmpty() + item.kinds)
                // 详情页选过来的那条备份已经变了，别再用它算「可勾选类型」
                viewModel.selectedEntries.remove(item.app.packageName)
            }
        }
    }

    fun startOverwrite(resume: Boolean = false) {
        val (items, operationId) = resolveBatch(BatchAction.OVERWRITE, resume) ?: return
        // 覆盖要删旧快照，锁定的删不掉：整项跳过，别跑到一半才报错
        val (locked, overwritable) = items.partition { it.entry?.locked == true }
        if (locked.isNotEmpty()) {
            AppLog.toastOnMain("${locked.size} 个应用的备份已锁定，已跳过")
        }
        if (overwritable.isEmpty()) return
        val batchId = operationId.toString()

        runBatch(
            title = "正在覆盖备份",
            doneTitle = "覆盖成功",
            isRestore = false,
            list = overwritable,
            stepsOf = { item -> planner.backupSteps(item.kinds) },
            onFinished = { successCount ->
                if (successCount > 0) writer.exportSelfApk()
            }
        ) { item, onProgress ->
            val entry = item.entry
                ?: return@runBatch Result.failure(IllegalStateException("没有可覆盖的备份"))
            backupCase.overwrite(item.app, entry, item.kinds, onProgress, batchId, operationId)
        }
    }

    fun startRestore(resume: Boolean = false) {
        val (items, _) = resolveBatch(BatchAction.RESTORE, resume) ?: return
        ssaidRebootNeeded = false
        runBatch(
            title = "正在恢复",
            doneTitle = "恢复成功",
            isRestore = true,
            list = items,
            stepsOf = { item ->
                item.entry?.let {
                    planner.restoreSteps(restoreCase.plannedSnapshots(it, item.kinds))
                } ?: emptyList()
            }
        ) { item, onProgress ->
            val entry = item.entry
                ?: return@runBatch Result.failure(IllegalStateException("没有可恢复的备份"))
            restoreCase.restore(
                app = item.app,
                entry = entry,
                groups = item.kinds,
                installed = !item.app.onlyInBackup,
                onProgress = onProgress
            ).map { needsReboot ->
                // 任意一个应用写了设备标识，整批完成后都要重启才生效
                if (needsReboot) ssaidRebootNeeded = true
            }
        }
    }

    // 从 tab 页「更多」菜单点「继续未完成」跳回来后自动续跑
    val resumeRequested by viewModel.resumeRequested.collectAsState()
    LaunchedEffect(resumeRequested) {
        if (!resumeRequested) return@LaunchedEffect
        viewModel.resumeRequested.value = false
        val pending = viewModel.pendingBatch.value ?: return@LaunchedEffect
        if (pending.origin != BatchOrigin.BATCH) return@LaunchedEffect
        when (pending.action) {
            BatchAction.CREATE -> startCreate(resume = true)
            BatchAction.OVERWRITE -> startOverwrite(resume = true)
            BatchAction.RESTORE -> startRestore(resume = true)
            BatchAction.DELETE -> startDelete(resume = true)
        }
    }

    val pageBackground = MaterialTheme.colorScheme.surfaceContainer
    val searchBarBackground = MaterialTheme.colorScheme.surfaceContainerHighest

    // 多选模式优先响应返回：先退出多选，再退页面
    BackHandler(enabled = multiSelect && !running) { exitMultiSelect() }

    // 备份进行中不允许离开，避免请求被打断
    BackHandler(enabled = running) { }

    var showHelp by remember { mutableStateOf(false) }
    // 加入黑名单前的确认：会把应用从所有列表里拿掉
    var showBlocklistConfirm by remember { mutableStateOf(false) }
    // 批量改标签
    var showTagsDialog by remember { mutableStateOf(false) }

    // 页面被销毁（切用户等）时别把前台服务和通知留在通知栏
    DisposableEffect(Unit) {
        onDispose { if (running) BackupNotifier.cancel(context) }
    }

    // 统计文字里的类型：单目标页就是列头那几列；多目标页是这一页所有目标的 kinds
    val summaryKinds = columnKinds.ifEmpty { targets.flatMap { it.kinds }.distinct() }
    val selectedCounts = summaryKinds.associateWith { kind ->
        apps.count { kind in kindsOf(it.packageName) }
    }
    val selectedApps = selected.size

    // 底部按钮能不能点：多选模式下只看选中的应用里有没有可操作的
    val actionableCount = if (multiSelect) {
        apps.count { it.packageName in multiSelected && kindsOf(it.packageName).isNotEmpty() }
    } else {
        selectedApps
    }

    // 顶部四个列头勾选框的作用范围：多选模式下只作用于多选里的行，否则是当前可见的全部行
    val controlledApps = if (multiSelect) {
        visibleApps.filter { it.packageName in multiSelected }
    } else {
        visibleApps
    }


    Scaffold(
        containerColor = pageBackground,
        topBar = {
            AppTopBar(
                viewModel = viewModel,
                title = if (mode == BackupBatchMode.CREATE) "新建备份" else "管理备份",
                // 应用和文件夹都「属于某个用户」；这一页的行是按当前用户展开的，切用户有意义
                showUserButton = targets.any { it.isApp || it == BackupTarget.DIR },
                // 系统数据页是固定三行，没有可排序的内容
                showSortMenu = tab != HomeTab.OTHERS,
                // 文件夹页只留「倒序」；只有应用页需要四种排序方式
                showSortTypes = targets.any { it.isApp },
                // 排序菜单的第三项：应用页能按「版本变了」置顶，文件夹 / 系统数据页没有版本可比
                sortMenuExtra = if (targets.any { it.isApp }) {
                    SortMenuExtra.PIN_DIFFERENT_VERSIONS
                } else {
                    SortMenuExtra.NONE
                },
                // 标签是应用概念：文件 / 系统数据目标的批量页没有可筛的标签
                onFilterByTag = if (targets.any { it.isApp }) onOpenTagFilter else null,
                searchOpen = searchOpen,
                searchQueryText = searchQuery,
                onToggleSearch = {
                    searchOpen = !searchOpen
                    if (!searchOpen) searchQuery = ""
                },
                onSearchQueryChange = { searchQuery = it },
                pageBackground = pageBackground,
                searchBarBackground = searchBarBackground,
                // 多选时顶栏变成「已选择 N 项 + 全选 / 反选」
                selectionMode = multiSelect,
                selectionCount = multiSelected.size,
                allSelected = visibleApps.isNotEmpty() &&
                        visibleApps.all { it.packageName in multiSelected },
                onSelectAll = { selectAllVisible() },
                onInvert = { invertSelection() },
                // 只有应用页有黑名单和标签；文件页的多选是一批路径，两个概念都不适用
                selectionMoreMenuContent = if (targets.any { it.isApp }) {
                    { onDismiss ->
                        DropdownMenuItem(
                            text = { Text("标签（${multiSelected.size}）") },
                            enabled = multiSelected.isNotEmpty(),
                            onClick = {
                                onDismiss()
                                showTagsDialog = true
                            }
                        )
                        DropdownMenuItem(
                            text = { Text("加入黑名单（${multiSelected.size}）") },
                            enabled = multiSelected.isNotEmpty(),
                            onClick = {
                                onDismiss()
                                showBlocklistConfirm = true
                            }
                        )
                    }
                } else {
                    null
                },
                navigationIcon = {
                    // 多选中点返回先退出多选，再退页面
                    IconButton(
                        onClick = { if (multiSelect) exitMultiSelect() else onBack() },
                        enabled = !running
                    ) {
                        Icon(
                            Icons.AutoMirrored.Filled.ArrowBack,
                            contentDescription = if (multiSelect) "退出多选" else "返回"
                        )
                    }
                },
                // 两个批量页互相切换，不再显示「新建 / 管理」入口
                moreMenuContent = { onDismiss ->
                    DropdownMenuItem(
                        text = {
                            Text(
                                if (mode == BackupBatchMode.CREATE) {
                                    "切换到管理备份"
                                } else {
                                    "切换到新建备份"
                                }
                            )
                        },
                        onClick = {
                            onDismiss()
                            onSwitchMode()
                        }
                    )

                    DropdownMenuItem(
                        text = { Text("选中已备份的") },
                        onClick = {
                            onDismiss()
                            selectByBackup(backedUp = true)
                        }
                    )
                    DropdownMenuItem(
                        text = { Text("选中未备份的") },
                        onClick = {
                            onDismiss()
                            selectByBackup(backedUp = false)
                        }
                    )

                    // 只有应用页才有「版本更新」这回事：文件夹 / 系统数据没有版本可比。
                    // 新建和管理都放 —— 管理页同样需要快速挑出「备份是旧版本」的那批去删或恢复。
                    if (targets.any { it.isApp }) {
                        DropdownMenuItem(
                            text = { Text("选中已更新的应用") },
                            onClick = {
                                onDismiss()
                                selectUpdated()
                            }
                        )
                    }

                    // 管理页的勾选来自仓库里的类型，没有「上次怎么勾」这回事
                    if (mode == BackupBatchMode.CREATE) {
                        DropdownMenuItem(
                            text = { Text("恢复上次的勾选") },
                            onClick = {
                                onDismiss()
                                applyLastBackup()
                            }
                        )
                    }

                    DropdownMenuItem(
                        text = { Text("帮助") },
                        onClick = {
                            onDismiss()
                            showHelp = true
                        }
                    )
                }
            )
        }
    ) { paddingValues ->
        Column(
            modifier = Modifier
                .fillMaxSize()
                .padding(paddingValues)
        ) {
            // 统计 + 列头勾选框固定在列表上方，不跟着滚动
            SelectionHeader(
                appCount = visibleApps.size,
                hasBackupOnly = mode == BackupBatchMode.MANAGE,
                selectedApps = selectedApps,
                counts = selectedCounts,
                currentUser = currentUserName,
                columns = columnKinds,
                unit = unit,
                enabled = !multiSelect || controlledApps.isNotEmpty(),
                allChecked = controlledApps.isNotEmpty() &&
                        controlledApps.all {
                            kindsOf(it.packageName).containsAll(availableKindsOf(it.packageName))
                        },
                columnChecked = { kind ->
                    val rows = controlledApps.filter { kind in availableKindsOf(it.packageName) }
                    rows.isNotEmpty() && rows.all { kind in kindsOf(it.packageName) }
                },
                onToggleAll = { toggleAll(controlledApps) },
                onToggleColumn = { kind -> toggleColumn(controlledApps, kind) },
                modifier = Modifier.padding(horizontal = 16.dp)
            )

            AppListContainer(
                items = visibleApps,
                modifier = Modifier.weight(1f),
                state = listState,
                // 顶部不留白，紧贴 header
                contentPadding = PaddingValues(
                    start = 16.dp,
                    end = 16.dp,
                    top = 0.dp,
                    bottom = 8.dp
                ),
                key = { _, app -> app.packageName }
            ) { _, app, shape ->
                BackupSelectRow(
                    app = app,
                    target = targetOfRow(app.packageName),
                    summary = overview[MediaPath.backupKey(app.packageName)],
                    entry = entryOf(app.packageName),
                    showBackupTime = mode == BackupBatchMode.MANAGE,
                    sortType = sortType,
                    kinds = kindsOf(app.packageName),
                    availableKinds = availableKindsOf(app.packageName),
                    // 列头只在单目标页显示；每行的勾选框永远按它自己的 target 画
                    columns = columnKinds.ifEmpty { targetOfRow(app.packageName).kinds },
                    shape = shape,
                    multiSelect = multiSelect,
                    selected = app.packageName in multiSelected,
                    swipeEnabled = !running,
                    onToggleKind = { toggleKind(app, it) },
                    onToggleApp = { if (multiSelect) toggleInMultiSelect(app) else toggleApp(app) },
                    // 多选模式下这一列不再可点，点击交给整行（只切换选中）
                    onOpenDetail = { onOpenAppDetail(app) },
                    onSwipeSelect = { onRowSwiped(app) },
                    exists = viewModel.dirExists(app.packageName)
                )
            }

            BatchActionBar(
                mode = mode,
                actionableCount = actionableCount,
                running = running,
                onCreate = { if (doubleClickGuard.consume("create")) startCreate() },
                onDelete = { if (doubleClickGuard.consume("delete")) startDelete() },
                onOverwrite = { if (doubleClickGuard.consume("overwrite")) startOverwrite() },
                onRestore = { if (doubleClickGuard.consume("restore")) startRestore() }
            )
        }
    }

    if (showProgress) {
        BackupProgressDialog(
            title = progressTitle,
            doneTitle = progressDoneTitle,
            subtitle = progressSubtitle,
            sections = progressSections,
            isRestore = progressRestore,
            error = progressError,
            errorDetail = progressErrorDetail,
            running = running,
            onDismiss = {
                showProgress = false
                connectionInterrupted = false
            },
            connectionInterrupted = connectionInterrupted,
            footerHint = if (ssaidRebootNeeded) {
                "设备标识已写入，重启手机后生效；重启前请不要打开刚恢复的应用。"
            } else {
                null
            }
        )
    }

    if (showTagsDialog) {
        // 用 apps 而不是 visibleApps：搜索后已选的行可能不可见
        val selectedPackages = apps
            .filter { it.packageName in multiSelected }
            .map { it.packageName }
        val usage = remember(tagMap) { viewModel.tagUsage() }
        EditTagsDialog(
            packages = selectedPackages,
            tagMap = tagMap,
            allTags = viewModel.allTags(),
            usage = usage,
            onConfirm = { tags ->
                viewModel.setTags(selectedPackages, tags)
                showTagsDialog = false
            },
            onDismiss = { showTagsDialog = false }
        )
    }

    if (showBlocklistConfirm) {
        AddToBlocklistDialog(
            // 用 apps 而不是 visibleApps：搜索后已选的行可能不可见
            apps = apps.filter { it.packageName in multiSelected },
            onDismiss = { showBlocklistConfirm = false },
            onConfirmed = {
                // 勾选也要清：不清会多算，备份还会带上已拉黑的应用
                multiSelected.forEach { selected.remove(it) }
                showBlocklistConfirm = false
                exitMultiSelect()
            }
        )
    }

    if (showHelp) {
        BackupHelpDialog(
            lines = listOf(
                "选项：点击图标反选整行",
                "多选：右滑某个应用进入多选，再右滑另一个应用会选中两者之间的全部应用",
                "多选模式下点应用只切换选中、不进详情，顶部的复选框、底部的按钮也只作用于选中的应用",
            ) + targets.flatMap { TargetSpecs.of(it).helpLines }.distinct(),
            onDismiss = { showHelp = false }
        )
    }
}

/** 列表上方的统计 + 列头勾选框。多选模式下这四个勾选框只作用于已选中的行。 */
@Composable
private fun SelectionHeader(
    appCount: Int,
    hasBackupOnly: Boolean,
    selectedApps: Int,
    counts: Map<BackupGroup, Int>,
    currentUser: String,
    /** 这一页有哪些勾选单位（apk/user/data 或 dir）。 */
    columns: List<BackupGroup>,
    /** 统计文字里的单位：「个应用」/「个文件夹」。 */
    unit: String,
    /** 多选里一个都没选时，这四个勾选框没有作用对象，置灰。 */
    enabled: Boolean,
    allChecked: Boolean,
    columnChecked: (BackupGroup) -> Boolean,
    onToggleAll: () -> Unit,
    onToggleColumn: (BackupGroup) -> Unit,
    modifier: Modifier = Modifier
) {
    Row(
        modifier = modifier
            .fillMaxWidth()
            .padding(start = 16.dp, end = 16.dp, top = 0.dp, bottom = 6.dp),
        verticalAlignment = Alignment.CenterVertically
    ) {
        Column(modifier = Modifier.weight(1f)) {
            Text(
                text = if (hasBackupOnly) "$appCount ${unit}有备份" else "$appCount $unit",
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Bold,
                color = MaterialTheme.colorScheme.onSurface
            )
            Spacer(modifier = Modifier.height(1.dp))
            Text(
                text = if (selectedApps == 0) {
                    "已选择: " + counts.entries.joinToString(" ") { "${it.key.title}:0" }
                } else {
                    "已选择: " + counts.entries.joinToString(" ") { "${it.key.title}:${it.value}" }
                },
                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Normal),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis
            )
            Spacer(modifier = Modifier.height(1.dp))
            Text(
                text = "当前用户: $currentUser",
                style = MaterialTheme.typography.labelSmall.copy(fontWeight = FontWeight.Normal),
                color = MaterialTheme.colorScheme.onSurfaceVariant,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis
            )
        }

        KindCheckboxColumn(
            checked = allChecked,
            enabled = enabled,
            onToggle = onToggleAll,
            label = "all"
        )
        // 只有一种内容时（例如目录的 dir），「all」和那一列是一回事，只留 all
        if (columns.size > 1) columns.forEach { kind ->
            KindCheckboxColumn(
                checked = columnChecked(kind),
                enabled = enabled,
                onToggle = { onToggleColumn(kind) },
                label = kind.title
            )
        }
    }
}

/**
 * 批量页的一个勾选列：固定宽度、勾选框居中，可选下面挂一行标签。
 *
 * 表头（带标签）和行内（不带标签）共用这一个格子。列宽和勾选框尺寸只由
 * [KindColumnWidth] / [KindCheckboxSize] 决定，加新列时不会漏掉某处的对齐。
 */
@Composable
private fun KindCheckboxColumn(
    checked: Boolean,
    enabled: Boolean,
    onToggle: () -> Unit,
    label: String? = null,
) {
    Box(
        modifier = Modifier.width(KindColumnWidth),
        contentAlignment = Alignment.Center
    ) {
        Column(horizontalAlignment = Alignment.CenterHorizontally) {
            Checkbox(
                checked = checked,
                onCheckedChange = { onToggle() },
                enabled = enabled,
                modifier = Modifier.size(KindCheckboxSize)
            )
            if (label != null) {
                Text(
                    text = label,
                    style = MaterialTheme.typography.labelSmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
        }
    }
}

/** 一行：图标 + 名称/版本 + 备份数/包名 + 三个勾选框。多选选中时整行变蓝底。 */
@Composable
private fun BackupSelectRow(
    app: AppInfo,
    target: BackupTarget,
    summary: AppBackupSummary?,
    /** 要展示的那条备份（详情页里选过的优先）。 */
    entry: BackupEntry?,
    showBackupTime: Boolean,
    /** 当前排序方式：新建页跟着它显示安装 / 更新 / 备份时间。 */
    sortType: SortType,
    kinds: Set<BackupGroup>,
    availableKinds: Set<BackupGroup>,
    /** 这一页要画哪几列勾选框。 */
    columns: List<BackupGroup>,
    shape: Shape,
    /** 多选模式：点击只切换选中、不显示水波纹。 */
    multiSelect: Boolean,
    /** 在多选集合里：整行蓝底。 */
    selected: Boolean,
    /** 备份进行中时不允许滑动改选中。 */
    swipeEnabled: Boolean,
    onToggleKind: (BackupGroup) -> Unit,
    onToggleApp: () -> Unit,
    onOpenDetail: () -> Unit,
    onSwipeSelect: () -> Unit,
    /** 文件夹目标：目录现在还在不在（按当前用户算）；应用 / 固定目标传 true。 */
    exists: Boolean = true
) {
    val colors = MaterialTheme.colorScheme

    // 应用没装 / 文件夹被删 / 文件夹已移除备份目标：和列表页一样，图标置灰 + 标题划线
    val missing = target.isMissing(app) || (target == BackupTarget.DIR && !exists)

    // 备份版本只取一次：下面判变化、显示「> 备份版本」都用它
    val backupVersion = summary?.latest?.version

    // 备份时的版本和现在装的不一致：版本号标蓝。
    val versionChanged = app.isVersionChangedFrom(backupVersion, !missing)

    // 右滑选中：跟手位移 + 松手弹回（动画参数在 theme/Animation.kt）
    val swipe = rememberRowSwipeState(onSwipe = onSwipeSelect)

    // 多选选中时整行蓝底
    val rowColor by rememberRowSelectionColor(
        selected = multiSelect && selected,
        selectedColor = colors.rowSelectedBackground,
        normalColor = MaterialTheme.colorScheme.surface
    )

    // 多选里点击直接选中，不要水波纹
    val rowClick = if (multiSelect) {
        Modifier.clickable(
            interactionSource = remember { MutableInteractionSource() },
            indication = null,
            onClick = onToggleApp
        )
    } else {
        Modifier.clickable(onClick = onToggleApp)
    }

    Surface(
        modifier = Modifier
            .fillMaxWidth()
            .offset { IntOffset(swipe.offsetPx.roundToInt(), 0) }
            .draggable(
                state = swipe.draggableState,
                orientation = Orientation.Horizontal,
                enabled = swipeEnabled,
                onDragStopped = { swipe.release() }
            ),
        shape = shape,
        color = rowColor
    ) {
        Row(
            modifier = Modifier
                .fillMaxWidth()
                .then(rowClick)
                .padding(horizontal = 16.dp, vertical = 8.dp),
            verticalAlignment = Alignment.CenterVertically
        ) {
            Box(modifier = Modifier.dimmedWhen(missing)) {
                // 批量页不查仓库里的图标，省一次「有没有 icon 快照」的查询。
                TargetIconBox(target, app, size = 48.dp, useBackupIcon = false)
            }
            Spacer(modifier = Modifier.width(14.dp))

            // 点这一块进应用详情页；点行的其他地方是勾选。多选模式下整行都只切换选中
            val rowTone = when {
                missing -> RowTone.Missing
                target.isApp && app.isSystem -> RowTone.SystemApp
                else -> RowTone.Normal
            }
            RowTextBlock(
                modifier = Modifier
                    .weight(1f)
                    .then(if (multiSelect) Modifier else Modifier.clickable(onClick = onOpenDetail)),
                density = RowTextDensity.Compact,
                tone = rowTone,
                // 应用名加粗由 RowTextBlock 按密度给（Compact 档是 SemiBold）
                title = AnnotatedString(app.name),
                // 文件夹、系统数据没有版本号；版本行和标题同色
                subtitle = if (app.version.isNotBlank()) {
                    buildAnnotatedString {
                        append(app.version)
                        if (showBackupTime && target.isApp && versionChanged) {
                            withStyle(SpanStyle(color = colors.heighLightColor)) {
                                append(" > $backupVersion")
                            }
                        }
                    }
                } else {
                    null
                },
                subtitleColor = rowTitleColor(rowTone),
                caption = AnnotatedString(app.packageName),
                captionColor = MaterialTheme.colorScheme.onSurfaceVariant,
                captionMaxLines = 1,
                extra = {
                    RowTextLine(
                        text = AnnotatedString("${summary?.count ?: 0} 个备份"),
                        density = RowTextDensity.Compact
                    )
                    // 新建页：时间跟着排序方式变；按名称排序 / 时间戳无效 / 没备份就不显示这一行
                    if (target.isApp && !showBackupTime) {
                        sortTimeLabel(sortType, app, summary?.latest?.time)?.let { label ->
                            RowTextLine(text = AnnotatedString(label), density = RowTextDensity.Compact)
                        }
                    }
                    if (showBackupTime && entry != null) {
                        RowTextLine(
                            text = AnnotatedString("备份于 ${formatShortDateTime(entry.time)}"),
                            density = RowTextDensity.Compact
                        )
                        // 有备注就显示在时间下面，备注可能换行所以不限行数
                        entry.description?.takeIf { it.isNotBlank() }?.let { note ->
                            RowTextLine(
                                text = AnnotatedString(note),
                                density = RowTextDensity.Compact,
                                maxLines = Int.MAX_VALUE
                            )
                        }
                    }
                }
            )

            Row(horizontalArrangement = Arrangement.End) {
                columns.forEach { kind ->
                    KindCheckboxColumn(
                        checked = kind in kinds,
                        enabled = kind in availableKinds,
                        onToggle = { onToggleKind(kind) }
                    )
                }
            }
        }
    }
}

/**
 * 批量页底部操作栏。
 *
 * 新建模式只有一个「备份」大按钮；管理模式是删除 / 覆盖备份 / 恢复三个等高的次要按钮。
 * 三种操作都走双击确认，[DoubleClickGuard] 由调用方持有（key 各不相同），这里只负责排版。
 *
 * 没有任何可操作的行时全部置灰（[actionableCount] == 0），运行中也不可点。
 */
@Composable
private fun BatchActionBar(
    mode: BackupBatchMode,
    actionableCount: Int,
    running: Boolean,
    onCreate: () -> Unit,
    onDelete: () -> Unit,
    onOverwrite: () -> Unit,
    onRestore: () -> Unit,
) {
    val enabled = actionableCount > 0 && !running

    if (mode == BackupBatchMode.CREATE) {
        Button(
            onClick = onCreate,
            enabled = enabled,
            shape = MaterialTheme.shapes.large,
            modifier = Modifier
                .fillMaxWidth()
                .padding(horizontal = 16.dp, vertical = 12.dp)
                .height(52.dp)
        ) {
            Text("备份", style = MaterialTheme.typography.titleMedium)
        }
        return
    }

    Row(
        modifier = Modifier
            .fillMaxWidth()
            .padding(start = 16.dp, end = 16.dp, top = 4.dp, bottom = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp)
    ) {
        BatchActionButton("删除", 0.9f, enabled, destructive = true, onClick = onDelete)
        BatchActionButton("覆盖备份", 1.1f, enabled, onClick = onOverwrite)
        BatchActionButton("恢复", 1.4f, enabled, onClick = onRestore)
    }
}

/** [BatchActionBar] 里的一个次要按钮：宽度按权重分，高度固定 40dp。 */
@Composable
private fun RowScope.BatchActionButton(
    text: String,
    weight: Float,
    enabled: Boolean,
    destructive: Boolean = false,
    onClick: () -> Unit,
) {
    FilledTonalButton(
        onClick = onClick,
        enabled = enabled,
        shape = MaterialTheme.shapes.medium,
        contentPadding = PaddingValues(horizontal = 8.dp, vertical = 0.dp),
        modifier = Modifier
            .weight(weight)
            .height(40.dp)
    ) {
        Text(
            text = text,
            color = if (destructive) {
                MaterialTheme.colorScheme.error
            } else {
                Color.Unspecified
            },
            style = MaterialTheme.typography.bodyMedium
        )
    }
}
