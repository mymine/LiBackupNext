package com.cc.libackupnext.service.browse

import android.os.Environment
import android.os.storage.StorageManager
import com.cc.libackupnext.App
import com.cc.libackupnext.data.LocalVolume
import com.cc.libackupnext.data.MediaPath
import com.cc.libackupnext.data.PathSegment
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import java.io.File

/**
 * 本地卷元数据：文件夹选择器第一屏与路径面包屑的数据来源。
 */
object LocalVolumes {

    /** 本地目录选择的默认起点：内部存储根目录。 */
    val localBrowseRoot: String
        get() = Environment.getExternalStorageDirectory().absolutePath.trimEnd('/')

    /**
     * 卷分类：既是第一屏上显示的名字，也决定先后。
     *
     * 「SD卡」只能靠**块设备**认（见 [isSdCard]），认不出来的可移除卷一律「外置存储」。
     */
    private enum class VolumeKind(val label: String, val order: Int) {
        INTERNAL("内部存储", 0),
        SD_CARD("SD卡", 2),
        EXTERNAL("外置存储", 3)
    }

    /** 共享挂载统一落在 /mnt 下；这里只认这个通用挂载域，不列举任何具体路径。 */
    private const val SHARE_PREFIX = "/mnt/"
    private const val MOUNTS_FILE = "/proc/mounts"

    /** 块设备主设备号：MMC（SD 卡）。SCSI 是 8（U 盘 / 移动硬盘），这里只认 MMC。 */
    private const val MMC_MAJOR = 179

    /**
     * 第一屏入口：allowRoot 时「根目录」("/") 排在最前，其后是主卷「内部存储」，
     * SD 卡叫「SD卡」、其余已挂载的卷叫「外置存储」，/mnt 下的共享挂载按挂载表补到最后。
     * 未挂载或拿不到目录的卷跳过。
     *
     * @param internalRoot 覆盖「内部存储」的落点。看别的用户的空间时传
     *   `/data/media/<userId>`：那个用户的 FUSE 视图（`/storage/emulated/<id>`）
     *   只有他启动着才挂得上，物理路径才总是读得到。
     */
    suspend fun list(allowRoot: Boolean, internalRoot: String? = null): List<LocalVolume> =
        withContext(Dispatchers.IO) { read(allowRoot, true, internalRoot) }

    /** 系统卷枚举：只认已挂载、能拿到挂载点的卷，别把其它用户的模拟卷列出来。 */
    private fun systemVolumes(): List<Pair<LocalVolume, VolumeKind>> = runCatching {
        val context = App.application
        val manager = context.getSystemService(StorageManager::class.java)
        manager?.getStorageVolumes().orEmpty().mapNotNull { vol ->
            val path = runCatching { vol.getDirectory()?.absolutePath?.trimEnd('/') }
                .getOrNull()
                ?.takeIf { it.isNotEmpty() } ?: return@mapNotNull null
            val state = runCatching { vol.getState() }.getOrNull()
            if (state != Environment.MEDIA_MOUNTED &&
                state != Environment.MEDIA_MOUNTED_READ_ONLY
            ) return@mapNotNull null
            val description = runCatching { vol.getDescription(context) }
                .getOrDefault("").orEmpty()
            val primary = runCatching { vol.isPrimary() }.getOrDefault(false)
            // 工作资料等其它用户的模拟卷不属于当前用户，别当成外置存储列出来
            if (!primary && runCatching { vol.isEmulated() }.getOrDefault(false)) {
                return@mapNotNull null
            }
            val kind = when {
                primary -> VolumeKind.INTERNAL
                // 只有确认是 MMC 设备才叫「SD卡」，其余都是「外置存储」
                isSdCard(path.substringAfterLast('/')) -> VolumeKind.SD_CARD
                else -> VolumeKind.EXTERNAL
            }
            // 只有主卷之外的 /mnt 挂载（厂商 / 模拟器共享目录）用系统描述当卷名，
            // 那里它是厂商给的挂载名，是唯一有意义的名字；其余卷用分类名
            val label = if (!primary && path.startsWith(SHARE_PREFIX) && description.isNotBlank()) {
                description
            } else {
                kind.label
            }
            LocalVolume(
                path = path,
                label = label,
                readOnly = state == Environment.MEDIA_MOUNTED_READ_ONLY
            ) to kind
        }
    }.getOrDefault(emptyList())

    /**
     * 确认可移除卷是不是SD卡
     * 按 `/proc/mounts` 找到这个卷对应的那一行，看源设备
     * `/dev/block/vold/public:<主设备号>,<次设备号>`：主设备号 179 是 MMC（SD 卡），
     * 8 是 SCSI（U 盘 / 移动硬盘）。
     *
     * 拿不到挂载表或格式不认识时返回 false，也就是算外置存储
     */
    private fun isSdCard(volumeId: String): Boolean = runCatching {
        File(MOUNTS_FILE).readLines().any { line ->
            val parts = line.split(' ')
            val source = parts.getOrNull(0).orEmpty()
            // 卷 id 的大小写由 blkid 给，两个挂载点理论上一致，这里不依赖这一点
            val mount = parts.getOrNull(1).orEmpty().replace("\\040", " ").trimEnd('/')
            mount.substringAfterLast('/').equals(volumeId, ignoreCase = true) &&
                    source.substringAfter("public:", "")
                        .substringBefore(',')
                        .toIntOrNull() == MMC_MAJOR
        }
    }.getOrDefault(false)

    /**
     * 共享挂载从 /proc/mounts 动态发现：路径和数量都由系统给出，不维护清单。
     * 只保留真实可列的目录，并排掉指向系统卷的软链与同一卷的另一个入口，
     * 空目录仍允许进入，免得刚挂载还没放文件时第一屏看不到它。
     */
    private fun discoverShares(knownPaths: List<String>): List<LocalVolume> = runCatching {
        File(MOUNTS_FILE).readLines().mapNotNull { line ->
            val mountPoint = line.split(' ').getOrNull(1)
                ?.replace("\\040", " ")
                ?.trimEnd('/')
                ?.takeIf { it.startsWith(SHARE_PREFIX) } ?: return@mapNotNull null
            val dir = File(mountPoint)
            if (!dir.isDirectory) return@mapNotNull null
            // canonicalPath 会解析软链：指向 /storage 的入口不算共享挂载
            val canonical = runCatching { dir.canonicalPath }
                .getOrDefault(mountPoint)
                .trimEnd('/')
            if (!canonical.startsWith(SHARE_PREFIX)) return@mapNotNull null
            // 读不到内容（权限 / 系统内部挂载）才跳过；空数组说明目录可浏览
            if (runCatching { dir.listFiles() }.getOrNull() == null) return@mapNotNull null
            val name = File(canonical).name
            val duplicated = knownPaths.any { known ->
                canonical == known || canonical.startsWith("$known/") ||
                        File(known).name.equals(name, ignoreCase = true)
            }
            if (duplicated) return@mapNotNull null
            LocalVolume(canonical, name)
        }.distinctBy { it.path }
    }.getOrDefault(emptyList())

    /**
     * 组装第一屏 / 路径别名用的卷表。
     *
     * [includeShares] 只给展示用；修正新建目录归属时传 false，避免把共享目录
     * 当成 FUSE 外部存储去 chown，那里未必是 media_rw 的语义。
     */
    internal fun read(
        allowRoot: Boolean,
        includeShares: Boolean,
        internalRoot: String? = null
    ): List<LocalVolume> {
        val system = systemVolumes()
            .distinctBy { it.first.path }
            .sortedWith(
                compareBy<Pair<LocalVolume, VolumeKind>> { it.second.order }
                    .thenBy { it.first.path }
            )
        val volumes = system.map { it.first }.toMutableList()
        // 内部存储是卷表里的第一项（order 0）；系统没报主卷就在最前补一个，保证第一屏永远能进内部存储。
        // 后面的「根目录」插在它上面，所以这里先记下它的下标，换落点时不能按 0 算。
        var internalIndex = system.indexOfFirst { it.second == VolumeKind.INTERNAL }
        if (internalIndex < 0) {
            volumes.add(0, LocalVolume(localBrowseRoot, VolumeKind.INTERNAL.label))
            internalIndex = 0
        }
        if (allowRoot) {
            // 「根目录」比任何卷都更靠外一层，排在内部存储上面
            volumes.add(0, LocalVolume("/", "根目录"))
            internalIndex += 1
        }
        if (includeShares) {
            discoverShares(volumes.map { it.path })
                .sortedBy { it.path }
                .forEach { volumes.add(it) }
        }
        // 换落点放在最后：前面所有判断（去重、共享挂载排重）都按真实挂载点算。
        return if (internalRoot == null) {
            volumes
        } else {
            volumes.toMutableList().also {
                it[internalIndex] = it[internalIndex].copy(path = internalRoot)
            }
        }
    }

    /**
     * 把本地绝对路径拆成可点的面包屑，每段自带要跳转的绝对目录，UI 只负责渲染。
     *
     * 落在某个卷里的路径显示「卷名 + 卷内相对层级」（内部存储 / DCIM，只看卷内层级）；
     * 卷外的路径（根目录下的系统目录，例如 /data/local/tmp）从「根目录」开始显示完整路径。
     * 点第一段（卷名 / 根目录）回到该卷根或文件系统根，回卷列表页走「..」。
     */
    fun pathSegments(path: String): List<PathSegment> {
        val parts = path.trim('/').split('/').filter { it.isNotEmpty() }
        val volumes = read(false, true).filter { it.path != "/" }
        val matched = volumes
            .filter { path == it.path || path.startsWith("${it.path.trimEnd('/')}/") }
            .maxByOrNull { it.path.length }
        return buildList {
            if (matched != null) {
                add(PathSegment(matched.label, matched.path))
                var current = matched.path.trimEnd('/')
                path.removePrefix(matched.path).trim('/')
                    .split('/')
                    .filter { it.isNotEmpty() }
                    .forEach { segment ->
                        current = "$current/$segment"
                        add(PathSegment(segment, current))
                    }
            } else {
                add(PathSegment("根目录", "/"))
                var current = ""
                parts.forEach { segment ->
                    current = "$current/$segment"
                    val label = volumes.firstOrNull {
                        it.path.equals(current, ignoreCase = true)
                    }?.label
                    add(PathSegment(label ?: segment, current))
                }
            }
        }
    }

    /**
     * 这个路径的存在性只能问 root。
     *
     * 普通应用进程只看得到卷（内部存储 / SD 卡 / 共享挂载）里的目录；根目录下的
     * /data、/system 这些系统目录它读不到，`File.isDirectory` 一律 false ——
     * 拿它判「目录还在不在」会把刚加进来的目标立刻当成已删除。
     */
    fun needsRootStat(path: String): Boolean = !MediaPath.isInVolume(path)
}
