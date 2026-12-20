package com.cc.libackupnext.data.prefs

import com.cc.libackupnext.data.SavedRepo
import org.junit.Assert.assertEquals
import org.junit.Test

/**
 * 仓库清单写入顺序的纯函数测试：编辑 / 重新初始化不挪位，新仓库追加到末尾。
 */
class SavedRepoOrderTest {

    private fun repo(location: String, name: String = location) = SavedRepo(
        id = location,
        name = name,
        location = location,
        password = "p"
    )

    private fun locations(list: List<SavedRepo>) = list.map { it.location }

    @Test
    fun `编辑中间项位置不变`() {
        val list = listOf(repo("a"), repo("b"), repo("c"))
        val updated = repo("b", name = "新名字")
        val result = list.upsertRepo(updated, oldLocation = "b")
        assertEquals(listOf("a", "b", "c"), locations(result))
        assertEquals("新名字", result[1].name)
    }

    @Test
    fun `编辑首项和末项位置不变`() {
        val list = listOf(repo("a"), repo("b"), repo("c"))
        assertEquals(
            listOf("a", "b", "c"),
            locations(list.upsertRepo(repo("a", "A"), oldLocation = "a"))
        )
        assertEquals(
            listOf("a", "b", "c"),
            locations(list.upsertRepo(repo("c", "C"), oldLocation = "c"))
        )
    }

    @Test
    fun `编辑成另一条记录的同一目录时去重并占旧位置`() {
        val list = listOf(repo("a"), repo("b"), repo("c"))
        // B 改成 A 的目录：A 被替换掉，编辑后的记录落在 B 原来的位置
        val result = list.upsertRepo(repo("a", "改过的B"), oldLocation = "b")
        assertEquals(listOf("a", "c"), locations(result))
        assertEquals("改过的B", result[0].name)
    }

    @Test
    fun `旧位置不存在时按新位置原位替换`() {
        val list = listOf(repo("a"), repo("b"), repo("c"))
        val result = list.upsertRepo(repo("b", "B"), oldLocation = "gone")
        assertEquals(listOf("a", "b", "c"), locations(result))
        assertEquals("B", result[1].name)
    }

    @Test
    fun `旧位置和新位置都不存在时追加到末尾`() {
        val list = listOf(repo("a"), repo("b"))
        val result = list.upsertRepo(repo("d", "D"), oldLocation = "gone")
        assertEquals(listOf("a", "b", "d"), locations(result))
        assertEquals("D", result[2].name)
    }

    @Test
    fun `新增全新位置追加到末尾`() {
        val list = listOf(repo("a"), repo("b"))
        assertEquals(
            listOf("a", "b", "c"),
            locations(list.upsertRepo(repo("c")))
        )
    }

    @Test
    fun `同位置重复新增时原位替换`() {
        val list = listOf(repo("a"), repo("b"), repo("c"))
        val result = list.upsertRepo(repo("b", "B"))
        assertEquals(listOf("a", "b", "c"), locations(result))
        assertEquals("B", result[1].name)
    }

    @Test
    fun `空列表新增得到一条记录`() {
        assertEquals(listOf("a"), locations(emptyList<SavedRepo>().upsertRepo(repo("a"))))
    }
}
