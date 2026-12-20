package com.cc.libackupnext.data.protocol

import com.cc.libackupnext.data.RemoteRepo

/**
 * FTP：连接方式三态（明文 / 显式 FTPS / 隐式 FTPS），端口随模式走（21 / 990）。
 *
 * 登录方式只有密码一种（匿名时用户名留空），表单不出「认证方式」下拉。
 *
 * 证书校验只认 backend 自己的 no_check_certificate（rclone ftp 读 SkipVerifyTLSCert），
 * 不读全局 InsecureSkipVerify；不能照抄 WebDAV 的 insecure（会被 Rust 剥成顶层参数）。
 *
 * 匿名登录靠空用户名兜底成 anonymous，密码可留空。
 */
object FtpProtocol : RepoProtocol {

    override val key: String = "ftp"

    override val label: String = "FTP"

    private const val USER = "user"
    private const val PASS = "password"
    private const val TLS_MODE = "tls_mode"
    private const val NO_CHECK_CERT = "no_check_certificate"
    private const val PLAIN = "plain"
    private const val EXPLICIT = "explicit"
    private const val IMPLICIT = "implicit"

    private val tlsModes = listOf(
        RepoAuthOption(PLAIN, "明文（不安全）"),
        RepoAuthOption(EXPLICIT, "显式 FTPS"),
        RepoAuthOption(IMPLICIT, "隐式 FTPS")
    )

    /** 存的值不认识时按明文处理，和表单回落到第一项一致。 */
    private fun mode(repo: RemoteRepo): String =
        repo[TLS_MODE].takeIf { value -> tlsModes.any { it.key == value } } ?: PLAIN

    override fun fields(repo: RemoteRepo): List<RepoField> = buildList {
        val tls = mode(repo)
        add(
            RepoField.Text(
                id = FIELD_HOST,
                label = "地址（地址:端口）",
                placeholder = if (tls == IMPLICIT) "192.168.1.10:990" else "192.168.1.10:21",
                required = true
            )
        )
        add(RepoField.Select(TLS_MODE, "连接方式", tlsModes))
        add(RepoField.Text(USER, "用户名", "留空表示 anonymous"))
        add(RepoField.Text(PASS, "服务密码", placeholder = "匿名登录可留空", secret = true))
        if (tls != PLAIN) {
            add(RepoField.Toggle(NO_CHECK_CERT, "允许自签名证书", "跳过 TLS 证书校验"))
        }
    }

    override fun rcloneOptions(repo: RemoteRepo): Map<String, String> {
        val tls = mode(repo)
        val (host, port) = splitHostPort(repo[FIELD_HOST], if (tls == IMPLICIT) "990" else "21")
        return buildMap {
            put("host", host)
            put("port", port)
            put("user", repo[USER].ifBlank { "anonymous" })
            put("pass", repo[PASS])
            when (tls) {
                EXPLICIT -> put("explicit_tls", "true")
                IMPLICIT -> put("tls", "true")
            }
            if (tls != PLAIN && repo.flag(NO_CHECK_CERT)) put(NO_CHECK_CERT, "true")
        }
    }

    override fun address(repo: RemoteRepo): String {
        val scheme = if (mode(repo) == PLAIN) "ftp" else "ftps"
        return withPath("$scheme://${stripScheme(repo[FIELD_HOST])}", repo)
    }
}
