package com.cc.libackupnext.service.gateway

import android.os.SystemClock
import com.cc.libackupnext.data.AppInfo
import com.cc.libackupnext.data.BackupEntry
import com.cc.libackupnext.data.BackupGroup
import com.cc.libackupnext.data.BackupProgress
import com.cc.libackupnext.data.BackupRequest
import com.cc.libackupnext.data.BackupSnapshot
import com.cc.libackupnext.data.BackupTarget
import com.cc.libackupnext.data.PruneStage
import com.cc.libackupnext.data.Retention
import com.cc.libackupnext.data.SnapshotKind
import com.cc.libackupnext.data.SnapshotOverride
import com.cc.libackupnext.data.json.BackupOptions
import com.cc.libackupnext.data.json.CleanupResponse
import com.cc.libackupnext.data.json.DeleteSnapshotsRequest
import com.cc.libackupnext.data.json.DeleteSnapshotsResponse
import com.cc.libackupnext.data.json.EstimateResponse
import com.cc.libackupnext.data.json.RestoreKindItem
import com.cc.libackupnext.data.json.RestoreSnapshotsRequest
import com.cc.libackupnext.data.json.SetSnapshotLockRequest
import com.cc.libackupnext.data.json.SnapshotOverrideDto
import com.cc.libackupnext.data.json.UpdateDescriptionRequest
import com.cc.libackupnext.data.kind
import com.cc.libackupnext.data.prefs.BackupPrefs
import com.cc.libackupnext.data.prefs.RepoPrefs
import com.cc.libackupnext.service.gateway.RusticSession.Companion.EMPTY_REQUEST
import com.cc.libackupnext.service.gateway.RusticSession.Companion.TAG
import com.cc.libackupnext.service.json.parseJson
import com.cc.libackupnext.service.json.toJsonText
import com.cc.libackupnext.service.progress.ProgressChannel
import com.cc.libackupnext.service.rclone.RcloneClient
import com.cc.libackupnext.util.AppLog
import com.topjohnwu.superuser.Shell
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import java.util.concurrent.atomic.AtomicBoolean
import kotlinx.coroutines.withContext

/**
 * 仓库的写入实现。
 *
 * 每个方法对应**一次 IPC**，参数就是这次命令需要的东西。
 * 不判断「该不该写」、不做暂停 / 清理 / 导出 —— 那些在 `service/usecase`。
 */
internal class RusticWriterGateway(
    private val session: RusticSession,
    private val reader: RepoReader,
    private val repoPrefs: RepoPrefs,
    private val backupPrefs: BackupPrefs,
) : RepoWriter {

    private companion object {
        /** 传输统计的轮询间隔：rclone 自己的 stats 也是秒级刷新，再密没有新信息。 */
        const val TRANSFER_POLL_INTERVAL_MS = 500L
    }

    /** 当前步骤名：传输帧只带字节数，步骤名靠进度回调补。binder 线程写、轮询协程读，故 `@Volatile`。 */
    @Volatile
    private var transferStage: String = ""

    /** 是否已收到第一条字节进度帧：在那之前还在下载索引，取基线会虚高。 */
    @Volatile
    private var transferStarted: Boolean = false

    /** 起一个轮询协程合成传输帧；本地仓库不需要，返回 null。 */
    private fun CoroutineScope.startTransferMonitor(
        onProgress: (BackupProgress) -> Unit
    ): Job? {
        transferStage = ""
        transferStarted = false
        if (!repoPrefs.isRemote) return null
        return launch {
            try {
                pollTransfer(onProgress)
            } catch (t: CancellationException) {
                // 操作结束时的正常退出，不能吞：吞了 while 会继续转
                throw t
            } catch (t: Throwable) {
                // 轮询失败只是少了「已上传 / 已下载」这一行，绝不能拖垮操作本身
                AppLog.w(TAG, "传输统计轮询失败", t)
            }
        }
    }

    override suspend fun write(
        request: BackupRequest,
        overrides: Map<String, SnapshotOverride>,
        deleteIds: List<String>,
        batchId: String?,
        operationId: Long,
        iconAlreadyBackedUp: Boolean?,
        parentIds: Map<SnapshotKind, String>?,
        onProgress: (BackupProgress) -> Unit
    ): Result<Unit> = withContext(Dispatchers.IO) {
        val op = AppLog.startOperation("backup", request.packageName)
        val startedAt = System.currentTimeMillis()
        // 传输帧（主进程自己合成的上传量）和槽帧走同一条回调，读端按 state / full 区分
        val transferMonitor = startTransferMonitor(onProgress)
        val channel = ProgressChannel.open()
        val stopped = AtomicBoolean(false)
        val deliver: (BackupProgress) -> Unit = { parsed ->
            if (parsed.stage.isNotBlank()) transferStage = parsed.stage
            if (parsed.full) transferStarted = true
            // 中断帧一到就停掉上传量轮询：条和「已上传」都停在那一刻
            if (parsed.state == BackupProgress.STATE_INTERRUPTED && stopped.compareAndSet(false, true)) {
                transferMonitor?.cancel()
            }
            onProgress(parsed)
        }
        val pump = channel?.let { ch -> launch { ch.pump(deliver) } }
        try {
            // 目录 / 系统数据都没有图标，跳过这一步（系统数据也就不用去仓库里查了）
            val isDir = request.packageName.startsWith('/')
            val isFixed = request.packageName in BackupTarget.fixedIds

            // 图标只保留一份：仓库里已有 pkg:icon 就不再备份。
            // 批量备份时调用方已经知道答案（来自备份概况），不用再查一遍。
            val hasIcon = isDir || isFixed || iconAlreadyBackedUp ?: reader.listSnapshots(
                packageName = request.packageName
            ).getOrThrow().any { it.label == "${request.packageName}:${SnapshotKind.ICON.key}" }

            // op 透传到 :root，两侧日志用同一个 op 串起来
            val payload = BackupOptions(
                op = op,
                packageName = request.packageName,
                appName = request.appName,
                version = request.version,
                userId = request.userId,
                // 这些 key 就是 RusticRequestBuilder 里读取的那几项
                apk = request.backupApk,
                obb = request.backupObb,
                user = request.backupUser,
                data = request.backupData,
                permissions = request.backupPermissions,
                kinds = request.kinds,
                timestamp = operationId,
                includeIcon = !hasIcon && !isDir,
                parents = parentIds?.takeIf { it.isNotEmpty() }?.mapKeys { it.key.key },
                // 同批次的多个应用共用一次「打开仓库 + 读索引」
                batch = batchId?.takeIf { it.isNotBlank() },
                overrides = overrides.takeIf { it.isNotEmpty() }?.mapValues { (_, override) ->
                    SnapshotOverrideDto(
                        label = override.label,
                        tags = override.tags,
                        description = override.description
                    )
                }
            )

            val reply = session.remote.call {
                session.service().backup(payload.toJsonText(), channel?.shared)
            }
            parseRusticReply(reply)?.let { failure ->
                AppLog.finishOperation(
                    op, "backup", request.packageName, startedAt, "failed: ${failure.message}"
                )
                return@withContext Result.failure(session.remote.error(failure))
            }

            // 覆盖备份：新的写成功了再删旧的
            if (deleteIds.isNotEmpty()) {
                val deleteRequest = DeleteSnapshotsRequest(ids = deleteIds)
                val raw = session.remote.call {
                    session.service().deleteSnapshots(deleteRequest.toJsonText())
                }
                val deleteFailure = parseRusticReply(raw)
                if (deleteFailure != null) {
                    AppLog.finishOperation(
                        op, "backup", request.packageName, startedAt,
                        "failed: 删除旧快照 ${deleteFailure.message}"
                    )
                    return@withContext Result.failure(session.remote.error(deleteFailure))
                }
                // 正常在 usecase 就拦住了；走到这里说明列表是旧的，必须报出来
                val skipped = runCatching {
                    raw.parseJson<DeleteSnapshotsResponse>().skipped
                }.getOrDefault(0)
                if (skipped > 0) {
                    AppLog.finishOperation(
                        op, "backup", request.packageName, startedAt,
                        "failed: 旧快照已锁定（skipped=$skipped）"
                    )
                    return@withContext Result.failure(
                        IllegalStateException("旧备份已锁定，覆盖未完成")
                    )
                }
            }

            AppLog.finishOperation(op, "backup", request.packageName, startedAt, "ok")
            Result.success(Unit)
        } catch (t: Throwable) {
            AppLog.e(TAG, "backup failed", t, op)
            AppLog.finishOperation(op, "backup", request.packageName, startedAt, "failed: ${t.message}")
            Result.failure(session.remote.failure(t))
        } finally {
            pump?.cancel()
            // 收尾**全量**补读一次：不看「变没变」，把每一格的最终状态都重放一遍。
            // 这一步是幂等的，能兜住中途任何一次漏送（轮询没赶上 / 某次回调出错），
            // 保证「操作结束时该有的步骤一个都不少」。
            runCatching { channel?.drainAll(deliver) }
            channel?.close()
            transferMonitor?.cancel()
        }
    }

    /**
     * 轮询 `core/stats` 合成传输帧。
     *
     * rustic 的字节进度到打包器为止，上传慢时分子静止；`core/stats` 的累计字节才是真实过网量，
     * 减基线得本次传输量，换步骤时重置基线。
     */
    private suspend fun pollTransfer(onProgress: (BackupProgress) -> Unit) {
        var baseline = -1L
        var stage = ""
        var lastBytes = 0L
        var lastAt = 0L

        while (true) {
            delay(TRANSFER_POLL_INTERVAL_MS)
            // 索引还没读完 / 还没有可挂的步骤：取基线会算错，等下一轮
            if (!transferStarted) continue
            val current = transferStage
            if (current.isBlank()) continue
            val stats = RcloneClient.transferStats() ?: continue
            val now = SystemClock.elapsedRealtime()

            if (baseline < 0 || current != stage) {
                stage = current
                baseline = stats.bytes
                lastBytes = 0
                lastAt = now
            }
            val transferred = (stats.bytes - baseline).coerceAtLeast(0)
            val elapsed = now - lastAt
            val speed = if (elapsed > 0) {
                ((transferred - lastBytes) * 1000 / elapsed).coerceAtLeast(0)
            } else {
                0
            }
            lastBytes = transferred
            lastAt = now

            onProgress(
                BackupProgress(
                    stage = stage,
                    state = BackupProgress.STATE_TRANSFER,
                    transferred = transferred,
                    transferSpeed = speed
                )
            )
        }
    }

    override suspend fun restoreSnapshots(
        app: AppInfo,
        snapshots: List<BackupSnapshot>,
        onProgress: (BackupProgress) -> Unit
    ): Result<Unit> = withContext(Dispatchers.IO) {
        val op = AppLog.startOperation("restore", app.packageName)
        val startedAt = System.currentTimeMillis()
        // 远程恢复同样会「卡」：restore 的字节进度是文件粒度，实时下载量只能靠传输帧
        val transferMonitor = startTransferMonitor(onProgress)
        val channel = ProgressChannel.open()
        val stopped = AtomicBoolean(false)
        val deliver: (BackupProgress) -> Unit = { parsed ->
            if (parsed.stage.isNotBlank()) transferStage = parsed.stage
            if (parsed.full) transferStarted = true
            if (parsed.state == BackupProgress.STATE_INTERRUPTED && stopped.compareAndSet(false, true)) {
                transferMonitor?.cancel()
            }
            onProgress(parsed)
        }
        val pump = channel?.let { ch -> launch { ch.pump(deliver) } }
        try {
            val request = RestoreSnapshotsRequest(
                op = op,
                userId = app.userId,
                packageName = app.packageName,
                delete = true,
                items = snapshots.mapNotNull { snapshot ->
                    snapshot.kind()?.let { kind ->
                        RestoreKindItem(kind = kind.key, id = snapshot.id)
                    }
                }
            )
            val failure = parseRusticReply(
                session.remote.call {
                    session.service().restoreSnapshots(request.toJsonText(), channel?.shared)
                }
            )
            if (failure != null) {
                AppLog.finishOperation(
                    op, "restore", app.packageName, startedAt, "failed: ${failure.message}"
                )
                return@withContext Result.failure(session.remote.error(failure))
            }

            AppLog.finishOperation(
                op, "restore", app.packageName, startedAt,
                "ok items=${snapshots.size}"
            )
            Result.success(Unit)
        } catch (t: Throwable) {
            AppLog.e(TAG, "restore failed", t, op)
            AppLog.finishOperation(op, "restore", app.packageName, startedAt, "failed: ${t.message}")
            Result.failure(session.remote.failure(t))
        } finally {
            pump?.cancel()
            // 同备份：收尾全量补读，恢复也一样不允许少一行
            runCatching { channel?.drainAll(deliver) }
            channel?.close()
            transferMonitor?.cancel()
        }
    }

    override suspend fun deleteSnapshots(ids: List<String>): Result<Unit> =
        withContext(Dispatchers.IO) {
            try {
                val request = DeleteSnapshotsRequest(ids = ids)
                val raw = session.remote.call {
                    session.service().deleteSnapshots(request.toJsonText())
                }
                parseRusticReply(raw)?.let { failure ->
                    return@withContext Result.failure(session.remote.error(failure))
                }
                // 上层已经过滤过，走到这里说明列表是旧的（别的设备刚锁过）
                val skipped = runCatching {
                    raw.parseJson<DeleteSnapshotsResponse>().skipped
                }.getOrDefault(0)
                if (skipped > 0) {
                    Result.failure(IllegalStateException("有 $skipped 个快照已锁定，未删除"))
                } else {
                    Result.success(Unit)
                }
            } catch (t: Throwable) {
                AppLog.e(TAG, "deleteSnapshots failed", t)
                Result.failure(t)
            }
        }

    override suspend fun deleteSelected(
        entry: BackupEntry,
        groups: Set<BackupGroup>
    ): Result<Unit> {
        // 锁定是整行的：要么全删，要么一个都不删
        if (entry.locked) return Result.failure(IllegalStateException(LOCKED_DELETE_MESSAGE))

        val ids = entry.selectedSnapshots(groups).map { it.id }
        if (ids.isEmpty()) {
            return Result.failure(IllegalStateException("请先勾选要删除的内容"))
        }
        return deleteSnapshots(ids)
    }

    override suspend fun deleteAll(packageName: String): Result<DeletionResult> {
        // 按包名查（rustic 侧按 label 前缀过滤），不要拿全量列表自己筛：
        // 全量列表有条数上限，备份次数多了会漏掉老快照，导致「删不干净」
        val snapshots = reader.listSnapshots(packageName).getOrElse {
            return Result.failure(it)
        }

        if (snapshots.isEmpty()) return Result.success(DeletionResult(0, 0))

        val deletable = snapshots.filterNot { it.locked }
        // 按「行」报数：一行好几个快照，报快照数会让人以为是好几条备份
        val keptLocked = Retention.rows(snapshots).count { it.locked }
        if (deletable.isEmpty()) return Result.success(DeletionResult(0, keptLocked))

        return deleteSnapshots(deletable.map { it.id })
            .map { DeletionResult(deletable.size, keptLocked) }
    }

    override suspend fun updateEntryDescription(
        entry: BackupEntry,
        description: String?
    ): Result<Unit> = withContext(Dispatchers.IO) {
        try {
            val request = UpdateDescriptionRequest(ids = entry.ids, description = description)
            val failure = parseRusticReply(
                session.remote.call { session.service().updateDescription(request.toJsonText()) }
            )
            if (failure == null) {
                Result.success(Unit)
            } else {
                Result.failure(session.remote.error(failure))
            }
        } catch (t: Throwable) {
            AppLog.e(TAG, "updateEntryDescription failed", t)
            Result.failure(t)
        }
    }

    override suspend fun setEntryLock(
        entry: BackupEntry,
        locked: Boolean
    ): Result<Unit> = withContext(Dispatchers.IO) {
        val ids = entry.snapshots.map { it.id }
        if (ids.isEmpty()) {
            return@withContext Result.failure(IllegalStateException("没有可锁定的快照"))
        }
        try {
            val request = SetSnapshotLockRequest(ids = ids, locked = locked)
            val failure = parseRusticReply(
                session.remote.call { session.service().setSnapshotLock(request.toJsonText()) }
            )
            if (failure == null) {
                Result.success(Unit)
            } else {
                Result.failure(session.remote.error(failure))
            }
        } catch (t: Throwable) {
            AppLog.e(TAG, "setEntryLock failed", t)
            Result.failure(t)
        }
    }

    /**
     * 整理仓库：先回收孤儿图标，再回收已删除备份占用的空间。
     *
     * 只有一个入口（设置页），固定做彻底清理（repack 所有半空的包）。
     * 顺序很重要：先删图标快照，它占的数据块才能在同一次 prune 里被回收。
     *
     * 远程仓库整理时，Rust 把累计上传字节写进专用槽（[PruneStage.TRANSFER_KEY]），
     * 这里换算成网速，合成 `transfer` 帧走同一条回调。
     *
     * @param onProgress 进度回调：阶段帧是完整状态（full=true）；transfer 帧只带网速
     * @return 清掉的孤儿图标数量（没有就是 0）
     */
    override suspend fun prune(onProgress: (BackupProgress) -> Unit): Result<Int> =
        withContext(Dispatchers.IO) {
            try {
                // 删除孤儿图标后再整理空间；前一步失败（含测连失败）直接中断
                val removedIcons = cleanOrphanIcons().getOrElse {
                    return@withContext Result.failure(it)
                }

                // 进度通道只覆盖 prune；孤儿图标清理没有进度帧，界面显示「正在准备」
                val channel = ProgressChannel.open()
                val tracker = PruneUploadTracker()
                val deliver: (BackupProgress) -> Unit = { parsed ->
                    if (parsed.stage == PruneStage.TRANSFER_KEY) {
                        tracker.onBytes(parsed.transferred, parsed.transferSpeed)
                    } else {
                        if (parsed.stage.isNotBlank()) tracker.stage = parsed.stage
                        onProgress(parsed)
                    }
                }
                val pump = channel?.let { ch -> launch { ch.pump(deliver) } }
                // 本地仓库没有上传，不轮询
                val ticker = if (!repoPrefs.isRemote) null else launch {
                    while (true) {
                        delay(TRANSFER_POLL_INTERVAL_MS)
                        val stage = tracker.stage
                        if (stage.isEmpty()) continue
                        val speed = tracker.speed(SystemClock.elapsedRealtime())
                        if (speed <= 0) continue
                        onProgress(
                            BackupProgress(
                                stage = stage,
                                state = BackupProgress.STATE_TRANSFER,
                                transferred = tracker.latestBytes(),
                                transferSpeed = speed
                            )
                        )
                    }
                }
                try {
                    val failure = parseRusticReply(
                        session.remote.call {
                            session.service().prune(EMPTY_REQUEST, channel?.shared)
                        }
                    )
                    if (failure != null) {
                        return@withContext Result.failure(session.remote.error(failure))
                    }

                    Result.success(removedIcons)
                } finally {
                    ticker?.cancel()
                    pump?.cancel()
                    // 同备份 / 恢复：收尾全量补读，保证最后阶段不会因漏轮询停在旧值
                    runCatching { channel?.drainAll(deliver) }
                    channel?.close()
                }
            } catch (t: Throwable) {
                AppLog.e(TAG, "prune failed", t)
                Result.failure(t)
            }
        }

    /**
     * 回收「备份已经删光、但 `包名:icon` 还留着」的孤儿图标快照。
     *
     * 图标快照不属于任何一次备份（没有时间戳分组），所以按备份删的时候碰不到它；
     * 应用的所有备份都删完之后需要单独清理，否则仓库里会一直留着这些垃圾。
     */
    private suspend fun cleanOrphanIcons(): Result<Int> = withContext(Dispatchers.IO) {
        if (!repoPrefs.hasRepository()) return@withContext Result.success(0)

        try {
            val response = session.remote.call {
                session.service().cleanOrphanIcons(EMPTY_REQUEST)
            }.parseJson<CleanupResponse>()
            if (!response.ok) {
                return@withContext Result.failure(
                    session.remote.error(
                        failureOf(
                            response.error,
                            response.reason,
                            "清理孤立图标失败",
                            response.path
                        )
                    )
                )
            }
            Result.success(response.removed)
        } catch (t: Throwable) {
            AppLog.e(TAG, "cleanOrphanIcons failed", t)
            Result.failure(t)
        }
    }

    override suspend fun estimatePrune(): Result<Long> = withContext(Dispatchers.IO) {
        try {
            val response = session.remote.call(retryOnDeath = true) {
                session.service().pruneEstimate(EMPTY_REQUEST)
            }.parseJson<EstimateResponse>()
            if (response.ok) {
                Result.success(response.bytes)
            } else {
                Result.failure(
                    session.remote.error(
                        failureOf(
                            response.error,
                            response.reason,
                            "估算可回收空间失败",
                            response.path
                        )
                    )
                )
            }
        } catch (t: Throwable) {
            AppLog.e(TAG, "prune estimate failed", t)
            Result.failure(t)
        }
    }

    /**
     * 把本程序自己的安装包复制到仓库根目录，方便从仓库里直接装回来。
     *
     * 只在「备份」类操作里调：普通备份和覆盖备份都算，恢复 / 删除不调。
     * 受 [backupPrefs.backupSelf] 控制；仓库路径为空时直接返回。
     */
    override suspend fun exportSelfApk() = withContext(Dispatchers.IO) {
        if (!backupPrefs.backupSelf) return@withContext
        // 远程仓库没有「根目录」可以 cp，跳过（不影响备份主流程）
        if (repoPrefs.isRemote) return@withContext
        val dir = session.repoPath
        if (dir.isBlank()) return@withContext

        runCatching {
            val source = session.application.applicationInfo.sourceDir
            val dest = "$dir/app.apk"
            val result = Shell.cmd("cp -f \"$source\" \"$dest\"").exec()
            if (!result.isSuccess) {
                AppLog.w(TAG, "copySelfApk 失败（不影响备份主流程）：${result.err.joinToString()}")
            }
        }.onFailure { AppLog.w(TAG, "copySelfApk 失败（不影响备份主流程）", it) }
    }
}

/**
 * 整理远程仓库时的上传网速：Rust 每写完一个文件报一次累计字节和单文件速度，
 * 按最近 [WINDOW_MS] 的增量算平均速度，窗口还没铺开时用单文件速度兜底。
 */
private class PruneUploadTracker {

    /** 当前阶段名；界面靠它决定要不要显示网速。 */
    @Volatile
    var stage: String = ""

    private val samples = ArrayDeque<Pair<Long, Long>>()
    private var latest = 0L
    private var lastWriteRate = 0L

    @Synchronized
    fun onBytes(bytes: Long, writeRate: Long) {
        val now = SystemClock.elapsedRealtime()
        samples.addLast(now to bytes)
        trim(now)
        latest = bytes
        if (writeRate > 0) lastWriteRate = writeRate
    }

    /** 当前上传速度（字节/秒）；还没上传过是 0。 */
    @Synchronized
    fun speed(now: Long): Long {
        trim(now)
        val first = samples.firstOrNull() ?: return lastWriteRate
        val elapsed = now - first.first
        if (elapsed < MIN_ELAPSED_MS) return lastWriteRate
        val delta = latest - first.second
        return if (delta > 0) delta * 1000 / elapsed else lastWriteRate
    }

    @Synchronized
    fun latestBytes(): Long = latest

    /** 只留窗口内的样本，多留一条窗口前的当基准。 */
    private fun trim(now: Long) {
        while (samples.size >= 2 && now - samples[1].first >= WINDOW_MS) samples.removeFirst()
    }

    private companion object {
        const val WINDOW_MS = 5_000L
        const val MIN_ELAPSED_MS = 1_000L
    }
}
