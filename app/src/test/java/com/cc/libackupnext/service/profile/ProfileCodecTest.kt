package com.cc.libackupnext.service.profile

import com.cc.libackupnext.data.json.ProfileDto
import com.cc.libackupnext.data.json.ProfileRepoDto
import com.cc.libackupnext.data.json.ProfileSettingsDto
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

/**
 * 配置文件的编解码测试：纯逻辑，不起 Android、不碰文件。
 *
 * 重点是「全有或全无」：任何解析失败都必须给出失败原因，不能返回半个配置。
 */
class ProfileCodecTest {

    private val current = 128

    private fun settings() = ProfileSettingsDto(
        sortType = "NAME",
        sortReverse = false,
        showSystemApps = true,
        colorSeed = "3B5B9B",
        colorStyle = "Vibrant",
        colorSpec = "SPEC_2021",
        backupSelf = true,
        keepScreenOn = false,
        retentionLimit = 3,
        fetchIconFromRepo = true,
        restoreSsaid = false,
        rescanMediaAfterRestore = true,
        checkUpdateOnLaunch = true,
        verboseLog = false
    )

    private fun profile(
        tags: Map<String, Set<String>> = mapOf(
            "com.tencent.mm" to setOf("社交", "工作"),
            "com.example.a" to setOf("测试")
        ),
        blocklist: Set<String> = setOf("com.example.blocked", "com.example.other")
    ) = ProfileDto(
        schema = current,
        exportedAt = "2026-12-10T00:40:03+08:00",
        tags = tags,
        blocklist = blocklist,
        settings = settings(),
        repos = emptyList()
    )

    private fun decode(text: String) = ProfileCodec.decode(text, current)

    // ==================== 正常路径 ====================

    @Test
    fun `导出再导入，标签和黑名单一个不差`() {
        val original = profile()
        val decoded = decode(ProfileCodec.encode(original))

        assertTrue(decoded is ProfileDecode.Ok)
        val restored = (decoded as ProfileDecode.Ok).profile
        assertEquals(original.tags, restored.tags)
        assertEquals(original.blocklist, restored.blocklist)
        assertEquals(original.settings, restored.settings)
        assertEquals(original.schema, restored.schema)
    }

    @Test
    fun `标签落成包名到数组，和 prefs 里的形式一致`() {
        val text = ProfileCodec.encode(profile())

        // 人手改文件时要能一眼认出来
        assertTrue(text.contains("\"com.tencent.mm\""))
        assertTrue(text.contains("\"社交\""))
        assertTrue(text.contains("\"schema\": 128"))
    }

    @Test
    fun `空标签和空黑名单也是合法配置`() {
        val decoded = decode(
            ProfileCodec.encode(profile(tags = emptyMap(), blocklist = emptySet()))
        )

        assertTrue(decoded is ProfileDecode.Ok)
        val restored = (decoded as ProfileDecode.Ok).profile
        assertTrue(restored.tags.isEmpty())
        assertTrue(restored.blocklist.isEmpty())
    }

    @Test
    fun `老版本导出的文件照常接受`() {
        val text = ProfileCodec.encode(profile()).replace("\"schema\": 128", "\"schema\": 1")
        assertTrue(decode(text) is ProfileDecode.Ok)
    }

    @Test
    fun `多出来的未知字段被忽略`() {
        val text = ProfileCodec.encode(profile())
            .replaceFirst("{", "{\n  \"device\": { \"model\": \"Pixel 8\" },")
        assertTrue(decode(text) is ProfileDecode.Ok)
    }

    // ==================== 拒绝的四种情况 ====================

    @Test
    fun `文件来自更新版本时拒绝`() {
        val text = ProfileCodec.encode(profile()).replace("\"schema\": 128", "\"schema\": 999")
        val decoded = decode(text)

        assertTrue(decoded is ProfileDecode.Failed)
        assertEquals(ProfileError.TOO_NEW, (decoded as ProfileDecode.Failed).error)
    }

    @Test
    fun `文件被截断时拒绝，不返回半个配置`() {
        val full = ProfileCodec.encode(profile())
        val cut = full.substring(0, full.length / 2)

        val decoded = decode(cut)
        assertTrue(decoded is ProfileDecode.Failed)
        assertEquals(ProfileError.INCOMPLETE, (decoded as ProfileDecode.Failed).error)
    }

    @Test
    fun `选的不是配置文件时明确说出来`() {
        listOf("", "   ", "随便一段文字", "{\"hello\":1}").forEach { text ->
            val decoded = decode(text)
            assertTrue("应拒绝：$text", decoded is ProfileDecode.Failed)
            assertEquals(
                "应判为不是配置文件：$text",
                ProfileError.NOT_PROFILE,
                (decoded as ProfileDecode.Failed).error
            )
        }
    }

    @Test
    fun `字段类型不对时拒绝`() {
        // tags 被手改成字符串、settings 缺字段
        val text = """
            {
              "schema": 1,
              "exportedAt": "2026-12-10T00:40:03+08:00",
              "tags": "oops",
              "blocklist": [],
              "settings": { "sortType": "NAME" }
            }
        """.trimIndent()

        val decoded = decode(text)
        assertTrue(decoded is ProfileDecode.Failed)
        assertEquals(ProfileError.INCOMPLETE, (decoded as ProfileDecode.Failed).error)
    }

    // ==================== 仓库清单 ====================

    @Test
    fun `仓库清单原样往返`() {
        val repos = listOf(
            ProfileRepoDto(
                id = "1",
                name = "家里",
                protocol = "webdav",
                path = "backup",
                values = mapOf("host" to "https://dav.example.com", "user" to "me"),
                password = "repo-pass",
                retentionLimit = 5
            ),
            ProfileRepoDto(
                id = "/storage/usb",
                name = "U 盘",
                protocol = "local",
                path = "/storage/usb",
                password = "local-pass",
                retentionLimit = 0
            )
        )
        val decoded = decode(ProfileCodec.encode(profile().copy(repos = repos)))

        assertTrue(decoded is ProfileDecode.Ok)
        val restored = (decoded as ProfileDecode.Ok).profile
        assertEquals(repos, restored.repos)
        assertEquals(listOf(5, 0), restored.repos.map { it.retentionLimit })
    }

    @Test
    fun `旧版本配置的仓库没有上限字段，沿用旧的全局值`() {
        // 旧版本导出的明文：仓库记录里没有 retentionLimit，全局设置在 settings.retentionLimit
        val text = """
            {
              "schema": 1,
              "exportedAt": "2026-12-10T00:40:03+08:00",
              "tags": {},
              "blocklist": [],
              "settings": {
                "sortType": "NAME",
                "sortReverse": false,
                "showSystemApps": true,
                "colorSeed": "3B5B9B",
                "colorStyle": "Vibrant",
                "colorSpec": "SPEC_2021",
                "backupSelf": true,
                "keepScreenOn": false,
                "retentionLimit": 3,
                "fetchIconFromRepo": true,
                "restoreSsaid": false,
                "rescanMediaAfterRestore": true,
                "checkUpdateOnLaunch": true,
                "verboseLog": false
              },
              "repos": [
                {
                  "id": "/storage/usb",
                  "name": "U 盘",
                  "protocol": "local",
                  "path": "/storage/usb",
                  "password": "local-pass"
                }
              ]
            }
        """.trimIndent()

        val decoded = decode(text)
        assertTrue(decoded is ProfileDecode.Ok)
        val restored = (decoded as ProfileDecode.Ok).profile
        assertEquals(3, restored.settings.retentionLimit)
        assertEquals(null, restored.repos.single().retentionLimit)
    }

    @Test
    fun `没有仓库时也照常导出`() {
        val text = ProfileCodec.encode(profile())
        assertTrue(text.contains("\"repos\": []"))
    }
}
