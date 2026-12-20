package com.cc.libackupnext.data

/**
 * 失败原因 + 它给用户的那句话。
 *
 * [wire] 是跨进程的稳定标识：Rust 回传的是它的子集，[REPO_INCOMPLETE] 由主进程判定；
 * [text] 是全项目唯一的失败文案。这里只有数据 —— 归因在懂那个后端的那一层，
 * 排版与未知兜底在 `BackendMessage`。
 *
 * 不含「仓库不存在 / 权限不足」：前两个是流程分支。
 */
enum class FailureReason(
    val wire: String,
    /** 失败文案；带 `%s` 的原因由 [textFor] 填入具体对象，空时填「所需文件」。 */
    val text: String
) {

    /** 结构完整但解不开 */
    PASSWORD("password", "密码有误，请确认密码"),

    /** config 和 keys 没有成对存在 */
    REPO_INCOMPLETE("repo_incomplete", "仓库目录有缺失，无法打开"),

    UNREACHABLE("unreachable", "无法连接到远程服务器"),

    /** HTTP 401 / 403 */
    AUTH("auth", "远程服务器拒绝访问，请检查账号或密码"),

    /** HTTP 404：找不到需要的对象，[textFor] 填入远端路径 */
    NOT_FOUND("not_found", "远程仓库中找不到%s"),

    /** HTTP 4xx（401/403/404 除外）：服务器明确拒绝了请求 */
    REMOTE_HTTP("remote_http", "远程服务器拒绝了请求"),

    TIMEOUT("timeout", "连接超时，请检查网络"),

    NO_SPACE("no_space", "存储空间不足"),

    /** 数据校验失败 */
    CORRUPT_DATA("corrupt_data", "备份数据已损坏");

    /** 传输层断连：批量备份要停批，不能当成「这个应用坏了」继续跑。 */
    val isTransport: Boolean get() = this in TRANSPORT

    /**
     * 批量要不要停批：传输层断连之外，找不到文件 / 被拒绝继续跑也只会同样失败。
     * 停批 ≠ 断连：不算连接中断，不提示重连。
     */
    val stopsBatch: Boolean get() = isTransport || this in STOP_BATCH

    /** 有具体路径时套模板，否则用默认的「所需文件」；无占位符的文案原样返回。 */
    fun textFor(path: String? = null): String {
        if (!text.contains("%s")) return text
        val target = path?.takeIf { it.isNotBlank() } ?: "所需文件"
        return text.format(target)
    }

    companion object {
        private val TRANSPORT = setOf(UNREACHABLE, AUTH, TIMEOUT)
        private val STOP_BATCH = setOf(NOT_FOUND, REMOTE_HTTP)

        /** 认不出来返回 null，调用方拿原文兜底。 */
        fun of(wire: String?): FailureReason? =
            wire?.let { value -> entries.firstOrNull { it.wire == value } }
    }
}
