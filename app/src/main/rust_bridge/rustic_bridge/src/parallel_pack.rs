//! 写 pack 的并发层：`write_bytes(Pack)` 入队即返回，N 个常驻 worker 并发上传。
//!
//! - 必须包在错误上报 / 上传计数层外面：重试、断连帧、取消、计数才按一次真实上传算。
//! - 非 Pack 写入与 `remove` 先 `drain()`：等 pack 落定并抛出首个错误，Index / Snapshot
//!   不会在 pack 失败后落盘（可能留下孤儿 pack，下次 prune 清掉）。
//! - Drop 不 join：`report()` 会在 worker 线程里清仓库缓存，自 join 会死锁。
//!
//! 用于备份与整理仓库（repack 只写新 pack，不回读）。

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;

use bytes::Bytes;
use rustic_core::{
    BytesList, ErrorKind, FileType, Id, ReadBackend, RusticError, RusticResult, WriteBackend,
};

/// 队列里最多再积压几个 pack（不算在飞）：积压占着整包内存，必须封顶；
/// 上传慢时阻塞打包线程就是正确的反压。
const BACKLOG: usize = 2;

struct Job {
    id: Id,
    cacheable: bool,
    content: BytesList,
}

struct State {
    queue: VecDeque<Job>,
    in_flight: usize,
    /// 首个上传错误（只写一次）。
    failed: Option<Box<RusticError>>,
    /// 已中止：不再接新任务，积压丢弃。
    aborted: bool,
    /// 已析构：worker 处理完在飞的就退出。
    closed: bool,
}

struct Shared {
    inner: Arc<dyn WriteBackend>,
    state: Mutex<State>,
    /// worker 等任务或退出信号。
    work: Condvar,
    /// 入队等空位、屏障等落定。
    settled: Condvar,
}

/// `workers` 是在飞上传数（至少 1）。
pub(crate) struct ParallelPackBackend {
    shared: Arc<Shared>,
}

impl ParallelPackBackend {
    pub(crate) fn new(inner: Arc<dyn WriteBackend>, workers: usize) -> Self {
        let shared = Arc::new(Shared {
            inner,
            state: Mutex::new(State {
                queue: VecDeque::new(),
                in_flight: 0,
                failed: None,
                aborted: false,
                closed: false,
            }),
            work: Condvar::new(),
            settled: Condvar::new(),
        });
        for index in 0..workers.max(1) {
            let shared = shared.clone();
            let _ = thread::Builder::new()
                .name(format!("pack-upload-{index}"))
                .spawn(move || worker(shared));
        }
        Self { shared }
    }

    /// 等在飞 pack 落定并抛出首个错误；有错立刻返回，丢弃未开始的任务。
    fn drain(&self) -> RusticResult<()> {
        let mut state = lock(&self.shared.state);
        loop {
            take_error(&self.shared, &mut state)?;
            if state.queue.is_empty() && state.in_flight == 0 {
                return Ok(());
            }
            state = wait(&self.shared.settled, state);
        }
    }
}

impl Drop for ParallelPackBackend {
    fn drop(&mut self) {
        let mut state = lock(&self.shared.state);
        state.closed = true;
        state.queue.clear();
        self.shared.work.notify_all();
        self.shared.settled.notify_all();
    }
}

impl ReadBackend for ParallelPackBackend {
    fn location(&self) -> String {
        self.shared.inner.location()
    }

    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        self.shared.inner.list_with_size(tpe)
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> RusticResult<Bytes> {
        self.shared.inner.read_full(tpe, id)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        self.shared
            .inner
            .read_partial(tpe, id, cacheable, offset, length)
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.shared.inner.warmup_path(tpe, id)
    }

    fn list(&self, tpe: FileType) -> RusticResult<Vec<Id>> {
        self.shared.inner.list(tpe)
    }

    fn needs_warm_up(&self) -> bool {
        self.shared.inner.needs_warm_up()
    }

    fn warm_up(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        self.shared.inner.warm_up(tpe, id)
    }
}

impl WriteBackend for ParallelPackBackend {
    fn create(&self) -> RusticResult<()> {
        self.shared.inner.create()
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> RusticResult<()> {
        if tpe != FileType::Pack {
            // 屏障：Index / Snapshot 等 pack 落定后再写
            self.drain()?;
            return self.shared.inner.write_bytes(tpe, id, cacheable, content);
        }

        let mut state = lock(&self.shared.state);
        loop {
            take_error(&self.shared, &mut state)?;
            if state.closed {
                return Err(aborted_error());
            }
            if state.queue.len() < BACKLOG {
                state.queue.push_back(Job {
                    id: *id,
                    cacheable,
                    content,
                });
                self.shared.work.notify_one();
                return Ok(());
            }
            state = wait(&self.shared.settled, state);
        }
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> RusticResult<()> {
        // 别把还在上传的 pack 删掉
        self.drain()?;
        self.shared.inner.remove(tpe, id, cacheable)
    }
}

fn worker(shared: Arc<Shared>) {
    loop {
        let job = {
            let mut state = lock(&shared.state);
            loop {
                if state.closed || state.aborted {
                    return;
                }
                if let Some(job) = state.queue.pop_front() {
                    state.in_flight += 1;
                    break job;
                }
                state = wait(&shared.work, state);
            }
        };
        shared.settled.notify_one();

        let Job {
            id,
            cacheable,
            content,
        } = job;
        let result = shared
            .inner
            .write_bytes(FileType::Pack, &id, cacheable, content);

        let mut state = lock(&shared.state);
        state.in_flight -= 1;
        if let Err(error) = result {
            if !state.aborted {
                state.failed = Some(error);
                abort(&shared, &mut state);
            }
            return;
        }
        shared.settled.notify_all();
    }
}

/// 取走首个错误并中止。
fn take_error(shared: &Shared, state: &mut State) -> RusticResult<()> {
    match state.failed.take() {
        Some(error) => {
            abort(shared, state);
            Err(error)
        }
        None if state.aborted => Err(aborted_error()),
        None => Ok(()),
    }
}

/// 标记中止并唤醒所有等待者（调用方已持锁）。
fn abort(shared: &Shared, state: &mut State) {
    state.aborted = true;
    state.queue.clear();
    shared.work.notify_all();
    shared.settled.notify_all();
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

fn wait<'a>(condvar: &Condvar, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
    condvar.wait(state).unwrap_or_else(|poison| poison.into_inner())
}

fn aborted_error() -> Box<RusticError> {
    RusticError::new(ErrorKind::Other, "并发上传已中止：已有 pack 上传失败")
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use super::*;

    /// 假后端：记录写入事件，Pack 可延时 / 失败。
    struct FakeBackend {
        inner: Mutex<FakeInner>,
        started: Condvar,
    }

    struct FakeInner {
        events: Vec<String>,
        active_packs: usize,
        max_active_packs: usize,
        pack_delay: Duration,
        fail_message: Option<String>,
        writes: usize,
    }

    impl FakeBackend {
        fn new(pack_delay: Duration) -> Arc<Self> {
            Arc::new(Self {
                inner: Mutex::new(FakeInner {
                    events: Vec::new(),
                    active_packs: 0,
                    max_active_packs: 0,
                    pack_delay,
                    fail_message: None,
                    writes: 0,
                }),
                started: Condvar::new(),
            })
        }

        fn fail_all(&self, message: &str) {
            self.inner.lock().unwrap().fail_message = Some(message.to_string());
        }

        fn events(&self) -> Vec<String> {
            self.inner.lock().unwrap().events.clone()
        }

        fn max_active_packs(&self) -> usize {
            self.inner.lock().unwrap().max_active_packs
        }

        fn writes(&self) -> usize {
            self.inner.lock().unwrap().writes
        }
    }

    impl ReadBackend for FakeBackend {
        fn location(&self) -> String {
            "fake".to_string()
        }

        fn list_with_size(&self, _tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
            Ok(Vec::new())
        }

        fn read_full(&self, _tpe: FileType, _id: &Id) -> RusticResult<Bytes> {
            Ok(Bytes::new())
        }

        fn read_partial(
            &self,
            _tpe: FileType,
            _id: &Id,
            _cacheable: bool,
            _offset: u32,
            _length: u32,
        ) -> RusticResult<Bytes> {
            Ok(Bytes::new())
        }

        fn warmup_path(&self, _tpe: FileType, _id: &Id) -> String {
            String::new()
        }
    }

    impl WriteBackend for FakeBackend {
        fn create(&self) -> RusticResult<()> {
            Ok(())
        }

        fn write_bytes(
            &self,
            tpe: FileType,
            id: &Id,
            _cacheable: bool,
            _content: BytesList,
        ) -> RusticResult<()> {
            {
                let mut inner = self.inner.lock().unwrap();
                inner.writes += 1;
                inner.events.push(format!("start:{tpe:?}:{}", id.to_hex().as_str()));
                if tpe == FileType::Pack {
                    inner.active_packs += 1;
                    inner.max_active_packs = inner.max_active_packs.max(inner.active_packs);
                }
                self.started.notify_all();
            }

            if tpe == FileType::Pack {
                let delay = self.inner.lock().unwrap().pack_delay;
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
            }

            let mut inner = self.inner.lock().unwrap();
            if tpe == FileType::Pack {
                inner.active_packs -= 1;
            }
            inner.events.push(format!("end:{tpe:?}:{}", id.to_hex().as_str()));
            if tpe == FileType::Pack {
                if let Some(message) = &inner.fail_message {
                    return Err(RusticError::new(ErrorKind::Other, message.clone()));
                }
            }
            Ok(())
        }

        fn remove(&self, _tpe: FileType, _id: &Id, _cacheable: bool) -> RusticResult<()> {
            Ok(())
        }
    }

    fn pack_id(n: u8) -> Id {
        format!("{n:02x}{}", "0".repeat(62)).parse().unwrap()
    }

    fn pack(content: &[u8]) -> BytesList {
        BytesList::from(content.to_vec())
    }

    #[test]
    fn packs_upload_concurrently_and_index_waits() {
        let fake = FakeBackend::new(Duration::from_millis(120));
        let backend = Arc::new(ParallelPackBackend::new(fake.clone(), 4));

        let started = Instant::now();
        for n in 1..=4u8 {
            backend
                .write_bytes(FileType::Pack, &pack_id(n), false, pack(&[n; 16]))
                .unwrap();
        }
        // 非 Pack 写入触发屏障：必须等 4 个包都传完才轮到 Index。
        backend
            .write_bytes(FileType::Index, &pack_id(0xee), true, pack(b"index"))
            .unwrap();
        let elapsed = started.elapsed();

        assert!(
            fake.max_active_packs() >= 2,
            "应有多个 pack 同时在传，实际峰值 {}",
            fake.max_active_packs()
        );
        // 串行要 4 * 120ms = 480ms，并发应明显更快
        assert!(
            elapsed < Duration::from_millis(450),
            "并发上传没有生效，耗时 {elapsed:?}"
        );

        let events = fake.events();
        let index_start = events
            .iter()
            .position(|e| e.starts_with("start:Index:"))
            .expect("Index 应该被写入");
        let last_pack_end = events
            .iter()
            .rposition(|e| e.starts_with("end:Pack:"))
            .expect("应有 pack 写完");
        assert!(
            last_pack_end < index_start,
            "Index 必须在所有 pack 落定后写：{events:?}"
        );
    }

    #[test]
    fn pack_failure_surfaces_before_index_and_blocks_later_writes() {
        let fake = FakeBackend::new(Duration::ZERO);
        fake.fail_all("pack upload boom");
        let backend = ParallelPackBackend::new(fake.clone(), 2);

        // 入队两个包；第一个 worker 立刻失败
        backend
            .write_bytes(FileType::Pack, &pack_id(1), false, pack(b"a"))
            .unwrap();
        backend
            .write_bytes(FileType::Pack, &pack_id(2), false, pack(b"b"))
            .unwrap();

        // Index 写入必须把错误抛出来，且不能真的写到内层
        let error = backend
            .write_bytes(FileType::Index, &pack_id(0xee), true, pack(b"index"))
            .expect_err("pack 上传失败必须让屏障报错");
        assert!(
            error.to_string().contains("pack upload boom"),
            "错误应是首个上传错误，实际：{error}"
        );
        assert!(
            !fake.events().iter().any(|e| e.starts_with("start:Index:")),
            "失败后 Index 不能被写入"
        );

        // 之后的任何写入都直接报错，不再进内层
        let writes_before = fake.writes();
        assert!(backend
            .write_bytes(FileType::Pack, &pack_id(3), false, pack(b"c"))
            .is_err());
        assert!(backend.remove(FileType::Pack, &pack_id(1), false).is_err());
        assert_eq!(fake.writes(), writes_before, "中止后不应再调内层后端");
    }

    #[test]
    fn drop_does_not_wait_for_in_flight_upload() {
        let fake = FakeBackend::new(Duration::from_millis(400));
        let backend = Arc::new(ParallelPackBackend::new(fake.clone(), 1));
        backend
            .write_bytes(FileType::Pack, &pack_id(1), false, pack(b"slow"))
            .unwrap();

        // 等 worker 真的开始上传
        {
            let mut inner = fake.inner.lock().unwrap();
            while inner.active_packs == 0 {
                inner = fake.started.wait(inner).unwrap();
            }
        }

        let dropped = Instant::now();
        drop(backend);
        assert!(
            dropped.elapsed() < Duration::from_millis(100),
            "Drop 不能等上传结束，实际等了 {:?}",
            dropped.elapsed()
        );

        // 在飞的上传仍然会跑完
        let deadline = Instant::now() + Duration::from_secs(2);
        while fake.writes() == 0 || !fake.events().iter().any(|e| e.starts_with("end:Pack:")) {
            assert!(Instant::now() < deadline, "在飞上传应该自己跑完");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn backlog_is_bounded() {
        // 只有 1 个 worker 且很慢：第 4 个包的入队必须被反压，不能无限攒内存。
        let fake = FakeBackend::new(Duration::from_millis(100));
        let backend = Arc::new(ParallelPackBackend::new(fake.clone(), 1));
        let enqueued = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for n in 1..=4u8 {
            let backend = backend.clone();
            let enqueued = enqueued.clone();
            handles.push(thread::spawn(move || {
                backend
                    .write_bytes(FileType::Pack, &pack_id(n), false, pack(&[n; 16]))
                    .unwrap();
                enqueued.fetch_add(1, Ordering::SeqCst);
            }));
        }
        thread::sleep(Duration::from_millis(60));
        let early = enqueued.load(Ordering::SeqCst);
        assert!(
            early <= BACKLOG + 1,
            "在飞 1 个 + 积压 {BACKLOG} 个封顶，不应有 {early} 个入队成功"
        );
        for handle in handles {
            handle.join().unwrap();
        }
        assert_eq!(enqueued.load(Ordering::SeqCst), 4);
    }
}
