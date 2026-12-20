package com.cc.libackupnext.data

/**
 * 整理仓库（prune）各阶段的 stage 名与展示文案。
 *
 * **[key] 必须与 rustic 的进度前缀一字不差**：Rust 侧 `BridgeProgress` 直接把 rustic
 * 传进来的 prefix 当 stage 写进共享内存（空前缀的阶段用 `set_title` 的文字，rustic 里
 * 两个都叫 `reading index...`），这份清单就是槽白名单。改了 key 就收不到对应阶段的进度。
 * [title] 是给用户看的动作名。
 *
 * 顺序即 rustic 的执行顺序，也是槽号顺序（收尾全量补读按槽号顺序投递，界面取最后一条
 * 就是最后执行的阶段）。
 */
enum class PruneStage(val key: String, val title: String) {
    /** 读索引（`to_indexed()` 与 `prune_plan` 各读一遍，同一个 stage 名）。 */
    READ_INDEX("reading index...", "读取索引"),

    /** 读全部快照。 */
    READ_SNAPSHOTS("reading snapshots...", "读取快照"),

    /** 从快照树里找出被引用的 blob。 */
    FIND_USED_BLOBS("finding used blobs...", "查找被引用的数据"),

    /** 列出仓库里现有的数据包（只有开始 / 结束，没有增量）。 */
    LIST_PACKS("getting packs from repository...", "列出数据包"),

    /** 删除未进索引的数据包。 */
    REMOVE_UNINDEXED_PACKS("removing unindexed packs...", "清理未索引的数据包"),

    /**
     * 重建索引。
     *
     * rustic 0.14.0 只设了长度、从不喂增量（不调 `inc`），没有真实进度可上报。
     */
    REBUILD_INDEX("rebuilding index...", "重建索引"),

    /** 重新打包半空的数据包，单位是字节。 */
    REPACKING("repacking...", "合并碎片数据"),

    /** 删除旧索引。 */
    REMOVE_OLD_INDEX_FILES("removing old index files...", "删除旧索引"),

    /** 删除旧数据包。 */
    REMOVE_OLD_DATA_PACKS("removing old data packs...", "删除旧数据包"),

    /** 删除旧目录包。 */
    REMOVE_OLD_TREE_PACKS("removing old tree packs...", "删除旧目录包");

    companion object {
        /** 上传字节计数槽（Rust 侧 `PRUNE_UPLOAD_STAGE` 必须一致），不是 rustic 阶段。 */
        const val TRANSFER_KEY = "@upload"

        /** 容错解析：认不出来的阶段返回 null。 */
        fun of(key: String): PruneStage? = entries.firstOrNull { it.key == key }

        /** 传给 `nativeSetProgress` 的槽清单（顺序即格号），末尾多留一格给上传计数。 */
        val stages: String = (entries.map { it.key } + TRANSFER_KEY).joinToString(",")
    }
}
