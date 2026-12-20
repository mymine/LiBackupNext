package com.cc.libackupnext.service.root

import com.cc.libackupnext.util.AppLog
import com.topjohnwu.superuser.Shell

object RootManager {

    private const val TAG = "RootManager"

    // ==================== 授权相关 ====================

    /**
     * 静默检查：当前进程是否已获得 Root（不会弹窗）。
     * 注意：首次启动时通常返回 false，即使设备已 root 也一样。
     */
    fun isGranted(): Boolean = try {
        Shell.isAppGrantedRoot() == true
    } catch (t: Throwable) {
        AppLog.w(TAG, "isGranted error", t)
        false
    }

    private var builderInstalled = false

    /** su 跑在全局挂载命名空间（--mount-master），否则 root 服务看不到 /data/user；不支持时 libsu 自行回退。 */
    @Synchronized
    fun installDefaultBuilder() {
        if (builderInstalled) return
        builderInstalled = true
        runCatching {
            Shell.setDefaultBuilder(
                Shell.Builder.create()
                    .setFlags(Shell.FLAG_MOUNT_MASTER)
                    .setTimeout(30)
            )
        }.onFailure { AppLog.w(TAG, "mount-master builder install failed", it) }
    }

    /**
     * 主动请求 Root 权限（阻塞直到用户响应）。
     * 用 Shell.cmd("id") 而不是 getShell().isRoot，
     * 因为 getShell() 是异步的，返回时 isRoot 未必准确。
     */
    fun request(): Boolean = try {
        installDefaultBuilder()
        val result = Shell.cmd("id").exec()
        result.isSuccess && result.out.any { it.contains("uid=0") }
    } catch (t: Throwable) {
        AppLog.e(TAG, "request error", t)
        false
    }

}
