package com.cc.libackupnext.ui.dialog

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.width
import androidx.compose.material3.ExperimentalMaterial3ExpressiveApi
import androidx.compose.material3.LinearWavyProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import com.cc.libackupnext.data.BackupProgress
import com.cc.libackupnext.data.PruneStage
import com.cc.libackupnext.ui.component.AppSurfaceDialog
import com.cc.libackupnext.ui.theme.rememberProgressFraction
import com.cc.libackupnext.ui.util.formatElapsed
import com.cc.libackupnext.ui.util.formatSize
import com.cc.libackupnext.ui.util.prunePercent
import com.cc.libackupnext.ui.util.pruneProgressDetail
import kotlinx.coroutines.delay

/**
 * 整理仓库（prune）进行中的进度弹窗：不可取消、不可关闭，避免中途退出损坏仓库。
 *
 * 阶段名和数值都来自 [PruneStage]（rustic 自己的阶段前缀）。没有真实增量的阶段
 * （还没收到第一帧、列数据包、重建索引）只显示阶段名和流动条，不画百分比。
 * 右上角：有上传网速（远程仓库）就只显示网速，否则显示百分比。
 *
 * @param progress 当前阶段状态；null 表示还没收到第一帧（正在清理孤儿图标）
 * @param speed 上传网速（字节/秒）；本地仓库 / 还没上传时是 0
 */
@OptIn(ExperimentalMaterial3ExpressiveApi::class)
@Composable
fun PruneProgressDialog(progress: BackupProgress?, speed: Long = 0L) {
    val stage = progress?.stage?.let { PruneStage.of(it) }
    val total = progress?.total ?: 0L
    val current = progress?.current ?: 0L
    // LIST_PACKS 只有开始 / 结束；REBUILD_INDEX 只设长度不喂 inc
    val indeterminate = stage == null ||
        stage == PruneStage.LIST_PACKS ||
        stage == PruneStage.REBUILD_INDEX ||
        total <= 0L
    // 只有这两个阶段会写远端
    val uploadStage = stage == PruneStage.REBUILD_INDEX || stage == PruneStage.REPACKING
    val speedText = if (uploadStage && speed > 0L) "${formatSize(speed)}/s" else null

    AppSurfaceDialog(
        onDismissRequest = { /* 运行过程中不允许关闭 */ },
        properties = DialogProperties(
            dismissOnBackPress = false,
            dismissOnClickOutside = false
        ),
        title = "正在整理仓库"
    ) {
        // 已用时间从弹窗第一次组合开始算（和备份 / 恢复弹窗一致）
        val startedAt = remember { SystemClock.elapsedRealtime() }
        var now by remember { mutableLongStateOf(startedAt) }
        LaunchedEffect(Unit) {
            while (true) {
                now = SystemClock.elapsedRealtime()
                delay(1_000)
            }
        }
        val elapsed = (now - startedAt).coerceAtLeast(0)

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween,
            verticalAlignment = Alignment.CenterVertically
        ) {
            Text(
                text = if (stage == null) "正在准备…" else stage.title,
                style = MaterialTheme.typography.bodyMedium,
                fontWeight = FontWeight.Medium,
                modifier = Modifier.weight(1f, fill = false),
                maxLines = 1,
                overflow = TextOverflow.Ellipsis
            )
            if (speedText != null) {
                Spacer(modifier = Modifier.width(8.dp))
                Text(
                    text = speedText,
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
            } else if (!indeterminate) {
                Spacer(modifier = Modifier.width(8.dp))
                Text(
                    text = "${prunePercent(current, total)}%",
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant
                )
            }
        }

        Spacer(modifier = Modifier.height(10.dp))
        if (indeterminate) {
            LinearWavyProgressIndicator(modifier = Modifier.fillMaxWidth())
        } else {
            val target = (current.toDouble() / total).coerceIn(0.0, 0.99).toFloat()
            // 线性缓动匀速追赶，和备份 / 恢复的进度条一致
            val fraction by rememberProgressFraction(target)
            // 波幅固定：默认实现会随进度衰减，99% 时压成一条直线
            val amplitude = with(LocalDensity.current) { 3.dp.toPx() }
            LinearWavyProgressIndicator(
                progress = { fraction },
                amplitude = { amplitude },
                modifier = Modifier.fillMaxWidth()
            )
        }
        Spacer(modifier = Modifier.height(10.dp))

        Row(
            modifier = Modifier.fillMaxWidth(),
            horizontalArrangement = Arrangement.SpaceBetween
        ) {
            Text(
                text = stage?.takeIf { !indeterminate }
                    ?.let { pruneProgressDetail(it, current, total) }
                    .orEmpty(),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
            Text(
                text = "已用 ${formatElapsed(elapsed)}",
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant
            )
        }

        Spacer(modifier = Modifier.height(12.dp))
        Text(
            text = "正在清理无用的数据，请勿关闭应用…",
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant
        )
    }
}
