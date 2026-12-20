package com.cc.libackupnext.ui.util

import com.cc.libackupnext.data.PruneStage

/** 进度详情：重打包按字节，其余阶段按个数。 */
fun pruneProgressDetail(stage: PruneStage, current: Long, total: Long): String =
    if (stage == PruneStage.REPACKING) {
        "${formatSize(current.coerceAtMost(total))} / ${formatSize(total)}"
    } else {
        "${current.coerceAtMost(total)} / $total 项"
    }

/** 0..99：到 100% 就说明分母不准了，宁可停在 99 等真正完成。 */
fun prunePercent(current: Long, total: Long): Int =
    if (total <= 0) 0 else ((current * 100) / total).coerceIn(0L, 99L).toInt()
