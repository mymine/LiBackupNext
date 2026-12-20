package com.cc.libackupnext.data

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 失败原因表本身的约束：文案和 wire 都不能重复、不能为空。
 *
 * 加新原因时最容易忘写文案，或者复制粘贴改漏一个词 —— 这条测试会直接拦住。
 */
class FailureReasonTest {

    @Test
    fun `每个原因都有文案`() {
        FailureReason.entries.forEach { reason ->
            assertTrue("${reason.name} 缺文案", reason.text.isNotBlank())
        }
    }

    @Test
    fun `文案不重复`() {
        val texts = FailureReason.entries.map { it.text }
        assertEquals("文案重复：$texts", texts.size, texts.toSet().size)
    }

    @Test
    fun `wire 不重复`() {
        val wires = FailureReason.entries.map { it.wire }
        assertEquals("wire 重复：$wires", wires.size, wires.toSet().size)
    }

    @Test
    fun `wire 能解析回原值`() {
        FailureReason.entries.forEach { reason ->
            assertEquals(reason, FailureReason.of(reason.wire))
        }
        assertNull(FailureReason.of("not_a_reason"))
        assertNull(FailureReason.of(null))
    }

    /** 只有网络类原因才算断连：密码错、目录缺件停 serve 只会掩盖真正的问题。 */
    @Test
    fun `断连类原因只有三个`() {
        val transport = FailureReason.entries.filter { it.isTransport }
        assertEquals(
            setOf(FailureReason.UNREACHABLE, FailureReason.AUTH, FailureReason.TIMEOUT),
            transport.toSet()
        )
        assertFalse(FailureReason.PASSWORD.isTransport)
        assertFalse(FailureReason.REPO_INCOMPLETE.isTransport)
        // 404 / 其他 4xx 不算断连，但要停批
        assertFalse(FailureReason.NOT_FOUND.isTransport)
        assertFalse(FailureReason.REMOTE_HTTP.isTransport)
    }

    @Test
    fun `停批原因是断连加 404 和其他 4xx`() {
        val stop = FailureReason.entries.filter { it.stopsBatch }.toSet()
        assertEquals(
            setOf(
                FailureReason.UNREACHABLE,
                FailureReason.AUTH,
                FailureReason.TIMEOUT,
                FailureReason.NOT_FOUND,
                FailureReason.REMOTE_HTTP
            ),
            stop
        )
    }

    @Test
    fun `404 文案带路径，没路径退回通用文案`() {
        assertEquals(
            "远程仓库中找不到data/fo/foxxxaskdjfasa",
            FailureReason.NOT_FOUND.textFor("data/fo/foxxxaskdjfasa")
        )
        assertEquals("远程仓库中找不到所需文件", FailureReason.NOT_FOUND.textFor(null))
        assertEquals("远程仓库中找不到所需文件", FailureReason.NOT_FOUND.textFor("  "))
        // 其他原因忽略 path
        assertEquals(FailureReason.AUTH.text, FailureReason.AUTH.textFor("data/fo/x"))
    }
}
