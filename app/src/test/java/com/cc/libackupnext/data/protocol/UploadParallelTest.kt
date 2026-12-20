package com.cc.libackupnext.data.protocol

import com.cc.libackupnext.data.RemoteRepo
import com.cc.libackupnext.data.json.BackendOptions
import com.cc.libackupnext.service.json.toJsonText
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/** 并发上传数：所有远程协议共用滑块，默认 4。 */
class UploadParallelTest {

    private fun repo(protocol: RepoProtocol, value: String = ""): RemoteRepo =
        RemoteRepo(
            protocolKey = protocol.key,
            values = if (value.isEmpty()) emptyMap() else mapOf(FIELD_UPLOAD_PARALLEL to value)
        )

    @Test
    fun remoteProtocolsReadSharedSliderValueAndClamp() {
        listOf(SmbProtocol, WebDavProtocol, SftpProtocol, FtpProtocol).forEach { protocol ->
            assertEquals(DEFAULT_UPLOAD_PARALLEL, protocol.uploadParallel(repo(protocol)))
            assertEquals(6, protocol.uploadParallel(repo(protocol, "6")))
            assertEquals(1, protocol.uploadParallel(repo(protocol, "0")))
            assertEquals(8, protocol.uploadParallel(repo(protocol, "99")))
            assertEquals(DEFAULT_UPLOAD_PARALLEL, protocol.uploadParallel(repo(protocol, "abc")))
            // 非档位值吸附到高一档
            assertEquals(1, protocol.uploadParallel(repo(protocol, "1")))
            assertEquals(2, protocol.uploadParallel(repo(protocol, "2")))
            assertEquals(4, protocol.uploadParallel(repo(protocol, "3")))
            assertEquals(6, protocol.uploadParallel(repo(protocol, "5")))
            assertEquals(8, protocol.uploadParallel(repo(protocol, "7")))
            assertEquals(listOf(1, 2, 4, 6, 8), UPLOAD_PARALLEL_STEPS)
        }
    }

    @Test
    fun protocolFormsOnlyUseSharedSliderField() {
        val smbFields = SmbProtocol.fields(RemoteRepo(protocolKey = SmbProtocol.key))
        assertTrue(smbFields.none { it.id == FIELD_UPLOAD_PARALLEL })

        val ftpFields = FtpProtocol.fields(RemoteRepo(protocolKey = FtpProtocol.key))
        assertTrue(ftpFields.none { it.id == "concurrency" })
        assertTrue(ftpFields.none { it.label.contains("最大连接数") })
    }

    @Test
    fun ftpRcloneOptionsOmitConcurrency() {
        val plain = RemoteRepo(
            protocolKey = FtpProtocol.key,
            values = mapOf(FIELD_HOST to "192.168.1.10:21")
        )
        // 不写 concurrency：用 rclone 默认 0（不限），旧配置残留的也不读
        assertTrue(FtpProtocol.rcloneOptions(plain).keys.none { it == "concurrency" })
        val parallel = plain.with(FIELD_UPLOAD_PARALLEL, "6")
        assertTrue(FtpProtocol.rcloneOptions(parallel).keys.none { it == "concurrency" })
    }

    @Test
    fun backendOptionsCarryUploadParallel() {
        val json = BackendOptions(restUrl = "http://127.0.0.1:8080", uploadParallel = "4").toJsonText()
        assertTrue(json, json.contains("\"rest_url\":\"http://127.0.0.1:8080\""))
        // 值必须是字符串，否则 Rust 侧 BTreeMap<String, String> 整张解析失败
        assertTrue(json, json.contains("\"upload_parallel\":\"4\""))
    }
}
