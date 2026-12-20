package com.cc.libackupnext.service.root

import android.content.Context
import android.os.IBinder
import android.os.SharedMemory
import android.os.SharedMemoryHidden
import android.util.Log
import com.cc.libackupnext.data.MediaPath
import com.cc.libackupnext.data.PruneStage
import com.cc.libackupnext.data.SnapshotKind
import com.cc.libackupnext.data.json.BackupOptions
import com.cc.libackupnext.data.json.ExportSnapshotRequest
import com.cc.libackupnext.data.json.InitRepoRequest
import com.cc.libackupnext.data.json.OkResponse
import com.cc.libackupnext.data.json.RestoreSnapshotsRequest
import com.cc.libackupnext.data.json.SystemDataCountsResponse
import com.cc.libackupnext.service.IRusticService
import com.cc.libackupnext.service.json.parseJson
import com.cc.libackupnext.service.json.toJsonText
import com.cc.libackupnext.service.root.sysdata.SystemDataExporter
import com.cc.libackupnext.service.root.sysdata.SystemDataHandlers
import com.cc.libackupnext.service.root.sysdata.SystemDataRestorer
import com.cc.libackupnext.util.AppLog
import dev.rikka.tools.refine.Refine
import java.io.File
import java.nio.ByteBuffer

/**
 * 恢复时要落到「应用数据目录」的那几种快照。
 *
 * 顺序就是恢复顺序：obb 先于 user / user_de / data。
 */
private val APP_DATA_KINDS = listOf(
    SnapshotKind.OBB,
    SnapshotKind.USER,
    SnapshotKind.USER_DE,
    SnapshotKind.DATA
)

/** 数据类快照恢复到哪里、归谁、什么权限。 */
private data class RestoreSpec(val dir: String, val gid: Int, val dirMode: String?)

/**
 * root 侧的 rustic 服务：`RootBinderService` + JNI 桥接 + 快照增删改查。
 *
 * 主进程用的入口在 `service.gateway.RusticRepoGateway`：那边负责绑定服务、拼请求、
 * 把结果整理成 UI 能渲染的模型。
 * 这里只管「把 JSON 丢进共享内存、调 native、把结果 JSON 拿回来」。
 *
 * 与 Rust 的交互走 SharedMemory：
 * ```
 * [0, 64KB)      请求 / 响应帧
 * [64KB, 128KB)  备份进度帧
 * ```
 * 帧格式是「大端 i32 长度 + UTF-8 JSON」。
 */

object RusticServer {

    private const val TAG = "RusticServer"

    /** /data/media/0/Android/data 的 gid（ext_data_rw）。 */
    private const val EXT_DATA_RW_GID = 1078

    /** /data/media/0/Android/obb 的 gid（ext_obb_rw）。*/
    private const val EXT_OBB_RW_GID = 1079

    /** 查五类文件在不在（config / keys / data / index / snapshots），不打开仓库。 */
    private external fun nativeRepoLayout(buffer: ByteBuffer): Int

    /**
     * 初始化 / 校验 rustic 仓库。
     *
     * @return 0 成功；1 业务失败（原因写回缓冲区）；2 共享内存不可用。
     */
    private external fun nativeInitRepo(buffer: ByteBuffer): Int

    /**
     * 备份。进度不写在这块缓冲区里，而是写进 [nativeSetProgress] 安装的进度区。
     *
     * @return 0 成功；1 业务失败（原因写回缓冲区）；2 共享内存不可用。
     */
    private external fun nativeBackup(buffer: ByteBuffer): Int

    /**
     * 按 tag 查询快照，结果写回缓冲区。
     *
     * @return 0 成功；1 业务失败（原因写回缓冲区）；2 共享内存不可用。
     */
    private external fun nativeListSnapshots(buffer: ByteBuffer): Int

    /** 每个包的备份概况，响应只带最近一次备份的快照。 */
    private external fun nativeOverview(buffer: ByteBuffer): Int

    /** 清理孤儿图标快照。 */
    private external fun nativeCleanOrphanIcons(buffer: ByteBuffer): Int

    /**
     * 修改一批快照的备注。
     *
     * @return 0 成功；1 业务失败（原因写回缓冲区）；2 共享内存不可用。
     */
    private external fun nativeUpdateDescription(buffer: ByteBuffer): Int

    /** 锁定 / 解锁一批快照（写快照自带的 `delete` 字段）。 */
    private external fun nativeSetSnapshotLock(buffer: ByteBuffer): Int

    /** 删除一批快照。 */
    private external fun nativeDeleteSnapshots(buffer: ByteBuffer): Int

    /** 把快照恢复到指定目录（进度同样走安装好的进度区）。 */
    private external fun nativeRestore(buffer: ByteBuffer): Int

    /**
     * 预热仓库索引：把索引读进内存，后面那次恢复就不用再等。
     *
     * 索引和具体恢复哪个应用无关，所以可以在用户还在挑应用的时候就先读进来。
     * 失败无所谓（下次恢复会自己读一遍），调用方按「没预热成」处理即可。
     */
    private external fun nativeWarmRepo(buffer: ByteBuffer): Int

    /**
     * 安装这笔操作的进度区，直到 [nativeClearProgress]。
     *
     * 传 fd 而不是 `ByteBuffer`：映射由 Rust 自己 `mmap`、`munmap`。交给
     * `MappedByteBuffer` 等于把撤销时机交给 GC（1.7.1 的崩溃）。
     *
     * @param fd 共享内存 fd。**所有权归调用方**：Rust 只 `mmap`（会持有文件引用），
     *   返回后即可 close。
     * @param size 共享内存字节数，不小于进度区布局要求。
     * @param stages 各格对应的 stage，逗号分隔、**顺序即格号**，来自 [SnapshotKind]。
     * @return 0 成功；1 区域太小；2 `mmap` 失败。**失败不是错误**：按「没有实时进度」继续跑。
     */
    private external fun nativeSetProgress(fd: Int, size: Int, stages: String): Int

    /** 摘掉进度区并释放映射（结束 / 失败都要调）；内部先停写再 `munmap`。 */
    private external fun nativeClearProgress(): Int

    /** root 侧编排的步骤状态（恢复的权限 / 系统数据都不是 rustic 干的）。 */
    private external fun nativeEmitProgress(stage: String, state: String, reason: String): Int

    /** 回收仓库空间（prune）。 */
    private external fun nativePrune(buffer: ByteBuffer): Int

    /** 只算不删：估算整理仓库能回收多少空间。 */
    private external fun nativePruneEstimate(buffer: ByteBuffer): Int

    /** 设置 rustic 的本地缓存目录（root 服务启动时调一次），空串表示关闭缓存。 */
    private external fun nativeSetCacheDir(path: String): Int

    /** 告诉 Rust panic hook 往哪个目录写 rust-panic.txt（panic=abort 前留痕）。 */
    private external fun nativeSetLogDir(path: String): Int

    /**
     * 把仓库地址、密码和后端选项写进 Rust 侧的静态凭据，顺便清掉三个仓库缓存。
     *
     * 这是业务命令唯一的凭据来源：root 侧 Kotlin 不留副本，业务请求的 JSON
     * 都不带 path / password。initRepo 例外，它自带候选凭据只用于本次校验。
     * path 可以是本地路径或带协议前缀的仓库位置，options 是 JSON 对象字符串。
     */
    private external fun nativeSetRepo(path: String, password: String, options: String): Int

    class Service : RootBinderService() {
        override fun createBinder(context: Context): IBinder = Impl(context).apply { initialize() }
    }

    private class Impl(private val context: Context) : IRusticService.Stub() {

        private val appState = AppState(context)
        private val rusticRequest = RusticRequestBuilder(context, appState)

        private var nativeError: String? = null

        /**
         * 恢复的底层动作。用 getter 而不是 lazy：`nativeError` 要等 onBind 才赋值，
         * lazy 会把它第一次读到的 null 缓存下来，native 库后来加载失败就短路不了。
         */
        private val restoreSupport: RusticRestoreSupport
            get() = RusticRestoreSupport(context, nativeError, ::nativeRestore)

        /** 备份时的系统数据导出 / 清理。无状态，直接用。 */
        private val backupSupport: RusticBackupSupport
            get() = RusticBackupSupport(context)

        /** 简单请求：转给 [runSimpleNative]，把 native 库错误一并带过去。 */
        private fun runSimple(
            request: String,
            native: (ByteBuffer) -> Int,
            failText: String = "操作失败"
        ): String = runSimpleNative(request, native, nativeError, failText)

        /**
         * 安装进度区，返回「收尾时调一次」的清理动作。
         *
         * 这里只把 fd 递给 Rust，不映射：映射和撤销都归 Rust，不能交给 GC
         * （见 [nativeSetProgress]）。安装失败只记日志，操作照跑。
         *
         * @param stages 槽清单（逗号分隔、顺序即格号）：备份 / 恢复用快照类型
         *   （[progressStages]），整理仓库用 [PruneStage.stages]
         */
        private fun installProgress(
            progress: SharedMemory?,
            op: String?,
            stages: String = progressStages
        ): (() -> Unit)? {
            if (progress == null) return null
            val installed = runCatching {
                // fd 只借给 Rust 的 mmap 用，不 dup、不 close。mmap 后内核自持文件引用，
                // 所以下面 close() 不影响那边的映射。
                nativeSetProgress(
                    Refine.unsafeCast<SharedMemoryHidden>(progress).fd,
                    progress.size,
                    stages
                )
            }.getOrDefault(-1)
            if (installed != 0) {
                AppLog.w(TAG, "安装进度区失败（code=$installed），这次没有实时进度", op = op)
            }
            return {
                runCatching { nativeClearProgress() }
                runCatching { progress.close() }
            }
        }

        /**
         * 进度槽要认的 stage 清单，逗号分隔、**顺序即格号**。
         *
         * 来源是 [SnapshotKind]，Rust 侧不再写死一张表 —— 以后加新的备份类型只改枚举，
         * Rust 不用动（写端按这张表映射，读端按槽里的 `stage` 字段认人）。
         */
        private val progressStages: String by lazy {
            SnapshotKind.entries.joinToString(",") { it.key }
        }

        /** 查询请求：转给 [runQueryNative]，结果 JSON 原样回给主进程。 */
        private fun runQuery(
            request: String,
            native: (ByteBuffer) -> Int,
            failText: String = "查询失败"
        ): String = runQueryNative(request, native, nativeError, failText)

        fun initialize() {
            nativeError = runCatching { loadRusticBridge() }
                .exceptionOrNull()
                ?.let { t ->
                    AppLog.e(TAG, "load librustic_bridge.so failed", t)
                    "无法加载 rustic 本地库：${t.message ?: t.javaClass.simpleName}"
                }

            // 缓存目录 + Rust panic 的落盘目录，都在 root 服务启动时设一次
            if (nativeError == null) {
                runCatching {
                    val cacheDir = File(context.cacheDir, "rustic")
                    cacheDir.mkdirs()
                    nativeSetCacheDir(cacheDir.absolutePath)

                    val logDir = File(context.filesDir, "logs")
                    logDir.mkdirs()
                    nativeSetLogDir(logDir.absolutePath)
                }.onFailure { AppLog.w(TAG, "set rustic cache/log dir failed", it) }

                AppLog.d(TAG, "root 服务绑定完成，native 库与缓存目录就绪")
            }
        }

        /** 主进程在绑定 / 初始化成功 / 改密码 / 清配置时调一次，凭据只进 Rust 静态配置。 */
        override fun setRepo(path: String, password: String, options: String) {
            if (nativeError != null) return
            runCatching { nativeSetRepo(path, password, options) }
                .onFailure { AppLog.e(TAG, "nativeSetRepo failed", it) }
        }

        /** 查结构给主进程判「建库 / 打开 / 缺件」。 */
        override fun repoLayout(request: String): String =
            runQuery(request, ::nativeRepoLayout, "读取仓库结构失败")

        /**
         * 候选凭据只随本次请求下传，不写全局配置。
         *
         * @param forceInit true = 建库（主进程已判定空仓库），false = 只打开
         */
        override fun initRepo(
            path: String,
            password: String,
            options: String,
            forceInit: Boolean
        ): String {
            val request = InitRepoRequest(
                path = path,
                password = password,
                // 和 nativeSetRepo 一样容个错：非法 JSON 退化成空 options，本地仓库照常工作
                options = runCatching { options.parseJson<Map<String, String>>() }
                    .getOrDefault(emptyMap()),
                forceInit = forceInit
            )
            return runSimple(
                request.toJsonText(),
                ::nativeInitRepo,
                if (forceInit) "初始化失败" else "打开仓库失败"
            )
        }

        override fun listSnapshots(request: String): String =
            runQuery(request, ::nativeListSnapshots, "列出快照失败")

        override fun overview(request: String): String =
            runQuery(request, ::nativeOverview, "读取备份概况失败")

        override fun cleanOrphanIcons(request: String): String =
            runQuery(request, ::nativeCleanOrphanIcons, "清理孤立图标失败")

        override fun warmUp(request: String): String =
            runSimple(request, ::nativeWarmRepo, "预热仓库失败")

        override fun updateDescription(request: String): String =
            runSimple(request, ::nativeUpdateDescription, "修改备注失败")

        override fun setSnapshotLock(request: String): String =
            runSimple(request, ::nativeSetSnapshotLock, "锁定失败")

        override fun prune(request: String, progress: SharedMemory?): String {
            nativeError?.let { return it }
            // 整理仓库的进度阶段是 rustic 自己的阶段前缀，槽清单换一份
            val release = installProgress(progress, null, PruneStage.stages)
            return try {
                runSimple(request, ::nativePrune, "回收空间失败")
            } finally {
                release?.invoke()
            }
        }

        override fun pruneEstimate(request: String): String =
            runQuery(request, ::nativePruneEstimate, "估算可回收空间失败")

        /**
         * 把一个快照解到指定目录，再把目录的归属交还给主进程。
         *
         * 和目录恢复走同一个 [RusticRestoreSupport.restoreTree]，区别只是快照里只有一个文件、没有顶层目录名，
         * 所以解包目录本身就是目标。
         */
        override fun exportSnapshot(request: String): String {
            val options = request.parseJson<ExportSnapshotRequest>()
            val dest = File(options.dest)
            val uid = context.applicationInfo.uid

            return restoreSupport.restoreTree(
                snapshotId = options.id,
                target = dest,
                uid = uid,
                gid = uid,
                dest = dest,
                parentContext = true
            ) ?: ""
        }

        override fun deleteSnapshots(request: String): String =
            runSimple(request, ::nativeDeleteSnapshots)

        override fun systemDataCounts(): String = try {
            // 三类都由 root 侧数：Wi-Fi 走 WifiManager，联系人 / 通话记录走 provider 的外部通道
            val counts = buildMap {
                for (kind in SystemDataExporter.SYSTEM_KINDS) {
                    SystemDataExporter.count(context, kind)?.let { put(kind.key, it) }
                }
            }
            SystemDataCountsResponse(ok = true, counts = counts).toJsonText()
        } catch (t: Throwable) {
            AppLog.e(TAG, "统计系统数据失败", t)
            OkResponse(ok = false, error = t.message ?: "统计失败").toJsonText()
        }

        override fun restoreSnapshots(request: String, progress: SharedMemory?): String {
            nativeError?.let { return it }
            val op = opOf(request)
            val startedAt = System.currentTimeMillis()
            AppLog.i(TAG, "root restore 开始", op = op)

            /**
             * 步骤状态是这边编排的（权限 / 系统数据都不是 rustic 干的），
             * 手里没有进度区指针，交给 Rust 写进当前安装的那一格。
             */
            fun emit(stage: String, state: String, reason: String = "") {
                runCatching { nativeEmitProgress(stage, state, reason) }
            }

            fun emit(kind: SnapshotKind, state: String) = emit(kind.key, state)

            val release = installProgress(progress, op)
            return try {
                val options = request.parseJson<RestoreSnapshotsRequest>()
                val packageName = options.packageName
                val userId = options.userId
                val deleteFirst = options.delete

                if (options.items.isEmpty()) return "没有可恢复的内容"

                // 类型 -> 快照 id
                val byKind = mutableMapOf<SnapshotKind, String>()
                for (item in options.items) {
                    val kind = SnapshotKind.of(item.kind) ?: continue
                    byKind[kind] = item.id
                }

                // 这次恢复会用到的全部快照 id：第一笔 native 调用就一次读完，后面几个
                // kind 直接命中缓存 —— 否则每进一次 native 都要为元数据付一个往返（~500ms）
                val allIds = byKind.values.toList()

                // 目录恢复：把快照写回原路径的父目录，顶层目录名就是文件夹名。
                byKind[SnapshotKind.DIR]?.let { id ->
                    emit(SnapshotKind.DIR, "running")

                    // 和备份对称：外部存储写到 /data/media/0，而不是 FUSE 的 /sdcard。
                    // 归属照系统自己写的来：模拟卷归 MediaProvider、SD 卡归 media_rw，属组一律 media_rw。
                    // 根目录下的系统目录（/data/local/tmp、/system/…）不归 media_rw：属主留空（-1）
                    // 不动，权限也保留快照里的，只把 SELinux 上下文对齐到父目录。
                    val target = File(MediaPath.physical(packageName))
                    val external = isExternalStorage(target.absolutePath)
                    val (uid, gid) = if (external) {
                        externalStorageOwner(context, target.absolutePath)
                    } else {
                        -1 to -1
                    }
                    val error = restoreSupport.restoreTree(
                        snapshotId = id,
                        target = target,
                        stage = SnapshotKind.DIR.key,
                        delete = false,
                        uid = uid,
                        gid = gid,
                        parentContext = true,
                        dirMode = if (external) "2770" else null,
                        siblings = allIds
                    )
                    if (error != null) {
                        emit(SnapshotKind.DIR, "failed")
                        return error
                    }

                    emit(SnapshotKind.DIR, "done")
                }

                byKind[SnapshotKind.APK]?.let { id ->
                    emit(SnapshotKind.APK, "running")

                    val dir = File(context.cacheDir, "restore_apk").apply {
                        deleteRecursively()
                        mkdirs()
                    }

                    val error = restoreSupport.restoreTo(
                        id,
                        dir.absolutePath,
                        delete = false,
                        stage = SnapshotKind.APK.key,
                        siblings = allIds
                    )
                    if (error.isNotBlank()) {
                        emit(SnapshotKind.APK, "failed")
                        return error
                    }

                    val apks = dir.listFiles()
                        ?.filter { it.isFile && it.name.endsWith(".apk") }
                        .orEmpty()
                    if (apks.isEmpty()) {
                        dir.deleteRecursively()
                        emit(SnapshotKind.APK, "failed")
                        return "恢复出来的 APK 不存在"
                    }

                    val installedUid = try {
                        installApks(apks, userId)
                    } finally {
                        dir.deleteRecursively()
                    }

                    if (installedUid.isFailure) {
                        emit(SnapshotKind.APK, "failed")
                        // installApks 只给原因，「安装失败：」前缀由这里拼
                        val reason = installedUid.exceptionOrNull()?.message?.takeIf { it.isNotBlank() }
                        return "安装失败：${reason ?: "未知错误"}"
                    }

                    emit(SnapshotKind.APK, "done")
                }
                val appUid: Int? = packageUid(context, packageName, userId)

                // 恢复 权限 / appops / 电池白名单
                byKind[SnapshotKind.PERMISSIONS]?.let { id ->
                    emit(SnapshotKind.PERMISSIONS, "running")

                    // appUid 是在 APK 装完之后算的，这里不用再查一遍
                    val uid = appUid
                    if (uid == null) {
                        emit(SnapshotKind.PERMISSIONS, "failed")
                        return "应用未安装，无法恢复数据"
                    }

                    val json = try {
                        restoreSupport.loadJsonFromRepo(id, SnapshotKind.PERMISSIONS.key)
                    } catch (e: IllegalStateException) {
                        emit(SnapshotKind.PERMISSIONS, "failed")
                        return e.message.orEmpty()
                    } catch (e: IllegalArgumentException) {
                        emit(SnapshotKind.PERMISSIONS, "skipped")
                        return@let
                    }

                    val failed = appState.apply(json, packageName, uid)
                    if (failed > 0) {
                        // 部分失败不会让整个恢复报错，但必须留痕：这是典型的「功能异常」
                        AppLog.w(TAG, "恢复权限有 $failed 项失败：$packageName", op = opOf(request))
                    }
                    emit(SnapshotKind.PERMISSIONS, "done")
                }

                for (kind in APP_DATA_KINDS) {
                    val id = byKind[kind] ?: continue

                    if (appUid == null) {
                        emit(kind, "failed")
                        return "应用未安装，无法恢复数据"
                    }

                    // 落点 / 归属 / 权限：只有数据类快照会走到这里
                    val spec = when (kind) {
                        SnapshotKind.OBB -> RestoreSpec(
                            dir = "/data/media/$userId/Android/obb",
                            gid = EXT_OBB_RW_GID,
                            dirMode = "2770"
                        )

                        SnapshotKind.USER -> RestoreSpec("/data/user/$userId", appUid, null)
                        SnapshotKind.USER_DE -> RestoreSpec("/data/user_de/$userId", appUid, null)
                        SnapshotKind.DATA -> RestoreSpec(
                            dir = "/data/media/$userId/Android/data",
                            gid = EXT_DATA_RW_GID,
                            dirMode = "2770"
                        )

                        else -> return "不支持恢复的快照类型：${kind.key}"
                    }

                    emit(kind, "running")
                    val error = restoreSupport.restoreTree(
                        snapshotId = id,
                        target = File(spec.dir, packageName),
                        stage = kind.key,
                        delete = deleteFirst,
                        uid = appUid,
                        gid = spec.gid,
                        dirMode = spec.dirMode,
                        siblings = allIds
                    )
                    if (error != null) {
                        emit(kind, "failed")
                        return error
                    }

                    emit(kind, "done")
                }

                // 遍历注册表（整机数据 + 应用侧的 SSAID）：加新类型只改注册表
                val failures = mutableListOf<String>()
                for (kind in SystemDataHandlers.kinds) {
                    val id = byKind[kind] ?: continue
                    emit(kind, "running")

                    val result = try {
                        // 解到临时目录（彩信的附件也在里面），用完删掉
                        val dir = restoreSupport.loadSystemDirFromRepo(id, kind)
                        try {
                            SystemDataRestorer.restoreFrom(context, kind, dir, userId, appUid)
                        } finally {
                            dir.deleteRecursively()
                        }
                    } catch (t: Throwable) {
                        AppLog.e(TAG, "恢复 ${kind.key} 失败", t, opOf(request))
                        emit(kind, "failed")
                        return t.message ?: "恢复失败"
                    }
                    Log.d(
                        TAG,
                        "恢复 ${kind.key}：新增 ${result.added}，跳过 ${result.skipped}，" +
                                "失败 ${result.failed}"
                    )
                    if (result.failed > 0) {
                        failures += "${kind.key} 有 ${result.failed} 条写入失败"
                    }
                    emit(kind, "done")
                }

                // 部分写入失败不当作整次恢复失败，返回失败的内容
                val outcome = failures.joinToString("；")
                AppLog.i(
                    TAG,
                    "root restore 完成 耗时=${System.currentTimeMillis() - startedAt}ms 失败项=${failures.size}",
                    op = op
                )
                outcome
            } catch (t: Throwable) {
                AppLog.e(TAG, "restoreSnapshots failed", t, op)
                "恢复异常：${t.message ?: t.javaClass.simpleName}"
            } finally {
                release?.invoke()
            }
        }

        override fun backup(request: String, progress: SharedMemory?): String {
            nativeError?.let { return it }
            val op = opOf(request)
            val startedAt = System.currentTimeMillis()
            AppLog.i(TAG, "root backup 开始：构建 rustic 请求", op = op)

            // 进度区在整笔操作开始前装上、结束后摘掉：恢复流程的步骤状态是这边
            // 用 nativeEmitProgress 写的，也要用同一个进度区
            val release = installProgress(progress, op)
            return try {
                val options = request.parseJson<BackupOptions>()
                val built = rusticRequest.build(options) ?: return "没有需要备份的内容"
                val prepared = backupSupport.prepareSystemItems(
                    built,
                    options.userId,
                    // 备份流程本来不查 uid；SSAID 表按 uid 索引，这里算一次是必要的
                    packageUid(context, options.packageName, options.userId)
                )
                val rustRequest = prepared.toJsonText()

                val shared = SharedMemory.create(RUSTIC_SHARED_MEMORY_NAME, RUSTIC_BUFFER_SIZE)
                try {
                    val buffer = shared.mapReadWrite()
                    writeFrameAt(buffer, 0, rustRequest)

                    try {
                        val code = nativeBackup(buffer)
                        AppLog.i(
                            TAG,
                            "nativeBackup 返回 code=$code 耗时=${System.currentTimeMillis() - startedAt}ms",
                            op = op
                        )

                        val raw = runCatching { readFrameAt(buffer, 0) }.getOrNull()
                        val response = raw?.let {
                            runCatching { it.parseJson<OkResponse>() }.getOrNull()
                        }
                        if (code == 0 && (response == null || response.ok)) {
                            ""
                        } else {
                            // 失败要带上 kind：主进程靠它区分「连不上」和「rustic 自己的错」
                            failureJson(response, "备份失败（code=$code）")
                        }
                    } finally {
                        backupSupport.cleanupSystemItems(prepared)
                    }
                } finally {
                    shared.close()
                }
            } catch (t: Throwable) {
                AppLog.e(TAG, "backup failed", t, op)
                "备份异常：${t.message ?: t.javaClass.simpleName}"
            } finally {
                release?.invoke()
            }
        }

    }
}
