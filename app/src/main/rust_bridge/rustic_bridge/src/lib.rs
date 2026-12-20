//! Android <-> rustic 的 JNI 桥接。
//!
//! 与 Kotlin 侧只通过一块 SharedMemory 交互，JNI 参数只有一个直接缓冲区：
//!
//! ```text
//! [0, 64KB)        请求 / 响应帧
//! [64KB, 128KB)    备份进度帧（备份过程中不断刷新）
//! ```
//!
//! 帧格式统一为「大端 i32 长度 + UTF-8 JSON」。
//! 仓库地址和密码由 `nativeSetRepo` 单独注入一次（绑定 / 初始化成功 / 换仓库时），
//! 业务请求 JSON 里只放命令本身的参数，不再带 path / password。
//! 唯一例外是 `initRepo`：它带候选 path / password，只用来建库 / 校验密码，
//! 不写全局凭据；成功与否由主进程判断，成功才保存并重新注入。
//! 响应：`{"ok":true}` 或 `{"ok":false,"error":"..."}`
//! 进度：`{"stage":"apk","done":123,"total":456,"finished":false}`

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use jni::objects::{JByteBuffer, JObject, JString};
use jni::sys::jint;
use jni::EnvUnowned;
use rustic_backend::choose::BackendOptions;
use rustic_backend::local::LocalBackend;
use rustic_core::{
    BackupOptions, ConfigOptions, Credentials, ErrorKind, KeyOptions, LsOptions, PathList, Progress,
    ProgressBars, ProgressType, Repository, RepositoryBackends, RepositoryOptions, RusticProgress,
    SnapshotOptions, StringList,
};
use rustic_core::repofile::{DeleteOption, SnapshotFile, SnapshotId};
use rustic_core::repofile::NodeType;
use rustic_core::{LimitOption, PruneOptions};
// ErrorReportingBackend 委托读写的类型。0.14 起 backend / id 是 pub(crate)，只能从根部导入。
use rustic_core::{BytesList, FileType, Id, ReadBackend, TreeId, WriteBackend};
use bytes::Bytes;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use std::ffi::c_void;
use std::io::Write;
use std::panic;
use std::sync::OnceLock;

/// 进度槽协议：每个 stage 一格、只存当前状态。
/// 单独一个模块，是为了能脱离 Android 用 `cargo test` 验证 seqlock 的可见性。
pub mod progress_slots;

/// 写 pack 的并发上传层。
mod parallel_pack;

// ==================== native 崩溃留痕 ====================

/// root 服务传进来的日志目录（filesDir/logs）。panic 时往这里追加 rust-panic.txt。
static LOG_DIR: OnceLock<String> = OnceLock::new();

/// `RusticServer.nativeSetLogDir(path: String): Int`
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeSetLogDir<'local>(
    mut env: EnvUnowned<'local>,
    _this: JObject<'local>,
    path: JString<'local>,
) -> jint {
    let outcome = env.with_env(|env| -> Result<jint, jni::errors::Error> {
        let value = path.try_to_string(&env)?;
        let _ = LOG_DIR.set(value);
        Ok(0)
    });

    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// release 是 panic=abort，catch_unwind 拦不住；只能在 abort 之前把信息写下来。
/// 同时写 logcat（导出包会抓）和文件（logcat 被冲掉也还在）。
fn install_panic_hook() {
    panic::set_hook(Box::new(|info| {
        let payload = if let Some(text) = info.payload().downcast_ref::<&str>() {
            (*text).to_string()
        } else if let Some(text) = info.payload().downcast_ref::<String>() {
            text.clone()
        } else {
            "unknown payload".to_string()
        };
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "unknown".to_string());
        let thread = std::thread::current().name().unwrap_or("?").to_string();
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0);

        let text = format!(
            "[libackup-rust] PANIC (process will abort)\ntime(ms): {stamp}\nthread: {thread}\nlocation: {location}\npayload: {payload}\n"
        );

        android_log_fatal(&text);

        if let Some(dir) = LOG_DIR.get() {
            let _ = std::fs::create_dir_all(dir);
            let file = std::path::Path::new(dir).join("rust-panic.txt");
            if let Ok(mut out) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(file)
            {
                let _ = write!(out, "===== {stamp} =====\n{text}\n");
                let _ = out.sync_all();
            }
        }
    }));
}

/// 真机走 liblog，panic 信息进 logcat（导出包会抓）。
#[cfg(target_os = "android")]
fn android_log_fatal(text: &str) {
    use std::ffi::{c_char, c_int, CString};

    extern "C" {
        fn __android_log_print(prio: c_int, tag: *const c_char, fmt: *const c_char, ...) -> c_int;
    }
    if let (Ok(tag), Ok(fmt), Ok(msg)) = (
        CString::new("LiBackupRust"),
        CString::new("%s"),
        CString::new(text),
    ) {
        // 6 = ANDROID_LOG_FATAL
        unsafe {
            __android_log_print(6, tag.as_ptr(), fmt.as_ptr(), msg.as_ptr());
        }
    }
}

/// 桌面（跑 `cargo test`）没有 liblog，链接不到 `__android_log_print`，
/// 测试二进制会因为一个符号直接链接失败。桌面只需要看得到这句话。
#[cfg(not(target_os = "android"))]
fn android_log_fatal(text: &str) {
    eprint!("{text}");
}

/// 日志双写：logcat（桌面 stderr）+ `LOG_DIR/rustic.log`，因为部分 ROM 会滤掉第三方 logcat。
/// `prio` 用 liblog 常量：4 = INFO，5 = WARN。
fn rust_log(prio: i32, text: &str) {
    rust_log_platform(prio, text);
    rust_log_file(prio, text);
}

#[cfg(target_os = "android")]
fn rust_log_platform(prio: i32, text: &str) {
    use std::ffi::{c_char, c_int, CString};

    extern "C" {
        fn __android_log_print(prio: c_int, tag: *const c_char, fmt: *const c_char, ...) -> c_int;
    }
    if let (Ok(tag), Ok(fmt), Ok(msg)) = (
        CString::new("LiBackupRust"),
        CString::new("%s"),
        CString::new(text),
    ) {
        unsafe {
            __android_log_print(prio, tag.as_ptr(), fmt.as_ptr(), msg.as_ptr());
        }
    }
}

#[cfg(not(target_os = "android"))]
fn rust_log_platform(_prio: i32, text: &str) {
    eprintln!("{text}");
}

/// 首次写入时打开并持有；LOG_DIR 未注入则跳过，下一条再试。
static LOG_FILE: Mutex<Option<fs::File>> = Mutex::new(None);

/// `12-06 17:03:21`，本地时区。logcat 自带时间戳，文件没有。
#[cfg(unix)]
fn log_stamp() -> String {
    // SAFETY: localtime_r 只写传入的 tm。
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return now.to_string();
        }
        stamp_of(&tm)
    }
}

/// 桌面 `cargo test` 用：Windows 只有 `localtime_s`，参数顺序相反。
#[cfg(not(unix))]
fn log_stamp() -> String {
    // SAFETY: localtime_s 只写传入的 tm。
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_s(&mut tm, &now) != 0 {
            return now.to_string();
        }
        stamp_of(&tm)
    }
}

fn stamp_of(tm: &libc::tm) -> String {
    format!(
        "{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// 0666：`:root` 建的文件是 0644 root:root，主进程截断不了（`clearLogs()` 会静默失败）。
#[cfg(unix)]
fn make_log_shared(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o666));
}

#[cfg(not(unix))]
fn make_log_shared(_path: &Path) {}

/// 追加一行到 `LOG_DIR/rustic.log`；打不开就静默放弃，日志失败不该影响备份。
/// 文件名必须以 `.log` 结尾：`LogRetention` 对 `.log` 是截断、其它是删除，
/// 正在 append 的文件被删掉，写入会静默进黑洞。
fn rust_log_file(prio: i32, text: &str) {
    let Some(dir) = LOG_DIR.get() else {
        return;
    };
    let mut guard = match LOG_FILE.lock() {
        Ok(guard) => guard,
        // 日志 panic 了也要继续写
        Err(poisoned) => poisoned.into_inner(),
    };
    if guard.is_none() {
        let _ = fs::create_dir_all(dir);
        let path = Path::new(dir).join("rustic.log");
        match fs::OpenOptions::new().create(true).append(true).open(&path) {
            Ok(file) => {
                make_log_shared(&path);
                *guard = Some(file);
            }
            Err(_) => return,
        }
    }
    if let Some(file) = guard.as_mut() {
        let level = if prio >= 5 { "W" } else { "I" };
        // 不 sync：掉电丢最后几行可接受
        let _ = writeln!(file, "{} {} {text}", log_stamp(), level);
    }
}

/// 库加载时安装 panic hook，不改动任何现有 JNI 函数名。
#[no_mangle]
pub extern "system" fn JNI_OnLoad(_vm: *mut c_void, _reserved: *mut c_void) -> jint {
    install_panic_hook();
    0x0001_0006 // JNI_VERSION_1_6
}

#[derive(Deserialize)]
struct BackupRequest {
    items: Vec<BackupItem>,
    /// 备份时要排除的路径模式（gitignore 语义，`!` 开头表示排除）
    #[serde(default)]
    excludes: Vec<String>,
    /// 批量备份的批次标识。
    ///
    /// 同一次批量操作里每个应用都会带同一个值，仓库只打开一次（省掉每次
    /// 563ms 的 scrypt + 读索引）；换批次 / 不传就重新打开。
    #[serde(default)]
    batch: Option<String>,
}

#[derive(Deserialize)]
struct BackupItem {
    /// 展示用：icon / apk / obb / user / user_de / data
    stage: String,
    label: String,
    tags: Vec<String>,
    sources: Vec<String>,
    /// 快照里保存的路径前缀，用来隐藏 /data/... 这些真实目录
    #[serde(default)]
    as_path: Option<String>,
    /// 客户端预判「没有可备份内容」时给出的说明
    #[serde(default)]
    skip_reason: Option<String>,
    /// 快照备注
    #[serde(default)]
    description: Option<String>,
    /// 上一次同类快照的 id，作为 parent 做增量备份。
    /// 不传的话 rustic 会调 `SnapshotFile::latest()`，也就是**把仓库里所有快照列一遍**
    /// 才能挑出 parent —— 每个应用每种类型各一次，批量备份时这是很大一笔开销。
    #[serde(default)]
    parent: Option<String>,
    // 过滤规则glab
    #[serde(default)]
    excludes: Vec<String>,

    #[serde(default)]
    ignore_inode: bool,
}

/// 初始化 / 校验仓库用的**候选**凭据：只跟着这一次请求走，不写全局配置。
/// `path` 现在既可以是本地路径，也可以是带协议前缀的仓库位置。
#[derive(Deserialize)]
struct InitRequest {
    path: String,
    password: String,
    /// 透传给 BackendOptions.options；本地仓库为空 map。
    #[serde(default)]
    options: BTreeMap<String, String>,
    /// true = 直接建库（主进程已判定是空仓库）；false = 只打开。
    #[serde(default)]
    force_init: bool,
}

#[derive(Deserialize)]
struct ListRequest {
    /// 包名；留空表示列出全部快照
    #[serde(default)]
    package_name: String,
}

#[derive(Deserialize)]
struct UpdateDescriptionRequest {
    ids: Vec<String>,
    #[serde(default)]
    description: Option<String>,
}

#[derive(Deserialize)]
struct DeleteRequest {
    ids: Vec<String>,
}

/// 加锁 / 解锁：写快照自带的 `delete` 字段（`never` = 永不删除）。
#[derive(Deserialize)]
struct SetLockRequest {
    ids: Vec<String>,
    locked: bool,
}

#[derive(Deserialize)]
struct RestoreItem {
    id: String,
    dest: String,
    /// 恢复后删除目标目录里快照没有的文件
    #[serde(default)]
    delete: bool,
    /// 这一步的快照类型（apk / user / data …）。进度帧用它标 stage，
    /// 读端才知道这些字节该挂到哪一步上。
    #[serde(default)]
    stage: String,
}

#[derive(Deserialize)]
struct RestoreRequest {
    items: Vec<RestoreItem>,
    /// 这一笔恢复会用到的**全部**快照 id（不只是 `items` 里那一条）。
    ///
    /// 恢复一个应用按 kind 分好几次进来，一次全读完（并行，读两个和读一个一样快），
    /// 后面就都命中 [SNAPSHOT_TREES]，不用每笔再付一个往返。
    #[serde(default)]
    siblings: Vec<String>,
}

#[derive(Serialize, Clone)]
struct SnapshotInfo {
    id: String,
    label: String,
    tags: String,
    time: i64,
    size: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// 带 `delete: never`：任何删除路径都删不掉
    locked: bool,
}

/// 锁就是 rustic 自己的 remove-protection 标记，不是另加的字段。
fn is_locked(snapshot: &SnapshotFile) -> bool {
    snapshot.delete == DeleteOption::Never
}

/// 响应里统一的失败字段：成功时这些字段都不出现（`skip_serializing_if`）。
#[derive(Serialize)]
struct WireError {
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    /// 404 找不到的对象路径（远程仓库布局，如 `data/fo/fox…`）；其余原因不写。
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<String>,
}

impl WireError {
    fn none() -> Self {
        Self {
            error: None,
            reason: None,
            path: None,
        }
    }
}

impl From<Failure> for WireError {
    fn from(failure: Failure) -> Self {
        let reason = failure.reason_wire();
        Self {
            error: Some(failure.message),
            reason,
            path: failure.path,
        }
    }
}

#[derive(Serialize)]
struct ListResponse {
    ok: bool,
    snapshots: Vec<SnapshotInfo>,
    #[serde(flatten)]
    err: WireError,
}

impl ListResponse {
    fn ok(snapshots: Vec<SnapshotInfo>) -> Self {
        Self {
            ok: true,
            snapshots,
            err: WireError::none(),
        }
    }

    fn err(failure: impl Into<Failure>) -> Self {
        Self {
            ok: false,
            snapshots: Vec::new(),
            err: failure.into().into(),
        }
    }
}

#[derive(Serialize)]
struct BridgeResponse {
    ok: bool,
    #[serde(flatten)]
    err: WireError,
}

impl BridgeResponse {
    fn ok() -> Self {
        Self {
            ok: true,
            err: WireError::none(),
        }
    }

    fn err(failure: impl Into<Failure>) -> Self {
        Self::from(failure.into())
    }
}

impl From<Failure> for BridgeResponse {
    fn from(failure: Failure) -> Self {
        Self {
            ok: false,
            err: failure.into(),
        }
    }
}

/// 失败原因：只回答「是什么问题」，中文文案由主进程按 wire 值查表。
///
/// 判定只在 [classify_error] 里做 —— 只有这里能看到 error_code、io 错误类型
/// 和 source 链；主进程拿到的只有一段文本，靠它猜必然出错。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reason {
    /// 密码错：仓库结构完整，但所有 key 都用这个密码解不开
    Password,
    /// 连不上远程后端（rest 请求失败 / 超时）
    Unreachable,
    /// 远程后端拒绝访问（HTTP 401 / 403）
    Auth,
    /// 远程仓库里找不到需要的对象（HTTP 404）
    NotFound,
    /// 远程服务器拒绝了请求（HTTP 4xx，401/403/404 除外）
    RemoteHttp,
    /// 超时
    Timeout,
    /// 磁盘满
    NoSpace,
    /// 数据校验失败
    CorruptData,
}

impl Reason {
    /// 跨进程的稳定标识，和 Kotlin 的 `FailureReason.wire` 逐字对应。
    fn wire(self) -> &'static str {
        match self {
            Reason::Password => "password",
            Reason::Unreachable => "unreachable",
            Reason::Auth => "auth",
            Reason::NotFound => "not_found",
            Reason::RemoteHttp => "remote_http",
            Reason::Timeout => "timeout",
            Reason::NoSpace => "no_space",
            Reason::CorruptData => "corrupt_data",
        }
    }

    /// [Reason::wire] 的反向：短路错误文本里带的就是这个值。
    fn from_wire(wire: &str) -> Option<Self> {
        Some(match wire {
            "password" => Reason::Password,
            "unreachable" => Reason::Unreachable,
            "auth" => Reason::Auth,
            "not_found" => Reason::NotFound,
            "remote_http" => Reason::RemoteHttp,
            "timeout" => Reason::Timeout,
            "no_space" => Reason::NoSpace,
            "corrupt_data" => Reason::CorruptData,
            _ => return None,
        })
    }

    /// 传输层原因：和 Kotlin 的 `FailureReason.isTransport` 逐字对应。
    /// 只有这三类要立刻写 `interrupted` 帧并停掉写操作；密码错 / 数据损坏 / 磁盘满
    /// 是正常失败，走原来的响应路径即可。
    fn is_transport(self) -> bool {
        matches!(self, Reason::Unreachable | Reason::Auth | Reason::Timeout)
    }

    /// 要不要中止当前操作（写中断帧 + 置 cancel）：传输层失败之外，
    /// 404 / 其他 4xx 也说明继续跑没有意义（缺件 / 被拒），但不算断连。
    fn aborts_operation(self) -> bool {
        self.is_transport() || matches!(self, Reason::NotFound | Reason::RemoteHttp)
    }
}

/// 一次失败：原始文本 + 原因。
///
/// `message` 是底层原文（已去掉 Backtrace / 文档链接），不是给用户看的文案：
/// 已知原因时主进程只显示一句中文，原文只进日志；未知原因才拿它兜底。
#[derive(Debug)]
struct Failure {
    message: String,
    reason: Option<Reason>,
    /// 404 时找不到的对象路径（远程仓库布局）；其余原因恒为 None。
    path: Option<String>,
}

impl Failure {
    fn app(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            reason: None,
            path: None,
        }
    }

    /// 加一段前缀，原因不变（「备份 apk 失败：」这类上下文）。
    fn context(self, prefix: impl fmt::Display) -> Self {
        Self {
            message: format!("{prefix}{}", self.message),
            reason: self.reason,
            path: self.path,
        }
    }

    /// 响应里的 `reason` 值：只有认得出来的原因才写。
    fn reason_wire(&self) -> Option<String> {
        self.reason.map(|reason| reason.wire().to_string())
    }
}

/// 业务代码里大量 `ok_or_else(|| "...".to_string())` / `format!` 都还能用 `?` 直接抛。
impl From<String> for Failure {
    fn from(message: String) -> Self {
        Self::app(message)
    }
}

impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self::app(message)
    }
}

/// rustic 调用返回 `Box<RusticError>`：直接 `?` 就转成 [Failure]。
impl From<Box<rustic_core::RusticError>> for Failure {
    fn from(error: Box<rustic_core::RusticError>) -> Self {
        describe_error(&error)
    }
}

/// 只用于拼接；原因要靠 [Failure::context] 传递，`format!` 之后会丢。
impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// 五类文件的存在情况；「完整 / 缺失」由主进程判定。
#[derive(Clone, Copy)]
struct RepoLayout {
    config: bool,
    keys: bool,
    data: bool,
    index: bool,
    snapshots: bool,
}

#[derive(Deserialize)]
struct RepoLayoutRequest {
    path: String,
    #[serde(default)]
    options: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct LayoutResponse {
    ok: bool,
    config: bool,
    keys: bool,
    data: bool,
    index: bool,
    snapshots: bool,
    #[serde(flatten)]
    err: WireError,
}

impl LayoutResponse {
    fn ok(layout: RepoLayout) -> Self {
        Self {
            ok: true,
            config: layout.config,
            keys: layout.keys,
            data: layout.data,
            index: layout.index,
            snapshots: layout.snapshots,
            err: WireError::none(),
        }
    }

    fn err(failure: Failure) -> Self {
        Self {
            ok: false,
            config: false,
            keys: false,
            data: false,
            index: false,
            snapshots: false,
            err: failure.into(),
        }
    }
}

// ==================== 仓库凭据 ====================

/// 仓库地址、密码和后端选项：由 `nativeSetRepo` 在绑定 / 初始化成功 / 换仓库时写入一次。
///
/// 业务请求 JSON 里不再带 path / password，都从这里读；`initRepo` 是例外，
/// 它自带的候选凭据只用于本次建库 / 校验，不写进这里。
/// `generation` 每次注入递增，三个仓库缓存拿它当 key —— 换仓库 / 改密码后
/// 即使缓存没来得及清，也不会错误复用旧仓库实例。
#[derive(Clone)]
struct RepoConfig {
    /// 本地文件系统路径，或逻辑仓库标识（remote: 等）
    path: String,
    password: String,
    /// 透传给 BackendOptions.options 的后端选项
    options: BTreeMap<String, String>,
    generation: u64,
}

static REPO_CONFIG: Mutex<Option<RepoConfig>> = Mutex::new(None);
static REPO_GENERATION: AtomicU64 = AtomicU64::new(0);

/// 空路径 / 空密码视为「没有配置」，避免拿半截凭据去开仓库。
fn set_repo(path: &str, password: &str, options: BTreeMap<String, String>) {
    let generation = REPO_GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
    if let Ok(mut guard) = REPO_CONFIG.lock() {
        *guard = if path.is_empty() || password.is_empty() {
            None
        } else {
            Some(RepoConfig {
                path: path.to_string(),
                password: password.to_string(),
                options,
                generation,
            })
        };
    }

    // 换了仓库 / 密码 / 后端选项：三级缓存里的 Repository 全部作废。
    // restic 服务由 rclone_bridge 按 key（位置 + inline 配置）自行切换，这里不再碰。
    clear_repo_cache();
    invalidate_indexed_repo();
    invalidate_backup_repo();
    invalidate_snapshot_cache();
    // 包长表是上个仓库的，留着会让窗口收窄到错误的包尾
    DATA_WINDOWS.forget_sizes();
}

fn repo_config() -> Result<RepoConfig, Failure> {
    REPO_CONFIG
        .lock()
        .ok()
        .and_then(|guard| (*guard).clone())
        .ok_or_else(|| Failure::app("仓库尚未配置，请先初始化仓库"))
}

/// 缓存标识：路径 + 凭据代数。密码不进 key，代数已经能区分每次注入。
fn repo_key(config: &RepoConfig) -> String {
    format!("{}\0{}", config.path, config.generation)
}

/// `RusticServer.nativeSetRepo(path, password, options): Int`
///
/// options 是 JSON 对象字符串；空串 / 非法 JSON 都退化成空 map（本地仓库就是这种情况）。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeSetRepo<'local>(
    mut env: EnvUnowned<'local>,
    _this: JObject<'local>,
    path: JString<'local>,
    password: JString<'local>,
    options: JString<'local>,
) -> jint {
    let outcome = env.with_env(|env| -> Result<jint, jni::errors::Error> {
        let path = path.try_to_string(&env)?;
        let password = password.try_to_string(&env)?;
        let options = options.try_to_string(&env)?;
        let options: BTreeMap<String, String> =
            serde_json::from_str(&options).unwrap_or_default();
        set_repo(&path, &password, options);
        Ok(0)
    });

    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

// ==================== 初始化 ====================

/// `RusticServer.nativeInitRepo(buffer: ByteBuffer): Int`
///
/// 请求：`{"path":"仓库位置","password":"候选密码","options":{}}`，只用于本次建库 /
/// 校验密码，不读写全局仓库凭据。返回 0 成功，1 业务失败，2 共享内存不可用。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeInitRepo<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        handle_json_request(ptr, capacity, |request: &InitRequest| {
            init_repo(&request.path, &request.password, &request.options, request.force_init)
        })
    })
}

/// `RusticServer.nativeRepoLayout(buffer: ByteBuffer): Int`
///
/// 请求 `{"path","options"}`，只查五类文件在不在，不需要密码、不打开仓库。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeRepoLayout<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        let request: RepoLayoutRequest = match read_request(ptr, capacity) {
            Ok(request) => request,
            Err(message) => {
                write_json(ptr, capacity, &LayoutResponse::err(message.into()));
                return 1;
            }
        };

        match repo_layout(&request.path, &request.options) {
            Ok(layout) => {
                write_json(ptr, capacity, &LayoutResponse::ok(layout));
                0
            }
            Err(failure) => {
                write_json(ptr, capacity, &LayoutResponse::err(failure));
                1
            }
        }
    })
}

/// 建库或打开仓库，**不读写全局 `REPO_CONFIG`，也不碰缓存**（失败无需回滚）。
///
/// 结构判定不在这里：主进程先用 [repo_layout] 查清楚再决定传哪个 `force_init`。
/// 放在这里判的话，「空仓库」「密码错」「缺 keys」会纠缠在同一个 C002 上
/// （本地 backend 列不存在的目录只记日志、返回空列表，open 看不出区别）。
fn init_repo(
    path: &str,
    password: &str,
    options: &BTreeMap<String, String>,
    force_init: bool,
) -> Result<(), Failure> {
    // 本地路径和 remote:/rest:/opendal: 走同一个工厂，不再用文件系统判断仓库是否存在。
    // 建库要写 config / key，远端首次建目录可能慢，按重档给预算。
    let backends =
        repository_backends(path, &with_budget(options, Budget::Bulk), Budget::Bulk, None, false, false)?;
    let repo_opts = repo_options();
    let credentials = Credentials::password(password);

    if force_init {
        return init_empty_repo(&repo_opts, &backends, &credentials);
    }

    Repository::new(&repo_opts, &backends)?
        .open(&credentials)?;
    Ok(())
}

/// 空仓库里建库：唯一的成功路径，失败原因原样交出去（不再和 open 的错误拼在一起）。
fn init_empty_repo(
    opts: &RepositoryOptions,
    backends: &RepositoryBackends,
    credentials: &Credentials,
) -> Result<(), Failure> {
    Repository::new(opts, backends)?
        .init(credentials, &KeyOptions::default(), &ConfigOptions::default())?;
    Ok(())
}

/// 查五类文件在不在（不打开仓库，不需要密码）。
///
/// 本地必须查「目录在不在」而不是「里面有没有东西」：init 会把 data/index/snapshots
/// 建成空目录，用 list 查内容会把刚建好的仓库判成「什么都没有」。
fn repo_layout(path: &str, options: &BTreeMap<String, String>) -> Result<RepoLayout, Failure> {
    // 本地仓库直接看文件系统：backend 的 list 对不存在的目录只记日志、返回空，
    // 区分不了「不存在」和「存在但空」
    if let Some(root) = local_root(path) {
        return Ok(RepoLayout {
            config: root.join("config").is_file(),
            keys: root.join("keys").is_dir(),
            data: root.join("data").is_dir(),
            index: root.join("index").is_dir(),
            snapshots: root.join("snapshots").is_dir(),
        });
    }

    // 远程只有 config 可信：restic 协议（rclone serve 同样）对不存在的目录返回
    // 200 + 空列表，keys/data/index/snapshots 的「列成功 = 存在」全是假阳性，
    // 空目录会被判成缺件。config 在 = 完整仓库，不在 = 空目录（建不建库由主进程定）。
    // 只是读一个 config，算快操作
    let backends =
        repository_backends(path, &with_budget(options, Budget::Fast), Budget::Fast, None, false, false)?;
    let repository =
        Repository::new(&repo_options(), &backends)?;

    let complete = repository
        .config_id()?
        .is_some();
    Ok(RepoLayout {
        config: complete,
        keys: complete,
        data: complete,
        index: complete,
        snapshots: complete,
    })
}

/// 本地仓库的路径（顺手去掉 `local:` 前缀）；远程（rest: / opendal: / remote: /
/// rclone: / 带 scheme）返回 None。
fn local_path(location: &str) -> Option<&str> {
    if location.contains("://")
        || location.starts_with("rest:")
        || location.starts_with("opendal:")
        || location.starts_with("remote:")
        || location.starts_with("rclone:")
    {
        return None;
    }
    // rustic 支持 local:/path 写法，其余是裸路径
    Some(location.strip_prefix("local:").unwrap_or(location))
}

/// 本地仓库的根目录；远程返回 None。
fn local_root(location: &str) -> Option<PathBuf> {
    local_path(location).map(PathBuf::from)
}

// ==================== 查询快照 ====================

/// `RusticServer.nativeSetCacheDir(path: String): Int`
///
/// 传空串表示关闭缓存。root 服务启动时调一次。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeSetCacheDir<'local>(
    mut env: EnvUnowned<'local>,
    _this: JObject<'local>,
    path: JString<'local>,
) -> jint {
    let outcome = env.with_env(|env| -> Result<jint, jni::errors::Error> {
        let value = path.try_to_string(&env)?;

        if let Ok(mut guard) = CACHE_DIR.lock() {
            *guard = if value.is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            };
        }

        Ok(0)
    });

    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// `RusticServer.nativeListSnapshots(buffer: ByteBuffer): Int`
///
/// 请求：`{"package_name":"包名"}`
/// 响应：`{"ok":true,"snapshots":[{"id","label","tags","time","description"}]}`
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeListSnapshots<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, handle_list)
}

fn handle_list(ptr: *mut u8, capacity: usize) -> jint {
    let request: ListRequest = match read_request(ptr, capacity) {
        Ok(request) => request,
        Err(message) => {
            write_json(ptr, capacity, &ListResponse::err(message));
            return 1;
        }
    };

    match list_snapshots(&request) {
        Ok(mut snapshots) => {
            // 按实际容量裁剪：描述可能很长，500 条不一定塞得下
            loop {
                let response = ListResponse::ok(snapshots.clone());

                match serde_json::to_vec(&response) {
                    Ok(json) if json.len() + 4 <= capacity => {
                        write_frame_at(ptr, capacity, 0, &json);
                        break;
                    }
                    Ok(_) if snapshots.is_empty() => {
                        write_json(ptr, capacity, &ListResponse::ok(Vec::new()));
                        break;
                    }
                    Ok(_) => {
                        snapshots.pop();
                    }
                    Err(_) => {
                        write_json(ptr, capacity, &ListResponse::err("序列化快照失败"));
                        break;
                    }
                }
            }
            0
        }
        Err(failure) => {
            write_json(ptr, capacity, &ListResponse::err(failure));
            1
        }
    }
}

fn list_snapshots(request: &ListRequest) -> Result<Vec<SnapshotInfo>, Failure> {
    let all_snapshots = load_all_snapshots()?;

    // 应用：label 形如 `<包名>:<类型>`，按前缀过滤（纯查找，不做语义处理）
    // 目录：label 形如 `<绝对路径>:dir`，整条精确匹配（避免 /a/DCIM 命中 /a/DCIM2）
    let prefix = format!("{}:", request.package_name);
    let dir_label = if request.package_name.starts_with('/') {
        Some(format!("{}:dir", request.package_name))
    } else {
        None
    };
    let filter_by_package = !request.package_name.is_empty();

    // 列表页的 SnapshotFile 里就有 `tree`，顺手存进 [SNAPSHOT_TREES]：不存的话点恢复时
    // [resolve_trees] 会把同一批快照文件再读一遍（实测 546 ms）。
    let mut trees: Vec<(String, TreeId)> = Vec::new();

    // 快照文件已经整批在内存里（见 [load_all_snapshots]），过滤在内存做，
    // 不再让 rustic 每次去读一遍全部快照文件
    let mut snapshots: Vec<SnapshotInfo> = all_snapshots
        .iter()
        .filter(|snap| match &dir_label {
            Some(label) => snap.label == *label,
            None => !filter_by_package || snap.label.starts_with(&prefix),
        })
        .map(|snap| {
            let id = snap.id.to_string();
            // 收集发生在 truncate 之前：老快照也要能命中，用户恢复的未必是最新那条
            trees.push((id.clone(), snap.tree));
            SnapshotInfo {
                id,
                label: snap.label.clone(),
                tags: snap.tags.clone(),
                time: backup_stamp(snap),
                size: snap.size,
                description: snap.description.clone(),
                locked: snap.locked,
            }
        })
        .collect();

    let mut cache = SNAPSHOT_TREES.lock().unwrap_or_else(|e| e.into_inner());
    for (id, tree) in trees {
        cache.insert(id, tree);
    }

    // 新的在前。全量列表要够长，否则备份次数多了会把老快照截掉，
    // 备份数统计和「删除全部」都会不准；按包名查只需要很少几条。
    // 512KB 响应区约能放 2600 条（一条约 200 字节）。
    let limit = if filter_by_package { 500 } else { 2000 };
    snapshots.sort_by(|a, b| b.time.cmp(&a.time));
    snapshots.truncate(limit);

    Ok(snapshots)
}

/// 本地缓存目录，由 Kotlin 侧在服务启动时传入（root 进程的 cacheDir/rustic）。
///
/// 有了它 rustic 会把索引、tree 之类的数据缓存到本地，第二次查询不用重新读。
static CACHE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

/// 统一的仓库选项：有缓存目录就用缓存，没有就退回不缓存。
fn repo_options() -> RepositoryOptions {
    let mut options = RepositoryOptions::default();

    let dir = CACHE_DIR.lock().ok().and_then(|guard| (*guard).clone());
    match dir {
        Some(dir) => {
            if std::fs::create_dir_all(&dir).is_ok() {
                options.no_cache = false;
                options.cache_dir = Some(dir);
            } else {
                options.no_cache = true;
            }
        }
        None => options.no_cache = true,
    }

    options
}

/// 短路错误文本里的标记前缀：`(cancelled:<reason>[:<path>])`。
/// 生产者见 [cancelled_error_marked]，解析见 [cancelled_classification]。
const CANCELLED_MARKER: &str = "(cancelled:";

/// cancel 之后的短路错误：文本带 rest 请求特征，`classify_error` 会归成 Unreachable，
/// 所以即使中断帧没赶上、由 JNI 的响应路径先返回，主进程仍按断连处理。
///
/// 只给没有可复用分类的场景用（整理取消估算）；[ErrorReportingBackend] 已经报过
/// 失败时改用 [cancelled_error_marked]。
fn cancelled_error() -> Box<rustic_core::RusticError> {
    rustic_core::RusticError::new(
        rustic_core::ErrorKind::Other,
        "error sending request for url (cancelled)",
    )
}

/// 带首个失败分类的短路错误。
///
/// 并发的在途线程拿到短路错误时，rayon 最终上抛的可能是它而不是最初那个 404；
/// 不带上分类，`classify_error` 只能按文本兜底成 Unreachable，UI 就会把
/// 「仓库里找不到文件」显示成「连接中断」。原因和路径编码进文本标记里，
/// 由 [cancelled_classification] 解析。
fn cancelled_error_marked(classified: &Classified) -> Box<rustic_core::RusticError> {
    let reason = classified.reason.wire();
    let body = match classified.path.as_deref() {
        Some(path) => format!("{reason}:{path}"),
        None => reason.to_string(),
    };
    rustic_core::RusticError::new(
        rustic_core::ErrorKind::Other,
        format!("error sending request for url {CANCELLED_MARKER}{body})"),
    )
}

/// 重试节奏：1s 起、每次翻倍，按次数收口。
///
/// 用次数而不是时间预算：真正的成本是「重发了几遍 32MB 的 pack」。
#[derive(Clone, Copy)]
struct RetryPolicy {
    initial: Duration,
    /// 重试次数上限；0 = 一次都不重试。
    max_attempts: u32,
}

impl RetryPolicy {
    /// 快档：失败立刻报，用户自己再点。偷偷重试只会让 10s 变成 20s。
    const FAST: Self = Self {
        initial: Duration::from_secs(1),
        max_attempts: 0,
    };

    /// 重档：只重试连接类瞬时错误（见 [retryable]），2 次够覆盖中继重启。
    const BULK: Self = Self {
        initial: Duration::from_secs(1),
        max_attempts: 2,
    };

    fn of(budget: Budget) -> Self {
        match budget {
            Budget::Fast => Self::FAST,
            Budget::Bulk => Self::BULK,
        }
    }
}

/// 值不值得重试：4xx 永久不重试；超时不重试（远端在慢慢干活，重发只会再压 32MB）；
/// 5xx 和拒连 / RST 可重试。
fn retryable(error: &rustic_core::RusticError) -> bool {
    // 密码错、解密后校验不一致：重试一万次也一样
    if error.is_incorrect_password() || error.is_code("C003") {
        return false;
    }

    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if let Some(http) = current.downcast_ref::<reqwest::Error>() {
            if http.is_timeout() {
                return false;
            }
            return match http.status().map(|status| status.as_u16()) {
                Some(code) => !(400..500).contains(&code),
                None => true,
            };
        }
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            // 磁盘满 / 文件不存在：等多久都不会变
            if io.raw_os_error() == Some(28) || io.to_string().contains("No space left on device")
            {
                return false;
            }
            if io.kind() == std::io::ErrorKind::TimedOut {
                return false;
            }
            return io.kind() != std::io::ErrorKind::NotFound;
        }
        cause = current.source();
    }

    // source 链里取不到类型时按文本兜底，只认特征明显的写法
    let text = error.to_string();
    if text.contains("status client error") {
        return false;
    }
    // rclone 的超时在文本里长这样：context deadline exceeded / i/o timeout
    if text.contains("deadline exceeded") || text.contains("i/o timeout") {
        return false;
    }
    text.contains("status server error") || text.contains("error sending request for url")
}

/// 远程后端的重试层 + 收尾层。
///
/// 重试放在这里：rustic 自带的 `retry` 在 `RestBackend` 内部，用尽才交出错误，
/// 外层没机会决定节奏 —— 所以 `with_budget` 把它的 `retry` 设成 0。写操作重试
/// 要整包重发（`content.clone()`）。
/// 传输层真断时仍写 `interrupted` 帧 + 置 `cancel`，只是时机挪到「重试用尽」。
struct ErrorReportingBackend {
    inner: Arc<dyn WriteBackend>,
    policy: RetryPolicy,
    /// 已经报过断连。并发的在途请求可能同时失败，只有第一个写帧。
    reported: AtomicBool,
    /// 报过之后所有读写直接失败，让 archiver 快速收尾。
    cancel: AtomicBool,
    /// 首个被分类的失败（在置 cancel 之前存下）：短路错误要带着它，
    /// 否则最终上抛的短路错误会丢掉 404 的路径和原因。
    first_failure: Mutex<Option<Classified>>,
}

impl ErrorReportingBackend {
    fn new(inner: Arc<dyn WriteBackend>, policy: RetryPolicy) -> Self {
        Self {
            inner,
            policy,
            reported: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            first_failure: Mutex::new(None),
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 短路错误：已经报过失败时带上首个失败的原因 / 路径。
    fn cancelled(&self) -> Box<rustic_core::RusticError> {
        let first = self
            .first_failure
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        match first.as_ref() {
            Some(classified) => cancelled_error_marked(classified),
            None => cancelled_error(),
        }
    }

    /// 一次操作 + 重试，所有读写都从这里过。`what` 只进日志；
    /// `op` 必须能独立重跑（写操作靠 clone 重发整包）。
    fn run<T>(
        &self,
        what: &str,
        mut op: impl FnMut() -> rustic_core::RusticResult<T>,
    ) -> rustic_core::RusticResult<T> {
        if self.is_cancelled() {
            return Err(self.cancelled());
        }
        let started = Instant::now();
        let mut delay = self.policy.initial;
        let mut attempt = 0u32;
        loop {
            match op() {
                Ok(value) => {
                    if attempt > 0 {
                        rust_log(4, &format!("[retry] {what} 第 {attempt} 次重试后成功"));
                    }
                    return Ok(value);
                }
                Err(error) => {
                    // 别的线程已判断连，这一笔不再等
                    if self.is_cancelled() {
                        return Err(error);
                    }
                    // 次数用尽 / 永久错误
                    if attempt >= self.policy.max_attempts || !retryable(&error) {
                        self.report(&error);
                        return Err(error);
                    }
                    attempt += 1;
                    rust_log(
                        5,
                        &format!(
                            "[retry] {what} 失败（{:.1}s 后第 {attempt} 次重试，已等 {:.1}s）：{}",
                            delay.as_secs_f32(),
                            started.elapsed().as_secs_f32(),
                            error
                        ),
                    );
                    std::thread::sleep(delay);
                    delay *= 2;
                }
            }
        }
    }

    /// 认不出来的错误（密码错 / 数据损坏 / 磁盘满）不上报、不取消：它们是正常失败。
    fn report(&self, error: &rustic_core::RusticError) {
        let classified = match classify_error(error) {
            Some(classified) if classified.reason.aborts_operation() => classified,
            _ => return,
        };
        let reason = classified.reason;
        // 抢报告权：并发的在途请求会同时失败，只有第一个写帧
        if self.reported.swap(true, Ordering::SeqCst) {
            return;
        }
        // 短路错误要复用这份分类，必须在置 cancel 之前存下
        *self.first_failure.lock().unwrap_or_else(|e| e.into_inner()) = Some(classified);
        // 这是整条链路上唯一会留下原始错误的地方：置 cancel 之后所有请求都被短路成
        // "error sending request for url (cancelled)"，从那一刻起就再也看不出是谁先断的。
        rust_log(5, &format!("远程仓库失败（{reason:?}）：{error}"));
        // 缓存的 Repository 握着这个实例，cancel 永不复位，先清掉。
        clear_repo_cache();
        invalidate_indexed_repo();
        invalidate_backup_repo();
        invalidate_snapshot_cache();
        // 先落帧再置 cancel：置位后后续调用会被短路，帧必须已经写进缓冲区。
        // ACTIVE_PROGRESS 为空说明这次不是备份 / 恢复（列目录、改备注等），静默跳过。
        if let Ok(guard) = ACTIVE_PROGRESS.lock() {
            if let Some(ctx) = guard.as_ref() {
                ctx.emit_interrupted(&current_stage(), reason.wire());
            }
        }
        self.cancel.store(true, Ordering::SeqCst);
    }
}

impl ReadBackend for ErrorReportingBackend {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(
        &self,
        tpe: FileType,
    ) -> rustic_core::RusticResult<Vec<(Id, u32)>> {
        self.run("list_with_size", || self.inner.list_with_size(tpe))
    }

    fn read_full(
        &self,
        tpe: FileType,
        id: &Id,
    ) -> rustic_core::RusticResult<Bytes> {
        self.run("read_full", || self.inner.read_full(tpe, id))
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> rustic_core::RusticResult<Bytes> {
        self.run("read_partial", || {
            self.inner.read_partial(tpe, id, cacheable, offset, length)
        })
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.inner.warmup_path(tpe, id)
    }

    fn list(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<Id>> {
        self.run("list", || self.inner.list(tpe))
    }

    fn needs_warm_up(&self) -> bool {
        self.inner.needs_warm_up()
    }

    fn warm_up(
        &self,
        tpe: FileType,
        id: &Id,
    ) -> rustic_core::RusticResult<()> {
        self.run("warm_up", || self.inner.warm_up(tpe, id))
    }
}

impl WriteBackend for ErrorReportingBackend {
    fn create(&self) -> rustic_core::RusticResult<()> {
        self.run("create", || self.inner.create())
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> rustic_core::RusticResult<()> {
        // clone 只复制分段指针，不复制数据；重试时重走同样的分段（等价 restic 的 rd.Rewind()）。
        self.run("write_bytes", || {
            self.inner.write_bytes(tpe, id, cacheable, content.clone())
        })
    }

    fn remove(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
    ) -> rustic_core::RusticResult<()> {
        self.run("remove", || self.inner.remove(tpe, id, cacheable))
    }
}

/// 估算取消代数：每开始一次整理就 +1。
///
/// 估算在开始时捕获它，后端每笔读写都比对；对不上就立刻报错退出（见 [CancelBackend]）。
/// 用代数而不是布尔位：不用登记 / 注销在跑的估算，也不会把整理之后新发起的估算一起取消。
static PRUNE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// 估算专用的取消层。
///
/// 估算的仓库是单独开的（不走 `OPEN_INDEXED` 缓存），所以这层只拦估算自己的读写，
/// 不会误伤整理。取消时不走 [ErrorReportingBackend]：既不报断连帧，也不清缓存。
struct CancelBackend {
    inner: Arc<dyn WriteBackend>,
    /// 创建时捕获的 [PRUNE_GENERATION]。
    generation: u64,
}

impl CancelBackend {
    fn new(inner: Arc<dyn WriteBackend>, generation: u64) -> Self {
        Self { inner, generation }
    }

    fn check(&self) -> rustic_core::RusticResult<()> {
        if PRUNE_GENERATION.load(Ordering::SeqCst) != self.generation {
            return Err(cancelled_error());
        }
        Ok(())
    }
}

impl ReadBackend for CancelBackend {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<(Id, u32)>> {
        self.check()?;
        self.inner.list_with_size(tpe)
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<Bytes> {
        self.check()?;
        self.inner.read_full(tpe, id)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> rustic_core::RusticResult<Bytes> {
        self.check()?;
        self.inner.read_partial(tpe, id, cacheable, offset, length)
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.inner.warmup_path(tpe, id)
    }

    fn list(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<Id>> {
        self.check()?;
        self.inner.list(tpe)
    }

    fn needs_warm_up(&self) -> bool {
        self.inner.needs_warm_up()
    }

    fn warm_up(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<()> {
        self.check()?;
        self.inner.warm_up(tpe, id)
    }
}

impl WriteBackend for CancelBackend {
    fn create(&self) -> rustic_core::RusticResult<()> {
        self.check()?;
        self.inner.create()
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> rustic_core::RusticResult<()> {
        self.check()?;
        self.inner.write_bytes(tpe, id, cacheable, content)
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> rustic_core::RusticResult<()> {
        self.check()?;
        self.inner.remove(tpe, id, cacheable)
    }
}

/// 整理仓库上传字节计数槽（Kotlin 侧 `PruneStage.TRANSFER_KEY` 必须一致）。
const PRUNE_UPLOAD_STAGE: &str = "@upload";

/// 本次整理已上传的字节数，开始时清零。
static PRUNE_UPLOADED: AtomicU64 = AtomicU64::new(0);

/// 整理远程仓库专用：每成功写完一个文件累加字节，写进上传槽供主进程算网速。
/// 包在 [ErrorReportingBackend] 外层，重试成功才计一次。
struct UploadCountingBackend {
    inner: Arc<dyn WriteBackend>,
}

impl UploadCountingBackend {
    fn new(inner: Arc<dyn WriteBackend>) -> Self {
        Self { inner }
    }
}

impl ReadBackend for UploadCountingBackend {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<(Id, u32)>> {
        self.inner.list_with_size(tpe)
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<Bytes> {
        self.inner.read_full(tpe, id)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> rustic_core::RusticResult<Bytes> {
        self.inner.read_partial(tpe, id, cacheable, offset, length)
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.inner.warmup_path(tpe, id)
    }

    fn list(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<Id>> {
        self.inner.list(tpe)
    }

    fn needs_warm_up(&self) -> bool {
        self.inner.needs_warm_up()
    }

    fn warm_up(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<()> {
        self.inner.warm_up(tpe, id)
    }
}

impl WriteBackend for UploadCountingBackend {
    fn create(&self) -> rustic_core::RusticResult<()> {
        self.inner.create()
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> rustic_core::RusticResult<()> {
        let size = content.size() as u64;
        let started = Instant::now();
        self.inner.write_bytes(tpe, id, cacheable, content)?;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        // 单文件平均速度：主进程窗口还没铺开时兜底
        let speed = if elapsed_ms > 0 { size * 1000 / elapsed_ms } else { 0 };
        let total = PRUNE_UPLOADED.fetch_add(size, Ordering::Relaxed) + size;
        clean_progress(|ctx| ctx.set_transferred(PRUNE_UPLOAD_STAGE, total, speed));
        Ok(())
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> rustic_core::RusticResult<()> {
        self.inner.remove(tpe, id, cacheable)
    }
}

/// 本地仓库的写后端：读写全部委托给 rustic 的 `LocalBackend`，只有「写一个文件」这一步
/// 自己做 —— 因为上游那一步会先调 `file.set_len(len)` 预占长度。
///
/// 上游的 `set_len` 纯粹是优化（后面 `copy` 反正会把内容写满），但在 Android 上它会让
/// 整个仓库写不进去：外部卷的 FUSE 视图（`/storage/<卷 id>`，SD 卡 / U 盘 / 移动硬盘）
/// 对这次 ftruncate 回 EPERM ——
///
/// ```text
/// Failed to set the length of the file `/storage/XXXX/repo/keys/<id>-tmp-`.
/// Operation not permitted (os error 1)
/// ```
///
/// 表现是「目录都建得出来、文件也 open 得出来，只有改长度被拒」：建库写第一个 key 就挂，
/// 备份则是每个文件都挂。所以这里只去掉那一次多余的调用 —— 目录创建、临时文件 + rename、
/// 列表、读取全部保持上游行为（`post-create-command` 这类我们没用到的选项也不在这里实现）。
struct LocalWriteBackend {
    /// 仓库根目录。和 `inner` 是同一个路径，单独留一份是为了自己拼文件落点。
    root: PathBuf,
    inner: LocalBackend,
}

impl LocalWriteBackend {
    fn new(root: &str, options: BTreeMap<String, String>) -> Result<Self, Failure> {
        let inner = LocalBackend::new(root, options)?;
        Ok(Self {
            root: PathBuf::from(root),
            inner,
        })
    }

    /// 文件落点，规则和上游 `LocalBackend::path()` 一致：config 在根上，pack 按 id 前两位
    /// 分桶，其余按类型分目录。临时文件写在同一目录里，rename 才是同盘操作。
    fn file_path(&self, tpe: FileType, id: &Id) -> PathBuf {
        let hex = id.to_hex();
        match tpe {
            FileType::Config => self.root.join("config"),
            FileType::Pack => self.root.join("data").join(&hex[..2]).join(&hex),
            _ => self.root.join(tpe.dirname()).join(&hex),
        }
    }
}

impl ReadBackend for LocalWriteBackend {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<(Id, u32)>> {
        self.inner.list_with_size(tpe)
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<Bytes> {
        self.inner.read_full(tpe, id)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> rustic_core::RusticResult<Bytes> {
        self.inner
            .read_partial(tpe, id, cacheable, offset, length)
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.inner.warmup_path(tpe, id)
    }

    fn list(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<Id>> {
        self.inner.list(tpe)
    }

    fn needs_warm_up(&self) -> bool {
        self.inner.needs_warm_up()
    }

    fn warm_up(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<()> {
        self.inner.warm_up(tpe, id)
    }
}

impl WriteBackend for LocalWriteBackend {
    fn create(&self) -> rustic_core::RusticResult<()> {
        self.inner.create()
    }

    /// 和上游唯一的差别：不调 `set_len`，只把内容写进去。
    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        _cacheable: bool,
        content: BytesList,
    ) -> rustic_core::RusticResult<()> {
        let filename = self.file_path(tpe, id);
        let parent = filename
            .parent()
            .ok_or_else(|| io_error("Failed to determine the parent directory", &filename))?;

        fs::create_dir_all(parent)
            .map_err(|err| io_error_with(err, "Failed to create directories", parent))?;

        // 临时文件 + rename，和上游一致：写到一半失败 / 进程被杀都不会留下半个正式文件
        let name = filename
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let tmp = parent.join(format!("{name}-tmp-"));

        let written = (|| -> std::io::Result<()> {
            let mut file = fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(&tmp)?;
            // 按 blob 整段写，零拷贝、格式不变。
            // 不要退回 `std::io::copy`：`BytesListReader` 不是 `BufReader`，它会退化
            // 成 8KB 栈缓冲（32MiB 的 pack = 4096 次写）。FUSE 视图（移动硬盘、
            // `/storage/emulated`）的吞吐只由单次请求大小决定，实测 8k 55MB/s、
            // 1M 323MB/s —— 改回去代码照样跑、测试照样过，只是慢 6 倍。
            for chunk in content.slice() {
                file.write_all(chunk)?;
            }
            file.sync_all()
        })();
        if let Err(err) = written {
            // 清理半成品，和上游一致
            let _ = fs::remove_file(&tmp);
            return Err(io_error_with(err, "Failed to write the file", &tmp));
        }

        fs::rename(&tmp, &filename).map_err(|err| {
            let _ = fs::remove_file(&tmp);
            io_error_with(err, "Failed to move the temporary file", &filename)
        })
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> rustic_core::RusticResult<()> {
        self.inner.remove(tpe, id, cacheable)
    }
}

/// 本机文件读写的错误：文案说清楚是哪个文件，原因原样带上（EPERM / ENOSPC 都在里面）。
fn io_error(message: &str, path: &Path) -> Box<rustic_core::RusticError> {
    rustic_core::RusticError::new(
        ErrorKind::InputOutput,
        format!("{message} `{{path}}`. Please check the file and try again."),
    )
    .attach_context("path", path.display().to_string())
}

fn io_error_with(
    err: std::io::Error,
    message: &str,
    path: &Path,
) -> Box<rustic_core::RusticError> {
    rustic_core::RusticError::with_source(
        ErrorKind::InputOutput,
        format!("{message} `{{path}}`. Please check the file and try again."),
        err,
    )
    .attach_context("path", path.display().to_string())
}

// ==================== 目录遍历的整包读 ====================
//
// tree blob 在仓库里是**单独打包**的（rustic 给 `BlobType::Tree` 建了独立的 `Packer`），
// 所以一个应用的目录往往只落在两三个包里 —— 微信 47669 个目录一共才 9.7 MB。
// 但 `NodeStreamer` 是深度优先、**串行**的（上游源码里就留着 TODO 未并行）：每进一个
// 子树一次 `read_partial`，47669 个目录 = 47669 次往返，按 40 ms 算是 31 分钟。
//
// `Tree` / `NodeStreamer` 都是 `pub(crate)`，换不掉遍历器，唯一能插手的是**读后端**：
// 窗口内第一次碰到某个 pack 就整个拉进内存，之后同包的每一块都从内存切。
// 窗口只在目录遍历期间打开，数据 blob 一个字节都不进这个缓存。

/// 整包缓存的内存上限。
///
/// tree 包通常几 MB，一两个应用的树加起来也远到不了这里；真超了就把旧包清掉重来 ——
/// 宁可多下几次，也不让一个畸形仓库把 `:root` 进程撑爆。
const PACK_CACHE_LIMIT: u64 = 128 * 1024 * 1024;

struct PackCache {
    /// 只有恢复的目录遍历会打开它。关着的时候 `read_partial` 原样透传。
    armed: AtomicBool,
    packs: Mutex<BTreeMap<Id, Bytes>>,
    bytes: AtomicU64,
    /// 整包读一共发生过几次。读侧只多一次原子加，用来在测试里断言「这条路真的走了」。
    full_reads: AtomicU64,
}

static PACK_CACHE: PackCache = PackCache::new();

impl PackCache {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            packs: Mutex::new(BTreeMap::new()),
            bytes: AtomicU64::new(0),
            full_reads: AtomicU64::new(0),
        }
    }

    fn armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// 整包读一共发生过几次。读侧只多一次原子加，用来在测试里断言「这条路真的走了」。
    #[cfg(test)]
    fn full_reads(&self) -> u64 {
        self.full_reads.load(Ordering::Relaxed)
    }

    /// 打开窗口，并返回一个「离开作用域自动关」的凭证。
    fn arm(&self) -> PackCacheGuard<'_> {
        self.clear();
        self.armed.store(true, Ordering::Release);
        PackCacheGuard(self)
    }

    fn clear(&self) {
        let mut packs = self.packs.lock().unwrap_or_else(|e| e.into_inner());
        packs.clear();
        self.bytes.store(0, Ordering::Relaxed);
    }

    fn get(&self, id: &Id) -> Option<Bytes> {
        let packs = self.packs.lock().unwrap_or_else(|e| e.into_inner());
        packs.get(id).cloned()
    }

    /// 收下一个整包。超上限就先清空再收 —— 需要的只是「当前这个包」在缓存里。
    fn put(&self, id: Id, pack: Bytes) {
        let size = pack.len() as u64;
        if size > PACK_CACHE_LIMIT {
            return;
        }
        let mut packs = self.packs.lock().unwrap_or_else(|e| e.into_inner());
        if self.bytes.load(Ordering::Relaxed) + size > PACK_CACHE_LIMIT {
            packs.clear();
            self.bytes.store(0, Ordering::Relaxed);
        }
        if packs.insert(id, pack).is_none() {
            self.bytes.fetch_add(size, Ordering::Relaxed);
        }
    }
}

/// 离开作用域就关窗并释放内存：目录遍历一结束，这些包就没有再用的机会了。
struct PackCacheGuard<'a>(&'a PackCache);

impl Drop for PackCacheGuard<'_> {
    fn drop(&mut self) {
        self.0.armed.store(false, Ordering::Release);
        self.0.clear();
    }
}

/// 从整包里切出请求的那一段。
///
/// `read_partial` 的契约是「offset + length 落在文件内」，越界说明索引和仓库对不上。
/// 这时候报错比返回一段短字节安全：短字节会让上层解出一个长度不对的树，最后变成
/// 一堆莫名其妙的「解密失败」。
fn slice_pack(pack: &Bytes, offset: u32, length: u32) -> rustic_core::RusticResult<Bytes> {
    let start = offset as usize;
    let end = start
        .checked_add(length as usize)
        .filter(|end| *end <= pack.len());
    match end {
        Some(end) => Ok(pack.slice(start..end)),
        None => Err(rustic_core::RusticError::new(
            ErrorKind::Internal,
            "整包读缓存越界：索引里的位置超出了包长。",
        )
        .attach_context("offset", offset.to_string())
        .attach_context("length", length.to_string())
        .attach_context("pack_size", pack.len().to_string())),
    }
}

/// 窗口大小。**这个数是实测出来的，不是拍的。**
///
/// 同一条云盘路径（手机 → rclone → AList → 302 → CDN），只改请求长度：
///
/// | 请求 | 单流耗时 | 折合 |
/// |---|---|---|
/// | 4 MiB | ~470 ms | 8.5 MB/s |
/// | 16 MiB | ~700 ms | 24 MB/s |
///
/// 四次 4 MiB 要 1880 ms，一次 16 MiB 只要 700 ms —— 每次请求有 200~300 ms 的固定
/// 开销（rclone 转发 + AList 302 + CDN 首字节），请求越大摊得越薄。所以决定快慢的不是
/// 带宽，是**请求数 × 固定开销**：144 个 4 MiB 请求光固定开销就是 36 秒请求时间，
/// 除以 8 并发 ≈ 4.5 秒墙钟，占了 9.0 秒数据段的一半。
///
/// 加并发救不了这个：实测并发 8 → 20，聚合吞吐反而 62 → 58 MB/s（单次请求从 477 ms
/// 涨到 556 ms）。这条链路的聚合吞吐就钉在 58~65 MB/s，唯一能降的是请求数。
///
/// 8 MiB 试过，**更慢**，别再往上调：请求数确实减半（144 → 81 个窗口），聚合吞吐也从
/// 62 涨到 71 MB/s，但窗口越大把不需要的字节也搬下来 —— 下载量从 561 MiB 涨到 643 MiB
/// （1.05 倍 → 1.21 倍），两头正好抵消，数据段 9.0 s → 9.1 s。
///
/// 这是个**平坦的最优点**：4 MiB 和 8 MiB 都落在 9 秒，中间（6 MiB）也一样。真正的墙是
/// 这条链路 60~70 MB/s 的聚合吞吐，不是窗口大小。
const DATA_WINDOW: u32 = 4 * 1024 * 1024;

/// 窗口缓存上限：256 MiB = 64 个 4 MiB 窗口。
///
/// 这个数不是「够 24 路在飞」就完了，它还得装下**散窗口**：Termux 里大量重复文件被
/// dedup 到远处，一个文件的第二块可能落在整笔扫描的任意位置。实测 145 个不同窗口里
/// 有 46 个不是任何文件的**第一块**所在的窗口，它们会在扫描过程中被反复回头找。
///
/// 在用的窗口 = 消费前沿（[RESTORE_CHUNK] × 24 文件 ≈ 11 个）+ 预取实际领先
/// （[RESTORE_PREFETCH] + [PREFETCH_LEAD] = 8 个）≈ 19 个，留 45 个窗口的余量。
///
/// 160 MiB 时只剩 40 个，扣掉在用的 19 个只有 21 个余量 —— 实测下成 789 MiB 才够
/// 536 MiB 的数据（1.47 倍），淘汰 171 次。提到 256 MiB 之后淘汰正好等于理论最小值
/// （145 个窗口塞 64 个槽位 = 81 次），下载 561 MiB（1.05 倍），一次多余的重读都没有。
const DATA_WINDOW_BUDGET: u64 = 256 * 1024 * 1024;

/// 窗口读里**真正发出去的那次请求**的次数与累计耗时。
///
/// 和 `hits` 分开记：命中是白拿的，只有这一次数才是成本。平均 = 单次往返（含 rclone
/// 跳 AList 302 那一段）；合计 / 墙钟 = 有效并发，一眼看出并发有没有排满。
static WINDOW_NET_NANOS: AtomicU64 = AtomicU64::new(0);
static WINDOW_NET_CALLS: AtomicU64 = AtomicU64::new(0);

/// 这一笔下载的窗口字节总数 / 淘汰次数。
///
/// 判据：`字节总数 / 实际要读的字节` 就是浪费倍数。整笔的耗时只由「下了多少字节」决定
/// （实测云盘链路稳定在 70 MB/s，并发高低不影响聚合吞吐，只影响单次延迟），所以这个
/// 倍数直接就是时间倍数。淘汰次数则说明浪费是不是缓存抖动刷出来的。
static WINDOW_BYTES: AtomicU64 = AtomicU64::new(0);
static WINDOW_EVICTS: AtomicU64 = AtomicU64::new(0);

/// 每次窗口请求的（起点毫秒, 耗时毫秒），排查用，正常是空的。
///
/// 「合计 74.8 s / 墙钟 10.5 s = 有效并发 7.1」只给出一个平均数，看不出这个 7.1 是
/// 全程排不满，还是前段排满、后段单飞。183 条区间足够画出并发随时间的曲线，
/// 而这两种情况的改法完全相反：前者要拆「同一窗口只许一个线程读」的单飞，
/// 后者要加预取，把尾巴上的窗口提前发出去。
static WINDOW_TRACE: Mutex<Vec<(u64, u32)>> = Mutex::new(Vec::new());

struct WindowCache {
    armed: AtomicBool,
    state: Mutex<WindowState>,
    /// 同一窗口只让一个线程去读，其余在这上面等它读完。否则多路并发会把同一个
    /// 窗口重复下好几遍，放大的字节比省下的还多。
    ready: Condvar,
    /// 发出的窗口读次数 / 命中次数：一次快照打一行，看命中率就知道窗口对这个应用有没有用。
    hits: AtomicU64,
    reads: AtomicU64,
    /// 底层后端。预取线程要自己发读请求，而 [PackCachingBackend] 是每个仓库一份、
    /// [Self] 是全局静态 —— 只能在这里留一份引用（见 [Self::attach]）。
    inner: Mutex<Option<Arc<dyn WriteBackend>>>,
}

/// 缓存里的一个窗口。
struct CachedWindow {
    data: Bytes,
    /// 有没有被真正用上（有线程从它里面切出过块）。
    ///
    /// 预取插进来的窗口是 `false`，被消费线程命中之后才变 `true`。
    /// [WindowState::unserved] 就靠它数「预取领先了多少」。
    served: bool,
    /// 插入序号。[WindowState::order] 里可能留着同一个窗口的旧条目（被淘汰后重读又会
    /// push 一条），弹出时靠它认出「这条已经过期」—— 否则会拿旧条目删掉现在活着的那份。
    stamp: u64,
}

struct WindowState {
    windows: BTreeMap<(Id, u32), CachedWindow>,
    /// 插入顺序，每条带插入序号：超预算时从最老的丢起。
    ///
    /// 不能整批清空（清空后所有在飞的文件都得把当前窗口重读一遍），也不能用「超了就丢到
    /// 半预算」—— 那个策略是 1 MiB 窗口时代的，现在窗口 4 MiB、24 路消费前沿本身就有
    /// 二十来个窗口宽，砍到半预算正好砍掉前沿正在用的，它们立刻被重读、又触发下一次
    /// 超预算。实测这条正向反馈把 98 个窗口刷成 220 次请求。
    order: VecDeque<((Id, u32), u64)>,
    /// 下一个插入序号。
    next_stamp: u64,
    /// 正在被读的窗口。`BTreeSet` 是为了能放进 `const fn new`（`HashSet::new` 还不是 const）。
    loading: BTreeSet<(Id, u32)>,
    /// 包长。窗口必须收窄到包尾：底层 `read_partial` 是 `read_exact`（rustic_backend 的
    /// local / rclone / reqwest 后端都一样），长度越过文件末尾**报错**而不是短读。
    ///
    /// 这张表**不问仓库**，由恢复入口按索引算（[WindowCache::seed_sizes]）。递归列
    /// 254 个包目录要 3~8 s，还会把整笔操作挂在那一次请求的成败上 —— 而它只是优化。
    /// 算出来的值是「这个包里要读的最后一个字节」，可能比真实包尾小（包里还有别的
    /// 快照的块），小是安全的：窗口短一点，多一次请求而已。
    pack_sizes: BTreeMap<Id, u32>,
    bytes: u64,
    /// 缓存里还没被用过的窗口数。预取的领先量就靠它卡：不卡的话预取会跑太远，
    /// 把还没消费的窗口挤出去、又重下一遍 —— 实测 178 次请求涨到 263 次，
    /// 多读了约 45% 的字节，整笔反而慢了 4 秒。
    unserved: usize,
    /// 这一笔里**曾经**读进来过的窗口（不管现在还在不在缓存里）。
    ///
    /// 预取必须看它，否则会把已经消费完、已经被淘汰的窗口再下一遍。清单按包轮转，
    /// 而消费线程在包里是按目录顺序走的，两边对不上：等预取轮到某一轮，那个窗口
    /// 早就读过并被淘汰了。不查这张表的话每个窗口都会被下两次 —— 实测 145 个窗口
    /// 发出 291 次请求，多读的字节全白费。
    loaded_once: BTreeSet<(Id, u32)>,
}

static DATA_WINDOWS: WindowCache = WindowCache::new();

impl WindowCache {
    const fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            state: Mutex::new(WindowState {
                windows: BTreeMap::new(),
                order: VecDeque::new(),
                next_stamp: 0,
                loading: BTreeSet::new(),
                pack_sizes: BTreeMap::new(),
                bytes: 0,
                unserved: 0,
                loaded_once: BTreeSet::new(),
            }),
            ready: Condvar::new(),
            hits: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            inner: Mutex::new(None),
        }
    }

    fn armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    fn hits(&self) -> u64 {
        self.hits.load(Ordering::Relaxed)
    }

    fn reads(&self) -> u64 {
        self.reads.load(Ordering::Relaxed)
    }

    fn arm(&self) -> WindowCacheGuard<'_> {
        self.clear();
        self.armed.store(true, Ordering::Release);
        WindowCacheGuard(self)
    }

    /// 装这一笔要用的包长表。调用方在 [Self::arm] 之后、开跑之前调一次。
    ///
    /// 表是整个恢复唯一的「先验知识」，所以它是**必到**的：不到就只能整笔直读
    /// （每块一次往返，实测 3.75 MB/s）。
    fn seed_sizes(&self, sizes: BTreeMap<Id, u32>) {
        if sizes.is_empty() {
            return;
        }
        let packs = sizes.len();
        let covered: u64 = sizes.values().map(|size| u64::from(*size)).sum();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pack_sizes = sizes;
        drop(state);
        rust_log(
            4,
            &format!("恢复包长表：{packs} 个包 / {} MiB（按索引算，不发请求）", covered / (1024 * 1024)),
        );
    }

    /// 仓库换了（路径 / 密码 / 后端）：表是按上一个仓库的索引算的，直接丢掉。
    fn forget_sizes(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pack_sizes.clear();
    }

    /// 清这一笔的窗口。包长表不动：它由 [Self::seed_sizes] 整表替换，
    /// 和窗口的生死周期无关（arm 之前就要装好）。
    fn clear(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.windows.clear();
        state.order.clear();
        state.bytes = 0;
        state.unserved = 0;
        state.loaded_once.clear();
    }

    /// 装上底层后端，供 [Self::prefetch] 发请求用。建仓库时调一次。
    fn attach(&self, inner: Arc<dyn WriteBackend>) {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Some(inner);
        }
    }

    /// 主动把一个窗口读进来，不等别人来要。
    ///
    /// 恢复线程是「用到才读」，所以排在最后的窗口一定要等到有人要它才发出去 —— 而那时
    /// 只剩一两个线程了。实测并发曲线前 5.5 s 稳定在 17~22 路，最后 4 s 掉到 1.2 路，
    /// 整笔恢复的后半段就废在这上面。
    ///
    /// 走和 [ReadBackend::read_partial] 完全一样的单飞路径：已经读过、或正在被别人读的
    /// 窗口直接跳过，不会多下一次。
    ///
    /// **必须卡领先量**（[PREFETCH_LEAD]）。不卡的话预取会一路跑到底，把还没消费的
    /// 窗口挤出缓存、又重下一遍 —— 实测请求数 178 → 263，多读 45% 的字节，整笔反而
    /// 慢了 4 秒。返回 `false` 表示领先量到顶，调用方应该等一下再来。
    fn prefetch(&self, id: Id, start: u32) -> bool {
        let Some(len) = self
            .remaining(&id, start)
            .map(|rest| rest.min(DATA_WINDOW))
            .filter(|len| *len > 0)
        else {
            return true;
        };
        {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // 这个窗口这一笔里已经读过了（不管现在还在不在缓存里）：预取再下一遍
            // 纯属白费 —— 消费线程要么还在缓存里命中，要么自己按需读一次。
            if state.loaded_once.contains(&(id, start)) {
                return true;
            }
            if state.unserved >= PREFETCH_LEAD {
                return false;
            }
        }
        if !matches!(self.begin(id, start, start, len), WindowTicket::Load) {
            return true;
        }
        let read = self.inner.lock().ok().and_then(|slot| slot.clone()).and_then(|inner| {
            let sent = Instant::now();
            let read = inner.read_partial(FileType::Pack, &id, true, start, len);
            let spent = sent.elapsed();
            WINDOW_NET_NANOS.fetch_add(spent.as_nanos() as u64, Ordering::Relaxed);
            WINDOW_NET_CALLS.fetch_add(1, Ordering::Relaxed);
            if let Ok(mut trace) = WINDOW_TRACE.lock() {
                trace.push((elapsed_ms(), spent.as_millis() as u32));
            }
            if read.is_ok() {
                self.reads.fetch_add(1, Ordering::Relaxed);
            }
            read.ok()
        });
        // 成败都要交还资格，否则等在这个窗口上的线程会一直等
        let _ = self.finish(id, start, read, start, len, false);
        true
    }

    /// 缓存里还没被用过的窗口数（排查用）。
    fn unserved(&self) -> usize {
        self.state.lock().map(|state| state.unserved).unwrap_or(0)
    }

    /// 这一笔真正读进来过的**不同**窗口数（排查用）。
    ///
    /// 和「发出 N 次请求」一比就是浪费倍数；和「M 个窗口要预取」一比就知道清单漏没漏
    /// （清单只记每个文件的**第一块**，跨窗口的大文件会让清单偏少）。
    fn distinct_loaded(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.loaded_once.len())
            .unwrap_or(0)
    }

    /// 这个包从 `start` 起还剩多少字节；`None` 表示不知道（不做窗口读，直读）。
    ///
    /// 只查表，绝不发请求：表由 [Self::seed_sizes] 在开跑前就从索引算好。
    /// 表里没有这个包（索引缺这一条）就退回直读 —— 优化不许让一条本来能成功的读失败。
    fn remaining(&self, id: &Id, start: u32) -> Option<u32> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pack_sizes.get(id).map(|size| size.saturating_sub(start))
    }

    /// 排队拿「这个窗口由我来读」的资格。
    ///
    /// 拿到 [WindowTicket::Load] 后**必须**调 [Self::finish] 交还，否则同窗口的其它线程会一直等。
    fn begin(&self, id: Id, start: u32, offset: u32, length: u32) -> WindowTicket {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if let Some(window) = state.windows.get_mut(&(id, start)) {
                if let Some(slice) = slice_window(&window.data, start, offset, length) {
                    // 预取插进来的窗口，第一次被切走才算「真的用上了」——
                    // 预取的领先量按这个数卡（见 [WindowCache::prefetch]）
                    if !window.served {
                        window.served = true;
                        state.unserved = state.unserved.saturating_sub(1);
                    }
                    self.hits.fetch_add(1, Ordering::Relaxed);
                    return WindowTicket::Hit(slice);
                }
                // 窗口已经在缓存里却盖不住这一段（跨窗口边界的块）：再读一遍这个窗口
                // 也没用，它不会变长。直接交给直读。
                return WindowTicket::Miss;
            }
            if state.loading.insert((id, start)) {
                return WindowTicket::Load;
            }
            state = self.ready.wait(state).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// 交还资格：`window` 读成功了就入缓存，失败（或没覆盖到）就不入，等下一个线程重试。
    ///
    /// `mine` 表示这次读是**调用方自己要用的**（会立刻切走），还是 [Self::prefetch]
    /// 替别人提前拉的。前者入缓存时就算已用，后者要等真的被命中才转为已用。
    fn finish(
        &self,
        id: Id,
        start: u32,
        window: Option<Bytes>,
        offset: u32,
        length: u32,
        mine: bool,
    ) -> Option<Bytes> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.loading.remove(&(id, start));
        let slice = window.map(|window| {
            let slice = slice_window(&window, start, offset, length);
            let size = window.len() as u64;
            let served = mine && slice.is_some();
            state.loaded_once.insert((id, start));
            let stamp = state.next_stamp;
            state.next_stamp = state.next_stamp.wrapping_add(1);
            WINDOW_BYTES.fetch_add(size, Ordering::Relaxed);
            let replaced = state.windows.insert(
                (id, start),
                CachedWindow {
                    data: window,
                    served,
                    stamp,
                },
            );
            if let Some(old) = replaced {
                // 同一窗口重读（旧的那个盖不住请求段，见 begin 的 Miss 分支）：
                // 按新的记，旧的从账上扣掉
                if !old.served {
                    state.unserved = state.unserved.saturating_sub(1);
                }
                state.bytes = state.bytes.saturating_sub(old.data.len() as u64);
            }
            state.bytes += size;
            if !served {
                state.unserved += 1;
            }
            state.order.push_back(((id, start), stamp));
            // 超预算就丢最老的，**只丢到刚好进预算**。
            //
            // 以前是「丢到半预算」，那个策略属于 1 MiB 窗口 + 32 路的年代：那时前沿窄，
            // 砍一半能换来一段不用淘汰的宽限期。现在窗口 4 MiB、[RESTORE_CHUNK] 128，
            // 24 路消费前沿本身就有二十来个窗口宽，半预算只剩 20 个 —— 一刀下去砍掉的
            // 正是前沿还在用的，它们立刻被重读，重读又触发下一次超预算。实测这条正向
            // 反馈把 98 个窗口刷成 220 次请求（2.24 倍），单次请求从 562 ms 恶化到 805 ms。
            while state.bytes > DATA_WINDOW_BUDGET {
                let Some((key, popped)) = state.order.pop_front() else {
                    break;
                };
                // 重读会让同一个窗口在 order 里留下两条：旧条目必须认出来扔掉，
                // 否则会拿它把**现在活着的那份**删掉（刚读进来就被清，下一秒重读）。
                if state.windows.get(&key).map(|old| old.stamp) != Some(popped) {
                    continue;
                }
                if let Some(old) = state.windows.remove(&key) {
                    state.bytes = state.bytes.saturating_sub(old.data.len() as u64);
                    if !old.served {
                        state.unserved = state.unserved.saturating_sub(1);
                    }
                    WINDOW_EVICTS.fetch_add(1, Ordering::Relaxed);
                }
            }
            slice
        });
        drop(state);
        // 通知等在同一窗口上的线程：要么命中，要么接着抢着读
        self.ready.notify_all();
        slice.flatten()
    }
}

/// [WindowCache::begin] 的结果。
enum WindowTicket {
    /// 别人已经读好，直接拿去用
    Hit(Bytes),
    /// 由当前线程去读，读完调 [WindowCache::finish]
    Load,
    /// 窗口在缓存里但盖不住请求段，直读
    Miss,
}

struct WindowCacheGuard<'a>(&'a WindowCache);

impl Drop for WindowCacheGuard<'_> {
    fn drop(&mut self) {
        self.0.armed.store(false, Ordering::Release);
        self.0.clear();
    }
}

/// 从窗口里切出请求段。窗口覆盖的是 `[start, start + 窗口实际长度)`，请求段必须整段
/// 落在里面；落不进去（尾部窗口、包被截断）就返回 None，让调用方退回直读。
fn slice_window(window: &Bytes, start: u32, offset: u32, length: u32) -> Option<Bytes> {
    // 起点在窗口之前：说明算窗口起点的调用方和这里对不上，交给直读最安全
    // （直接相减在 debug 下会下溢 panic，这条读路径不该有 panic）
    let from = offset.checked_sub(start)? as usize;
    let to = from.checked_add(length as usize)?;
    if to <= window.len() {
        Some(window.slice(from..to))
    } else {
        None
    }
}

/// 把整包缓存插在真后端和 rustic 之间。
///
/// 只截 `read_partial(FileType::Pack, ..)`，其余（快照文件、索引、数据 blob）原样转发；
/// 写路径完全不碰。放在 [ErrorReportingBackend] **外面**，整包那次 `read_full` 才能
/// 照旧享受重试和断连上报。
struct PackCachingBackend {
    inner: Arc<dyn WriteBackend>,
}

impl PackCachingBackend {
    fn new(inner: Arc<dyn WriteBackend>) -> Self {
        Self { inner }
    }
}

impl ReadBackend for PackCachingBackend {
    fn location(&self) -> String {
        self.inner.location()
    }

    fn list_with_size(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<(Id, u32)>> {
        self.inner.list_with_size(tpe)
    }

    fn read_full(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<Bytes> {
        self.inner.read_full(tpe, id)
    }

    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        offset: u32,
        length: u32,
    ) -> rustic_core::RusticResult<Bytes> {
        // 只有 pack 才可能被这两层缓存接住；其余一律原样透传。
        if tpe != FileType::Pack {
            return self.inner.read_partial(tpe, id, cacheable, offset, length);
        }

        // ① 目录遍历窗口：整包拉下来（tree 包小、且每包被反复切）
        if PACK_CACHE.armed() {
            if let Some(pack) = PACK_CACHE.get(id) {
                return slice_pack(&pack, offset, length);
            }
            // 第一次碰到这个包。拉失败就退回分片读：缓存是优化，不能让一条本来能成功的
            // 读因为它而失败。
            let Ok(pack) = self.inner.read_full(tpe, id) else {
                return self.inner.read_partial(tpe, id, cacheable, offset, length);
            };
            let slice = slice_pack(&pack, offset, length)?;
            PACK_CACHE.full_reads.fetch_add(1, Ordering::Relaxed);
            PACK_CACHE.put(*id, pack);
            return Ok(slice);
        }

        // ② 数据恢复窗口：一次读 1 MiB，同窗内的块从内存切（详见 [DATA_WINDOWS]）
        if DATA_WINDOWS.armed() && length <= DATA_WINDOW {
            let start = offset - offset % DATA_WINDOW;
            match DATA_WINDOWS.begin(*id, start, offset, length) {
                WindowTicket::Hit(slice) => return Ok(slice),
                // 窗口在缓存里却盖不住这一段：再读一遍也没用，直读
                WindowTicket::Miss => {}
                WindowTicket::Load => {
                    // 窗口要收窄到包尾（底层是 read_exact，越界即报错）；包长不知道就不读，
                    // 别为了一次优化多付一次失败
                    let window_len = DATA_WINDOWS
                        .remaining(id, start)
                        .map_or(0, |rest| rest.min(DATA_WINDOW));
                    let read = if window_len >= length {
                        let sent = Instant::now();
                        let read = self.inner.read_partial(tpe, id, cacheable, start, window_len);
                        let spent = sent.elapsed();
                        WINDOW_NET_NANOS.fetch_add(spent.as_nanos() as u64, Ordering::Relaxed);
                        WINDOW_NET_CALLS.fetch_add(1, Ordering::Relaxed);
                        if let Ok(mut trace) = WINDOW_TRACE.lock() {
                            trace.push((elapsed_ms(), spent.as_millis() as u32));
                        }
                        if read.is_ok() {
                            DATA_WINDOWS.reads.fetch_add(1, Ordering::Relaxed);
                        }
                        read.ok()
                    } else {
                        None
                    };
                    // 成败都要交还资格，否则同窗口的其它线程会一直等
                    if let Some(slice) =
                        DATA_WINDOWS.finish(*id, start, read, offset, length, true)
                    {
                        return Ok(slice);
                    }
                    // 窗口没盖住请求段：退回直读，让优化退回「没有它也一样能成功」
                }
            }
        }

        self.inner.read_partial(tpe, id, cacheable, offset, length)
    }

    fn warmup_path(&self, tpe: FileType, id: &Id) -> String {
        self.inner.warmup_path(tpe, id)
    }

    fn list(&self, tpe: FileType) -> rustic_core::RusticResult<Vec<Id>> {
        self.inner.list(tpe)
    }

    fn needs_warm_up(&self) -> bool {
        self.inner.needs_warm_up()
    }

    fn warm_up(&self, tpe: FileType, id: &Id) -> rustic_core::RusticResult<()> {
        self.inner.warm_up(tpe, id)
    }
}

impl WriteBackend for PackCachingBackend {
    fn create(&self) -> rustic_core::RusticResult<()> {
        self.inner.create()
    }

    fn write_bytes(
        &self,
        tpe: FileType,
        id: &Id,
        cacheable: bool,
        content: BytesList,
    ) -> rustic_core::RusticResult<()> {
        // 改备注 / 锁定会存新快照并换新 id：记下来供 patch_snapshot_cache 用
        if tpe == FileType::Snapshot {
            if let Ok(mut capture) = SNAPSHOT_WRITE_CAPTURE.lock() {
                if let Some(ids) = capture.as_mut() {
                    ids.push(SnapshotId::from(*id));
                }
            }
        }
        self.inner.write_bytes(tpe, id, cacheable, content)
    }

    fn remove(&self, tpe: FileType, id: &Id, cacheable: bool) -> rustic_core::RusticResult<()> {
        self.inner.remove(tpe, id, cacheable)
    }
}

// ==================== pariter 在飞窗口 ====================
//
// 窗口按**元素个数**算，同时作用于块流（元素约 1MB）和包流（一整个包 32–45MB，
// 见 rustic_core `blob/packer.rs` 的 `Actor`）。包流在飞数恒为 `2R + 5`，`WINDOW`
// 只作用于压缩段的 `parallel_map`（元素是分块）。本地与远程统一用浅窗口：
// 实测 256/256 = 10:31 / 峰值 1.7GB，0/32 = 8:35 / 稳态 ~450MB。
const READAHEAD: usize = 0;
const WINDOW: usize = 32;

/// 私有选项：解析后摘掉，不透传给 rustic_backend。
const OPT_UPLOAD_PARALLEL: &str = "upload_parallel";

/// 上限 8：每个在飞 pack 32~45MB，再多内存扛不住。
const MAX_UPLOAD_PARALLEL: usize = 8;

/// 取走并夹到上限；缺省 / 非法按 1（串行）。
fn take_upload_parallel(options: &mut BTreeMap<String, String>) -> usize {
    options
        .remove(OPT_UPLOAD_PARALLEL)
        .and_then(|value| value.trim().parse::<usize>().ok())
        .map_or(1, |n| n.clamp(1, MAX_UPLOAD_PARALLEL))
}

/// 交给 rustic_backend 现成的 RestBackend。自定义 option 不会透传给后端。
/// 本地路径走 [LocalWriteBackend]，其余前缀（rest: / opendal:）照旧由 rustic_backend 分派。
///
/// `remote:` 是本项目的逻辑前缀（不含端口和凭据）：先让 librclone 起一个只监听
/// 127.0.0.1 的 restic 服务，再换成 `rest:<url>`。
/// `allow_parallel` 只给备份和整理仓库开：在错误上报层外包一层并发上传，其余串行。
fn repository_backends(
    location: &str,
    options: &BTreeMap<String, String>,
    budget: Budget,
    cancel_generation: Option<u64>,
    count_upload: bool,
    allow_parallel: bool,
) -> Result<RepositoryBackends, Failure> {
    // 必须在流水线构造前设置（窗口在构造时被读走）。
    pariter::set_defaults(READAHEAD, WINDOW);

    let mut backend_options = options.clone();
    let parallel = take_upload_parallel(&mut backend_options);
    let effective = effective_location(location, &mut backend_options)?;

    // 本地仓库换成自己的写后端：读写仍然全交给 rustic 的 LocalBackend，只把写文件前
    // 那次多余的 `set_len` 去掉（原因见 LocalWriteBackend）。远程仓库照旧走
    // BackendOptions，不经过这一层。
    if let Some(path) = local_path(&effective) {
        let backend = LocalWriteBackend::new(path, backend_options)?;
        let inner: Arc<dyn WriteBackend> = Arc::new(backend);
        let inner = wrap_cancel(inner, cancel_generation);
        // 预取线程要自己发请求，把底层后端留一份给窗口缓存（见 WindowCache::prefetch）
        DATA_WINDOWS.attach(inner.clone());
        return Ok(RepositoryBackends::new(
            Arc::new(PackCachingBackend::new(inner)),
            None,
        ));
    }

    let backends = raw_backends(&effective, backend_options)?;

    // 只有远程仓库需要「错误一产生就送达」：本地仓库没有连接可断，
    // 包一层只是多一次间接调用。repo_hot 原样透传，不改写冷热分层语义。
    let remote = location.starts_with("remote:");
    let chain: Arc<dyn WriteBackend> = if remote {
        let reporting: Arc<dyn WriteBackend> = Arc::new(ErrorReportingBackend::new(
            backends.repository(),
            RetryPolicy::of(budget),
        ));
        // 整理仓库才计上传字节：在错误上报层外层，重试成功只计一次
        if count_upload {
            Arc::new(UploadCountingBackend::new(reporting))
        } else {
            reporting
        }
    } else {
        backends.repository()
    };
    // 取消层放在错误上报层外面：取消是主动退出，不该被当成断连去写帧 / 清缓存。
    // 并发层只包写路径；预取窗口挂它下面那层，否则全局窗口槽会一直握着 worker。
    let base = wrap_cancel(chain.clone(), cancel_generation);
    let inner = if remote && allow_parallel && parallel > 1 {
        wrap_cancel(
            Arc::new(parallel_pack::ParallelPackBackend::new(chain, parallel)),
            cancel_generation,
        )
    } else {
        base.clone()
    };

    // 整包缓存永远在最外层：它自己不产生 IO，只是把目录遍历时的分片读换成一次整包读，
    // 真正的读还是由下面这层发出去的（所以整包那次同样有超时、重试和断连上报）。
    DATA_WINDOWS.attach(base);
    Ok(RepositoryBackends::new(
        Arc::new(PackCachingBackend::new(inner)),
        backends.repo_hot(),
    ))
}

/// 需要取消能力（估算）时把底层后端包进 [CancelBackend]；其余操作原样返回。
fn wrap_cancel(
    inner: Arc<dyn WriteBackend>,
    cancel_generation: Option<u64>,
) -> Arc<dyn WriteBackend> {
    match cancel_generation {
        Some(generation) => Arc::new(CancelBackend::new(inner, generation)),
        None => inner,
    }
}

/// 远程仓库把 `remote:` 换成 `rest:{rest_url}`（rest_url 由主进程向
/// RcloneService.ensureServe 临时取回，含本次会话的随机 token 与端口；这里只做字符串拼接）。
/// 本地仓库原样返回。
fn effective_location(
    location: &str,
    options: &mut BTreeMap<String, String>,
) -> Result<String, Failure> {
    if !location.starts_with("remote:") {
        return Ok(location.to_string());
    }
    let url = options
        .remove("rest_url")
        .ok_or_else(|| Failure::app("缺少远程服务地址"))?;
    Ok(format!("rest:{url}"))
}

/// 按协议选项构造 rustic 后端（不挂缓存 / 错误上报层）。
fn raw_backends(
    effective: &str,
    options: BTreeMap<String, String>,
) -> Result<RepositoryBackends, Failure> {
    Ok(BackendOptions::default()
        .repository(effective)
        .options(options)
        .to_backends()?)
}

/// 远程操作的超时档位，同时决定 [RetryPolicy]：快档不重试，重档只重试连接类瞬时错误。
/// 判定统一交给 rustic 的 `http-read-timeout`，rclone 的 `Timeout` 只是比它长的保险丝。
#[derive(Clone, Copy)]
enum Budget {
    /// 列快照 / 改备注 / 删快照。
    Fast,
    /// 备份 / 恢复 / prune / 建库（传 32MB 的 pack）。
    Bulk,
}

impl Budget {
    /// 两次读之间的空闲上限（不是总时长）：慢但持续的传输不会被打断，卡住才断。
    /// 上传也一样 —— 发完 body 要等响应，远端断了就卡在这一步。
    fn read_timeout(self) -> &'static str {
        match self {
            Budget::Fast => "10s",
            Budget::Bulk => "90s",
        }
    }

    /// 恒为 0：重试统一由 [ErrorReportingBackend::run] 负责，两层都开会把退避叠成
    /// 1+2+3×3 秒这种说不清的账。
    fn retry(self) -> &'static str {
        "0"
    }
}

/// 按档位补齐远程超时参数；其余选项原样保留。
fn with_budget(
    options: &BTreeMap<String, String>,
    budget: Budget,
) -> BTreeMap<String, String> {
    let mut options = options.clone();
    options.insert(
        "http-read-timeout".to_string(),
        budget.read_timeout().to_string(),
    );
    options.insert("retry".to_string(), budget.retry().to_string());
    // 打的是 127.0.0.1，正常秒连，这个值只是兜底
    options.insert("http-connect-timeout".to_string(), "5s".to_string());
    options
}

/// 打开仓库（不需要索引，列表 / 改备注 / 整理 / 估算都够用）。
///
/// 走 `new_with_progress`：rustic 内部的进度回调会经 [BridgeProgressBars] 写进共享内存。
/// 只有当前操作装了进度端（备份 / 恢复 / 整理）才会写；没装或 stage 不在本次槽清单里，
/// 写入会被静默丢弃。
///
/// 缓存槽（[OPEN_REPO] / [OPEN_INDEXED] / [OPEN_BACKUP]）和独立开库的操作
/// （[prune_repo] / [prune_estimate]）都走这一个函数；`cancel_generation` 只有估算传
/// `Some`，其余传 `None`。
fn open_repo(
    config: &RepoConfig,
    budget: Budget,
    cancel_generation: Option<u64>,
) -> Result<rustic_core::Repository<rustic_core::OpenStatus>, Failure> {
    open_repo_inner(config, budget, cancel_generation, false, false)
}

/// 整理仓库专用：远程上传计数 + pack 并发上传（repack 会写新 pack）。
fn open_prune_repo(
    config: &RepoConfig,
) -> Result<rustic_core::Repository<rustic_core::OpenStatus>, Failure> {
    open_repo_inner(config, Budget::Bulk, None, true, true)
}

fn open_repo_inner(
    config: &RepoConfig,
    budget: Budget,
    cancel_generation: Option<u64>,
    count_upload: bool,
    allow_parallel: bool,
) -> Result<rustic_core::Repository<rustic_core::OpenStatus>, Failure> {
    let backends = repository_backends(
        &config.path,
        &with_budget(&config.options, budget),
        budget,
        cancel_generation,
        count_upload,
        allow_parallel,
    )?;

    let repository = Repository::new_with_progress(&repo_options(), &backends, BridgeProgressBars)?
        .open(&Credentials::password(&config.password))?;
    Ok(repository)
}

/// 空闲超过这个时间就丢掉缓存，避免长期占着远程连接（本地仓库只是省一次 scrypt）。
const REPO_CACHE_IDLE: Duration = Duration::from_secs(600);

/// 仓库缓存槽：同一时间只保留一个仓库实例（应用只会打开一个仓库）。
///
/// 键是 [repo_key]（路径 + 凭据代数）。`Repository` 本身不含快照列表和索引，
/// 仓库内容变了不会从这里读到旧数据 —— 各层缓存由调用方在写操作后主动失效。
struct RepoSlot<T> {
    inner: Mutex<Option<SlotEntry<T>>>,
    /// 每次 [Self::clear] 递增：在途的打开结果代数对不上就不再写回。
    generation: AtomicU64,
}

struct SlotEntry<T> {
    key: String,
    repo: Arc<T>,
    last_used: Instant,
    generation: u64,
}

impl<T> RepoSlot<T> {
    const fn new() -> Self {
        Self {
            inner: Mutex::new(None),
            generation: AtomicU64::new(0),
        }
    }

    /// 丢掉缓存：仓库内容变了 / 换仓库 / 备份失败时调。
    /// 可能被持锁线程调用（`report()` 在 `open()` 里清），只推代数 + `try_lock`，不阻塞。
    fn clear(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut guard) = self.inner.try_lock() {
            *guard = None;
        }
    }

    /// 在已持有的锁上查缓存：命中也要求代数未变，否则清掉。
    fn take(guard: &mut Option<SlotEntry<T>>, key: &str, generation: u64) -> Option<Arc<T>> {
        if let Some(entry) = guard.as_mut() {
            if entry.generation == generation
                && entry.key == key
                && entry.last_used.elapsed() < REPO_CACHE_IDLE
            {
                entry.last_used = Instant::now();
                return Some(entry.repo.clone());
            }
        }
        *guard = None;
        None
    }

    /// 写回缓存：打开期间被 `clear()` 过（代数变了）就不写。
    fn store(&self, guard: &mut Option<SlotEntry<T>>, key: String, repo: &Arc<T>, generation: u64) {
        if self.generation.load(Ordering::SeqCst) == generation {
            *guard = Some(SlotEntry {
                key,
                repo: repo.clone(),
                last_used: Instant::now(),
                generation,
            });
        }
    }

    /// 命中缓存直接复用；未命中时**在锁外**打开仓库再写回。
    fn get_or_open(
        &self,
        key: String,
        open: impl FnOnce() -> Result<Arc<T>, Failure>,
    ) -> Result<Arc<T>, Failure> {
        let generation = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let generation = self.generation.load(Ordering::SeqCst);
            if let Some(repo) = Self::take(&mut guard, &key, generation) {
                return Ok(repo);
            }
            generation
        };

        let repo = open()?;
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        self.store(&mut guard, key, &repo, generation);
        Ok(repo)
    }

    /// 和 [Self::get_or_open] 一样，但整段持锁：并发进来只打开一次，后来者等同一份结果。
    fn get_or_open_serialized(
        &self,
        key: String,
        open: impl FnOnce() -> Result<Arc<T>, Failure>,
    ) -> Result<Arc<T>, Failure> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let generation = self.generation.load(Ordering::SeqCst);
        if let Some(repo) = Self::take(&mut guard, &key, generation) {
            return Ok(repo);
        }

        let repo = open()?;
        self.store(&mut guard, key, &repo, generation);
        Ok(repo)
    }
}

/// `Repository<OpenStatus>` 里只有 config、派生好的密钥和 backend，
/// **不含快照列表和索引**，所以仓库内容变了也不会读到旧数据 ——
/// 快照列表另有 [SNAPSHOT_CACHE] 一层，那层按写操作和 TTL 自己失效。
static OPEN_REPO: RepoSlot<Repository<rustic_core::OpenStatus>> = RepoSlot::new();

fn clear_repo_cache() {
    OPEN_REPO.clear();
}

/// 取仓库：命中缓存就直接复用（省掉 scrypt 派生），否则打开并缓存。
fn open_repo_cached() -> Result<Arc<Repository<rustic_core::OpenStatus>>, Failure> {
    let config = repo_config()?;
    let key = repo_key(&config);
    OPEN_REPO.get_or_open(key, || Ok(Arc::new(open_repo(&config, Budget::Fast, None)?)))
}

/// 缓存里只留 UI 真用到的字段。
///
/// 完整 [SnapshotFile] 里还带着 25 项的 summary、带时区的 Zoned 时间、paths/hostname/
/// username 等，UI 一个都不用；时间戳本来就在 tag 里，不用单独留。572 条放完整结构
/// 实测多占约 2 MB。这里压成一条扁结构，tags 直接拼成字符串（不再留 BTreeSet）。
#[derive(Clone)]
struct CachedSnapshot {
    id: SnapshotId,
    label: String,
    /// 已按 `,` 拼好的 tag 串（原 StringList 的 Display 结果）
    tags: String,
    size: u64,
    description: Option<String>,
    /// 带 `delete: never`：任何删除路径都删不掉
    locked: bool,
    tree: TreeId,
}

impl CachedSnapshot {
    fn from_file(snapshot: &SnapshotFile) -> Self {
        Self {
            id: snapshot.id,
            label: snapshot.label.clone(),
            tags: snapshot.tags.to_string(),
            size: snapshot
                .summary
                .as_ref()
                .map(|summary| summary.total_bytes_processed)
                .unwrap_or(0),
            description: snapshot.description.clone(),
            locked: is_locked(snapshot),
            tree: snapshot.tree,
        }
    }
}

/// 全部快照元数据的内存缓存。
///
/// 列表概况和详情页都要列 `snapshots/` 目录并读完全部快照文件（rustic 的 predicate
/// 在读完、解密后才生效），缓存后查询只走内存过滤。
///
/// 失效：写操作成功后 [patch_snapshot_cache] 就地增删条目；失败 / prune / 换仓库 /
/// 改密码 / 远程断开整批清；外部设备写入靠 [SNAPSHOT_CACHE_TTL] 兜底。
struct CachedSnapshots {
    /// 仓库标识：路径 + 凭据代数（见 [repo_key]）。
    key: String,
    snapshots: Arc<Vec<CachedSnapshot>>,
    fetched_at: Instant,
}

/// 外部写入的兜底窗口：本进程的写操作都会立刻 patch 缓存。
const SNAPSHOT_CACHE_TTL: Duration = Duration::from_secs(60);

static SNAPSHOT_CACHE: Mutex<Option<CachedSnapshots>> = Mutex::new(None);

/// 串行化「去仓库读快照列表」这一步：冷启动时 overview 和列表页的 listSnapshots
/// 几乎同时进来，不串行的话两笔都看不到缓存、各读一遍全部快照文件（实测多花 1.7s）。
static SNAPSHOT_LOAD_LOCK: Mutex<()> = Mutex::new(());

/// 每次失效递增：读快照期间仓库被写（备份 / 删除）时，这份结果就不能再写回缓存。
static SNAPSHOT_GENERATION: AtomicU64 = AtomicU64::new(0);

fn invalidate_snapshot_cache() {
    bump_snapshot_generation();
    if let Ok(mut guard) = SNAPSHOT_CACHE.lock() {
        *guard = None;
    }
}

/// 写操作开始前只递增代数不清缓存，防止在途的列表读取把旧列表写回缓存。
fn bump_snapshot_generation() {
    SNAPSHOT_GENERATION.fetch_add(1, Ordering::SeqCst);
}

/// 命中返回缓存的 Arc；`fresh` 为 true 时要求未过 TTL。
///
/// 短 id 解析不看 TTL：快照 id 是内容哈希，文件还在 id 就不会变，过期列表只会
/// 缺外部设备新写的快照，不会把短 id 映射错。
fn cached_snapshots(key: &str, fresh: bool) -> Option<Arc<Vec<CachedSnapshot>>> {
    let guard = SNAPSHOT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let cached = guard.as_ref()?;
    if cached.key == key && (!fresh || cached.fetched_at.elapsed() < SNAPSHOT_CACHE_TTL) {
        Some(cached.snapshots.clone())
    } else {
        None
    }
}

/// 当前仓库的快照缓存（不看 TTL），只给短 id 解析用。
fn cached_snapshots_for_repo() -> Option<Arc<Vec<CachedSnapshot>>> {
    let config = repo_config().ok()?;
    cached_snapshots(&repo_key(&config), false)
}

/// 写快照文件时捕获新 id；只有 [capture_snapshot_writes] 包住的写才记录。
static SNAPSHOT_WRITE_CAPTURE: Mutex<Option<Vec<SnapshotId>>> = Mutex::new(None);

/// 执行一次写并收集写出的快照 id（写闸门保证同时只有一笔写）。
fn capture_snapshot_writes<T>(write: impl FnOnce() -> T) -> (T, Vec<SnapshotId>) {
    *SNAPSHOT_WRITE_CAPTURE
        .lock()
        .unwrap_or_else(|e| e.into_inner()) = Some(Vec::new());
    let result = write();
    let ids = SNAPSHOT_WRITE_CAPTURE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .unwrap_or_default();
    (result, ids)
}

/// 写成功后就地更新快照缓存：删掉 [old_ids]，插入 [new_snapshots]。
/// 缓存不存在 / 仓库对不上时不动，下次查询自然从仓库读。
fn patch_snapshot_cache(old_ids: &[SnapshotId], new_snapshots: Vec<CachedSnapshot>) {
    if old_ids.is_empty() && new_snapshots.is_empty() {
        return;
    }
    let Ok(config) = repo_config() else { return; };
    let key = repo_key(&config);
    let mut guard = SNAPSHOT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(cached) = guard.as_mut() else { return; };
    if cached.key != key {
        return;
    }
    let mut merged: Vec<CachedSnapshot> = cached
        .snapshots
        .iter()
        .filter(|snap| {
            !old_ids.contains(&snap.id)
                && new_snapshots.iter().all(|fresh| fresh.id != snap.id)
        })
        .cloned()
        .collect();
    merged.extend(new_snapshots);
    cached.snapshots = Arc::new(merged);
    cached.fetched_at = Instant::now();
}

/// 完整 64 位 hex id：`Id` 的 Display 只有前 8 位，交给 rustic 按 id 查必须用完整值。
fn full_hex_id(id: &SnapshotId) -> String {
    id.to_hex().as_str().to_string()
}

/// 按 id 读回刚写的快照并转成缓存条目（只有几条，rustic 内部并行读）。
fn read_snapshots_for_cache(
    repository: &Repository<rustic_core::OpenStatus>,
    ids: &[SnapshotId],
) -> Result<Vec<CachedSnapshot>, Failure> {
    let hex_ids: Vec<String> = ids.iter().map(full_hex_id).collect();
    let full = repository
        .get_snapshots(&hex_ids)?;
    Ok(full.iter().map(CachedSnapshot::from_file).collect())
}

/// 按 8 位短 id 前缀在缓存里找唯一匹配。
fn find_by_prefix<'a>(all: &'a [CachedSnapshot], short: &str) -> Option<&'a CachedSnapshot> {
    let mut matches = all
        .iter()
        .filter(|snap| snap.id.to_hex().as_str().starts_with(short));
    match (matches.next(), matches.next()) {
        (Some(snap), None) => Some(snap),
        _ => None,
    }
}

/// 请求里的快照 id 是列表返回的 8 位短 id（`Id` 的 Display 只取前 8 位）。
/// rustic 解析失败会当成前缀去 LIST 整个 snapshots/ 目录（实测 ~1.4s）；
/// 先用缓存换回完整 hex id，没有缓存或前缀不唯一时原样交给 rustic。
fn resolve_snapshot_ids(ids: &[String]) -> Vec<String> {
    let Some(all) = cached_snapshots_for_repo() else {
        return ids.to_vec();
    };
    ids.iter()
        .map(|short| {
            find_by_prefix(&all, short)
                .map(|snap| full_hex_id(&snap.id))
                .unwrap_or_else(|| short.clone())
        })
        .collect()
}

/// 用缓存解析删除请求：`Ok(None)` 表示没有可用缓存（退回读仓库），
/// `Err(short)` 表示缓存里没有这个 id（快照已不存在），直接报错不让 rustic 全量 LIST。
///
/// 缓存能唯一命中时顺带拿到 locked，省掉读快照文件那轮往返；id 是内容哈希，
/// 内容没变 id 就不会变，缓存里的 locked 对该文件始终成立。
fn resolve_cached_delete_ids(
    ids: &[String],
) -> Result<Option<Vec<(SnapshotId, bool)>>, String> {
    let Some(all) = cached_snapshots_for_repo() else {
        return Ok(None);
    };
    let mut resolved = Vec::with_capacity(ids.len());
    for short in ids {
        match find_by_prefix(&all, short) {
            Some(snap) => resolved.push((snap.id, snap.locked)),
            None => return Err(short.clone()),
        }
    }
    Ok(Some(resolved))
}

/// 用刚写出的快照替换缓存里的旧条目；id 数对不上或读不回来就整批作废。
fn replace_cached_snapshots(
    repository: &Repository<rustic_core::OpenStatus>,
    old_ids: &[SnapshotId],
    new_ids: &[SnapshotId],
) {
    let fresh = if new_ids.len() == old_ids.len() {
        read_snapshots_for_cache(repository, new_ids).ok()
    } else {
        None
    };
    match fresh {
        Some(fresh) if fresh.len() == old_ids.len() => patch_snapshot_cache(old_ids, fresh),
        _ => invalidate_snapshot_cache(),
    }
}

/// 改备注 / 锁定共用：读旧快照 → 改字段 → 写新快照（新 id）→ 删旧快照 → 更新缓存。
/// 单条编辑直接用内存里改好的快照回填缓存，省掉把新文件读回来。
fn rewrite_snapshots(
    repository: &Repository<rustic_core::OpenStatus>,
    ids: &[String],
    mut edit: impl FnMut(&mut SnapshotFile),
) -> Result<(), Failure> {
    let resolved = resolve_snapshot_ids(ids);
    let mut snapshots = repository.get_snapshots(&resolved)?;
    if snapshots.is_empty() {
        return Err(Failure::app("snapshot not found"));
    }

    // 快照 id 是内容哈希，改完会变成新 id，所以先记住旧 id 再删
    let old_ids: Vec<SnapshotId> = snapshots.iter().map(|snap| snap.id).collect();
    for snapshot in &mut snapshots {
        edit(snapshot);
    }

    // 单条时留一份改好的副本，新 id 捕获后直接拼缓存条目
    let single = (snapshots.len() == 1).then(|| snapshots[0].clone());

    // save_snapshots 不返回新 id，在后端写文件时捕获
    let (saved, new_ids) = capture_snapshot_writes(|| repository.save_snapshots(snapshots));
    saved?;
    repository.delete_snapshots(&old_ids)?;
    match (single, new_ids.as_slice()) {
        (Some(mut snapshot), [new_id]) => {
            snapshot.id = *new_id;
            patch_snapshot_cache(&old_ids, vec![CachedSnapshot::from_file(&snapshot)]);
        }
        // 多条时写出的顺序不确定，只能读回来对号
        _ => replace_cached_snapshots(repository, &old_ids, &new_ids),
    }
    Ok(())
}

/// 只做「列快照目录」的轻量远程后端：和 [repository_backends] 用同一个 rest 地址，
/// 但不挂窗口缓存 / 整包缓存（列目录不走这些）。用来和 [open_repo_cached] 并行跑：
/// 远程实测开仓库 ~0.6s、列目录 ~1.4s（往返多），串行要 2s，并行只等慢的那一笔。
fn early_snapshot_ids(config: &RepoConfig) -> Result<Vec<SnapshotId>, Failure> {
    let mut options = with_budget(&config.options, Budget::Fast);
    let effective = effective_location(&config.path, &mut options)?;
    let backends = raw_backends(&effective, options)?;
    let inner: Arc<dyn WriteBackend> = Arc::new(ErrorReportingBackend::new(
        backends.repository(),
        RetryPolicy::of(Budget::Fast),
    ));
    let ids = inner.list(FileType::Snapshot)?;
    Ok(ids.into_iter().map(SnapshotId::from).collect())
}

/// 取全部快照：命中内存缓存直接返回（克隆 Arc，不复制数据）；未命中才打开仓库。
///
/// 未命中时先列一次目录拿 id，再按 id 读快照文件（本地缓存命中时几十毫秒）。
/// 远程仓库的「开仓库」和「列目录」互不依赖，并行跑。
fn load_all_snapshots() -> Result<Arc<Vec<CachedSnapshot>>, Failure> {
    let config = repo_config()?;
    let key = repo_key(&config);
    if let Some(hit) = cached_snapshots(&key, true) {
        return Ok(hit);
    }

    // 单飞：等锁期间前一笔可能已经读好并写进缓存了，拿到锁后再看一眼
    let _loading = SNAPSHOT_LOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(hit) = cached_snapshots(&key, true) {
        return Ok(hit);
    }

    // 读之前记下代数：读的过程中仓库被写，这份结果就只返回给本次调用，不写回缓存
    let generation = SNAPSHOT_GENERATION.load(Ordering::SeqCst);
    let started = Instant::now();

    let (repository, ids, open_ms, list_ms) = if config.path.starts_with("remote:") {
        let list_config = config.clone();
        let list_handle = std::thread::spawn(move || {
            let list_started = Instant::now();
            (early_snapshot_ids(&list_config), list_started.elapsed())
        });
        let open_started = Instant::now();
        let repository = open_repo_cached();
        let open_ms = open_started.elapsed().as_millis();
        let (listed, list_elapsed) = list_handle
            .join()
            .unwrap_or_else(|_| (Err(Failure::app("列快照目录线程异常")), Duration::ZERO));
        (repository?, listed?, open_ms, list_elapsed.as_millis())
    } else {
        let open_started = Instant::now();
        let repository = open_repo_cached()?;
        let open_ms = open_started.elapsed().as_millis();
        let list_started = Instant::now();
        let ids = repository
            .list::<SnapshotId>()?
            .collect::<Vec<_>>();
        (repository, ids, open_ms, list_started.elapsed().as_millis())
    };

    let read_started = Instant::now();
    let hex_ids: Vec<String> = ids.iter().map(full_hex_id).collect();
    let full = repository
        .get_snapshots(&hex_ids)?;
    let read_ms = read_started.elapsed().as_millis();
    let snapshots = full
        .iter()
        .map(CachedSnapshot::from_file)
        .collect::<Vec<_>>();
    let snapshots = Arc::new(snapshots);
    drop(full);
    drop(hex_ids);

    rust_log(
        4,
        &format!(
            "读快照列表：{} 个 / {}ms（开仓库 {}ms / 列目录 {}ms / 读文件 {}ms）",
            snapshots.len(),
            started.elapsed().as_millis(),
            open_ms,
            list_ms,
            read_ms,
        ),
    );

    if SNAPSHOT_GENERATION.load(Ordering::SeqCst) == generation {
        let mut guard = SNAPSHOT_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some(CachedSnapshots {
            key,
            snapshots: snapshots.clone(),
            fetched_at: Instant::now(),
        });
    }
    Ok(snapshots)
}

/// 缓存的「已建索引」仓库。
///
/// `to_indexed()` 要把整个仓库的索引读进来，再加上 `open_repo` 的 scrypt 密钥派生，
/// 一次要几百毫秒。恢复一个应用会按 apk / user / user_de / data / permissions
/// 分 5 次调用，每次都重来一遍 —— 光这块固定开销就要 3~4 秒（实测 1.4GB 的
/// Termux 里 user_de 只有几百个文件却花了 845ms，就是它的锅）。
///
/// 索引只在写操作（备份 / 删除快照 / 整理仓库）之后才会变，所以那几处会主动失效。
/// 快照列表走单独的 [SNAPSHOT_CACHE]，同样在那些地方失效，不会读到旧数据。
static OPEN_INDEXED: RepoSlot<Repository<rustic_core::IndexedFullStatus>> = RepoSlot::new();

/// 丢掉索引缓存：仓库内容变了（备份 / 删除 / 整理）之后必须调。
fn invalidate_indexed_repo() {
    OPEN_INDEXED.clear();
}

/// 取「已建索引」的仓库：命中缓存直接复用，省掉 scrypt 派生和读索引。
fn open_indexed_repo_cached() -> Result<Arc<Repository<rustic_core::IndexedFullStatus>>, Failure> {
    let config = repo_config()?;
    let key = repo_key(&config);

    // 整段持锁：预热和恢复会同时进来（列表一加载完用户就点恢复），不互斥就两边各读
    // 一遍索引，白付一倍带宽；后来者等的本来就是这一份，所以只有好处。
    //
    // 不能用 [open_repo_cached] 那份：它是 `Budget::Fast`，恢复必须 `Budget::Bulk`。
    // 预算跟着仓库走，混用等于把恢复的超时降级。
    OPEN_INDEXED.get_or_open_serialized(key, || {
        Ok(Arc::new(open_repo(&config, Budget::Bulk, None)?.to_indexed()?))
    })
}

/// 预热「已建索引」的仓库：把索引读进内存，恢复时就不用再等。
///
/// `to_indexed()` 要读完所有索引文件，实测远程仓库 **1612 ms**；这一笔落在恢复的计时
/// 窗口**外面**，用户看到的是「点了恢复，进度条一秒多不动」。索引和恢复哪个应用无关，
/// 趁用户还在挑应用先读进来 —— [OPEN_INDEXED] 缓存 600 秒，够走到确认框。
///
/// 注意它走 `open_repo(Budget::Bulk)` 而不是 `open_repo_cached`，scrypt 会重付一遍，
/// 所以后台实测 3364 ms 而不是 1612 —— 但这笔本来也要在恢复里付，挪到后台是净赚。
fn warm_indexed_repo() -> Result<(), Failure> {
    let started = Instant::now();
    open_indexed_repo_cached()?;
    rust_log(
        4,
        &format!("预热索引：{}ms", started.elapsed().as_millis()),
    );
    Ok(())
}

/// 备份用的「已建索引」仓库缓存，只在同一个批次内有效。
///
/// 打开仓库（scrypt 密钥派生）+ 读一遍索引实测 563ms，批量备份 96 个应用
/// 就是 54 秒的纯开销。同批次内复用同一个 `Repository` 就能省掉它。
///
/// 为什么按批次隔离：仓库索引在备份过程中会变（新写入的 pack 会落成新的索引文件），
/// 缓存的读索引看不到这些新 blob，跨批次复用会让「重复备份同一个应用」失去去重、
/// 把数据再存一遍。所以只允许同批次内复用，批次一换立刻重开。
static OPEN_BACKUP: RepoSlot<Repository<rustic_core::IndexedIdsStatus>> = RepoSlot::new();

/// 丢掉备份用的仓库缓存：备份失败、整理仓库、换仓库时都要调。
fn invalidate_backup_repo() {
    OPEN_BACKUP.clear();
}

fn open_backup_repo_cached(
    batch: Option<&str>,
) -> Result<Arc<Repository<rustic_core::IndexedIdsStatus>>, Failure> {
    let config = repo_config()?;
    // 没有批次标识就不缓存：单次备份本来也只会用一次
    let key = match batch {
        Some(batch) if !batch.is_empty() => {
            format!("{}\0batch\0{batch}", repo_key(&config))
        }
        _ => return open_backup_repo(&config),
    };
    OPEN_BACKUP.get_or_open(key, || open_backup_repo(&config))
}

/// 备份用：和 [open_repo] 一样，只多 `to_indexed_ids` 与 pack 并发上传。
fn open_backup_repo(
    config: &RepoConfig,
) -> Result<Arc<Repository<rustic_core::IndexedIdsStatus>>, Failure> {
    Ok(Arc::new(
        open_repo_inner(config, Budget::Bulk, None, false, true)?.to_indexed_ids()?,
    ))
}

/// 只回跳过几条、不回 id：几百个 id 会撑爆 64KB 的帧，上层只要知道有没有东西被留下。
#[derive(Serialize)]
struct DeleteResponse {
    ok: bool,
    skipped: u32,
    #[serde(flatten)]
    err: WireError,
}

impl DeleteResponse {
    fn ok(skipped: u32) -> Self {
        Self {
            ok: true,
            skipped,
            err: WireError::none(),
        }
    }

    fn err(failure: Failure) -> Self {
        Self {
            ok: false,
            skipped: 0,
            err: failure.into(),
        }
    }
}

// ==================== 仓库写访问闸门 ====================

/// 仓库内容的**写**访问闸门。
///
/// 这是 DAO 对自己持有的资源（仓库句柄、索引 / 仓库实例这几个 static 缓存）做的
/// 并发保护，**不是业务策略**：谁该写、写什么、要不要拦下并提示用户，仍然由
/// service 层决定。放在这里的原因是这些资源只有这里持有，任何调用方都绕不过去。
///
/// 为什么必须有：`:root` 里的每个 JNI 入口都跑在自己的 binder 线程上，两笔写调用
/// 会同时进 rustic。整理仓库用的是 `instant_delete`，它会把「还没进索引的新包」
/// 当成无引用数据直接删掉——此时若有一笔备份刚写完包还没写索引，那个包就没了，
/// 仓库直接损坏。上游 0.14.0 修的是「并发 prune 之间」的问题，它没法替调用方
/// 保证「同一时刻只有一笔写」。
///
/// 只挡写：列表 / 概览 / 估算这类只读调用不进闸门，备份跑几分钟也不会把界面卡住。
static REPO_WRITE_GATE: Mutex<()> = Mutex::new(());

/// 进入写闸门，离开作用域时（guard drop）自动放行。
///
/// 中毒（持锁线程 panic）也照样放行：release 是 `panic = "abort"`，进程会直接
/// 退出，不可能留下一个中毒的锁；真出现了也只该继续用，不该让后续写操作永久失败。
fn enter_write_gate() -> std::sync::MutexGuard<'static, ()> {
    REPO_WRITE_GATE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

// ==================== 备份概况 ====================

/// 概况里的一条快照：只带 id / label / 大小。
///
/// 同一次备份里所有快照的 tag、时间、备注都一样，所以这些提到 [PackageOverview] 上，
/// 单条只留真正随快照变化的部分，省响应体积。
#[derive(Serialize)]
struct OverviewSnapshot {
    id: String,
    label: String,
    size: u64,
    /// 批量页据此跳过删除
    locked: bool,
}

/// 一个包的备份概况：备份次数 + 最近一次备份 + 最新 apk 快照的信息。
#[derive(Serialize)]
struct PackageOverview {
    package: String,
    /// 备份次数（按 tag 里的时间戳分组）
    count: u32,
    /// 最近一次备份的时间戳（毫秒）
    time: i64,
    /// 最近一次备份的 tag（`应用名|版本|用户名|时间戳`），组内所有快照共用
    tags: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// 最近一次备份包含的快照（删除 / 覆盖 / 恢复要用它的 id）
    snapshots: Vec<OverviewSnapshot>,
    /// 有没有 apk 备份：没有 apk 的包不会出现在「只在备份里」的应用列表
    has_apk: bool,
    /// 最新一条 apk 快照的 tag。应用名 / 版本从这里取，
    /// 可能比最近一次备份更早（那次没勾 apk），所以单独带一份。
    #[serde(skip_serializing_if = "Option::is_none")]
    apk_tags: Option<String>,
    apk_time: i64,
    /// 仓库里已经有 `包名:icon` 快照：备份时不用再存一次图标
    has_icon: bool,
}

#[derive(Serialize)]
struct OverviewResponse {
    ok: bool,
    packages: Vec<PackageOverview>,
    #[serde(flatten)]
    err: WireError,
}

/// 快照属于哪一次备份：取 tag 里的时间戳，解析不出来按 0 处理（本应用写出的快照恒带）。
///
/// 这里只为了分组取一个稳定的 key，完整的 tag 语义解析仍然在 Kotlin 的 SnapshotMeta。
fn backup_stamp(snapshot: &CachedSnapshot) -> i64 {
    snapshot
        .tags
        .split(',')
        .find(|tag| tag.contains('|'))
        .and_then(|tag| tag.rsplit('|').next())
        .and_then(|stamp| stamp.trim().parse::<i64>().ok())
        .unwrap_or(0)
}

fn build_overview() -> Result<Vec<PackageOverview>, Failure> {
    let snapshots = load_all_snapshots()?;

    // 包名 -> 该包的所有快照（图标快照不算一次备份）
    let mut by_package: std::collections::BTreeMap<String, Vec<&CachedSnapshot>> =
        std::collections::BTreeMap::new();

    // 已经有图标快照的包：顺带统计出来，省得备份时每个应用再单独查一次
    let mut icon_packages: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();

    for snapshot in snapshots.iter() {
        // label 一律是 `<键>:<类型>`：应用是 `<包名>:<类型>`，目录是 `<绝对路径>:dir`
        let Some((package, kind)) = snapshot.label.rsplit_once(':') else {
            continue;
        };
        if package.is_empty() {
            continue;
        }
        let package = package.to_string();
        if kind == "icon" {
            icon_packages.insert(package.clone());
            continue;
        }
        by_package.entry(package).or_default().push(snapshot);
    }

    let mut result = Vec::with_capacity(by_package.len());

    for (package, group) in by_package {
        // 同一次备份产生的 apk / user / user_de / data 属于同一组
        let mut by_stamp: std::collections::BTreeMap<i64, Vec<&CachedSnapshot>> =
            std::collections::BTreeMap::new();
        for snapshot in group.iter().copied() {
            by_stamp
                .entry(backup_stamp(snapshot))
                .or_default()
                .push(snapshot);
        }

        let count = by_stamp.len() as u32;

        let Some((&time, latest)) = by_stamp.iter().next_back() else {
            continue;
        };

        let tags = latest
            .first()
            .map(|snapshot| snapshot.tags.clone())
            .unwrap_or_default();

        let description = latest
            .iter()
            .find_map(|snapshot| snapshot.description.clone())
            .filter(|text| !text.trim().is_empty());

        let latest_snapshots = latest
            .iter()
            .map(|snapshot| OverviewSnapshot {
                id: snapshot.id.to_string(),
                label: snapshot.label.clone(),
                size: snapshot.size,
                locked: snapshot.locked,
            })
            .collect::<Vec<_>>();

        // 最新一条 apk 快照：应用名 / 版本以它为准
        let apk = group
            .iter()
            .copied()
            .filter(|snapshot| snapshot.label.ends_with(":apk"))
            .map(|snapshot| (backup_stamp(snapshot), snapshot))
            .max_by_key(|(stamp, _)| *stamp)
            .map(|(_, snapshot)| snapshot);

        let has_icon = icon_packages.contains(&package);

        result.push(PackageOverview {
            package,
            count,
            time,
            tags,
            description,
            snapshots: latest_snapshots,
            has_apk: apk.is_some(),
            apk_tags: apk.map(|snapshot| snapshot.tags.clone()),
            apk_time: apk.map(backup_stamp).unwrap_or(0),
            has_icon,
        });
    }

    // 最近备份的在前
    result.sort_by(|a, b| b.time.cmp(&a.time));
    Ok(result)
}

/// `RusticServer.nativeOverview(buffer: ByteBuffer): Int`
///
/// 一次拿到所有包的备份概况：每个包一条，只带最近一次备份的快照。
/// 相比「拉全量快照列表」，响应大小只跟应用数量有关，跟备份次数无关。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeOverview<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        match build_overview() {
            Ok(packages) => {
                write_json(ptr, capacity, &OverviewResponse {
                    ok: true,
                    packages,
                    err: WireError::none(),
                });
                0
            }
            Err(failure) => {
                write_json(ptr, capacity, &OverviewResponse {
                    ok: false,
                    packages: Vec::new(),
                    err: failure.into(),
                });
                1
            }
        }
    })
}

/// `RusticServer.nativeUpdateDescription(buffer: ByteBuffer): Int`
///
/// 请求：`{"ids":["..."],"description":"..."|null}`
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeUpdateDescription<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        handle_json_request(ptr, capacity, update_descriptions)
    })
}

fn update_descriptions(request: &UpdateDescriptionRequest) -> Result<(), Failure> {
    let _gate = enter_write_gate();

    if request.ids.is_empty() {
        return Ok(());
    }

    // 写前递增代数，防止在途的列表读取把旧列表写回缓存
    bump_snapshot_generation();

    let outcome = (|| -> Result<(), Failure> {
        let repository = open_repo_cached()?;
        let description = request
            .description
            .clone()
            .filter(|text| !text.trim().is_empty());
        rewrite_snapshots(&repository, &request.ids, |snapshot| {
            snapshot.description.clone_from(&description);
        })
    })();

    // 索引缓存照旧作废；快照缓存已就地更新，失败不清（清掉后下次会退回短 id 触发全量 LIST）
    invalidate_indexed_repo();
    outcome
}

/// `RusticServer.nativeSetSnapshotLock(buffer: ByteBuffer): Int`
///
/// 请求：`{"ids":["..."],"locked":true|false}`
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeSetSnapshotLock<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        handle_json_request(ptr, capacity, set_snapshot_lock)
    })
}

/// 打上 / 摘掉「永不删除」标记。和改备注同一条路：id 是内容哈希，只能存新删旧；
/// 快照只有一两 KB 元数据，pack 一个字节不动。
fn set_snapshot_lock(request: &SetLockRequest) -> Result<(), Failure> {
    let _gate = enter_write_gate();

    if request.ids.is_empty() {
        return Ok(());
    }

    bump_snapshot_generation();

    let outcome = (|| -> Result<(), Failure> {
        let repository = open_repo_cached()?;
        let target = if request.locked {
            DeleteOption::Never
        } else {
            DeleteOption::NotSet
        };
        rewrite_snapshots(&repository, &request.ids, |snapshot| {
            snapshot.delete.clone_from(&target);
        })
    })();

    // 索引缓存照旧作废；快照缓存同改备注，失败不清
    invalidate_indexed_repo();
    outcome
}

/// 简单的 JNI 包装：取缓冲区地址和容量，交给具体实现。
fn run_simple<'local>(
    mut env: EnvUnowned<'local>,
    buffer: JByteBuffer<'local>,
    handler: impl Fn(*mut u8, usize) -> jint,
) -> jint {
    let outcome = env.with_env(|env| -> Result<jint, jni::errors::Error> {
        let ptr = env.get_direct_buffer_address(&buffer)?;
        let capacity = env.get_direct_buffer_capacity(&buffer)?;

        if ptr.is_null() || capacity <= 4 {
            return Ok(2);
        }

        Ok(handler(ptr, capacity))
    });

    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// 读一帧并反序列化成请求；失败返回错误文案。
fn read_request<Req: DeserializeOwned>(ptr: *mut u8, capacity: usize) -> Result<Req, String> {
    let bytes = read_frame_at(ptr, capacity, 0).map_err(|failure| failure.message)?;
    serde_json::from_slice::<Req>(&bytes).map_err(|error| error.to_string())
}

/// 写回 `{ok}` / `{ok:false,error}` 响应并给出 JNI 返回值（0 成功 / 1 失败）。
fn respond(ptr: *mut u8, capacity: usize, result: Result<(), Failure>) -> jint {
    match result {
        Ok(()) => {
            write_json(ptr, capacity, &BridgeResponse::ok());
            0
        }
        Err(failure) => {
            write_json(ptr, capacity, &BridgeResponse::err(failure));
            1
        }
    }
}

/// 读帧 → 反序列化 → 执行 → 写回 `{ok}` / `{ok:false,error}`，简单请求共用。
fn handle_json_request<Req: DeserializeOwned>(
    ptr: *mut u8,
    capacity: usize,
    run: impl FnOnce(&Req) -> Result<(), Failure>,
) -> jint {
    let request: Req = match read_request(ptr, capacity) {
        Ok(request) => request,
        Err(message) => {
            write_json(ptr, capacity, &BridgeResponse::err(message));
            return 1;
        }
    };
    respond(ptr, capacity, run(&request))
}

/// `RusticServer.nativeDeleteSnapshots(buffer: ByteBuffer): Int`
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeDeleteSnapshots<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        let request: DeleteRequest = match read_request(ptr, capacity) {
            Ok(request) => request,
            Err(message) => {
                write_json(ptr, capacity, &BridgeResponse::err(message));
                return 1;
            }
        };

        match delete_snapshots(&request) {
            Ok(skipped) => {
                write_json(ptr, capacity, &DeleteResponse::ok(skipped));
                0
            }
            Err(failure) => {
                write_json(ptr, capacity, &DeleteResponse::err(failure));
                1
            }
        }
    })
}

/// 删除一批快照，返回因为锁定而没删的数量。
///
/// 锁定判定只在这里做：`delete: never` 是数据完整性约束，所有删除路径
/// （含覆盖备份的收尾）都绕不过去；上层只负责提前把按钮置灰。
fn delete_snapshots(request: &DeleteRequest) -> Result<u32, Failure> {
    let _gate = enter_write_gate();

    if request.ids.is_empty() {
        return Ok(0);
    }

    invalidate_indexed_repo();
    // 写前递增代数，防止在途的列表读取把删之前的旧列表写回缓存
    bump_snapshot_generation();

    let outcome = (|| -> Result<u32, Failure> {
        let repository = open_repo_cached()?;

        // 快路径：缓存能唯一解析时直接用完整 id 和 locked，省掉读快照文件那轮往返
        let resolved = match resolve_cached_delete_ids(&request.ids) {
            Ok(Some(resolved)) => resolved,
            Ok(None) => repository
                .get_snapshots(&request.ids)?
                .into_iter()
                .map(|snap| (snap.id, is_locked(&snap)))
                .collect(),
            Err(short) => return Err(Failure::app(format!("No suitable id found for `{short}`"))),
        };

        let mut skipped = 0u32;
        let ids: Vec<SnapshotId> = resolved
            .into_iter()
            .filter_map(|(id, locked)| {
                if locked {
                    skipped += 1;
                    None
                } else {
                    Some(id)
                }
            })
            .collect();

        if !ids.is_empty() {
            repository.delete_snapshots(&ids)?;
            patch_snapshot_cache(&ids, Vec::new());
        }
        Ok(skipped)
    })();

    // 删除期间若有 listSnapshots 把旧索引缓存进来，收尾再清一次；
    // 快照缓存不清：失败通常只是 id 已不存在，清掉会让后续操作重读全量列表。
    invalidate_indexed_repo();
    outcome
}

// ==================== 清理孤儿图标 ====================

#[derive(Serialize)]
struct CleanupResponse {
    ok: bool,
    removed: u32,
    #[serde(flatten)]
    err: WireError,
}

/// 删掉「备份已经清空、但 `包名:icon` 还留着」的图标快照。
///
/// 图标快照不属于任何一次备份（它没有时间戳分组），所以按备份删的时候碰不到它；
/// 应用的所有备份都删光之后，这个图标就变成了仓库里的垃圾，需要单独回收。
fn clean_orphan_icons() -> Result<u32, Failure> {
    // 整理仓库的第一步：先把可能还在跑的估算取消掉（估算自己开着仓库读索引 / 快照树）
    PRUNE_GENERATION.fetch_add(1, Ordering::SeqCst);
    let _gate = enter_write_gate();

    // 和 prune 同属「整理仓库」，按重档给预算；快照列表直接用内存缓存
    let snapshots = load_all_snapshots()?;

    // 包名 -> 是否还有真实备份（非 icon）
    let mut has_backup: std::collections::BTreeMap<&str, bool> =
        std::collections::BTreeMap::new();
    // 包名 -> 图标快照
    let mut icons: std::collections::BTreeMap<&str, Vec<&CachedSnapshot>> =
        std::collections::BTreeMap::new();

    for snapshot in snapshots.iter() {
        let Some((package, kind)) = snapshot.label.rsplit_once(':') else {
            continue;
        };
        if package.is_empty() {
            continue;
        }

        if kind == "icon" {
            icons.entry(package).or_default().push(snapshot);
        } else {
            has_backup.insert(package, true);
        }
    }

    let orphan_ids = icons
        .into_iter()
        .filter(|(package, _)| !has_backup.get(package).copied().unwrap_or(false))
        .flat_map(|(_, group)| group.into_iter().map(|snapshot| snapshot.id))
        .collect::<Vec<_>>();

    if orphan_ids.is_empty() {
        return Ok(0);
    }

    let removed = orphan_ids.len() as u32;
    bump_snapshot_generation();
    let repository = open_repo_cached()?;
    if let Err(error) = repository.delete_snapshots(&orphan_ids) {
        invalidate_snapshot_cache();
        return Err(error.into());
    }

    invalidate_indexed_repo();
    // 只摘掉删掉的图标条目
    patch_snapshot_cache(&orphan_ids, Vec::new());
    Ok(removed)
}

/// `RusticServer.nativeCleanOrphanIcons(buffer: ByteBuffer): Int`
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeCleanOrphanIcons<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        match clean_orphan_icons() {
            Ok(removed) => {
                write_json(ptr, capacity, &CleanupResponse {
                    ok: true,
                    removed,
                    err: WireError::none(),
                });
                0
            }
            Err(failure) => {
                write_json(ptr, capacity, &CleanupResponse {
                    ok: false,
                    removed: 0,
                    err: failure.into(),
                });
                1
            }
        }
    })
}

/// `RusticServer.nativePrune(buffer: ByteBuffer): Int`
///
/// 删除快照后回收空间：rustic 删快照只是删引用，数据要 prune 才真正释放。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativePrune<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| respond(ptr, capacity, prune_repo()))
}

/// 整理仓库的固定参数。
///
/// 只有「整理仓库」一个入口，统一做彻底清理：所有半空的包都重新打包，
/// 直接拷贝 blob（不重新加密压缩），比默认 repack 快很多。
fn prune_options() -> PruneOptions {
    let mut options = PruneOptions::default();
    // 立刻回收：不标记等待，也不保留 23 小时。
    options.instant_delete = true;
    options.keep_marked = jiff::Span::new();
    options.fast_repack = true;
    options.max_repack = LimitOption::Unlimited;
    options.max_unused = LimitOption::Percentage(0);
    options
}

fn prune_repo() -> Result<(), Failure> {
    // 先取消可能还在跑的估算（正常情况下 clean_orphan_icons 已经取消过一次，这里兜底）
    PRUNE_GENERATION.fetch_add(1, Ordering::SeqCst);
    // 上传计数归零
    PRUNE_UPLOADED.store(0, Ordering::SeqCst);
    let _gate = enter_write_gate();

    // 整理会重写 pack 和索引，缓存必须作废
    invalidate_indexed_repo();
    invalidate_backup_repo();
    invalidate_snapshot_cache();

    // 自己开一份仓库，不走 OPEN_INDEXED：入口刚清过缓存，命中必然 miss，开完就丢；
    // 且 prune_plan 自己会重读索引，to_indexed() 那遍索引白读（远程 ~1.6s），
    // 还会占着缓存槽的串行锁，和恢复 / 预热 / 估算互相等。
    let config = repo_config()?;
    let repository = open_prune_repo(&config)?;

    let options = prune_options();

    let plan = repository
        .prune_plan(&options)?;

    let result = repository
        .prune(&options, plan)
        .map_err(|e| describe_error(&e));

    // 整理重写了 pack 和索引，收尾再失效一次
    invalidate_indexed_repo();
    invalidate_backup_repo();
    invalidate_snapshot_cache();
    result
}

/// 只算不删：估算这次整理能回收多少字节。
///
/// 算法：整包删除的字节 + 重打包时被丢弃的未使用字节 + 无引用的包文件。
///
/// 自己开一份仓库（不走 `OPEN_INDEXED` 缓存），有三个原因：
/// - 整理一开始要能取消它：后端包了 [CancelBackend]，共用缓存的仓库就分不清哪笔读写是估算的；
/// - 不占缓存槽的串行锁，点「开始整理」不会被估算正在做的读索引卡住；
/// - `prune_plan` 本来就自己重新读一遍索引，不需要 `to_indexed()`。
fn prune_estimate() -> Result<u64, Failure> {
    let generation = PRUNE_GENERATION.load(Ordering::SeqCst);
    let config = repo_config()?;
    let repository = open_repo(&config, Budget::Bulk, Some(generation))?;

    let options = prune_options();
    let plan = repository
        .prune_plan(&options)?;

    let stats = &plan.stats;
    let blobs = stats.size_sum();

    Ok(stats.size_to_delete.remove
        + blobs.remove
        + blobs.repackrm
        + stats.size_unref)
}

#[derive(Serialize)]
struct EstimateResponse {
    ok: bool,
    bytes: u64,
    #[serde(flatten)]
    err: WireError,
}

fn write_estimate(ptr: *mut u8, capacity: usize, result: Result<u64, Failure>) {
    let response = match result {
        Ok(bytes) => EstimateResponse {
            ok: true,
            bytes,
            err: WireError::none(),
        },
        Err(failure) => EstimateResponse {
            ok: false,
            bytes: 0,
            err: failure.into(),
        },
    };
    write_json(ptr, capacity, &response);
}

/// `RusticServer.nativePruneEstimate(buffer: ByteBuffer): Int`
///
/// 只算不删，返回 `{"ok":true,"bytes":可回收字节数}`。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativePruneEstimate<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        match prune_estimate() {
            Ok(bytes) => {
                write_estimate(ptr, capacity, Ok(bytes));
                0
            }
            Err(message) => {
                write_estimate(ptr, capacity, Err(message));
                1
            }
        }
    })
}

/// `RusticServer.nativeWarmRepo(buffer: ByteBuffer): Int`
///
/// 请求体被忽略（复用同一套帧协议，省一个不传参的 JNI 分支）。只做一件事：把仓库的
/// 索引读进内存，让后面那次恢复不用再付这 1.6 秒。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeWarmRepo<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| respond(ptr, capacity, warm_indexed_repo()))
}

/// `RusticServer.nativeRestore(buffer: ByteBuffer): Int`
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeRestore<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        handle_json_request(ptr, capacity, |request: &RestoreRequest| {
            // 进度端由 root 侧 Kotlin 在整笔恢复开始前安装（nativeSetProgress），
            // 恢复的步骤状态也由它编排（权限 / 系统数据不是 rustic 干的）
            set_current_stage("");
            restore_snapshots(request)
        })
    })
}

/// 快照 id → 根 tree 的 blob id。
///
/// 快照文件是内容寻址的、写完不再变，所以按 id 缓存永不失效 —— 不需要过期，也不需要
/// 按仓库分片（id 全局唯一）。
///
/// 取快照元数据是一次单文件网络读（实测 ~500 ms），而恢复一个应用按 kind 分好几次
/// 进来，每次都重读就等于把同一个往返付五遍。第一笔把**全部** id 一起读进来（并行），
/// 后面全命中。
static SNAPSHOT_TREES: Mutex<BTreeMap<String, TreeId>> = Mutex::new(BTreeMap::new());

/// 把 `ids` 里还没缓存的快照一次读完，写进 [SNAPSHOT_TREES]。
///
/// **纯优化，不许把恢复搞挂**：读不到（前缀写法 / 刚被删 / 一时连不上）只记日志就返回，
/// 真失败留给 [snapshot_tree] 按 item 报 —— 报「恢复 xxx 失败」，而不是整笔死在预热上。
fn resolve_trees<S: rustic_core::IndexedFull + Sync>(repository: &Repository<S>, ids: &[String]) {
    let missing: Vec<&str> = {
        let cache = SNAPSHOT_TREES.lock().unwrap_or_else(|e| e.into_inner());
        ids.iter()
            .filter(|id| !cache.contains_key(*id))
            .map(|id| id.as_str())
            .collect()
    };
    if missing.is_empty() {
        return;
    }

    let started = Instant::now();
    let snapshots = match repository.get_snapshots(&missing) {
        Ok(snapshots) => snapshots,
        Err(error) => {
            rust_log(
                3,
                &format!(
                    "批量取快照元数据失败（{} 个 id），退回逐个取：{}",
                    missing.len(),
                    describe_error(&error).message
                ),
            );
            return;
        }
    };

    let mut cache = SNAPSHOT_TREES.lock().unwrap_or_else(|e| e.into_inner());
    for snapshot in snapshots {
        // 键用 `to_string()`，和 SnapshotInfo.id 的写法保持一致 —— 请求里的 id 就是它
        cache.insert(snapshot.id.to_string(), snapshot.tree);
    }
    rust_log(
        4,
        &format!(
            "批量取快照：{} 个 id / {}ms",
            missing.len(),
            started.elapsed().as_millis()
        ),
    );
}

/// 取一个快照的根 tree：先查缓存，查不到才走网络。
fn snapshot_tree<S: rustic_core::IndexedFull + Sync>(
    repository: &Repository<S>,
    id: &str,
) -> Result<TreeId, Failure> {
    if let Some(tree) = SNAPSHOT_TREES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(id)
    {
        return Ok(*tree);
    }

    let snapshot = repository
        .get_snapshots(&[id])?
        .into_iter()
        .next()
        .ok_or_else(|| Failure::app(format!("备份里没有这个快照：{id}")))?;

    SNAPSHOT_TREES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(snapshot.id.to_string(), snapshot.tree);
    Ok(snapshot.tree)
}

fn restore_snapshots(request: &RestoreRequest) -> Result<(), Failure> {
    let started = std::time::Instant::now();
    // 恢复只读仓库，但它要读的包可能正被整理仓库删掉，所以和写操作互斥
    let _gate = enter_write_gate();
    let gate_ms = started.elapsed().as_millis();

    if request.items.is_empty() {
        return Ok(());
    }

    // 恢复一个应用会分 5 次进来（apk / user / user_de / data / permissions），
    // 走缓存，免得每次都重开仓库 + 读索引。
    let repository = open_indexed_repo_cached()?;
    let open_ms = started.elapsed().as_millis();

    // 前置开销落在 [restore_snapshot] 的计时窗口**外面**，混进总耗时就是个黑洞
    rust_log(
        4,
        &format!(
            "恢复前置：等闸门 {gate_ms}ms / 开仓库（含读索引）{}ms",
            open_ms - gate_ms
        ),
    );

    if !request.siblings.is_empty() {
        resolve_trees(repository.as_ref(), &request.siblings);
    }

    for item in &request.items {
        let item_at = std::time::Instant::now();
        let tree = snapshot_tree(repository.as_ref(), &item.id)?;
        // 只有批量预热没覆盖到（没传 siblings，或那个 id 读失败）才真的走网络
        let snap_ms = item_at.elapsed().as_millis();

        // 字节进度的 stage 由调用方指定：恢复是逐个快照调进来的，
        // Rust 侧只认 id，不知道这是 apk 还是 data
        set_current_stage(&item.stage);
        let bytes = BytesProgress::default();

        let outcome = restore_snapshot(
            repository.as_ref(),
            tree,
            std::path::Path::new(&item.dest),
            item.delete,
            &bytes,
        );
        let all_ms = item_at.elapsed().as_millis();
        rust_log(
            4,
            &format!(
                "恢复 item {}：取快照 {snap_ms}ms / 解包 {}ms",
                item.stage,
                all_ms - snap_ms
            ),
        );
        outcome.map_err(|e| e.context(format!("恢复 {} 失败：", item.id)))?;
    }

    Ok(())
}

/// 恢复时同时写文件的线程数。
///
/// 小文件只有一块，所以这个数**就是网络并发**：每路同时只发一个窗口请求（同窗口的
/// 其它线程在条件变量上等）。1 MiB 窗口时代实测 32 路 → 22.7 MB/s、64 路 → 19.2 MB/s，
/// 加并发只会互相挤；4 MiB 窗口下 16 路就够吃满链路，24 路实测有效并发只有 8.6~9.8，
/// 取 12 仍有富余。
const RESTORE_THREADS: usize = 12;

/// 预取线程数。
///
/// **注意这个数不是「并发」，是「领先量的一部分」**：每个预取线程手里握着一个正在飞的
/// 窗口，所以预取实际领先 = [RESTORE_PREFETCH] + [PREFETCH_LEAD]。之前按 `PREFETCH_LEAD`
/// 当领先量算，12 + 8 实际是 20，加上消费前沿 21 个共 41 个窗口，超出 40 个的预算 ——
/// 缓存一超就丢最老的，而最老的正是预取刚拉进来还没人用的，消费线程走到那里只能再下一次。
/// 所以这个数必须小：4 + 4 = 8，和前沿 11 个加起来 19，对 64 个的预算绰绰有余。
const RESTORE_PREFETCH: usize = 4;

/// 预取在「已拉进来但还没被用」之上最多再领先多少个窗口。
///
/// 见 [RESTORE_PREFETCH]：实际领先 = 线程数 + 这个数。别单独拿它当领先量。
const PREFETCH_LEAD: usize = 4;

/// 单个文件内部最多同时要几个块。
///
/// 这是**上限**，不是预算 —— 真正的预算见 [RESTORE_BLOBS_GLOBAL]。
/// 同一个 QQ apk（368.6 MB）实测在飞 4 / 8 / 16 个约 10 / 20 / 25～40 MB/s；
/// 再加会被云盘限速、内存也按「在飞数 × blob」涨，所以单文件停在 16。
const RESTORE_BLOBS_PER_FILE: usize = 16;

/// 全局同时在飞的 blob 请求数 —— 恢复唯一的并发预算。
///
/// 两层并发会**相乘**：16 个文件 × 每文件 16 块 = 256 个在飞。微信 user
/// （24212 文件 / 25775 块）实测在这个量级掉到几十 KB/s～1 MB/s，收到 64 之后回到 20 MB/s。
/// 所以真正要管的是这个总数：文件多时每个文件少要几个（见 [blob_batch_size]），
/// 文件少时（APK 这种单文件快照）一个文件就能用满 16 个。
const RESTORE_BLOBS_GLOBAL: usize = 64;

/// 全局在飞 blob 的闸门。
///
/// 只管「同时在读几个块」，没有别的语义。放在 [read_blob] 里而不是调用方，
/// 是因为它是唯一一处真正发起读请求的地方 —— 以后再加新的读取路径也自动受约束。
static RESTORE_BLOB_GATE: BlobGate = BlobGate::new(RESTORE_BLOBS_GLOBAL);

/// 计数信号量。std 的 `Semaphore` 还没稳定，这里只要二十行。
struct BlobGate {
    free: Mutex<usize>,
    ready: Condvar,
}

impl BlobGate {
    const fn new(permits: usize) -> Self {
        Self {
            free: Mutex::new(permits),
            ready: Condvar::new(),
        }
    }

    fn acquire(&self) -> BlobPermit<'_> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            free = self.ready.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= 1;
        BlobPermit(self)
    }
}

struct BlobPermit<'a>(&'a BlobGate);

impl Drop for BlobPermit<'_> {
    fn drop(&mut self) {
        let mut free = self.0.free.lock().unwrap_or_else(|e| e.into_inner());
        *free += 1;
        self.0.ready.notify_one();
    }
}

/// 每个文件内部同时要几个块：把全局预算按「同时有几个文件在跑」摊下去。
///
/// 单文件快照（APK）摊到 16 个上限，能占满带宽；4 万个小文件的快照摊到 4 个，
/// 16 个文件 × 4 = 64，正好顶到全局预算，不会再多起线程去抢闸门。
fn blob_batch_size(file_count: usize) -> usize {
    let active = file_count.min(restore_threads()).max(1);
    (RESTORE_BLOBS_GLOBAL / active).clamp(1, RESTORE_BLOBS_PER_FILE)
}

/// 恢复线程降到的 nice 值：让前台（安装、滚动）优先拿到 CPU / IO。
const RESTORE_NICE: i32 = 10;

/// 把当前线程降为后台优先级（每个线程只设一次）。
fn lower_thread_priority_once() {
    use std::cell::Cell;

    thread_local! {
        static DONE: Cell<bool> = const { Cell::new(false) };
    }

    DONE.with(|done| {
        if done.get() {
            return;
        }
        // Linux 上 nice 是按线程算的，who=0 就是当前线程
        #[cfg(unix)]
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, RESTORE_NICE);
        }
        done.set(true);
    });
}

/// 恢复线程数：8 核跑满 24，小核机器按三倍核心数收，最少留 4。
///
/// 4 MiB 窗口下 16 路已经能把这时的链路吃满，24 是留一点余量（窗口未命中、写盘抖动）。
fn restore_threads() -> usize {
    let cores = std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(2);
    RESTORE_THREADS.min(cores * 3).max(4)
}

/// 把单个文件按块读出并写入目标路径。
///
/// 刻意不用 `Repository::read_file_at`：读接口只能整块取，按固定长度切段会让跨段边界的块
/// 被前后各下一次（1 MiB 段长实测多下 1.5 倍字节）。直接按 `node.content` 的块清单读，一块只读一次。
/// 等数据块的累计耗时 / 落盘的累计耗时（各线程相加，不是墙钟）。
///
/// 两个数一比就知道这一段是被网络卡住还是被本地文件系统卡住 —— 光看总时长分不出来，
/// 而这两种情况该动的地方完全不同。
static RESTORE_BLOB_NANOS: AtomicU64 = AtomicU64::new(0);
static RESTORE_FILE_NANOS: AtomicU64 = AtomicU64::new(0);

/// 每一路恢复线程的账：处理了几个文件、第一个和最后一个各在第几毫秒。
///
/// 24 路相加看不出「有几个线程在空转」—— 一个线程从头到尾没分到活，和 24 个线程
/// 一起等同一个窗口，加起来是同一个数。按 `rayon::current_thread_index()` 摊开才
/// 能分清是分片不均（前几路几千、后几路几百）还是有长尾（大家都干到一半就没活了）。
///
/// 只在排查时看，正常不占什么：一次 fetch_add + 两次 store。
struct RestoreSlot {
    items: AtomicU64,
    first_ms: AtomicU64,
    last_ms: AtomicU64,
}

impl RestoreSlot {
    const fn new() -> Self {
        Self {
            items: AtomicU64::new(0),
            // 0 是合法时刻，用 MAX 当「还没干活」
            first_ms: AtomicU64::new(u64::MAX),
            last_ms: AtomicU64::new(0),
        }
    }
}

/// 上限按 [restore_threads] 的收口（`cores * 3`）给足，超出的线程折叠到前几格。
static RESTORE_SLOTS: [RestoreSlot; 64] = [const { RestoreSlot::new() }; 64];

fn reset_restore_slots() {
    for slot in &RESTORE_SLOTS {
        slot.items.store(0, Ordering::Relaxed);
        slot.first_ms.store(u64::MAX, Ordering::Relaxed);
        slot.last_ms.store(0, Ordering::Relaxed);
    }
}

/// 每路线程的处理数 / 首末时刻。`wall_ms` 是墙钟，用来换算成「第几秒」。
fn log_restore_slots(wall_ms: u128) {    let mut items = Vec::new();
    let mut tails = Vec::new();
    for slot in &RESTORE_SLOTS {
        let count = slot.items.load(Ordering::Relaxed);
        if count == 0 {
            continue;
        }
        items.push(count.to_string());
        tails.push(format!(
            "{:.1}",
            slot.last_ms.load(Ordering::Relaxed) as f64 / 1000.0
        ));
    }
    let busy = items.len();
    rust_log(
        4,
        &format!(
            "恢复分片：{busy} 路真的分到活 / 墙钟 {:.1}s\n  各路线程处理数：{}\n  各路末件时刻：{}",
            wall_ms as f64 / 1000.0,
            items.join(" "),
            tails.join(" ")
        ),
    );
}

/// 把 [WINDOW_TRACE] 画成一条并发曲线：每 500ms 一格，格内「在飞请求数 × 毫秒」
/// 除以 500ms 就是这一格的平均并发。
fn log_window_trace(origin_ms: u64, wall_ms: u128) {
    let Ok(trace) = WINDOW_TRACE.lock().map(|trace| trace.clone()) else {
        return;
    };
    if trace.is_empty() {
        return;
    }
    const BUCKET: u64 = 500;
    let buckets = (wall_ms as u64 / BUCKET).max(1);
    let mut profile = Vec::with_capacity(buckets as usize);
    for at in 0..buckets {
        let (lo, hi) = (at * BUCKET, at * BUCKET + BUCKET);
        let busy: u64 = trace
            .iter()
            .map(|(start, spent)| {
                let begin = start.saturating_sub(origin_ms);
                let end = begin + u64::from(*spent);
                end.min(hi).saturating_sub(begin.max(lo))
            })
            .sum();
        profile.push(format!("{:.1}", busy as f64 / BUCKET as f64));
    }
    let mut spent: Vec<u32> = trace.iter().map(|(_, ms)| *ms).collect();
    spent.sort_unstable();
    rust_log(
        4,
        &format!(
            "恢复并发曲线（每 500ms 的在飞请求数）：{}\n  单次请求 p50 {}ms / p90 {}ms / max {}ms",
            profile.join(" "),
            spent[spent.len() / 2],
            spent[spent.len() * 9 / 10],
            spent[spent.len() - 1]
        ),
    );
}

fn restore_file<S: rustic_core::IndexedFull + Sync>(
    repository: &Repository<S>,
    node: &rustic_core::repofile::Node,
    target: &std::path::Path,
    blobs_per_file: usize,
) -> Result<(), Failure> {
    use std::io::Write;

    lower_thread_priority_once();
    let started = Instant::now();
    let mut blob_nanos = 0u64;

    // 上一轮可能留下同名目录 / 软链：直接 File::create 会 EISDIR，或者写穿到链接指向的文件
    remove_existing(target);

    let mut file =
        std::fs::File::create(target).map_err(|e| format!("{}: {e}", target.display()))?;

    // content 是 None 的节点（空文件、目录、软链）没有内容可写，建出空文件就够了
    let content = node.content.as_deref().unwrap_or(&[]);
    for batch in content.chunks(blobs_per_file) {
        // 批内并行取、批间按序写：写是顺序的，既不用 pwrite 也不用管落盘顺序
        let fetching = Instant::now();
        let blobs = fetch_blobs(repository, batch)?;
        blob_nanos += fetching.elapsed().as_nanos() as u64;
        for blob in blobs {
            file.write_all(&blob)
                .map_err(|e| format!("{}: {e}", target.display()))?;
        }
    }

    file.flush()
        .map_err(|e| format!("{}: {e}", target.display()))?;

    // 长度必须和快照里记的一致：短了说明有块没取到，宁可当场报错也别留个错位的文件
    // 让用户以为恢复成功（这种文件可能几个月后才被发现）。
    let written = file.metadata().map(|m| m.len()).unwrap_or(0);
    if written != node.meta.size {
        return Err(format!(
            "{}: 大小不符（写入 {written} 字节，快照记的是 {} 字节）",
            target.display(),
            node.meta.size
        )
        .into());
    }
    // 权限和时间都在已打开的 fd 上设：路径版要重新走一遍路径解析，还得再 open 一次，
    // 4.4 万文件时全是白花的（实测这一笔里小文件开销是唯一大头）。
    finish_file_meta(&file, node);
    drop(file);

    // 账分两笔：`blob_nanos` 是这块数据等网络的时间，剩下全算落盘（建文件 / 写 / chmod /
    // utimensat / close）。失败路径直接 `?` 出去，少记一笔 —— 这一行只看正常路径。
    let wall = started.elapsed().as_nanos() as u64;
    RESTORE_BLOB_NANOS.fetch_add(blob_nanos, Ordering::Relaxed);
    RESTORE_FILE_NANOS.fetch_add(wall.saturating_sub(blob_nanos), Ordering::Relaxed);

    Ok(())
}

/// 在已打开的 fd 上还原权限和时间。
///
/// 顺序有讲究：必须在内容写完、长度校验通过之后再设，写盘会改动 mtime。
#[cfg(unix)]
fn finish_file_meta(file: &std::fs::File, node: &rustic_core::repofile::Node) {
    use std::os::unix::fs::PermissionsExt;

    // 有些应用数据必须是 0600
    if let Some(mode) = node.meta.mode {
        let _ = file.set_permissions(std::fs::Permissions::from_mode(mode & 0o7777));
    }

    // 不写回去的话恢复出来的文件全是「刚刚」
    if let Some(mtime) = node.meta.mtime {
        if let Ok(secs) = u64::try_from(mtime.as_second()) {
            let time = std::time::UNIX_EPOCH
                + std::time::Duration::new(secs, mtime.subsec_nanosecond().max(0) as u32);
            let times = std::fs::FileTimes::new()
                .set_modified(time)
                .set_accessed(time);
            let _ = file.set_times(times);
        }
    }
}

#[cfg(not(unix))]
fn finish_file_meta(_file: &std::fs::File, _node: &rustic_core::repofile::Node) {}

/// 取一批块，返回顺序与传入的块清单一致。
///
/// 只有一块就在当前线程读：应用数据里绝大多数文件只有一块，为它起线程比读本身还贵。
fn fetch_blobs<S: rustic_core::IndexedFull + Sync>(
    repository: &Repository<S>,
    ids: &[rustic_core::DataId],
) -> Result<Vec<Bytes>, Failure> {
    if let [only] = ids {
        return Ok(vec![read_blob(repository, only)?]);
    }

    std::thread::scope(|scope| {
        let handles: Vec<_> = ids
            .iter()
            .map(|id| {
                scope.spawn(move || {
                    lower_thread_priority_once();
                    read_blob(repository, id)
                })
            })
            .collect();

        let mut blobs = Vec::with_capacity(handles.len());
        let mut failure: Option<Failure> = None;
        for handle in handles {
            match handle.join() {
                Ok(Ok(blob)) => blobs.push(blob),
                Ok(Err(error)) => {
                    failure.get_or_insert(error);
                }
                Err(_) => {
                    failure.get_or_insert_with(|| Failure::app("恢复线程异常退出"));
                }
            }
        }
        // 有一块没取到就是缺的，绝不能拿去写盘：短一块会让后面所有内容整体错位
        failure.map_or(Ok(blobs), Err)
    })
}

/// 读一整块数据（解压后的原始字节）。
fn read_blob<S: rustic_core::IndexedFull + Sync>(
    repository: &Repository<S>,
    id: &rustic_core::DataId,
) -> Result<Bytes, Failure> {
    // 闸门一直握到读完：解密和解压也算在飞里，它们同样吃 CPU 和内存。
    // 整个恢复只有这一个地方真正发起读请求，所以这里是唯一需要卡的口子。
    let _permit = RESTORE_BLOB_GATE.acquire();
    Ok(repository.get_blob_cached(
        &rustic_core::BlobId::from(*id),
        rustic_core::repofile::BlobType::Data,
    )?)
}

/// 一遍遍历索引得到的全部先验知识。
struct PackLayout {
    /// 每个包「这一笔最多读到哪」（窗口必须收窄到包尾）
    ends: BTreeMap<Id, u32>,
    /// 每个文件的第一个数据块落在哪个窗口（给 [window_order] 排序用）
    windows_of: Vec<Option<(Id, u32)>>,
    /// 每个文件的**全部**数据块所在的窗口（给 [window_plan] 排清单用）。
    ///
    /// 不能只记第一块：Termux 这类应用里大量文件内容重复，dedup 会把第二块挪到包里
    /// 任意远处。实测 145 个不同窗口里有 46 个不是任何文件第一块所在的窗口 ——
    /// 清单漏了它们，预取就走不到，只能等消费线程按需去要，那 18 次请求串在最后
    /// 3.5 秒里（主体 6.0 秒就干完了）。
    windows_all: Vec<Vec<(Id, u32)>>,
}

/// 按索引算三件事：每个包「这一笔最多读到哪」、每个文件的数据落在哪个包、
/// 这一笔一共要读哪些窗口。
///
/// 包尾：窗口读必须收窄到包尾，底层 `read_partial` 是 `read_exact`，长度越过文件末尾
/// **报错**而不是短读。这个值以前靠 `list_with_size(FileType::Pack)` 问仓库
/// （递归列 254 个包目录，实测顺序 8.1 s、冷的时候几十秒），而它只是优化 ——
/// 那一次请求超时就会把整笔恢复判成断连。
///
/// 现在改从索引算：遍历时已经拿到每个文件的数据块清单，索引里每个块都记着
/// 「在哪个包、包内偏移、长度」，同一个包里最大的「偏移 + 长度」就是能读到的末尾。
/// 索引本来就在内存里（恢复靠它定位块），所以这一趟只花几毫秒，且一次请求都不发。
///
/// 算出来的值可能比真实包尾**小** —— 包里可能还有别的快照的块，那些不在这一批文件里。
/// 小是安全的：窗口短一点，多付一次请求；大了才会把一条本来能成功的读变成越界错误。
///
/// 归包（第二项）是给 [pack_order] 用的，窗口清单（第三项）是给预取用的，
/// 同一趟遍历顺手记下，不另扫一遍。
fn pack_layout<S: rustic_core::IndexedFull>(
    repository: &Repository<S>,
    files: &[(std::path::PathBuf, rustic_core::repofile::Node)],
) -> PackLayout {
    let mut ends: BTreeMap<Id, u32> = BTreeMap::new();
    let mut windows_of: Vec<Option<(Id, u32)>> = Vec::with_capacity(files.len());
    let mut windows_all: Vec<Vec<(Id, u32)>> = Vec::with_capacity(files.len());
    for (_, node) in files {
        let mut window = None;
        let mut every: Vec<(Id, u32)> = Vec::new();
        if let Some(content) = node.content.as_deref() {
            for blob in content {
                // 索引里查不到就跳过：少一个包的贡献只是少一段窗口，不能让整笔恢复失败
                let Ok(entry) = repository.get_index_entry(blob) else {
                    continue;
                };
                let id = entry.pack.into_inner();
                let offset = entry.location.offset;
                let at = (id, offset - offset % DATA_WINDOW);
                window.get_or_insert(at);
                // 同一文件连续几块通常落在同一窗口，只留变化点
                if every.last() != Some(&at) {
                    every.push(at);
                }
                let end = offset.saturating_add(entry.location.length);
                let slot = ends.entry(id).or_insert(0);
                if end > *slot {
                    *slot = end;
                }
            }
        }
        windows_of.push(window);
        windows_all.push(every);
    }
    PackLayout {
        ends,
        windows_of,
        windows_all,
    }
}

/// 预取清单：按 [window_order] 给出的消费顺序走一遍，每个窗口只留第一次出现的位置。
///
/// 清单必须**覆盖每一个窗口**，而且排在「第一次需要它的那个文件」的位置上。
///
/// 以前按包轮转排（A1 B1 C1 … A2 B2 …），想当然地以为 24 路是同时在 19 个包上推进的；
/// 实际是 rayon 从头到尾顺序发活，消费前沿是一条顺序扫过去的线。轮转清单于是永远落后于
/// 前沿，读的全是消费线程早就读过、已经被淘汰的窗口 —— 实测 145 个窗口发出 291 次请求。
///
/// 也不能只记每个文件的**第一块**：dedup 会把重复内容的块挪到包里任意远处，实测 145 个
/// 窗口里有 46 个不是任何文件第一块所在的窗口，清单漏了它们，预取就走不到，只能等消费
/// 线程按需去要 —— 那 18 次请求串在最后 3.5 秒里，主体 6.0 秒就干完了。
fn window_plan(seq: &[usize], windows_all: &[Vec<(Id, u32)>]) -> Vec<(Id, u32)> {
    let mut seen: BTreeSet<(Id, u32)> = BTreeSet::new();
    let mut plan: Vec<(Id, u32)> = Vec::new();
    for index in seq {
        for window in &windows_all[*index] {
            // 一个 4 MiB 窗口里能装几百个块，连续几百个文件都要同一个窗口
            if seen.insert(*window) {
                plan.push(*window);
            }
        }
    }
    plan
}

/// 文件按「第一个数据块落在哪个窗口」排序，返回下标序列。
///
/// 排序键必须是**窗口**，不是包：包内是路径顺序，和包内偏移毫无关系，同一个 4 MiB
/// 窗口会在序列里出现四五次，每次都隔着别的窗口。预算（[DATA_WINDOW_BUDGET] /
/// [DATA_WINDOW] = 64 个）装不下整笔的 145 个，于是来回淘汰、回头重读 —— 重读全挤在
/// 最后几秒，拖出一条长尾（1 MiB 时代实测：216 次请求里 71 次是重读）。
///
/// 按窗口排之后同一窗口的文件连成一段，整笔对窗口的访问是**单调扫描**：每个窗口只打开
/// 一次、只发一次请求，缓存里永远不会出现「读过的又被淘汰」。
///
/// 顺序上唯一有语义的是硬链接（同一 inode 只写第一份）—— 那个主份在遍历时就定好了，
/// 和这里的排序无关；目录的 mode/mtime 也是遍历结束后统一补的，不依赖文件顺序。
fn window_order(windows_of: &[Option<(Id, u32)>]) -> Vec<usize> {
    let mut seq: Vec<usize> = (0..windows_of.len()).collect();
    // 稳定排序：同一个窗口内保持遍历顺序。
    // 没有内容的文件（空文件 / 软链 / 目录）是 None，排在前面，它们不读数据，放哪都一样。
    seq.sort_by_key(|index| windows_of[*index]);
    seq
}

/// 一个 rayon 分片最多装多少个文件。
///
/// 分片太粗会拖出一条单线程长尾：rayon 默认按线程数（24）切，一片 1400 个文件，
/// 谁拿到最后一片谁就独自跑到底。实测 24 路里 11 路在 7.6 s 就干完了，剩下一路
/// 独自跑到 13.3 s —— 那 5.7 s 里只有一个请求在飞（187 次请求有 13 次落在这一段），
/// 整笔恢复被它一个人拖住。前 7.6 s 的吞吐是 71 MB/s，已经贴着云盘上限了，
/// 所以那 5.7 s 是纯浪费。
///
/// 也不能太大。消费顺序按窗口排（[window_order]）之后 24 路是挨着往前走的，同时能摊开
/// 几个窗口由分片宽度决定，而摊开的窗口数就是并发上限，也直接决定占多少内存。
///
/// 128 个文件约 1.7 MiB，24 路摊开 11 个窗口 = 44 MiB，和「预取 8 个」凑成 19 个窗口，
/// 对 64 个的预算留了 45 个余量 —— 实测淘汰正好等于理论最小值，一次多余重读都没有。
///
/// **别按「分片越大并发越高」去调**：实测把这里从 128 提到 256（前沿 11 → 21 个窗口），
/// 并发峰值从 16.3 涨到 20.7，聚合吞吐反而从 62 掉到 58 MB/s（单次请求 477 → 556 ms），
/// 数据段 9.0 → 10.1 s。这条链路的吞吐钉在 58~71，加并发只会拉长单次请求。
const RESTORE_CHUNK: usize = 128;

/// 把时间写回文件 / 目录。
fn restore_mtime(path: &std::path::Path, secs: i64, nanos: u32) {
    let Ok(secs) = u64::try_from(secs) else { return };
    let time = std::time::UNIX_EPOCH + std::time::Duration::new(secs, nanos);
    let Ok(handle) = std::fs::File::open(path) else { return };
    let times = std::fs::FileTimes::new()
        .set_modified(time)
        .set_accessed(time);
    let _ = handle.set_times(times);
}

/// 把快照里的相对路径安全地拼到恢复目标目录下。
///
/// 快照里的节点名是**仓库内容**，不能当可信输入：一个被篡改或损坏的仓库里放一个
/// 名为 `..` 的节点，`dest.join("..")` 就跑到目标目录外面去了。`:root` 是 uid 0，
/// 出界等于任意位置写文件，而且 [restore_file] 第一步是 [remove_existing] —— 先删再写。
///
/// 上游 0.14.0 在 `LocalDestination::path()` 里补了同样的逐组件校验（拒绝 RootDir /
/// ParentDir / Prefix）；本项目自己实现了恢复循环、没走那个类型，所以这里得自己挡。
fn join_inside_dest(
    dest: &std::path::Path,
    rel: &std::path::Path,
) -> Result<std::path::PathBuf, Failure> {
    use std::path::Component;

    let mut target = dest.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) => target.push(part),
            // 快照路径理论上不会出现 `.`，出现了也不算越界，直接跳过
            Component::CurDir => {}
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => {
                return Err(format!(
                    "快照里的路径不合法（越出恢复目标）：{}",
                    rel.display()
                )
                .into());
            }
        }
    }
    Ok(target)
}

/// 把快照内容展开到 dest（快照里的路径都是相对路径）。
///
/// 只吃 `tree` 而不是整个 `SnapshotFile`：恢复真正用到的只有根 tree 的 blob id，
/// 而元数据（label / time / tags）已经在调用方手里了。这样「取快照」这一步就能被
/// [SNAPSHOT_TREES] 缓存掉，不必为了一个 id 去读一整个快照文件。
fn restore_snapshot<S: rustic_core::IndexedFull + Sync>(
    repository: &Repository<S>,
    tree: TreeId,
    dest: &std::path::Path,
    delete: bool,
    bytes: &BytesProgress,
) -> Result<(), Failure> {
    let phase = std::time::Instant::now();

    let mut written: std::collections::HashSet<std::path::PathBuf> =
        std::collections::HashSet::new();
    // 目录权限最后再设：先设成只读的话，后面的文件就写不进去了
    let mut dir_modes: Vec<(std::path::PathBuf, u32)> = Vec::new();
    // 目录的修改时间要等所有文件写完再设（写文件会改动父目录的 mtime）
    let mut dir_times: Vec<(std::path::PathBuf, i64, u32)> = Vec::new();
    // 先把目录建好，文件收集起来并行写
    let mut files: Vec<(std::path::PathBuf, rustic_core::repofile::Node)> = Vec::new();
    // 符号链接必须建成真正的链接（以前当空文件写，Termux 这类应用直接废掉）
    let mut symlinks: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();
    // 硬链接
    let mut hardlink_primary: std::collections::HashMap<(u64, u64), std::path::PathBuf> =
        std::collections::HashMap::new();
    let mut hardlink_followers: Vec<(std::path::PathBuf, std::path::PathBuf)> = Vec::new();

    // 目录遍历整段开在整包缓存窗口里：tree blob 是单独打包的，第一次碰到某个包就
    // 整包拉下来，之后同包的每一个目录都从内存取 —— 微信 47669 个目录因此从 47669
    // 次往返压到 2 次。窗口一关缓存立刻释放，后面的数据 blob 一个字节都不会进去。
    {
        let _pack_cache = PACK_CACHE.arm();

        // 空路径就是快照根节点
        let root = repository
            .node_from_path(tree, std::path::Path::new(""))?;

        let streamer = repository
            .ls(&root, &LsOptions::default())?;

        for entry in streamer {
            let (path, node) = entry?;
            if path.as_os_str().is_empty() {
                continue;
            }

            // 路径先过闸。不合法就整次恢复失败，而不是跳过这一条：跳过等于告诉用户
            // 「恢复成功」，实际少了一部分数据，比直接报错更糟。
            let target = join_inside_dest(dest, &path)?;

            // written 里存的是快照内的相对路径，[remove_extras] 会拿它的首段拼目标目录，
            // 所以必须先过闸再记录
            written.insert(path.clone());

            // 有 subtree 的就是目录
            if node.subtree.is_some() {
                std::fs::create_dir_all(&target)
                    .map_err(|e| format!("{}: {e}", target.display()))?;
                if let Some(mode) = node.meta.mode {
                    dir_modes.push((target.clone(), mode));
                }
                if let Some(mtime) = node.meta.mtime {
                    dir_times.push((
                        target.clone(),
                        mtime.as_second(),
                        mtime.subsec_nanosecond().max(0) as u32,
                    ));
                }
                continue;
            }

            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("{}: {e}", parent.display()))?;
            }

            // 符号链接：记下目标，等文件和目录都就位后统一创建
            if matches!(&node.node_type, NodeType::Symlink { .. }) {
                let link = node.node_type.to_link().to_path_buf();
                symlinks.push((target, link));
                continue;
            }

            // fifo / socket / 设备节点在应用数据目录里还原不了，跳过
            if !matches!(&node.node_type, NodeType::File | NodeType::Dir) {
                continue;
            }

            // 硬链接：同一 (device, inode) 只写第一份，后面的建成链接。
            // 不依赖 meta.links —— 有些快照里它并不准，靠「inode 重复出现」判断更可靠。
            if node.meta.inode != 0 {
                let key = (node.meta.device_id, node.meta.inode);
                if let Some(primary) = hardlink_primary.get(&key) {
                    hardlink_followers.push((target, primary.clone()));
                    continue;
                }
                hardlink_primary.insert(key, target.clone());
            }

            files.push((target, node));
        }
    }
    // 遍历结束：到现在为止一个数据字节都没读，进度条不动是正常的
    let walk_ms = phase.elapsed().as_millis();

    // （等块秒数, 落盘秒数）各线程相加；墙钟见最后那行「恢复分段」
    let mut ops = (0.0f64, 0.0f64);
    // 线程池实际起了几个：`restore_threads()` 只是期望值，rayon 才算数
    let mut pool_threads = 0usize;
    // 写盘段的墙钟。「恢复分段」和「恢复分片」都用这一个数，别各算一遍
    let mut data_ms = 0u128;

    if !files.is_empty() {
        // 总量直接来自快照元数据：恢复不需要扫盘，也不需要走 rustic 的 ProgressBars
        bytes.set_length(files.iter().map(|(_, node)| node.meta.size).sum());

        // 每个文件内部要几个块：按「同时有几个文件在跑」摊全局预算。
        // 这一项只决定线程数（不摊的话会起 16×16=256 个线程去抢 64 个名额），
        // 真正的上限由 [RESTORE_BLOB_GATE] 兜底。
        let blobs_per_file = blob_batch_size(files.len());

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(restore_threads())
            .thread_name(|index| format!("restore-{index}"))
            .build()
            .map_err(|e| format!("无法创建恢复线程：{e}"))?;
        pool_threads = pool.current_num_threads();

        let windows_before = (DATA_WINDOWS.reads(), DATA_WINDOWS.hits());
        let net_before = (
            WINDOW_NET_NANOS.load(Ordering::Relaxed),
            WINDOW_NET_CALLS.load(Ordering::Relaxed),
        );
        let waste_before = (
            WINDOW_BYTES.load(Ordering::Relaxed),
            WINDOW_EVICTS.load(Ordering::Relaxed),
        );
        let ops_before = (
            RESTORE_BLOB_NANOS.load(Ordering::Relaxed),
            RESTORE_FILE_NANOS.load(Ordering::Relaxed),
        );
        // 「这个包能被读到哪里」「每个文件落在哪个窗口」「要读哪些窗口」都不用问仓库：
        // 遍历时已经拿到每个文件的数据块清单，索引里每个块都记着自己在哪个包、
        // 包内偏移、长度。全在内存里算，不发一次请求。
        let layout = pack_layout(repository, &files);
        DATA_WINDOWS.seed_sizes(layout.ends);
        let seq = window_order(&layout.windows_of);
        // 块数：和「下载 MiB」一除就是平均 blob 大小（这一笔是 12.5 KiB）。
        let blobs: usize = layout.windows_all.iter().map(Vec::len).sum();
        let plan = window_plan(&seq, &layout.windows_all);
        rust_log(
            4,
            &format!(
                "恢复读序：{} 个文件 / {blobs} 个块按窗口重排 / {} 个窗口要预取",
                seq.len(),
                plan.len()
            ),
        );

        reset_restore_slots();
        if let Ok(mut trace) = WINDOW_TRACE.lock() {
            trace.clear();
        }
        let trace_origin = elapsed_ms();
        // 预取线程和恢复线程一起跑，scope 退出时一起收。
        // 窗口只在这段里打开，写完立刻释放。
        let cursor = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let _windows = DATA_WINDOWS.arm();
        std::thread::scope(|scope| -> Result<(), Failure> {
            for _ in 0..RESTORE_PREFETCH {
                scope.spawn(|| {
                    lower_thread_priority_once();
                    while !stop.load(Ordering::Relaxed) {
                        let at = cursor.fetch_add(1, Ordering::Relaxed);
                        let Some((id, start)) = plan.get(at).copied() else {
                            break;
                        };
                        // 领先量到顶就等一下：把位置退回去，等消费跟上再拉这一个
                        while !DATA_WINDOWS.prefetch(id, start) {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(std::time::Duration::from_millis(2));
                        }
                    }
                });
            }
            let outcome = pool.install(|| {
                use rayon::prelude::*;
                // 数据块按 4 MiB 窗口读：小文件一个块一次往返的话，4.5 万次请求全耗在
                // 延迟上（实测 3.75 MB/s）。
                seq.par_iter().with_max_len(RESTORE_CHUNK).try_for_each(|index| {
                    let (target, node) = &files[*index];
                    // 按路记账，见 [RESTORE_SLOTS]
                    let slot = rayon::current_thread_index()
                        .map(|at| &RESTORE_SLOTS[at % RESTORE_SLOTS.len()]);
                    if let Some(slot) = slot {
                        if slot.items.fetch_add(1, Ordering::Relaxed) == 0 {
                            slot.first_ms
                                .store(phase.elapsed().as_millis() as u64, Ordering::Relaxed);
                        }
                    }
                    let result = restore_file(repository, node, target, blobs_per_file);
                    if let Some(slot) = slot {
                        slot.last_ms
                            .store(phase.elapsed().as_millis() as u64, Ordering::Relaxed);
                    }
                    // 失败的文件不计入进度：进度条走完了但少文件，比慢一点更糟
                    if result.is_ok() {
                        bytes.inc(node.meta.size);
                    }
                    result
                })
            });
            // 失败就立刻停预取：否则报错要等整份清单跑完才返回
            stop.store(true, Ordering::Relaxed);
            outcome
        })?;
        data_ms = phase.elapsed().as_millis() - walk_ms;
        log_restore_slots(data_ms);
        log_window_trace(trace_origin, data_ms);

        // 一行收支。命中率低说明这个应用的数据块在包里不是顺序排布的，再调大窗口也没用。
        let reads = DATA_WINDOWS.reads() - windows_before.0;
        let hits = DATA_WINDOWS.hits() - windows_before.1;
        let net_s =
            (WINDOW_NET_NANOS.load(Ordering::Relaxed) - net_before.0) as f64 / 1e9;
        let calls = WINDOW_NET_CALLS.load(Ordering::Relaxed) - net_before.1;
        let wall_s = (phase.elapsed().as_millis() as f64 / 1000.0 - walk_ms as f64 / 1000.0)
            .max(0.001);
        rust_log(
            4,
            &format!(
                "恢复窗口读：{reads} 次窗口 / {hits} 次命中 / 发出 {calls} 次请求，\
                 合计 {net_s:.1}s 平均 {:.0}ms（墙钟 {wall_s:.1}s → 有效并发 {:.1}）\
                 \n  下载 {waste_mib:.0} MiB / 不同窗口 {distinct} 个 / 淘汰 {evicts} 次\
                 / 缓存里还没被用过的 {unserved} 个（预取领先上限 {PREFETCH_LEAD}）",
                net_s * 1000.0 / calls.max(1) as f64,
                net_s / wall_s,
                waste_mib = (WINDOW_BYTES.load(Ordering::Relaxed) - waste_before.0) as f64
                    / (1024.0 * 1024.0),
                distinct = DATA_WINDOWS.distinct_loaded(),
                evicts = WINDOW_EVICTS.load(Ordering::Relaxed) - waste_before.1,
                unserved = DATA_WINDOWS.unserved(),
            ),
        );

        ops = (
            (RESTORE_BLOB_NANOS.load(Ordering::Relaxed) - ops_before.0) as f64 / 1e9,
            (RESTORE_FILE_NANOS.load(Ordering::Relaxed) - ops_before.1) as f64 / 1e9,
        );

        bytes.finish();
    }

    // 建硬链接：等 primary 的内容全部落盘之后再连
    for (target, primary) in hardlink_followers {
        remove_existing(&target);
        std::fs::hard_link(&primary, &target)
            .map_err(|e| format!("{}: {e}", target.display()))?;
    }

    // 建符号链接：放在设目录权限之前，否则只读目录里建不了
    for (target, link) in symlinks {
        remove_existing(&target);
        create_symlink(&target, &link)
            .map_err(|e| format!("{}: {e}", target.display()))?;
    }

    // 由深到浅设置目录权限
    dir_modes.sort_by_key(|(path, _)| std::cmp::Reverse(path.components().count()));
    for (path, mode) in dir_modes {
        set_mode(&path, mode);
    }

    // 目录时间也由深到浅写回，避免被父目录的写入覆盖
    dir_times.sort_by_key(|(path, _, _)| std::cmp::Reverse(path.components().count()));
    for (path, secs, nanos) in dir_times {
        restore_mtime(&path, secs, nanos);
    }

    // delete：把目标目录里快照没有的文件删掉（等价 rustic 的 --delete）
    if delete {
        remove_extras(dest, &written)?;
    }

    // 一段三段。遍历那段不读数据字节（只读 tree 包），写盘那段才是真正在下载；
    // 收尾是权限 / 时间 / 删多余，全在本地。分不清这三段就会以为「网络慢」。
    let total_ms = phase.elapsed().as_millis();
    rust_log(
        4,
        &format!(
            "恢复分段：遍历 {walk_ms}ms / 写盘 {data_ms}ms / 收尾 {}ms",
            total_ms - walk_ms - data_ms
        ),
    );
    // 写盘那一段的收支：两个数都是各线程相加，除以线程数才是平均每路花了多少。
    // 「等块」远大于「落盘」就是被网络卡住（加并发/放大窗口），反过来就是被本地
    // 文件系统卡住（减每次文件的系统调用），两种改法完全不同。
    rust_log(
        4,
        &format!(
            "恢复开销：等块 {:.1}s / 落盘 {:.1}s（{pool_threads} 路相加，墙钟 {:.1}s）",
            ops.0,
            ops.1,
            data_ms as f64 / 1000.0
        ),
    );

    Ok(())
}

/// 目标位置如果有东西就清掉，保证后续 create / symlink 不会撞车。
fn remove_existing(path: &std::path::Path) {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.is_dir() {
            let _ = std::fs::remove_dir_all(path);
        } else {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(unix)]
fn create_symlink(target: &std::path::Path, link: &std::path::Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(link, target)
}

#[cfg(not(unix))]
fn create_symlink(_target: &std::path::Path, _link: &std::path::Path) -> std::io::Result<()> {
    Ok(())
}

/// 设置权限位（Windows 上编译时是空实现，真机是 Android）。
#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode & 0o7777));
}

#[cfg(not(unix))]
fn set_mode(_path: &std::path::Path, _mode: u32) {}

/// 删掉 dest 下不在 written 里的条目，只处理快照出现过的顶层目录，避免误删别的应用。
fn remove_extras(
    dest: &std::path::Path,
    written: &std::collections::HashSet<std::path::PathBuf>,
) -> Result<(), Failure> {
    let mut roots: Vec<std::path::PathBuf> = Vec::new();
    for path in written {
        // 只认普通组件：这一步会真的删文件，不能给 `..` / 绝对路径任何机会
        if let Some(std::path::Component::Normal(first)) = path.components().next() {
            let root = dest.join(first);
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }

    for root in roots {
        let mut extras: Vec<std::path::PathBuf> = Vec::new();
        collect_extras(dest, &root, written, &mut extras)?;

        // 由深到浅删，保证父目录在子项之后处理
        extras.sort_by_key(|p| std::cmp::Reverse(p.components().count()));
        for extra in extras {
            // 用 symlink_metadata：符号链接要当文件删，不能跟进去
            let is_dir = std::fs::symlink_metadata(&extra)
                .map(|meta| meta.is_dir())
                .unwrap_or(false);

            if is_dir {
                let _ = std::fs::remove_dir_all(&extra);
            } else {
                let _ = std::fs::remove_file(&extra);
            }
        }
    }

    Ok(())
}

fn collect_extras(
    dest: &std::path::Path,
    dir: &std::path::Path,
    written: &std::collections::HashSet<std::path::PathBuf>,
    out: &mut Vec<std::path::PathBuf>,
) -> Result<(), Failure> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(()),
    };

    for entry in entries.flatten() {
        let path = entry.path();
        let relative = match path.strip_prefix(dest) {
            Ok(relative) => relative.to_path_buf(),
            Err(_) => continue,
        };

        if !written.contains(&relative) {
            out.push(path);
            continue;
        }

        // 只递归真实目录，符号链接不跟进去
        let is_real_dir = entry
            .file_type()
            .map(|tpe| tpe.is_dir())
            .unwrap_or(false);

        if is_real_dir {
            collect_extras(dest, &path, written, out)?;
        }
    }

    Ok(())
}

// ==================== 进度区 ====================

/// `RusticServer.nativeSetProgress(fd: Int, size: Int, stages: String): Int`
///
/// 安装本笔操作的进度端，布局见 [`progress_slots`]。
///
/// 收 fd 而不是 `ByteBuffer`：映射由这里 `mmap`、也由这里 `munmap`。交给
/// `MappedByteBuffer` 等于把撤销时机交给 GC —— 1.7.1 就是这么崩的。
///
/// 返回 0 成功，1 区域太小，2 fd 非法 / `mmap` 失败。**失败不是错误**：
/// 按「这次没有实时进度」继续跑。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeSetProgress<'local>(
    mut env: EnvUnowned<'local>,
    _this: JObject<'local>,
    fd: jint,
    size: jint,
    stages: JString<'local>,
) -> jint {
    let outcome = env.with_env(|env| -> Result<jint, jni::errors::Error> {
        let stages = stages.try_to_string(&env)?;

        // 兜住漏调 nativeClearProgress 的异常路径；旧映射由 ProgressMapping::drop 还回去。
        clear_active_progress();
        set_current_stage("");

        if fd < 0 || size <= 0 {
            return Ok(2);
        }
        let len = size as usize;
        if len < progress_slots::REGION_SIZE {
            return Ok(1);
        }

        // SAFETY: fd 仍然有效（调用方之后才 close），长度是共享内存的真实大小。
        let Some(ptr) = map_progress(fd, len) else {
            return Ok(2);
        };

        let stages: Vec<&str> = stages.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        // SAFETY: 刚 mmap 成功、长度已校验；所有权移交给 ProgressCtx。
        set_active_progress(Arc::new(unsafe { ProgressCtx::new(ptr, len, &stages) }));
        Ok(0)
    });

    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// `RusticServer.nativeClearProgress()`
///
/// 操作结束（含失败）后调用，把进度端摘掉。
///
/// 这里不 `munmap`：映射的所有权在 [`ProgressCtx`] 手里，最后一个引用消失时由
/// [`ProgressMapping`] 的 `Drop` 还回去 —— 顺序错误从类型上就不可能发生。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeClearProgress<'local>(
    _env: EnvUnowned<'local>,
    _this: JObject<'local>,
) -> jint {
    clear_active_progress();
    set_current_stage("");
    0
}

/// `RusticServer.nativeEmitProgress(stage, state, reason): Int`
///
/// 恢复流程的步骤状态是 root 侧 Kotlin 编排的（权限、Wi-Fi、联系人这些不是 rustic 干的），
/// 它手里没有进度区指针，只能借这里写进当前安装的那一格。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeEmitProgress<'local>(
    mut env: EnvUnowned<'local>,
    _this: JObject<'local>,
    stage: JString<'local>,
    state: JString<'local>,
    reason: JString<'local>,
) -> jint {
    let outcome = env.with_env(|env| -> Result<jint, jni::errors::Error> {
        let stage = stage.try_to_string(&env)?;
        let state = state.try_to_string(&env)?;
        let reason = reason.try_to_string(&env)?;
        clean_progress(|ctx| ctx.emit_state(&stage, &state, &reason));
        Ok(0)
    });

    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

/// 在持有进度端的情况下做一件事；没安装就什么也不做。
fn clean_progress(f: impl FnOnce(&ProgressCtx)) {
    if let Ok(guard) = ACTIVE_PROGRESS.lock() {
        if let Some(ctx) = guard.as_ref() {
            f(ctx);
        }
    }
}

// ==================== 备份 ====================

/// `RusticServer.nativeBackup(buffer: ByteBuffer): Int`
///
/// 返回 0 成功，1 业务失败，2 共享内存不可用。
#[no_mangle]
pub extern "system" fn Java_com_cc_libackupnext_service_root_RusticServer_nativeBackup<'local>(
    env: EnvUnowned<'local>,
    _this: JObject<'local>,
    buffer: JByteBuffer<'local>,
) -> jint {
    run_simple(env, buffer, |ptr, capacity| {
        handle_json_request(ptr, capacity, |request: &BackupRequest| {
            // 进度端不在这里安装 / 清理：root 侧 Kotlin 在整笔操作前调 nativeSetProgress，
            // 结束时调 nativeClearProgress（恢复流程的步骤状态是 Kotlin 编排的，
            // 也要用同一个进度端）。没安装就是「这次没有实时进度」，备份照跑。
            set_current_stage("");
            backup_repo(request, active_or_detached_progress())
        })
    })
}

fn backup_repo(request: &BackupRequest, progress: Arc<ProgressCtx>) -> Result<(), Failure> {
    // 整批备份占住写闸门：批量备份期间任何一笔 prune / 删除都要排队，
    // 否则刚写完还没进索引的包会被当成无引用数据回收掉
    let _gate = enter_write_gate();

    // 索引缓存作废；快照缓存成功后并入本次写出的快照，不重列目录
    invalidate_indexed_repo();
    bump_snapshot_generation();

    let outcome = (|| -> Result<(), Failure> {
        // 这一段是「每个应用一次」的固定开销：scrypt 密钥派生 + 读一遍索引。
        // 同批次内复用，命中缓存就不用再付。
        let repository = open_backup_repo_cached(request.batch.as_deref())?;
        let saved = backup_items(request, repository.as_ref(), progress.clone())?;
        // 跳过「与父快照完全一致」时不会写快照文件（id 仍是默认全 0），不要放进缓存
        let fresh: Vec<CachedSnapshot> = saved
            .iter()
            .filter(|snap| snap.id != SnapshotId::default())
            .map(CachedSnapshot::from_file)
            .collect();
        patch_snapshot_cache(&[], fresh);
        Ok(())
    })();

    // 备份期间若有 listSnapshots 缓存了旧索引，收尾必须清掉
    invalidate_indexed_repo();

    // 备份过程中任何一步失败，缓存的索引就可能和磁盘对不上，直接丢掉
    if outcome.is_err() {
        invalidate_snapshot_cache();
        invalidate_backup_repo();
    }
    outcome
}

fn backup_items(
    request: &BackupRequest,
    repository: &Repository<rustic_core::IndexedIdsStatus>,
    progress: Arc<ProgressCtx>,
) -> Result<Vec<SnapshotFile>, Failure> {
    let mut saved = Vec::new();
    for item in &request.items {
        progress.emit(&item.stage, "running");

        let sources: Vec<PathBuf> = item
            .sources
            .iter()
            .map(PathBuf::from)
            .filter(|path| path.exists())
            .collect();

        if sources.is_empty() {
            // 没有可备份的路径就跳过，不能让 LocalSource 拿到空列表
            let reason = item
                .skip_reason
                .clone()
                .unwrap_or_else(|| format!("源路径不存在：{}", item.sources.join(", ")));
            progress.emit_skipped(&item.stage, &reason);
            continue;
        }

        let mut snapshot_options = SnapshotOptions::default();
        snapshot_options.label = Some(item.label.clone());
        if !item.tags.is_empty() {
            let tags = item.tags.join(",");
            snapshot_options.tags = vec![tags
                .parse::<StringList>()
                .map_err(|e| format!("标签格式不合法（{tags}）：{e}"))?];
        }

        snapshot_options.description.clone_from(&item.description);

        let snapshot = SnapshotFile::from_options(&snapshot_options)?;

        let mut backup_options = BackupOptions::default();
        backup_options.as_path = item.as_path.as_ref().map(PathBuf::from);
        // 排除规则由 Kotlin 侧传入（gitignore 语义：`!` 开头表示排除）。
        // item 自己带了就用自己的，否则用整批共用的。
        backup_options.excludes.globs = if item.excludes.is_empty() {
            request.excludes.clone()
        } else {
            item.excludes.clone()
        };
        // 保留默认的 no_scan = false：rustic 会在独立线程里并行扫一遍源目录拿总字节，
        // 给进度条当分母（`archiver` 里是 `scope.spawn`，和备份内容读并行，不阻塞主流程）。
        // 关掉它进度条就永远只有「已处理多少」，没有「总共多少」。

        // 直接指定 parent：省掉 rustic 内部的「列全部快照找最新」这一遍扫描。
        // 客户端传的是 8 位短 id，不换回完整 hex 的话 rustic 仍会 LIST 整个
        // snapshots/ 目录（和找最新一样贵）；换不到就退回短 id，结果不变。
        if let Some(parent) = &item.parent {
            backup_options.parent_opts.parents = resolve_snapshot_ids(std::slice::from_ref(parent));
        }

        // inode 比较：0.13.0 里 `is_parent` 把条件写反了（`!ignore_inode`），所以
        // 默认**从不**比较 inode；0.14.0 修正后默认比较。
        //
        // 本项目的备份源几乎都落在真实文件系统（/data/user、/data/user_de、
        // /data/media、/data/app），inode 跨备份、跨重启稳定，比较它只会更准
        // （比如被「复制替换」的文件：mtime 被保留、inode 变了，以前会漏判）。
        // 唯一例外是 SD 卡 / 非主用户这类 FUSE 视图 —— 那里的 inode 编号由用户态
        // 分配，重挂载后可能整体变一遍。对它们由客户端传 ignore_inode 关掉比较：
        // 真改过内容时 ctime 一定会变，靠 ctime 仍然能发现，不损失正确性。
        backup_options.parent_opts.ignore_inode = item.ignore_inode;

        let paths: PathList = sources.into_iter().collect();

        let snapshot = repository
            .backup(&backup_options, &paths, snapshot)
            // 前缀不能吃掉类别：传输层失败照样要报成「连不上」
            .map_err(|e| describe_error(&e).context(format!("备份 {} 失败：", item.stage)))?;

        // 0.14.0 起快照摘要带 error_count：源文件读不出来（SELinux 拒绝、权限不够、
        // 文件正在被写）时 rustic 只打日志、照样出快照、照样返回成功。不把这个数
        // 报上去，用户看到的就是「备份成功」，实际少了一部分数据。
        let (files, errors) = snapshot
            .summary
            .as_ref()
            .map(|summary| {
                (
                    Some(summary.total_files_processed),
                    summary.error_count,
                )
            })
            .unwrap_or((None, 0));

        progress.emit_done(&item.stage, files, errors);
        saved.push(snapshot);
    }

    Ok(saved)
}

// ==================== 进度 ====================

/// 一次操作的进度端：所有写入都落到共享内存里按 stage 分的槽（见 [`progress_slots`]）。
///
/// 写的不是「一条条事件」，而是**每个 stage 的完整状态**：读端（主进程）拿到的
/// 永远是当前真相，丢一次读没有代价，也不需要游标 / 重发 / ack。
/// 两种写入源（步骤状态、rustic 的字节进度）先合并到内存里的状态表，再整格覆盖。
struct ProgressCtx {
    board: Option<progress_slots::SlotBoard>,
    /// 只有自己 mmap 出来的实例才有。**不要因为「never read」删掉它**：
    /// 它唯一的用途是持有所有权，`Drop` 时 `munmap`。
    #[allow(dead_code)]
    mapping: Option<ProgressMapping>,
}

impl ProgressCtx {
    /// 没安装进度区时的空实现：写入全部丢弃，备份 / 恢复照常跑。
    /// 进度是附加信息，任何情况下都不该让它变成操作失败的理由。
    fn detached() -> Self {
        Self { board: None, mapping: None }
    }

    /// # Safety
    ///
    /// `ptr` 必须指向一块至少 [`progress_slots::REGION_SIZE`] 字节、8 字节对齐、
    /// 长度为 `len` 的 `mmap` 映射。所有权移交本结构，**调用方不要再 `munmap`**。
    ///
    /// `stages` 是 Kotlin 侧 `SnapshotKind` 的全部 key（顺序不重要，只要唯一）。
    unsafe fn new(ptr: *mut u8, len: usize, stages: &[&str]) -> Self {
        Self {
            board: Some(progress_slots::SlotBoard::new(ptr, stages)),
            mapping: Some(ProgressMapping { addr: ptr as usize, len }),
        }
    }

    /// 测试用：借一块堆内存，**不接管所有权**（那块 `Vec` 由测试自己持有）。
    #[cfg(test)]
    unsafe fn borrowed(ptr: *mut u8, stages: &[&str]) -> Self {
        Self {
            board: Some(progress_slots::SlotBoard::new(ptr, stages)),
            mapping: None,
        }
    }

    /// 写一个步骤状态（`running` / `done` / `skipped` / `failed` / `interrupted`）。
    ///
    /// `reason` 只有跳过 / 失败 / 中断才有意义，其余传空串。
    fn emit_state(&self, stage: &str, state: &str, reason: &str) {
        // 记下当前步骤：rustic 的字节进度回调只给一个 "backing up..." 前缀，
        // 没有步骤信息，靠这里补上
        if state == "running" && !stage.is_empty() {
            set_current_stage(stage);
        }
        if let Some(board) = &self.board {
            board.set_state(stage, state, None, 0, (!reason.is_empty()).then_some(reason));
        }
    }

    fn emit(&self, stage: &str, state: &str) {
        self.emit_state(stage, state, "");
    }

    /// 一个步骤备份完成：带上文件数和「读不出来的源文件数」。
    ///
    /// 后者不能丢：rustic 遇到读不出来的文件照样出快照、照样报成功，
    /// 不把它显示出来，用户看到的就是「备份成功，实际少了一部分数据」。
    fn emit_done(&self, stage: &str, files: Option<u64>, errors: u64) {
        if let Some(board) = &self.board {
            board.set_state(stage, "done", files, errors, None);
        }
    }

    fn emit_skipped(&self, stage: &str, reason: &str) {
        if let Some(board) = &self.board {
            board.set_state(stage, "skipped", None, 0, Some(reason));
        }
    }

    /// 传输层错误：后端已经判出「连不上」，立刻落到槽里，主进程下一轮读就能停掉进度。
    /// `reason` 是 `FailureReason.wire`，文案由主进程查表，不在这里拼中文。
    fn emit_interrupted(&self, stage: &str, reason: &str) {
        if let Some(board) = &self.board {
            board.set_state(stage, "interrupted", None, 0, Some(reason));
        }
    }

    /// 字节进度：只改这一格的 total / current，步骤状态保持不变。
    fn set_progress(&self, stage: &str, total: u64, current: u64) {
        if let Some(board) = &self.board {
            board.set_progress(stage, total, current);
        }
    }

    /// 上传字节累计（整理远程仓库专用）。
    fn set_transferred(&self, stage: &str, transferred: u64, speed: u64) {
        if let Some(board) = &self.board {
            board.set_transferred(stage, transferred, speed);
        }
    }

    /// 当前槽清单里认不认得这个 stage。
    fn has_stage(&self, stage: &str) -> bool {
        self.board
            .as_ref()
            .is_some_and(|board| board.has_stage(stage))
    }
}

// ==================== rustic 字节进度 ====================

/// 当前进度区的映射。**`Drop` 就是 `munmap`**：撤销绑在所有权上，跟着
/// [`ProgressCtx`] 走，最后一个 `Arc` 消失时才还地址。
///
/// 地址存 `usize` 而不是 `*mut u8`：裸指针不是 `Send`，进 `Arc` 还得补
/// `unsafe impl`；这里唯一的用法是原样传给 `munmap`。
struct ProgressMapping {
    addr: usize,
    len: usize,
}

impl Drop for ProgressMapping {
    fn drop(&mut self) {
        // SAFETY: 地址与长度来自唯一一次 mmap，Drop 只跑一次。
        unmap_progress(self.addr, self.len);
    }
}

/// `mmap` 一块可读写的共享内存；失败返回 `None`。
/// 非 unix 只有开发机跑 `cargo test` 会走到，直接判失败（进度区是附加信息）。
#[cfg(unix)]
fn map_progress(fd: jint, len: usize) -> Option<*mut u8> {
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    (ptr != libc::MAP_FAILED).then_some(ptr as *mut u8)
}

#[cfg(not(unix))]
fn map_progress(_fd: jint, _len: usize) -> Option<*mut u8> {
    None
}

/// 还回 [`map_progress`] 建的那块映射。
#[cfg(unix)]
fn unmap_progress(addr: usize, len: usize) {
    unsafe {
        libc::munmap(addr as *mut c_void, len);
    }
}

#[cfg(not(unix))]
fn unmap_progress(_addr: usize, _len: usize) {}

/// 当前这次 JNI 调用可写的进度端。
///
/// **必须放全局，不能挂在 `ProgressBars` 实例上**：`Repository` 会被
/// `open_indexed_repo_cached()` 缓存并跨多次 JNI 调用复用，而每次调用拿到的
/// direct buffer 地址可能不同。挂在实例上，第二次调用写的就是已经失效的地址。
static ACTIVE_PROGRESS: Mutex<Option<Arc<ProgressCtx>>> = Mutex::new(None);

/// 当前正在备份的步骤（`apk` / `user` / `data` …）。
///
/// rustic 的字节进度回调只给一个 `"backing up..."` 前缀，没有步骤信息；
/// 步骤由 `backup_items` 在开始每一项时设置，字节帧读它补上 stage。
static CURRENT_STAGE: Mutex<String> = Mutex::new(String::new());

fn set_current_stage(stage: &str) {
    if let Ok(mut guard) = CURRENT_STAGE.lock() {
        guard.clear();
        guard.push_str(stage);
    }
}

fn current_stage() -> String {
    CURRENT_STAGE.lock().map(|g| g.clone()).unwrap_or_default()
}

fn set_active_progress(ctx: Arc<ProgressCtx>) {
    if let Ok(mut guard) = ACTIVE_PROGRESS.lock() {
        *guard = Some(ctx);
    }
}

fn clear_active_progress() {
    if let Ok(mut guard) = ACTIVE_PROGRESS.lock() {
        *guard = None;
    }
}

/// 当前操作的进度端；没安装（或安装失败）时返回一个丢弃写入的空实现。
///
/// 进度是附加信息：拿不到它只能让界面没有实时进度，绝不能让备份失败。
fn active_or_detached_progress() -> Arc<ProgressCtx> {
    ACTIVE_PROGRESS
        .lock()
        .ok()
        .and_then(|guard| guard.clone())
        .unwrap_or_else(|| Arc::new(ProgressCtx::detached()))
}

/// 写帧节流间隔：`inc` 每 1 MiB 调一次，7 GB 就是 7000 次；
/// 读端 60ms 才轮询一次，写那么密纯属浪费。
const PROGRESS_THROTTLE_MS: u64 = 200;

/// 进程启动时刻，用于节流计时（`Instant` 不能直接放进 atomic）。
static PROGRESS_EPOCH: OnceLock<Instant> = OnceLock::new();

fn elapsed_ms() -> u64 {
    PROGRESS_EPOCH
        .get_or_init(Instant::now)
        .elapsed()
        .as_millis() as u64
}

/// rustic 内部每调用一次 `progress_bytes()` 就创建一条，对应一个快照的字节进度。
#[derive(Debug, Default)]
struct BytesProgress {
    total: AtomicU64,
    current: AtomicU64,
    last_emit_ms: AtomicU64,
}

impl RusticProgress for BytesProgress {
    /// 必须返回 false：`archiver` 里只有 `!p.is_hidden()` 才会去扫描源目录
    /// 拿总字节数，返回 true 就永远没有分母。
    fn is_hidden(&self) -> bool {
        false
    }

    fn set_length(&self, len: u64) {
        self.total.store(len, Ordering::Relaxed);
        self.emit(true);
    }

    fn set_title(&self, _title: &str) {}

    fn inc(&self, inc: u64) {
        self.current.fetch_add(inc, Ordering::Relaxed);
        self.emit(false);
    }

    fn finish(&self) {
        self.emit(true);
    }
}

impl BytesProgress {
    fn emit(&self, force: bool) {
        let now = elapsed_ms();
        if !force {
            let last = self.last_emit_ms.load(Ordering::Relaxed);
            if now.saturating_sub(last) < PROGRESS_THROTTLE_MS {
                return;
            }
        }
        self.last_emit_ms.store(now, Ordering::Relaxed);

        let Ok(guard) = ACTIVE_PROGRESS.lock() else {
            return;
        };
        let Some(ctx) = guard.as_ref() else {
            return;
        };
        ctx.set_progress(
            &current_stage(),
            self.total.load(Ordering::Relaxed),
            self.current.load(Ordering::Relaxed),
        );
    }
}

/// 把 rustic 的进度回调接到共享内存上。
///
/// 零大小类型：`Repository` 会被缓存复用，挂状态就会在两次调用之间串味。
#[derive(Debug, Clone, Copy)]
struct BridgeProgressBars;

impl ProgressBars for BridgeProgressBars {
    fn progress(&self, progress_type: ProgressType, prefix: &str) -> Progress {
        Progress::new(BridgeProgress::new(progress_type, prefix))
    }
}

/// rustic 内部每调一次 `progress_*()` 就建一条。
///
/// 三类进度都接，stage 名直接用 rustic 的前缀；前缀为空时等 `set_title` 补上
/// （rustic 的 `to_indexed()` 就是 `progress_counter("")` + `set_title("reading index...")`）。
/// 只有本次安装的槽清单（[`progress_slots::SlotBoard`] 的白名单）里的 stage 才会写进共享内存：
/// - 备份 / 恢复的槽清单是快照类型，rustic 内部的计数 / 转圈前缀
///   （`"reading snapshots..."` 等）对不上，自动丢弃，不影响原来的步骤表；
/// - 整理仓库的槽清单是 Kotlin 侧 `PruneStage` 那几条前缀，快照类型对不上，不会串进备份步骤。
///
/// 字节进度是个历史特例：备份的字节前缀是 `"backing up..."`，不是步骤名，步骤名由
/// Kotlin 写进 `CURRENT_STAGE`，所以前缀不在白名单里时回退到 `current_stage()`。
#[derive(Debug)]
struct BridgeProgress {
    kind: ProgressType,
    /// 槽里的 stage 名：创建时的前缀；前缀为空时由 `set_title` 填。
    stage: Mutex<String>,
    total: AtomicU64,
    current: AtomicU64,
    last_emit_ms: AtomicU64,
}

impl BridgeProgress {
    fn new(kind: ProgressType, prefix: &str) -> Self {
        let progress = Self {
            kind,
            stage: Mutex::new(prefix.to_string()),
            total: AtomicU64::new(0),
            current: AtomicU64::new(0),
            last_emit_ms: AtomicU64::new(0),
        };
        // 白名单里的阶段一创建就先落一条 running：转圈类阶段（只有 finish，没有数值）
        // 也能让读端知道已经走到这一步。
        progress.announce();
        progress
    }

    /// 当前槽里的 stage 名（前缀为空时可能还是空的，等 `set_title` 填）。
    fn stage_name(&self) -> String {
        self.stage.lock().map(|g| g.clone()).unwrap_or_default()
    }

    /// 新阶段开始：写一条 total / current 都是 0 的 running（只写白名单里的阶段）。
    fn announce(&self) {
        let stage = self.stage_name();
        if stage.is_empty() {
            return;
        }
        let ctx = active_or_detached_progress();
        if !ctx.has_stage(&stage) {
            return;
        }
        ctx.set_progress(&stage, 0, 0);
    }

    fn emit(&self, force: bool) {
        let now = elapsed_ms();
        if !force {
            let last = self.last_emit_ms.load(Ordering::Relaxed);
            if now.saturating_sub(last) < PROGRESS_THROTTLE_MS {
                return;
            }
        }
        self.last_emit_ms.store(now, Ordering::Relaxed);

        let Ok(guard) = ACTIVE_PROGRESS.lock() else {
            return;
        };
        let Some(ctx) = guard.as_ref() else {
            return;
        };
        let stage = self.stage.lock().map(|g| g.clone()).unwrap_or_default();
        let target = if matches!(self.kind, ProgressType::Bytes) && !ctx.has_stage(&stage) {
            // 备份 / 恢复的字节前缀不是槽名，步骤名由 CURRENT_STAGE 给出
            current_stage()
        } else if ctx.has_stage(&stage) {
            stage
        } else {
            // 不在本次槽清单里的计数 / 转圈：直接丢弃，不写共享内存
            return;
        };
        if target.is_empty() {
            return;
        }
        ctx.set_progress(
            &target,
            self.total.load(Ordering::Relaxed),
            self.current.load(Ordering::Relaxed),
        );
    }
}

impl RusticProgress for BridgeProgress {
    /// 必须返回 false：`archiver` 里只有 `!p.is_hidden()` 才会去扫描源目录
    /// 拿总字节数，返回 true 就永远没有分母。
    fn is_hidden(&self) -> bool {
        false
    }

    fn set_length(&self, len: u64) {
        self.total.store(len, Ordering::Relaxed);
        self.emit(true);
    }

    fn set_title(&self, title: &str) {
        if title.is_empty() {
            return;
        }
        let Ok(mut stage) = self.stage.lock() else {
            return;
        };
        // 前缀已经给了 stage 的（备份的 "backing up..." 等）不被标题覆盖
        if !stage.is_empty() {
            return;
        }
        stage.push_str(title);
        drop(stage);
        self.announce();
    }

    fn inc(&self, inc: u64) {
        self.current.fetch_add(inc, Ordering::Relaxed);
        self.emit(false);
    }

    fn finish(&self) {
        self.emit(true);
    }
}

// ==================== 帧读写 ====================

/// 读取指定偏移处的「大端 i32 长度 + JSON」帧。
fn read_frame_at(ptr: *mut u8, capacity: usize, offset: usize) -> Result<Vec<u8>, Failure> {
    if offset + 4 > capacity {
        return Err(Failure::app("共享内存太小"));
    }

    unsafe {
        let header = std::slice::from_raw_parts(ptr.add(offset), 4);
        let length = i32::from_be_bytes([header[0], header[1], header[2], header[3]]);

        if length < 0 {
            return Err(format!("数据长度非法：{length}").into());
        }

        let length = length as usize;
        if offset + 4 + length > capacity {
            return Err(Failure::app("数据超出共享内存"));
        }

        Ok(std::slice::from_raw_parts(ptr.add(offset + 4), length).to_vec())
    }
}

/// 在指定偏移处写入「大端 i32 长度 + JSON」帧。
fn write_frame_at(ptr: *mut u8, capacity: usize, offset: usize, bytes: &[u8]) {
    if offset + 4 > capacity {
        return;
    }

    let available = capacity - offset - 4;

    // 装不下就写一条错误响应。以前是直接截断，客户端拿到半截 JSON 解析必失败，
    // 表现成「莫名其妙一个备份都没有」，还查不出原因。
    if bytes.len() > available {
        let message = format!(
            r#"{{"ok":false,"error":"响应过大：{} 字节，缓冲区只有 {} 字节"}}"#,
            bytes.len(),
            available
        );
        let payload = message.as_bytes();
        let length = payload.len().min(available);
        unsafe {
            std::ptr::copy_nonoverlapping(
                (length as i32).to_be_bytes().as_ptr(),
                ptr.add(offset),
                4,
            );
            std::ptr::copy_nonoverlapping(payload.as_ptr(), ptr.add(offset + 4), length);
        }
        return;
    }

    let header = (bytes.len() as i32).to_be_bytes();
    unsafe {
        std::ptr::copy_nonoverlapping(header.as_ptr(), ptr.add(offset), 4);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), ptr.add(offset + 4), bytes.len());
    }
}

/// 把响应序列化成一帧写回缓冲区。
fn write_json<T: Serialize>(ptr: *mut u8, capacity: usize, value: &T) {
    if let Ok(json) = serde_json::to_vec(value) {
        write_frame_at(ptr, capacity, 0, &json);
    }
}

// ==================== 失败原因判定 ====================

/// 判定结果：原因 + 404 时找不到的对象路径。
struct Classified {
    reason: Reason,
    path: Option<String>,
}

impl Classified {
    fn new(reason: Reason) -> Self {
        Self { reason, path: None }
    }

    fn with_path(reason: Reason, path: Option<String>) -> Self {
        Self { reason, path }
    }
}

/// 失败原因的唯一判定点（只有这里能看 error_code / io 类型 / source 链）。
///
/// 顺序：官方 error_code → reqwest（在 io 外层，先判才能拿到状态码）→
/// io kind → 文本兜底。认不出来返回 None，让主进程显示原文，不瞎猜。
fn classify_error(error: &rustic_core::RusticError) -> Option<Classified> {
    let text = error.to_string();
    // 短路错误本身没有状态码，原因和路径在文本标记里（见 [cancelled_error_marked]）
    if let Some(classified) = cancelled_classification(&text) {
        return Some(classified);
    }
    if error.is_incorrect_password() {
        return Some(Classified::new(Reason::Password));
    }
    // C003：解密后校验不一致 —— 数据损坏
    if error.is_code("C003") {
        return Some(Classified::new(Reason::CorruptData));
    }

    let mut cause: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(current) = cause {
        if let Some(http) = current.downcast_ref::<reqwest::Error>() {
            return Some(match http.status() {
                Some(status) => classify_http_status(status.as_u16(), http.url()),
                None if http.is_timeout() => Classified::new(Reason::Timeout),
                None => Classified::new(Reason::Unreachable),
            });
        }
        if let Some(io) = current.downcast_ref::<std::io::Error>() {
            // StorageFull 还没稳定，只能认 ENOSPC 和文本
            if io.raw_os_error() == Some(28) || io.to_string().contains("No space left on device")
            {
                return Some(Classified::new(Reason::NoSpace));
            }
            return match io.kind() {
                std::io::ErrorKind::TimedOut => Some(Classified::new(Reason::Timeout)),
                // 仓库里的文件缺失（keys / index / 快照 / pack）：数据不完整
                std::io::ErrorKind::NotFound => Some(Classified::new(Reason::CorruptData)),
                // 权限错不单独归类：root 进程不会遇到，真出现说明环境异常，交给原文兜底
                _ => None,
            };
        }
        cause = current.source();
    }

    // 上游若换了错误包装方式，source 链里取不到类型时按文本兜底，只认特征明显的写法。
    if text.contains("status server error") || text.contains("error sending request for url") {
        return Some(Classified::new(Reason::Unreachable));
    }
    if text.contains("status client error") {
        return Some(Classified::new(Reason::RemoteHttp));
    }
    None
}

/// 从短路错误文本里取回首个失败的分类：
/// `error sending request for url (cancelled:not_found:data/25/…)`。
/// 不带标记的 `(cancelled)`（整理取消估算）返回 None，仍按文本兜底成 Unreachable。
fn cancelled_classification(text: &str) -> Option<Classified> {
    let start = text.find(CANCELLED_MARKER)? + CANCELLED_MARKER.len();
    let rest = &text[start..];
    let end = rest.find(')')?;
    let body = &rest[..end];
    // 仓库布局的路径里不会出现 ':'，按第一个冒号切开即可
    let (wire, path) = match body.split_once(':') {
        Some((wire, path)) => (wire, Some(path)),
        None => (body, None),
    };
    let reason = Reason::from_wire(wire)?;
    Some(Classified::with_path(
        reason,
        path.filter(|p| !p.is_empty()).map(str::to_string),
    ))
}

/// HTTP 状态码 → 原因。5xx 不动，仍归 [Reason::Unreachable]：
/// rclone serve 只回 `http.StatusText(500)`，拿不到具体原因。
fn classify_http_status(code: u16, url: Option<&reqwest::Url>) -> Classified {
    match code {
        401 | 403 => Classified::new(Reason::Auth),
        404 => Classified::with_path(Reason::NotFound, url.and_then(object_path)),
        500..=599 => Classified::new(Reason::Unreachable),
        400..=499 => Classified::new(Reason::RemoteHttp),
        _ => Classified::new(Reason::Unreachable),
    }
}

/// 从报错 URL 的 path（`/data/<id>`）还原远端仓库布局：
/// `data/<id>` → `data/<id前两位>/<id>`；其余类型平铺原样。
/// 前面的 `http://***@127.0.0.1:端口` 一律不要。
fn object_path(url: &reqwest::Url) -> Option<String> {
    let path = url.path().trim_start_matches('/');
    if path == "config" {
        return Some("config".to_string());
    }
    let mut parts = path.splitn(2, '/');
    let kind = parts.next()?;
    let id = parts.next()?.trim_end_matches('/');
    if id.is_empty() {
        return None;
    }
    match kind {
        "data" => Some(match id.get(..2) {
            Some(prefix) => format!("data/{prefix}/{id}"),
            None => format!("data/{id}"),
        }),
        "snapshots" | "index" | "keys" => Some(format!("{kind}/{id}")),
        _ => None,
    }
}

/// rustic 的错误全文里可能带 `http://user:pass@host/...` 形式的 rest_url，
/// 抹掉 userinfo 再交给 Kotlin（这段文本只进日志）。
fn redact_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(scheme) = rest.find("://") {
        let head = &rest[..scheme + 3];
        let after = &rest[scheme + 3..];
        match after.find('@') {
            Some(at)
                if !after[..at].contains('/')
                    && !after[..at].chars().any(char::is_whitespace) =>
            {
                out.push_str(head);
                out.push_str("***@");
                rest = &after[at + 1..];
            }
            _ => {
                out.push_str(head);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 去掉 Display 里的文档链接 / issue 模板 / Backtrace，只留错误本身 + 原因。
fn describe_error(error: &rustic_core::RusticError) -> Failure {
    let text = error.to_string();
    let mut out = String::new();

    for line in text.lines() {
        let line = line.trim();

        if line.is_empty() {
            if !out.is_empty() && !out.ends_with("\n\n") {
                out.push('\n');
            }
            continue;
        }

        // Backtrace 是 Display 的最后一节，从这里起后面全部丢掉（含栈帧和那句提示）。
        if line.starts_with("Backtrace:") {
            break;
        }

        if line.starts_with("For more information, see:")
            || line.starts_with("We believe this is a bug")
            || line.starts_with("Related issues:")
            || line.starts_with("- http")
            || line.starts_with("http")
            || line.starts_with("Some additional details")
            || line.starts_with("Please report it by opening an issue")
            || line.starts_with("If you can, please attach")
            || line.starts_with("Thank you for helping")
        {
            continue;
        }

        out.push_str(line);
        out.push('\n');
    }

    let cleaned = out.trim().to_string();
    let full = if cleaned.is_empty() { text } else { cleaned };
    let message = redact_userinfo(&full);

    let classified = classify_error(error);
    Failure {
        message,
        reason: classified.as_ref().map(|c| c.reason),
        path: classified.and_then(|c| c.path),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        backup_repo, cancelled_error, cancelled_error_marked, classify_http_status,
        clear_active_progress, describe_error, init_repo, object_path, progress_slots,
        read_frame_at, repo_layout, set_active_progress, set_current_stage, set_repo,
        BackupItem, BackupRequest, BytesProgress, Failure, ProgressCtx, Reason, WireError,
    };
    use rustic_core::RusticProgress;
    use std::sync::{Arc, Mutex};

    /// 8 字节对齐的槽区（真机上来自 mmap，页对齐）。
    fn test_region() -> Vec<u64> {
        vec![0u64; progress_slots::REGION_SIZE.div_ceil(8)]
    }

    /// 测试用的 stage 清单（真机上由 Kotlin 的 `SnapshotKind` 传进来）。
    const TEST_STAGES: [&str; 15] = [
        "apk", "obb", "user", "user_de", "data", "permissions", "ssaid", "icon", "dir", "wifi",
        "contacts", "calls", "sms", "mms", "media",
    ];

    /// 读某一格里的 JSON，找不到就 panic。
    fn slot_json(ptr: *const u8, stage: &str) -> serde_json::Value {
        let slot = TEST_STAGES.iter().position(|s| *s == stage).expect("清单里没有这个 stage");
        let (_, body) = unsafe { progress_slots::read_slot(ptr, slot) }.expect("这一格没写过");
        let text = String::from_utf8(body).expect("正文不是 UTF-8");
        serde_json::from_str(&text).expect("正文不是合法 JSON")
    }

    /// 私有选项解析后摘掉，值夹到 [1, 8]。
    #[test]
    fn upload_parallel_option_is_private_and_clamped() {
        let parse = |value: Option<&str>| {
            let mut map = std::collections::BTreeMap::new();
            if let Some(value) = value {
                map.insert(super::OPT_UPLOAD_PARALLEL.to_string(), value.to_string());
            }
            let n = super::take_upload_parallel(&mut map);
            assert!(map.is_empty(), "私有选项不能漏给 rustic_backend");
            n
        };
        assert_eq!(parse(None), 1);
        assert_eq!(parse(Some("4")), 4);
        assert_eq!(parse(Some(" 6 ")), 6);
        assert_eq!(parse(Some("0")), 1);
        assert_eq!(parse(Some("99")), super::MAX_UPLOAD_PARALLEL);
        assert_eq!(parse(Some("abc")), 1);
        assert_eq!(parse(Some("-2")), 1);
    }

    /// Backtrace 是 Display 的最后一节，从源头截断，日志和 UI 都不再出现这一段。
    #[test]
    fn describe_error_drops_backtrace_section() {
        let err = rustic_core::RusticError::new(
            rustic_core::ErrorKind::Other,
            "No space left on device",
        );
        let failure = describe_error(&err);
        let text = &failure.message;
        assert!(text.contains("No space left on device"), "{text}");
        assert!(!text.contains("Backtrace"), "{text}");
        assert!(!text.contains("disabled backtrace"), "{text}");
        assert!(!text.contains("RUST_BACKTRACE"), "{text}");
        // 认不出原因时不能硬猜一个类别：主进程会拿原文兜底，编错了比不编更糟
        assert_eq!(failure.reason, None, "{text}");
    }

    /// 404 单独归类并带路径；401/403 不变；5xx 不动仍归连不上；其他 4xx 归拒绝请求。
    #[test]
    fn classify_http_status_maps_code_and_path() {
        let url = reqwest::Url::parse("http://user:pass@127.0.0.1:1234/data/foxxxaskdjfasa")
            .expect("url");
        let not_found = classify_http_status(404, Some(&url));
        assert_eq!(not_found.reason, Reason::NotFound);
        assert_eq!(not_found.path.as_deref(), Some("data/fo/foxxxaskdjfasa"));
        // 404 停批但不算断连
        assert!(not_found.reason.aborts_operation());
        assert!(!not_found.reason.is_transport());

        assert_eq!(classify_http_status(401, Some(&url)).reason, Reason::Auth);
        assert_eq!(classify_http_status(403, Some(&url)).reason, Reason::Auth);
        assert_eq!(classify_http_status(500, Some(&url)).reason, Reason::Unreachable);
        assert_eq!(classify_http_status(503, Some(&url)).reason, Reason::Unreachable);
        assert_eq!(classify_http_status(400, Some(&url)).reason, Reason::RemoteHttp);
        assert_eq!(classify_http_status(429, Some(&url)).reason, Reason::RemoteHttp);
        assert!(classify_http_status(400, Some(&url)).reason.aborts_operation());
        assert!(!classify_http_status(400, Some(&url)).reason.is_transport());
        // 没状态码以外的其他状态码不编原因
        assert_eq!(classify_http_status(302, Some(&url)).reason, Reason::Unreachable);
    }

    /// cancel 短路错误带着首个失败的分类：并发恢复里 rayon 先抛短路错误时，
    /// 404 的路径不能退化成「连不上」。
    #[test]
    fn cancelled_error_keeps_first_failure_classification() {
        let not_found = super::Classified::with_path(
            Reason::NotFound,
            Some("data/25/25fd1734".to_string()),
        );
        let marked = cancelled_error_marked(&not_found);
        // 实际链路上还会被 "恢复 <id> 失败：" 这类上下文包一层
        let wrapped = rustic_core::RusticError::new(
            rustic_core::ErrorKind::Other,
            format!("恢复 abc 失败：{marked}"),
        );
        let failure = describe_error(&wrapped);
        assert_eq!(failure.reason, Some(Reason::NotFound));
        assert_eq!(failure.path.as_deref(), Some("data/25/25fd1734"));

        // 无路径的原因（4xx 拒绝请求）也能带回来
        let rejected = super::Classified::new(Reason::RemoteHttp);
        let marked = cancelled_error_marked(&rejected);
        let failure = describe_error(&marked);
        assert_eq!(failure.reason, Some(Reason::RemoteHttp));
        assert_eq!(failure.path, None);

        // 普通短路（整理取消估算）没有标记，仍按文本兜底成 Unreachable
        let plain = cancelled_error();
        assert_eq!(describe_error(&plain).reason, Some(Reason::Unreachable));
    }

    /// 路径从 URL 的 path 取，丢掉 scheme/host/端口；data/<id> 按 id 前两位还原分桶。
    #[test]
    fn object_path_follows_repo_layout() {
        let path = |s: &str| object_path(&reqwest::Url::parse(s).expect("url"));
        assert_eq!(
            path("http://***@127.0.0.1:1234/data/abcdef").as_deref(),
            Some("data/ab/abcdef")
        );
        assert_eq!(
            path("http://127.0.0.1:1234/snapshots/abcdef").as_deref(),
            Some("snapshots/abcdef")
        );
        assert_eq!(
            path("http://127.0.0.1:1234/index/abcdef").as_deref(),
            Some("index/abcdef")
        );
        assert_eq!(
            path("http://127.0.0.1:1234/keys/abcdef").as_deref(),
            Some("keys/abcdef")
        );
        assert_eq!(path("http://127.0.0.1:1234/config").as_deref(), Some("config"));
        assert_eq!(path("http://127.0.0.1:1234/data/"), None);
        assert_eq!(path("http://127.0.0.1:1234/other/abcdef"), None);
        assert_eq!(path("http://127.0.0.1:1234/"), None);
    }

    /// 协议透传 path；加前缀上下文后 path 不丢；非 404 不写 path。
    #[test]
    fn wire_error_carries_path_and_context_keeps_it() {
        let failure = Failure {
            message: "boom".into(),
            reason: Some(Reason::NotFound),
            path: Some("data/fo/abc".into()),
        }
        .context("备份 data 失败：");
        let json = serde_json::to_string(&WireError::from(failure)).expect("json");
        assert!(json.contains("\"reason\":\"not_found\""), "{json}");
        assert!(json.contains("\"path\":\"data/fo/abc\""), "{json}");
        assert!(json.contains("备份 data 失败：boom"), "{json}");

        let auth = serde_json::to_string(&WireError::from(Failure {
            message: "x".into(),
            reason: Some(Reason::Auth),
            path: None,
        }))
        .expect("json");
        assert!(!auth.contains("path"), "{auth}");
    }

    /// 凭据现在是进程级静态状态，测试必须串行跑，否则会互相覆盖仓库路径。
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// 整包切片的边界：范围内原样切出，越界必须报错而不是给一段短的。
    ///
    /// 给短字节是最坏的结果：上层拿到一段长度不对的密文，报出来的错会是「解密失败」，
    /// 和真正的密钥问题混在一起，查起来毫无线索。
    #[test]
    fn slice_pack_rejects_out_of_range() {
        let pack = bytes::Bytes::from_static(b"0123456789");
        assert_eq!(&super::slice_pack(&pack, 2, 3).unwrap()[..], b"234");
        assert_eq!(&super::slice_pack(&pack, 0, 10).unwrap()[..], b"0123456789");
        // 刚好在末尾的零长度是合法的
        assert!(super::slice_pack(&pack, 10, 0).unwrap().is_empty());
        assert!(super::slice_pack(&pack, 8, 4).is_err(), "跨出末尾应该报错");
        assert!(super::slice_pack(&pack, 11, 0).is_err(), "起点越界应该报错");
    }

    /// 窗口切片的边界：窗口内原样切出，覆盖不到就返回 None（让调用方退回直读）。
    ///
    /// 这里绝不能 panic 也不能给短字节：窗口是共享静态缓存，任一路读踩空都会影响
    /// 别的线程；给短字节则会让上层解出长度不对的数据，错报成「解密失败」。
    #[test]
    fn slice_window_bounds() {
        let window = bytes::Bytes::from_static(b"0123456789");
        // 窗口起点 100，请求落在窗口内
        assert_eq!(&super::slice_window(&window, 100, 102, 3).unwrap()[..], b"234");
        assert_eq!(&super::slice_window(&window, 100, 100, 10).unwrap()[..], b"0123456789");
        assert!(super::slice_window(&window, 100, 110, 0).unwrap().is_empty());
        // 越过窗口末尾：说明窗口没盖住请求段（尾部窗口 / 包被截断）
        assert!(super::slice_window(&window, 100, 108, 4).is_none(), "跨出窗口末尾应该返回 None");
        assert!(super::slice_window(&window, 100, 110, 1).is_none());
        // 起点在窗口之前：offset - start 会下溢，必须先判掉
        assert!(super::slice_window(&window, 100, 99, 1).is_none(), "起点早于窗口应该返回 None");
    }

    fn setup_repo(path: &str) -> std::sync::MutexGuard<'static, ()> {
        let guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set_repo(path, "rustic", Default::default());
        init_repo(path, "rustic", &Default::default(), true).expect("init 应该成功");
        guard
    }

    #[test]
    fn backup_creates_snapshot() {
        let base = std::env::temp_dir().join(format!("rustic-backup-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src_dir = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("hello.txt"), b"hello rustic").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "apk".to_string(),
                label: "com.example:apk".to_string(),
                tags: vec![
                    "com.example".to_string(),
                    "user:0".to_string(),
                    "1700000000".to_string(),
                ],
                sources: vec![src_dir.to_string_lossy().to_string()],
                as_path: None,
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        // 这条测的是快照本身，不关心进度：用空实现，省掉对齐问题
        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).expect("backup 应该成功");

        let snapshots = repo_dir.join("snapshots");
        let count = std::fs::read_dir(&snapshots).map(|d| d.count()).unwrap_or(0);
        assert!(count > 0, "没有生成快照");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 端到端：rustic 的字节进度必须真的流到共享内存里。
    ///
    /// 这条链路有三处容易断，任何一处都会让帧被静默丢弃、UI 永远停在不确定态：
    /// `is_hidden()` 返回 true、`no_scan = true`、全局进度端没挂上。
    #[test]
    fn backup_emits_byte_progress() {
        let base = std::env::temp_dir().join(format!("rustic-byte-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src_dir = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src_dir).unwrap();
        std::fs::write(src_dir.join("hello.txt"), b"hello rustic").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        // setup_repo 持着 TEST_LOCK：进度端是全局的，不能和别的测试并行
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "user".to_string(),
                label: "com.example:user".to_string(),
                tags: vec!["com.example".to_string()],
                sources: vec![src_dir.to_string_lossy().to_string()],
                as_path: None,
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        let mut mem = test_region();
        let ptr = mem.as_mut_ptr() as *mut u8;
        let progress = Arc::new(unsafe { ProgressCtx::borrowed(ptr, &TEST_STAGES) });

        set_current_stage("");
        set_active_progress(progress.clone());
        let result = backup_repo(&request, progress);
        clear_active_progress();
        result.expect("backup 应该成功");

        // 字节进度和步骤状态写在同一格里：收尾后这一格必须是「完成 + 有分母」
        let value = slot_json(ptr, "user");
        assert_eq!(value["state"], "done", "{value}");
        assert!(
            value["total"].as_u64().unwrap_or(0) > 0,
            "字节进度的总量一直是 0：{value}"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn init_creates_repository() {
        let dir = std::env::temp_dir().join(format!("rustic-bridge-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.to_string_lossy().to_string();
        let _guard = setup_repo(&path);

        // 初始化后仓库目录里应该有 config 文件
        assert!(dir.join("config").exists(), "仓库缺少 config 文件");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 建一个空仓库并返回目录，供「结构」类测试复用。
    fn init_temp_repo(prefix: &str, password: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("{prefix}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        init_repo(&dir.to_string_lossy(), password, &Default::default(), true)
            .expect("首次建库应成功");
        dir
    }

    /// 密码错：config 和 key 都在、只是解不开 —— 必须报密码。
    #[test]
    fn init_reports_wrong_password() {
        let dir = init_temp_repo("rustic-pwd-test", "right-password");

        let error = init_repo(
            &dir.to_string_lossy(),
            "wrong-password",
            &Default::default(),
            false,
        )
        .expect_err("密码错必须失败");

        assert_eq!(error.reason, Some(Reason::Password), "{}", error.message);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 空目录：五类都不存在 —— 主进程据此走「建库」。
    #[test]
    fn repo_layout_reports_empty_dir() {
        let dir = std::env::temp_dir().join(format!("rustic-layout-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let layout = repo_layout(&dir.to_string_lossy(), &Default::default()).unwrap();

        assert!(!layout.config, "空目录不该有 config");
        assert!(!layout.keys, "空目录不该有 keys");
        assert!(!layout.data && !layout.index && !layout.snapshots);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 刚建好的仓库五类都在：rustic 的 init 会把 data / index / snapshots 建成空目录。
    /// 主进程据此判「完整」→ 直接打开。
    #[test]
    fn repo_layout_after_init_reports_all_five() {
        let dir = init_temp_repo("rustic-layout-test", "rustic");

        let layout = repo_layout(&dir.to_string_lossy(), &Default::default()).unwrap();

        assert!(layout.config, "config 应该存在");
        assert!(layout.keys, "keys 应该存在");
        assert!(layout.data, "data 应该存在（init 会建空目录）");
        assert!(layout.index, "index 应该存在");
        assert!(layout.snapshots, "snapshots 应该存在");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 删掉 keys：config 还在 —— 主进程据此报「仓库目录有缺失」，而不是密码错。
    #[test]
    fn repo_layout_sees_missing_keys() {
        let dir = init_temp_repo("rustic-layout-nokeys", "rustic");
        std::fs::remove_dir_all(dir.join("keys")).unwrap();

        let layout = repo_layout(&dir.to_string_lossy(), &Default::default()).unwrap();

        assert!(layout.config, "config 还在");
        assert!(!layout.keys, "keys 已被删掉");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn backup_multiple_sources() {
        let base = std::env::temp_dir().join(format!("rustic-multi-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let dir_a = base.join("a");
        let dir_b = base.join("b");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&dir_a).unwrap();
        std::fs::create_dir_all(&dir_b).unwrap();
        std::fs::write(dir_a.join("a.txt"), b"aaaaaaaaaa").unwrap();
        std::fs::write(dir_b.join("b.txt"), b"bbbbbbbbbbbb").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "user".to_string(),
                label: "com.example:user".to_string(),
                tags: vec!["com.example".to_string()],
                sources: vec![
                    dir_a.to_string_lossy().to_string(),
                    dir_b.to_string_lossy().to_string(),
                ],
                as_path: None,
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).expect("backup 应该成功");

        // 用仓库 API 读回快照，确认两个源目录的内容都进去了
        let backends =
            super::repository_backends(&repo, &Default::default(), super::Budget::Fast, None, false, false)
                .unwrap();
        let mut options = rustic_core::RepositoryOptions::default();
        options.no_cache = true;
        let opened = rustic_core::Repository::new(&options, &backends)
            .unwrap()
            .open(&rustic_core::Credentials::password("rustic"))
            .unwrap()
            .to_indexed_ids()
            .unwrap();

        let ids: Vec<String> = std::fs::read_dir(repo_dir.join("snapshots"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        let snaps = opened.get_snapshots(&ids).unwrap();
        println!("snaps={} details={:?}", snaps.len(), snaps.iter().map(|s| (s.label.clone(), s.summary.as_ref().map(|x| x.total_bytes_processed))).collect::<Vec<_>>());
        let total: u64 = snaps.iter().filter_map(|s| s.summary.as_ref()).map(|s| s.total_bytes_processed).sum();
        assert_eq!(total, 22, "两个源目录的内容都应该被备份，实际 {total} 字节");
    }

    #[test]
    fn backup_with_as_path() {
        let base = std::env::temp_dir().join(format!("rustic-asp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let dir = base.join("data");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(dir.join("files")).unwrap();
        std::fs::write(dir.join("files").join("a.txt"), b"aaaaaaaaaa").unwrap();
        std::fs::write(dir.join("base.apk"), b"bbbbbbbbbbbb").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        // 目录：as_path = 包名；文件：as_path = 文件名
        let request = BackupRequest {
            items: vec![
                BackupItem {
                    stage: "user".to_string(),
                    label: "pkg:user".to_string(),
                    tags: vec!["pkg".to_string()],
                    sources: vec![dir.to_string_lossy().to_string()],
                    as_path: Some("com.example".to_string()),
                    skip_reason: None,
                    description: None,
                    parent: None,
                    excludes: Vec::new(),
                    ignore_inode: false,
                },
                BackupItem {
                    stage: "apk".to_string(),
                    label: "pkg:apk".to_string(),
                    tags: vec!["pkg".to_string()],
                    sources: vec![dir.join("base.apk").to_string_lossy().to_string()],
                    as_path: Some("base.apk".to_string()),
                    skip_reason: None,
                    description: None,
                    parent: None,
                    excludes: Vec::new(),
                    ignore_inode: false,
                },
            ],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).expect("带 as_path 的备份应该成功");

        let ids: Vec<String> = std::fs::read_dir(repo_dir.join("snapshots"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(ids.len(), 2, "应该生成两个快照");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn list_snapshots_by_label_prefix() {
        let base = std::env::temp_dir().join(format!("rustic-list-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![
                BackupItem {
                    stage: "apk".to_string(),
                    label: "com.example:apk".to_string(),
                    tags: vec![
                        "com.example".to_string(),
                        "version:1.0(1)".to_string(),
                        "user:owner".to_string(),
                        "1700000000000".to_string(),
                    ],
                    sources: vec![src.to_string_lossy().to_string()],
                    as_path: Some("com.example".to_string()),
                    skip_reason: None,
                    description: None,
                    parent: None,
                    excludes: Vec::new(),
                    ignore_inode: false,
                },
                BackupItem {
                    stage: "icon".to_string(),
                    label: "com.example:icon".to_string(),
                    tags: vec!["com.example".to_string()],
                    sources: vec![src.join("a.txt").to_string_lossy().to_string()],
                    as_path: Some("icon.png".to_string()),
                    skip_reason: None,
                    description: None,
                    parent: None,
                    excludes: Vec::new(),
                    ignore_inode: false,
                },
            ],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).unwrap();

        let list = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .expect("查询应该成功");

        assert_eq!(list.len(), 2, "两个快照都应该被 label 前缀匹配到");

        // 前缀相同的另一个包名不能被误伤
        let other = super::list_snapshots(&super::ListRequest {
            package_name: "com.exam".to_string(),
        })
        .expect("查询应该成功");
        assert!(other.is_empty(), "com.exam 不应该匹配 com.example 的快照");

        let none = super::list_snapshots(&super::ListRequest {
            package_name: "com.other".to_string(),
        })
        .expect("查询应该成功");
        assert!(none.is_empty(), "别的包名不应该匹配到快照");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn update_and_remove_description() {
        let base = std::env::temp_dir().join(format!("rustic-desc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let item = |stage: &str| BackupItem {
            stage: stage.to_string(),
            label: format!("com.example:{stage}"),
            tags: vec![
                "com.example".to_string(),
                "version:1.0(1)".to_string(),
                "1700000000000".to_string(),
            ],
            sources: vec![src.to_string_lossy().to_string()],
            as_path: Some("com.example".to_string()),
            skip_reason: None,
            description: None,
            parent: None,
            excludes: Vec::new(),
            ignore_inode: false,
        };

        let request = BackupRequest {
            items: vec![item("apk"), item("user")],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).unwrap();

        let ids: Vec<String> = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .unwrap()
        .into_iter()
        .map(|s| s.id)
        .collect();
        assert_eq!(ids.len(), 2);

        // 写入备注
        super::update_descriptions(&super::UpdateDescriptionRequest {
            ids: ids.clone(),
            description: Some("更新前备份".to_string()),
        })
        .expect("写备注应该成功");

        let after: Vec<_> = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .unwrap();
        assert_eq!(after.len(), 2, "改备注后数量不应该变");
        assert!(
            after.iter().all(|s| s.description.as_deref() == Some("更新前备份")),
            "两个快照都应该带上备注"
        );

        // 移除备注
        let new_ids: Vec<String> = after.iter().map(|s| s.id.clone()).collect();
        super::update_descriptions(&super::UpdateDescriptionRequest {
            ids: new_ids,
            description: None,
        })
        .expect("移除备注应该成功");

        let cleared: Vec<_> = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .unwrap();
        assert_eq!(cleared.len(), 2);
        assert!(cleared.iter().all(|s| s.description.is_none()), "备注应该被清空");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn restore_snapshot_to_dest() {
        let base = std::env::temp_dir().join(format!("rustic-restore-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        let out = base.join("out");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(src.join("sub")).unwrap();
        std::fs::write(src.join("a.txt"), b"hello world").unwrap();
        std::fs::write(src.join("sub").join("b.bin"), b"0123456789").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "user".to_string(),
                label: "com.example:user".to_string(),
                tags: vec!["com.example".to_string()],
                sources: vec![src.to_string_lossy().to_string()],
                as_path: Some("com.example".to_string()),
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).unwrap();

        let snap = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .unwrap()
        .into_iter()
        .next()
        .unwrap();

        // 目标目录里放个快照没有的文件，恢复后应该被删掉
        std::fs::create_dir_all(out.join("com.example")).unwrap();
        std::fs::write(out.join("com.example").join("stale.txt"), b"stale").unwrap();

        super::restore_snapshots(&super::RestoreRequest {
            items: vec![super::RestoreItem {
                id: snap.id,
                dest: out.to_string_lossy().to_string(),
                delete: true,
                stage: "user".to_string(),
            }],
            siblings: Vec::new(),
        })
        .expect("恢复应该成功");

        assert_eq!(
            std::fs::read(out.join("com.example").join("a.txt")).unwrap(),
            b"hello world"
        );
        assert_eq!(
            std::fs::read(out.join("com.example").join("sub").join("b.bin")).unwrap(),
            b"0123456789"
        );
        assert!(
            !out.join("com.example").join("stale.txt").exists(),
            "delete 应该清掉快照里没有的文件"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 目录一多，恢复结果必须逐字节一致。
    ///
    /// 这条测试盯的是 [PACK_CACHE]：目录遍历现在把 tree 包整包拉下来，每个目录的树都
    /// 从内存切。切错一个字节，解出来就是垃圾 —— 多数情况会直接报解密失败，但错位后
    /// 长度刚好对得上时，解出来的树「看起来是合法的」，只有逐字节比对才抓得住。
    #[test]
    fn restore_many_directories_matches_bytes() {
        let base =
            std::env::temp_dir().join(format!("rustic-restore-many-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        let out = base.join("out");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();

        // 40 个目录 × 50 个文件，每个内容都不一样：位置错一位就能看出来。
        let mut expected: std::collections::BTreeMap<String, Vec<u8>> =
            std::collections::BTreeMap::new();
        for d in 0..40u32 {
            let dir = src.join(format!("d{d:02}"));
            std::fs::create_dir_all(dir.join("nested")).unwrap();
            for f in 0..25u32 {
                let seed = d * 25 + f;
                let top = vec![seed as u8; 700 + (seed % 97) as usize];
                std::fs::write(dir.join(format!("f{f:02}.bin")), &top).unwrap();
                expected.insert(format!("d{d:02}/f{f:02}.bin"), top);

                let deep = vec![(seed + 1) as u8; 300 + (seed % 53) as usize];
                std::fs::write(dir.join("nested").join(format!("f{f:02}.bin")), &deep).unwrap();
                expected.insert(format!("d{d:02}/nested/f{f:02}.bin"), deep);
            }
        }

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "user".to_string(),
                label: "com.example:user".to_string(),
                tags: vec!["com.example".to_string()],
                sources: vec![src.to_string_lossy().to_string()],
                as_path: Some("com.example".to_string()),
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).unwrap();

        let snap = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .unwrap()
        .into_iter()
        .next()
        .unwrap();

        let before = super::PACK_CACHE.full_reads();
        let windows_before = (super::DATA_WINDOWS.reads(), super::DATA_WINDOWS.hits());
        super::restore_snapshots(&super::RestoreRequest {
            items: vec![super::RestoreItem {
                id: snap.id,
                dest: out.to_string_lossy().to_string(),
                delete: false,
                stage: "user".to_string(),
            }],
            siblings: Vec::new(),
        })
        .expect("恢复应该成功");

        // 一条测试同时占着 TEST_LOCK，所以这个差值是干净的：只要有 1 次整包读，
        // 就说明目录遍历真的走了新路径（改之前这条路一次都不会被走到）。
        assert!(
            super::PACK_CACHE.full_reads() > before,
            "目录遍历应该走整包读，实际一次都没走"
        );

        // 数据块走的是窗口读：2000 个文件（约 2 MB）落在同一个包里，第一次读把窗口
        // 拉下来，后面的块都该是命中 —— 命中数必须远多于真实读次数。
        let reads = super::DATA_WINDOWS.reads() - windows_before.0;
        let hits = super::DATA_WINDOWS.hits() - windows_before.1;
        assert!(reads > 0, "数据块应该走窗口读，实际一次窗口读都没有");
        assert!(
            hits > reads,
            "同窗口的块应该命中缓存（命中 {hits} 次 / 窗口读 {reads} 次）"
        );

        for (rel, body) in &expected {
            let got = std::fs::read(out.join("com.example").join(rel))
                .unwrap_or_else(|e| panic!("{rel} 没恢复出来：{e}"));
            assert_eq!(&got, body, "{rel} 内容不一致");
        }

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 恢复的字节进度：总量直接来自快照元数据（不用扫盘），写文件时按文件大小累加。
    #[test]
    fn restore_emits_byte_progress() {
        let base =
            std::env::temp_dir().join(format!("rustic-restore-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        let out = base.join("out");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&out).unwrap();

        // 64 KiB 整块，断言时能精确对上
        std::fs::write(src.join("a.bin"), vec![7u8; 64 * 1024]).unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "user".to_string(),
                label: "com.example:user".to_string(),
                tags: vec!["com.example".to_string()],
                sources: vec![src.to_string_lossy().to_string()],
                as_path: Some("com.example".to_string()),
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        let backup_progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, backup_progress).expect("backup 应该成功");

        let snap = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .unwrap()
        .into_iter()
        .next()
        .unwrap();

        let mut mem = test_region();
        let ptr = mem.as_mut_ptr() as *mut u8;
        set_current_stage("");
        set_active_progress(Arc::new(unsafe { ProgressCtx::borrowed(ptr, &TEST_STAGES) }));

        let result = super::restore_snapshots(&super::RestoreRequest {
            items: vec![super::RestoreItem {
                id: snap.id,
                dest: out.to_string_lossy().to_string(),
                delete: false,
                stage: "user".to_string(),
            }],
            siblings: Vec::new(),
        });
        clear_active_progress();
        result.expect("恢复应该成功");

        // 恢复的字节进度落在 user 这一格：分母必须等于文件大小
        let value = slot_json(ptr, "user");
        assert_eq!(
            value["total"].as_u64().unwrap_or(0),
            64 * 1024,
            "恢复的分母应该等于文件大小：{value}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// tag 用 `|` 拼成一个整体，写入读回顺序不变（多个 tag 会被 BTreeSet 排序）。
    #[test]
    fn single_tag_survives_roundtrip() {
        let base = std::env::temp_dir().join(format!("rustic-tags-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hi").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "apk".to_string(),
                label: "com.example:apk".to_string(),
                tags: vec!["酷安|1.10.2(2410151)|机主|1792520620636".to_string()],
                sources: vec![src.to_string_lossy().to_string()],
                as_path: Some("base.apk".to_string()),
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).unwrap();

        let snap = super::list_snapshots(&super::ListRequest {
            package_name: "com.example".to_string(),
        })
        .unwrap()
        .into_iter()
        .next()
        .unwrap();

        assert_eq!(
            snap.tags.to_string(),
            "酷安|1.10.2(2410151)|机主|1792520620636",
            "单个 tag 里的顺序不会被 rustic 打乱"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn frame_roundtrip() {
        let mut buffer = vec![0u8; 1024];
        let ptr = buffer.as_mut_ptr();
        let capacity = buffer.len();

        let json = br#"{"package_name":"com.example"}"#;
        let header = (json.len() as i32).to_be_bytes();
        unsafe {
            std::ptr::copy_nonoverlapping(header.as_ptr(), ptr, 4);
            std::ptr::copy_nonoverlapping(json.as_ptr(), ptr.add(4), json.len());
        }

        let bytes = read_frame_at(ptr, capacity, 0).expect("读取帧失败");
        assert_eq!(bytes, json);
    }

    /// 清进度端必须真的清掉。
    ///
    /// 这里曾经写成 `clean_progress(|_| {})`（空操作）：主进程关掉共享内存后，
    /// Rust 还挂着指向它的指针，再写就是 SIGSEGV（栈落在槽正文的偏移上）。
    #[test]
    fn clear_active_progress_really_clears() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut mem = test_region();
        let ptr = mem.as_mut_ptr() as *mut u8;
        set_active_progress(Arc::new(unsafe { ProgressCtx::borrowed(ptr, &TEST_STAGES) }));
        assert!(
            super::active_or_detached_progress().board.is_some(),
            "装完应该有进度端"
        );

        clear_active_progress();
        assert!(
            super::active_or_detached_progress().board.is_none(),
            "清完必须没有进度端，否则主进程关掉内存后 Rust 会往死内存里写"
        );
    }

    /// 槽内容是**跨进程协议**：字段名必须和 Kotlin 侧 `BackupProgress` 对得上，
    /// 否则「有几个文件没读到」这条信息会静默丢掉，界面又变回「备份成功」。
    #[test]
    fn slot_carries_error_count() {
        let mut mem = test_region();
        let ptr = mem.as_mut_ptr() as *mut u8;
        let progress = unsafe { ProgressCtx::borrowed(ptr, &TEST_STAGES) };

        progress.emit_done("data", Some(12), 3);
        let value = slot_json(ptr, "data");
        assert_eq!(value["stage"], "data");
        assert_eq!(value["state"], "done");
        assert_eq!(value["files"], 12);
        assert_eq!(value["errors"], 3);
    }

    /// 字节进度也落在同一格里：Kotlin 侧 `BackupProgress` 的 `total` / `current`
    /// 必须和这里对得上，否则进度条永远停在不确定态。
    #[test]
    fn slot_carries_total_and_current() {
        // 进度端是全局的，和别的测试同时写会互相覆盖
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        let mut mem = test_region();
        let ptr = mem.as_mut_ptr() as *mut u8;

        set_current_stage("data");
        set_active_progress(Arc::new(unsafe { ProgressCtx::borrowed(ptr, &TEST_STAGES) }));

        let progress = BytesProgress::default();
        progress.set_length(1000);
        progress.inc(250);
        // inc 有 200ms 节流，finish 是强制写，正好把累计值带出来
        progress.finish();
        clear_active_progress();

        let value = slot_json(ptr, "data");
        assert_eq!(value["stage"], "data");
        assert_eq!(value["total"], 1000);
        assert_eq!(value["current"], 250);
        // 只收到字节进度、还没有步骤帧时，状态按「跑着」算
        assert_eq!(value["state"], "running");
    }

    /// 整理仓库的阶段进度：rustic 的计数 / 转圈 / 字节回调只看槽清单白名单，
    /// 空前缀的阶段靠 `set_title` 补 stage；不在白名单里的前缀（备份内部的计数）不能写进槽。
    #[test]
    fn bridge_progress_maps_whitelisted_stages() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // 整理仓库槽清单的顺序（和 Kotlin `PruneStage` 一致）
        const PRUNE_STAGES: [&str; 4] = [
            "reading index...",
            "reading snapshots...",
            "repacking...",
            "rebuilding index...",
        ];
        let mut mem = test_region();
        let ptr = mem.as_mut_ptr() as *mut u8;
        set_current_stage("");
        set_active_progress(Arc::new(unsafe { ProgressCtx::borrowed(ptr, &PRUNE_STAGES) }));

        // 空前缀 + set_title：rustic 的 to_indexed() 就是这么报读索引的
        let index = super::BridgeProgress::new(super::ProgressType::Counter, "");
        index.set_title("reading index...");
        index.set_length(4);
        index.inc(1);
        index.finish();

        // 普通计数：前缀就是 stage
        let snaps = super::BridgeProgress::new(super::ProgressType::Counter, "reading snapshots...");
        snaps.set_length(569);
        snaps.inc(3);
        snaps.finish();

        // 字节进度：前缀在白名单里就用前缀，不能被 CURRENT_STAGE 抢走
        set_current_stage("user");
        let repack = super::BridgeProgress::new(super::ProgressType::Bytes, "repacking...");
        repack.set_length(1000);
        repack.inc(250);
        repack.finish();

        // 转圈阶段只有 announce / finish，没有数值也要占位
        let rebuild = super::BridgeProgress::new(super::ProgressType::Spinner, "rebuilding index...");
        rebuild.finish();

        // 不在白名单里的计数（备份内部前缀）：一格都不能写
        let other = super::BridgeProgress::new(super::ProgressType::Counter, "getting snapshots...");
        other.set_length(9);
        other.finish();

        clear_active_progress();
        set_current_stage("");

        let read = |slot: usize| -> serde_json::Value {
            let (_, body) = unsafe { progress_slots::read_slot(ptr, slot) }.expect("这一格没写过");
            serde_json::from_str(&String::from_utf8(body).unwrap()).unwrap()
        };
        let value = read(0);
        assert_eq!(value["stage"], "reading index...", "{value}");
        assert_eq!(value["total"], 4, "{value}");
        assert_eq!(value["current"], 1, "总量来自 set_length，已处理量只按 inc 累加：{value}");
        assert_eq!(value["state"], "running", "{value}");
        let value = read(1);
        assert_eq!(value["total"], 569, "{value}");
        assert_eq!(value["current"], 3, "{value}");
        let value = read(2);
        assert_eq!(value["total"], 1000, "{value}");
        assert_eq!(value["current"], 250, "{value}");
        let value = read(3);
        assert_eq!(value["stage"], "rebuilding index...", "{value}");
        assert_eq!(value["state"], "running", "{value}");
        for slot in PRUNE_STAGES.len()..progress_slots::SLOT_COUNT {
            assert!(
                unsafe { progress_slots::read_slot(ptr, slot) }.is_none(),
                "不该写到第 {slot} 格"
            );
        }
    }

    /// 端到端：整理仓库时 rustic 的阶段前缀必须真的落进槽里，和 Kotlin `PruneStage` 对得上。
    /// 改 rustic 版本后哪个前缀变了，这条会先红。
    #[test]
    fn prune_reports_stage_progress() {
        let base =
            std::env::temp_dir().join(format!("rustic-prune-progress-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello prune").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "user".to_string(),
                label: "com.example:user".to_string(),
                tags: vec!["com.example".to_string()],
                sources: vec![src.to_string_lossy().to_string()],
                as_path: None,
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };
        backup_repo(&request, Arc::new(ProgressCtx::detached())).expect("backup 应该成功");
        // 再备一次（内容变了）造出第二个索引文件：只有一个「太小」的索引文件时
        // rustic 的 filter_index_files 会直接清空计划，走不到 rebuilding index
        std::fs::write(src.join("a.txt"), b"hello prune again").unwrap();
        backup_repo(&request, Arc::new(ProgressCtx::detached())).expect("第二次 backup 应该成功");

        // 和 Kotlin `PruneStage.entries` 的顺序 / 字符串完全一致
        const PRUNE_STAGES: [&str; 10] = [
            "reading index...",
            "reading snapshots...",
            "finding used blobs...",
            "getting packs from repository...",
            "removing unindexed packs...",
            "rebuilding index...",
            "repacking...",
            "removing old index files...",
            "removing old data packs...",
            "removing old tree packs...",
        ];
        let mut mem = test_region();
        let ptr = mem.as_mut_ptr() as *mut u8;
        set_current_stage("");
        set_active_progress(Arc::new(unsafe { ProgressCtx::borrowed(ptr, &PRUNE_STAGES) }));
        let result = super::prune_repo();
        clear_active_progress();
        result.expect("prune 应该成功");

        let read = |stage: &str| -> Option<serde_json::Value> {
            let slot = PRUNE_STAGES
                .iter()
                .position(|s| *s == stage)
                .expect("测试阶段不在清单里");
            let (_, body) = unsafe { progress_slots::read_slot(ptr, slot) }?;
            serde_json::from_str(&String::from_utf8(body).unwrap()).ok()
        };

        // 只造了一个小备份，repack / 删数据包这些分支不会走到；前面这些必须走到
        for stage in [
            "reading index...",
            "reading snapshots...",
            "finding used blobs...",
            "getting packs from repository...",
            "rebuilding index...",
            "removing old index files...",
        ] {
            let value = read(stage).unwrap_or_else(|| panic!("{stage} 没有写进槽"));
            assert_eq!(value["stage"], stage, "{value}");
            assert_eq!(value["state"], "running", "{value}");
        }
        // 读快照有真实分母（两次备份 = 2 个快照）且读完时已处理量跟上
        let snaps = read("reading snapshots...").unwrap();
        assert_eq!(snaps["total"], 2, "{snaps}");
        assert_eq!(snaps["current"], 2, "{snaps}");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 开始整理后，正在跑的估算必须能立刻停下：后端读写发现代数变了就报错。
    ///
    /// 按 `prune_estimate()` 的搭法开仓库（独立仓库 + `CancelBackend`）：先确认没取消时
    /// `prune_plan` 能跑通，再把代数 +1 模拟「点了开始整理」，同一份仓库上的读写必须报取消。
    #[test]
    fn prune_cancels_in_flight_estimate() {
        use std::sync::atomic::Ordering;

        let base = std::env::temp_dir().join(format!(
            "rustic-estimate-cancel-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&base);
        let repo_dir = base.join("repo");
        let src = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello cancel").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "user".to_string(),
                label: "com.example:user".to_string(),
                tags: vec!["com.example".to_string()],
                sources: vec![src.to_string_lossy().to_string()],
                as_path: None,
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };
        backup_repo(&request, Arc::new(ProgressCtx::detached())).expect("backup 应该成功");

        let generation = super::PRUNE_GENERATION.load(Ordering::SeqCst);
        let config = super::repo_config().unwrap();
        let repository = super::open_repo(&config, super::Budget::Bulk, Some(generation)).unwrap();

        repository
            .prune_plan(&super::prune_options())
            .expect("未取消时 prune_plan 应该成功");

        // 模拟点「开始整理」：代数 +1
        super::PRUNE_GENERATION.fetch_add(1, Ordering::SeqCst);
        let error = repository
            .prune_plan(&super::prune_options())
            .expect_err("整理开始后估算应该被取消");
        assert!(
            error.to_string().contains("cancelled"),
            "取消错误应带 cancelled 标记：{error}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    /// 锁定 = `delete: never`：加锁后删除被拒、解锁后能删。顺带钉住
    /// 「加锁不改数量、id 必变」—— 谁想省掉这次重写，先看这条。
    #[test]
    fn locked_snapshot_cannot_be_deleted() {
        let base = std::env::temp_dir().join(format!("rustic-lock-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);

        let repo_dir = base.join("repo");
        let src = base.join("src");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("a.txt"), b"hello").unwrap();

        let repo = repo_dir.to_string_lossy().to_string();
        let _guard = setup_repo(&repo);

        let request = BackupRequest {
            items: vec![BackupItem {
                stage: "apk".to_string(),
                label: "com.lock:apk".to_string(),
                tags: vec![
                    "com.lock".to_string(),
                    "1.0.0".to_string(),
                    "owner".to_string(),
                    "1700000000000".to_string(),
                ],
                sources: vec![src.to_string_lossy().to_string()],
                as_path: Some("com.lock".to_string()),
                skip_reason: None,
                description: None,
                parent: None,
                excludes: Vec::new(),
                ignore_inode: false,
            }],
            excludes: Vec::new(),
            batch: None,
        };

        let progress = Arc::new(ProgressCtx::detached());
        backup_repo(&request, progress).expect("backup 应该成功");

        let list = || {
            super::list_snapshots(&super::ListRequest {
                package_name: "com.lock".to_string(),
            })
            .expect("查询应该成功")
        };

        let before = list();
        assert_eq!(before.len(), 1);
        assert!(!before[0].locked, "刚备份的快照不应该带锁");
        let original_id = before[0].id.clone();

        super::set_snapshot_lock(&super::SetLockRequest {
            ids: vec![original_id.clone()],
            locked: true,
        })
        .expect("加锁应该成功");

        let locked = list();
        assert_eq!(locked.len(), 1, "加锁不该改变快照数量");
        assert!(locked[0].locked, "加锁后应该标记为 locked");
        assert_ne!(locked[0].id, original_id, "改锁状态必然换 id");

        let skipped = super::delete_snapshots(&super::DeleteRequest {
            ids: vec![locked[0].id.clone()],
        })
        .expect("删除请求本身应该成功返回");
        assert_eq!(skipped, 1, "锁定的快照应该被跳过");
        assert_eq!(list().len(), 1, "锁定的快照必须还在");

        super::set_snapshot_lock(&super::SetLockRequest {
            ids: vec![locked[0].id.clone()],
            locked: false,
        })
        .expect("解锁应该成功");

        let unlocked = list();
        assert!(!unlocked[0].locked, "解锁后不该再带锁");

        let skipped = super::delete_snapshots(&super::DeleteRequest {
            ids: vec![unlocked[0].id.clone()],
        })
        .expect("删除应该成功");
        assert_eq!(skipped, 0, "解锁后不应该有跳过的");
        assert!(list().is_empty(), "解锁后应该能删掉");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// 打开期间触发 `clear()`（`report()` 会清缓存）：不能自锁，也不能写回。
    #[test]
    fn repo_slot_clear_during_open_does_not_deadlock_or_cache() {
        let slot: super::RepoSlot<u32> = super::RepoSlot::new();
        let opens = std::sync::atomic::AtomicUsize::new(0);
        let bump = || opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);

        let first = slot
            .get_or_open_serialized("k".into(), || {
                bump();
                slot.clear();
                Ok(Arc::new(1u32))
            })
            .unwrap();
        assert_eq!(*first, 1);

        let second = slot
            .get_or_open_serialized("k".into(), || {
                bump();
                Ok(Arc::new(2u32))
            })
            .unwrap();
        assert_eq!(*second, 2);
        assert_eq!(opens.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
