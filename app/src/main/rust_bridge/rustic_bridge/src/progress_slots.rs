//! 进度通道的共享内存槽布局：备份 / 恢复的进度就写在这里。
//!
//! 为什么不是环形缓冲：现在的进度是「增量事件」，丢一条就永久错；这里改成
//! 「每个 stage 一格、只存当前真相」，丢了下一轮还能再拿到，读端也不需要游标。
//!
//! ```text
//! 区起点 +0      u32 slotCount      // 固定 SLOT_COUNT，大端
//! 区起点 +4      u32 reserved       // 0，大端
//! 区起点 +8      slot[0]
//!
//! 每个槽 SLOT_SIZE = 320 字节：
//!   +0   u32 version   // seqlock：奇数 = 正在写，偶数 = 稳定；每次写完 +2
//!                      // **本机字节序**（见下）
//!   +4   u32 len       // 正文字节数，<= BODY_CAP，大端
//!   +8   u8  body[len] // 一格一条 BackupProgress JSON（UTF-8）
//! ```
//!
//! 区总大小 = 8 + 32 * 320 = 10248 字节。
//!
//! **version 是本机字节序，不是大端**：它是 `AtomicU32`（要 Release/Acquire 语义），
//! 而原子读写不做字节序转换。同一台设备上两个进程的本机字节序必然相同
//! （arm64 / x86_64 都是小端），所以这里没有不一致问题；Kotlin 侧必须用
//! `ByteOrder.nativeOrder()` 读这一格，用大端读会拿到 0x02000000 这种值。
//! 其余字段仍然统一大端，和现有的帧协议一致。
//!
//! 读端（主进程）不占这块内存的写权限，靠「读版本 → 读正文 → 再读版本」确认
//! 没被写端插进来，所以写端必须保证：**奇数版本期间正文不完整**。
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

/// 通道格数。实际用到几格由 Kotlin 侧传进来的类型清单决定，这里只给总量上限；
/// 留了一倍余量，加新类型不用动这个文件。
pub const SLOT_COUNT: usize = 32;

/// 每格总字节数。正文上限 312 字节，够放一条带中文跳过原因的 JSON。
pub const SLOT_SIZE: usize = 320;

/// 正文上限。
pub const BODY_CAP: usize = SLOT_SIZE - 8;

/// 区头：`u32 slotCount` + `u32 reserved`。
pub const HEADER_SIZE: usize = 8;

/// 整块进度区大小。
pub const REGION_SIZE: usize = HEADER_SIZE + SLOT_COUNT * SLOT_SIZE;

/// 第 `slot` 格在区内的偏移。
pub const fn slot_offset(slot: usize) -> usize {
    HEADER_SIZE + slot * SLOT_SIZE
}

/// 一个 stage 的当前状态，也就是写进槽里的那份内容。
#[derive(Default, Clone)]
pub struct StageState {
    state: String,
    files: u64,
    errors: u64,
    reason: String,
    total: u64,
    current: u64,
}

impl StageState {
    fn to_json(&self, stage: &str) -> String {
        format!(
            r#"{{"stage":"{}","state":"{}","files":{},"errors":{},"reason":"{}","total":{},"current":{}}}"#,
            escape(stage),
            escape(&self.state),
            self.files,
            self.errors,
            escape(&self.reason),
            self.total,
            self.current
        )
    }
}

/// 写端的状态表：先改表，再把这一格的完整状态写进槽。
///
/// 为什么要有表：字节进度帧只带 total / current，步骤帧只带 state / files / errors，
/// 而槽里必须是**完整**状态（读端不做合并）。表就是负责把两者合起来的地方。
pub struct SlotBoard {
    writer: SlotWriter,
    /// stage -> 槽下标，**由调用方传进来**（Kotlin 的 `SnapshotKind` 是唯一清单）。
    ///
    /// 写死一张表的话，每加一个备份类型都得回这里改一次 —— 而这张表本来只在
    /// 写端内部用（读端是按槽里的 `stage` 字段认人的），没必要复制一份。
    slots: HashMap<String, usize>,
    states: Mutex<Vec<StageState>>,
}

impl SlotBoard {
    /// # Safety
    ///
    /// 同 [`SlotWriter::new`]。
    ///
    /// `stages` 的第 i 项用第 i 格；超过 [`SLOT_COUNT`] 的部分会被忽略（写端只降级，
    /// 不会越界）。
    pub unsafe fn new(base: *mut u8, stages: &[&str]) -> Self {
        // 整块清零：这块内存是复用的，上一笔的槽内容必须消失，
        // 否则收尾时的「全量读」会把上一个应用的最终状态当成这一笔的。
        std::ptr::write_bytes(base, 0, REGION_SIZE);
        let writer = SlotWriter::new(base);
        writer.init_header();
        let slots = stages
            .iter()
            .take(SLOT_COUNT)
            .enumerate()
            .map(|(index, stage)| ((*stage).to_string(), index))
            .collect();
        Self {
            writer,
            slots,
            states: Mutex::new(vec![StageState::default(); SLOT_COUNT]),
        }
    }

    /// 认不出来的 stage 直接丢弃：界面上就是这一步没有进度，不影响备份本身。
    fn slot_of(&self, stage: &str) -> Option<usize> {
        self.slots.get(stage).copied()
    }

    /// 这个 stage 在本次清单里吗（Rust 侧 `BridgeProgress` 靠它过滤外来阶段）。
    pub fn has_stage(&self, stage: &str) -> bool {
        self.slot_of(stage).is_some()
    }

    /// 改步骤状态。
    ///
    /// `files` 为 None 时按 0 写（和以前「running 帧不带 files」的表现一致：
    /// 步骤重新开始时清掉上一步留下的文件数）。
    pub fn set_state(
        &self,
        stage: &str,
        state: &str,
        files: Option<u64>,
        errors: u64,
        reason: Option<&str>,
    ) {
        let Some(slot) = self.slot_of(stage) else {
            return;
        };
        let body = {
            let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            let entry = &mut states[slot];
            if !state.is_empty() {
                entry.state.clear();
                entry.state.push_str(state);
            }
            entry.files = files.unwrap_or(0);
            entry.errors = errors;
            entry.reason = reason.map(|r| truncate_utf8(r, REASON_CAP)).unwrap_or("").to_string();
            entry.to_json(stage)
        };
        self.writer.write(slot, body.as_bytes());
    }

    /// 写上传槽：累计字节 + 单文件速度（字节/秒）。
    /// 单独写最小 JSON，不碰 [StageState]，免得把别的槽正文顶出 [BODY_CAP]。
    pub fn set_transferred(&self, stage: &str, transferred: u64, speed: u64) {
        let Some(slot) = self.slot_of(stage) else {
            return;
        };
        let body = format!(
            r#"{{"stage":"{}","state":"transfer","transferred":{},"transferSpeed":{}}}"#,
            escape(stage),
            transferred,
            speed
        );
        self.writer.write(slot, body.as_bytes());
    }

    /// 只改进度字节。没收到过步骤帧时按「跑着」算，免得读端看到一条没有状态的进度。
    pub fn set_progress(&self, stage: &str, total: u64, current: u64) {
        let Some(slot) = self.slot_of(stage) else {
            return;
        };
        let body = {
            let mut states = self.states.lock().unwrap_or_else(|e| e.into_inner());
            let entry = &mut states[slot];
            if entry.state.is_empty() {
                entry.state.push_str("running");
            }
            entry.total = total;
            entry.current = current;
            entry.to_json(stage)
        };
        self.writer.write(slot, body.as_bytes());
    }
}

/// 跳过原因最多留这么多字节：正文上限 312，去掉 JSON 骨架约 100 字节。
const REASON_CAP: usize = 200;

/// 按字节上限截断，但不切开 UTF-8 字符（否则写端会产出非法 JSON）。
fn truncate_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// JSON 字符串转义（够用即可：引号、反斜杠、换行）。
fn escape(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', " ")
}

/// 在任意对齐的位置写一个大端 u32（协议固定大端，和 `ByteBuffer` 默认一致）。
unsafe fn put_be_u32(at: *mut u8, value: u32) {
    std::ptr::write_unaligned(at as *mut [u8; 4], value.to_be_bytes());
}

/// 读一个大端 u32。
unsafe fn get_be_u32(at: *const u8) -> u32 {
    u32::from_be_bytes(std::ptr::read_unaligned(at as *const [u8; 4]))
}

/// 写端：只有本进程（`:root`）持有。
pub struct SlotWriter {
    base: *mut u8,
    /// 写端串行化。步骤帧和字节帧来自不同线程，可能撞同一格；
    /// 一次写完只有十几个字节，锁的争用可以忽略。
    lock: Mutex<()>,
}

// 裸指针本身不 Send，但写端会被多个备份线程共享，语义上是有锁保护的。
unsafe impl Send for SlotWriter {}
unsafe impl Sync for SlotWriter {}

impl SlotWriter {
    /// # Safety
    ///
    /// `base` 必须指向一块至少 [`REGION_SIZE`] 字节、8 字节对齐、且在 writer
    /// 存活期间不被释放或移动的内存（`SharedMemory.mapReadWrite()` 的地址就满足）。
    pub unsafe fn new(base: *mut u8) -> Self {
        Self {
            base,
            lock: Mutex::new(()),
        }
    }

    /// 写区头。只在拿到一块新内存时调用一次。
    pub fn init_header(&self) {
        unsafe {
            put_be_u32(self.base, SLOT_COUNT as u32);
            put_be_u32(self.base.add(4), 0);
        }
    }

    /// 把一条状态写进第 `slot` 格。
    ///
    /// 返回 false 表示这一格没写（下标越界 / 正文超长）。**绝不截断**：
    /// 截断的 JSON 读端解析必定失败，比不写更糟。
    pub fn write(&self, slot: usize, body: &[u8]) -> bool {
        if slot >= SLOT_COUNT || body.len() > BODY_CAP {
            return false;
        }
        // 进度上报不该因为别的线程 panic 而停掉，锁毒化就照常拿走
        let _guard = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        let version = self.version(slot);
        let current = version.load(Ordering::Relaxed);

        // 奇数：告诉读端「这一格正在变」
        version.store(current.wrapping_add(1), Ordering::Release);

        unsafe {
            let at = self.base.add(slot_offset(slot));
            // 先正文、后长度：读端只在长度写到之后才会去看正文
            std::ptr::copy_nonoverlapping(body.as_ptr(), at.add(8), body.len());
            put_be_u32(at.add(4), body.len() as u32);
        }

        // 偶数：稳定了
        version.store(current.wrapping_add(2), Ordering::Release);
        true
    }

    fn version(&self, slot: usize) -> &AtomicU32 {
        unsafe { &*(self.base.add(slot_offset(slot)) as *const AtomicU32) }
    }
}

/// 读一格：读不到完整内容就返回 None（正在写 / 长度非法 / 期间被改过）。
///
/// 生产代码里读端在 Kotlin，这个实现供测试和金标准导出使用。
///
/// # Safety
///
/// 同 [`SlotWriter::new`] 对 `base` 的要求。
pub unsafe fn read_slot(base: *const u8, slot: usize) -> Option<(u32, Vec<u8>)> {
    if slot >= SLOT_COUNT {
        return None;
    }
    let version = &*(base.add(slot_offset(slot)) as *const AtomicU32);

    let before = version.load(Ordering::Acquire);
    if before % 2 == 1 {
        return None;
    }
    let at = base.add(slot_offset(slot));
    let len = get_be_u32(at.add(4)) as usize;
    // 0 长度表示这一格还没用过（区是清零的）
    if len == 0 || len > BODY_CAP {
        return None;
    }
    let mut body = vec![0u8; len];
    std::ptr::copy_nonoverlapping(at.add(8), body.as_mut_ptr(), len);

    // 期间被写过就丢掉，下次再读
    if version.load(Ordering::Acquire) != before {
        return None;
    }
    Some((before, body))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的 stage 清单，**顺序和 Kotlin `SnapshotKind` 的声明顺序一致**
    /// （真机上这份清单由 Kotlin 在 nativeSetProgress 时传进来）。
    const STAGES: [&str; 15] = [
        "apk", "obb", "user", "user_de", "data", "permissions", "ssaid", "icon", "dir", "wifi",
        "contacts", "calls", "sms", "mms", "media",
    ];

    /// 8 字节对齐的一块区（真机上来自 mmap，页对齐）。
    fn region() -> Vec<u64> {
        vec![0u64; REGION_SIZE.div_ceil(8)]
    }

    fn board(mem: &mut [u64]) -> SlotBoard {
        unsafe { SlotBoard::new(mem.as_mut_ptr() as *mut u8, &STAGES) }
    }

    /// stage 在清单里的下标（也就是它占的槽）。
    fn idx(stage: &str) -> usize {
        STAGES.iter().position(|s| *s == stage).expect("清单里没有这个 stage")
    }

    #[test]
    fn layout_matches_kotlin() {
        assert_eq!(SLOT_COUNT, 32, "Kotlin 侧 ProgressSlotReader.SLOT_COUNT 必须一样");
        assert_eq!(SLOT_SIZE, 320, "Kotlin 侧 ProgressSlotReader.SLOT_SIZE 必须一样");
        assert_eq!(HEADER_SIZE, 8);
        assert_eq!(BODY_CAP, 312);
        assert_eq!(REGION_SIZE, 10248, "Kotlin 侧 ProgressSlotReader.REGION_SIZE 必须一样");
        assert_eq!(slot_offset(0), 8);
        assert_eq!(slot_offset(31), 8 + 31 * 320);
        assert_eq!(slot_offset(31) + SLOT_SIZE, REGION_SIZE);
    }

    #[test]
    fn write_then_read_roundtrip() {
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let writer = unsafe { SlotWriter::new(base) };
        writer.init_header();
        let body = r#"{"stage":"ssaid","state":"skipped","reason":"系统尚未给应用分配SSAID"}"#;

        assert!(writer.write(5, body.as_bytes()));

        let (version, got) = unsafe { read_slot(base, 5) }.expect("刚写完应该读得到");
        assert_eq!(version, 2, "一次写净增 2，且结束在偶数");
        assert_eq!(String::from_utf8(got).unwrap(), body);
        // 别的格子没被带脏
        assert!(unsafe { read_slot(base, 4) }.is_none());
    }

    #[test]
    fn oversize_body_is_rejected() {
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let writer = unsafe { SlotWriter::new(base) };
        writer.write(0, b"first");

        assert!(!writer.write(0, &vec![b'x'; BODY_CAP + 1]), "超长必须拒绝");
        assert!(!writer.write(SLOT_COUNT, b"x"), "下标越界必须拒绝");

        let (version, got) = unsafe { read_slot(base, 0) }.unwrap();
        assert_eq!(version, 2, "被拒绝的写不能动版本号");
        assert_eq!(got, b"first");
    }

    /// 槽下标由传进来的清单决定：写端内部用它，读端是按正文里的 `stage` 认人的，
    /// 所以顺序怎么排都不影响正确性 —— 但同一份清单里必须唯一。
    #[test]
    fn slot_index_follows_the_passed_order() {
        let mut mem = region();
        let board = board(&mut mem);

        assert_eq!(board.slot_of("apk"), Some(idx("apk")));
        assert_eq!(board.slot_of("ssaid"), Some(idx("ssaid")));
        assert_eq!(board.slot_of("data"), Some(idx("data")));
        assert_eq!(board.slot_of("不认识"), None);
    }

    /// 清单比槽多的时候，多出来的部分要被丢掉，而不是越界写。
    #[test]
    fn stages_beyond_slot_count_are_ignored() {
        let mut mem = region();
        let mut stages: Vec<String> = (0..SLOT_COUNT + 4).map(|i| format!("s{i}")).collect();
        stages.push("apk".to_string());
        let refs: Vec<&str> = stages.iter().map(String::as_str).collect();

        let board = unsafe { SlotBoard::new(mem.as_mut_ptr() as *mut u8, &refs) };
        // apk 排在第 SLOT_COUNT+4 位，超出上限 → 认不出来，写的时候被丢掉
        assert_eq!(board.slot_of("apk"), None);

        board.set_state("apk", "running", None, 0, None);
        assert!(unsafe { read_slot(mem.as_ptr() as *const u8, 0) }.is_none(), "不该写到格 0");
    }

    #[test]
    fn board_merges_step_state_and_byte_progress() {
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let board = board(&mut mem);

        board.set_state("user", "running", None, 0, None);
        board.set_progress("user", 1000, 400);

        let slot = idx("user");
        let body = unsafe { read_slot(base, slot) }.expect("应该写得进去");
        let text = String::from_utf8(body.1).unwrap();
        // 一格里必须是「完整状态」：既有步骤状态，又有字节进度
        assert!(text.contains(r#""state":"running""#), "{text}");
        assert!(text.contains(r#""total":1000"#), "{text}");
        assert!(text.contains(r#""current":400"#), "{text}");

        board.set_state("user", "done", Some(12), 3, None);
        let (_, body) = unsafe { read_slot(base, slot) }.unwrap();
        let text = String::from_utf8(body).unwrap();
        assert!(text.contains(r#""state":"done""#), "{text}");
        assert!(text.contains(r#""files":12"#), "{text}");
        assert!(text.contains(r#""errors":3"#), "{text}");
        // 收尾时不该把字节进度清掉
        assert!(text.contains(r#""total":1000"#), "{text}");
    }

    #[test]
    fn board_truncates_long_reason_without_breaking_json() {
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let board = board(&mut mem);
        let long = "很长的跳过原因".repeat(40); // 远超 200 字节

        board.set_state("data", "skipped", None, 0, Some(&long));

        let (_, body) = unsafe { read_slot(base, idx("data")) }.expect("再长也要写进去");
        assert!(body.len() <= BODY_CAP);
        let text = String::from_utf8(body).expect("截断不能切坏 UTF-8");
        assert!(text.contains(r#""state":"skipped""#));
        assert!(text.starts_with('{') && text.ends_with('}'));
    }

    /// 同一块内存复用给下一笔时，上一笔的槽内容必须被清掉。
    ///
    /// 不清的话，收尾那次「全量读」会把上一个应用的状态当成这一笔的 —— 界面会显示
    /// 一个这一步根本没做过的「完成」。
    #[test]
    fn new_board_clears_previous_content() {
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;

        let first = unsafe { SlotBoard::new(base, &STAGES) };
        first.set_state("data", "done", Some(9), 0, None);
        assert!(unsafe { read_slot(base, idx("data")) }.is_some());

        // 第二笔复用同一块内存
        let _second = unsafe { SlotBoard::new(base, &STAGES) };
        for slot in 0..SLOT_COUNT {
            assert!(unsafe { read_slot(base, slot) }.is_none(), "第 {slot} 格没清干净");
        }
    }

    #[test]
    fn board_writes_upload_counter() {
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let mut stages = STAGES.to_vec();
        stages.push("@upload");
        let board = unsafe { SlotBoard::new(base, &stages) };
        let slot = stages.iter().position(|s| *s == "@upload").unwrap();

        board.set_transferred("@upload", 32_000_000, 8_000_000);

        let (_, body) = unsafe { read_slot(base, slot) }.unwrap();
        assert_eq!(
            String::from_utf8(body).unwrap(),
            r#"{"stage":"@upload","state":"transfer","transferred":32000000,"transferSpeed":8000000}"#
        );
        // 不认识的 stage 静默丢弃
        board.set_transferred("@nope", 1, 1);
        for i in 0..SLOT_COUNT {
            if i != slot {
                assert!(unsafe { read_slot(base, i) }.is_none(), "第 {i} 格不该被写");
            }
        }
    }

    #[test]
    fn unknown_stage_is_ignored() {
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let board = board(&mut mem);
        board.set_state("不存在的类型", "running", None, 0, None);
        for slot in 0..SLOT_COUNT {
            assert!(unsafe { read_slot(base, slot) }.is_none(), "不该写到任何一格");
        }
    }

    /// seqlock 的核心承诺：读端永远读不到「两次写混在一起」的半条正文。
    #[test]
    fn concurrent_write_never_tears() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let writer = Arc::new(unsafe { SlotWriter::new(base) });
        let done = Arc::new(AtomicBool::new(false));

        let handle = {
            let writer = writer.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                for i in 0..200_000usize {
                    // 长度和内容每轮都变：混写一定暴露成「字节不一致」
                    let fill = (i % 251) as u8;
                    let len = (i % (BODY_CAP - 1)) + 1;
                    assert!(writer.write(3, &vec![fill; len]));
                }
                done.store(true, Ordering::Release);
            })
        };

        let mut reads = 0usize;
        while !done.load(Ordering::Acquire) {
            if let Some((version, body)) = unsafe { read_slot(base, 3) } {
                reads += 1;
                assert_eq!(version % 2, 0, "读到的版本必须是稳定的偶数");
                // 同一次写入的正文是同一个字节填满的；出现两种值就是撕裂
                assert!(body.iter().all(|&b| b == body[0]), "读出撕裂的正文");
            }
        }
        handle.join().unwrap();
        assert!(reads > 0, "整段时间一次都没读成功，说明读者没跟上");
    }

    /// 生成 Kotlin 侧跨语言校验用的金标准文件：
    /// `GOLDEN_OUT=<path> cargo test --lib progress_slots::tests::export_golden -- --ignored`
    #[test]
    #[ignore = "手动运行：需要 GOLDEN_OUT 指定输出路径"]
    fn export_golden() {
        let path = std::env::var("GOLDEN_OUT").expect("必须给 GOLDEN_OUT");
        let mut mem = region();
        let base = mem.as_mut_ptr() as *mut u8;
        let board = board(&mut mem);

        // 三种典型状态：跑着的（带字节进度）、完成的、跳过的（带中文原因）
        board.set_state("apk", "running", None, 0, None);
        board.set_progress("apk", 8388608, 1048576);
        board.set_state("data", "done", Some(1234), 3, None);
        board.set_progress("data", 52428800, 52428800);
        board.set_state("ssaid", "skipped", None, 0, Some("系统尚未给应用分配SSAID"));

        let bytes = unsafe { std::slice::from_raw_parts(base, REGION_SIZE) };
        std::fs::write(&path, bytes).expect("写金标准文件失败");
        eprintln!(
            "已写出 {path}（{REGION_SIZE} 字节）：apk={} data={} ssaid={}",
            idx("apk"),
            idx("data"),
            idx("ssaid")
        );
    }
}
