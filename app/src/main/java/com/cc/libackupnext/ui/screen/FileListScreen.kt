package com.cc.libackupnext.ui.screen

import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.CreateNewFolder
import androidx.compose.material3.FloatingActionButton
import androidx.compose.material3.FloatingActionButtonDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.runtime.Composable
import androidx.compose.runtime.remember
import androidx.compose.ui.Modifier
import com.cc.libackupnext.data.AppBackupSummary
import com.cc.libackupnext.data.AppInfo
import com.cc.libackupnext.data.BackupTarget
import com.cc.libackupnext.data.FolderPickerLauncher
import com.cc.libackupnext.data.FolderPickerMode
import com.cc.libackupnext.data.MediaPath
import com.cc.libackupnext.ui.FloatingLayerElevation
import com.cc.libackupnext.util.AppLog

/**
 * 文件页：列出要备份的目录。
 *
 * 行由 [com.cc.libackupnext.data.dirRows] 算好（备份目标 ∪ 仓库里有备份的目录），
 * 这里只负责搜索、倒序和画。点一行进这个目录的「文件信息」页，快照 label 是 `<绝对路径>:dir`。
 */
@Composable
fun FileListScreen(
    /** 已经算好的行：带 `onlyInBackup`（已移除备份目标），目录在不在由渲染时判 */
    dirs: List<AppInfo>,
    summaries: Map<String, AppBackupSummary>,
    /** 每次从后台回到前台递增：让行重新算一遍「目录还在不在」（划线判据在渲染时算） */
    refreshTick: Int,
    /** 搜索词：按完整路径或文件夹名匹配，空串不过滤 */
    query: String,
    listState: LazyListState,
    onOpen: (AppInfo) -> Unit,
    onAdd: (String) -> Unit,
    /** 打开通用文件夹选择弹窗；可以回到文件系统根 "/"，备份根目录下的任意文件夹。 */
    onOpenFolderPicker: (FolderPickerLauncher) -> Unit = {},
    modifier: Modifier = Modifier,
    /** 倒序：顶栏排序菜单里唯一对文件夹列表生效的开关。 */
    reverse: Boolean = false,
    /** 下拉刷新：重算目录存在性 + 刷新备份数，具体动作由调用方给 */
    isRefreshing: Boolean = false,
    onRefresh: (() -> Unit)? = null,
    /** 目录现在还在不在（按当前用户算）；行是否划线由它决定 */
    exists: (String) -> Boolean = { true },
    /** 顶栏选中的用户：+ 号打开的文件夹选择器看他的空间 */
    currentUserId: Int = MediaPath.PRIMARY_USER_ID,
) {
    // 文件 tab 的 + 号：除了存储卷，也能进「根目录」选系统里的文件夹（备份由 :root 读写）
    val pickFolder: () -> Unit = {
        onOpenFolderPicker(
            FolderPickerLauncher(
                mode = FolderPickerMode.LOCAL,
                userId = currentUserId,
                allowRoot = true,
                onPick = { path ->
                    if (path == "/") {
                        // 弹窗在根目录已经收起了按钮，这里再挡一次：整盘备份没有意义
                        AppLog.toastOnMain("根目录不能整体作为备份目标，请选择其中的文件夹")
                    } else {
                        val row = dirs.firstOrNull { it.packageName == path }
                        // 只剩备份的行（已移除备份目标）再选一次 = 重新加回目标
                        if (row != null && !row.onlyInBackup) {
                            AppLog.toastOnMain("已经在列表里了")
                        } else {
                            onAdd(path)
                        }
                    }
                }
            )
        )
    }

    // 列表就是并集，不再按「磁盘上还在不在」筛行：目录被删了也要露出来（划线置灰），
    // 否则它一直留在备份目标里，界面上却够不着。
    // refreshTick 进 key 是为了让行重新算一次存在性 —— 划线判据在渲染时才读磁盘。
    val visible = remember(dirs, refreshTick, query, reverse) {
        val keyword = query.trim()
        val filtered = if (keyword.isEmpty()) {
            dirs
        } else {
            // 完整路径或文件夹名任一命中即可
            dirs.filter {
                it.packageName.contains(keyword, ignoreCase = true) ||
                        it.name.contains(keyword, ignoreCase = true)
            }
        }
        // 先过滤再反转：搜索命中的那几条也要按倒序展示
        if (reverse) filtered.asReversed() else filtered
    }

    TargetListScreen(
        rows = remember(visible) { visible.map { TargetRow(BackupTarget.DIR, it) } },
        summaries = summaries,
        listState = listState,
        onOpen = onOpen,
        modifier = modifier,
        isRefreshing = isRefreshing,
        onRefresh = onRefresh,
        exists = exists,
        // 右下角圆形按钮：打开全屏文件夹选择弹窗
        extraAction = {
            FloatingActionButton(
                onClick = pickFolder,
                containerColor = MaterialTheme.colorScheme.secondaryContainer,
                contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                elevation = FloatingActionButtonDefaults.elevation(
                    defaultElevation = FloatingLayerElevation,
                    pressedElevation = FloatingLayerElevation,
                    focusedElevation = FloatingLayerElevation,
                    hoveredElevation = FloatingLayerElevation
                )
            ) {
                Icon(Icons.Filled.CreateNewFolder, contentDescription = "添加文件夹")
            }
        }
    )
}
