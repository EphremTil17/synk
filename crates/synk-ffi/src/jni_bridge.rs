//! The JNI surface of `aa.synk.nativebridge.SynkNative`.
//!
//! Each `Java_*` export is a thin wrapper: it converts arguments, runs a plain Rust function from
//! `calls` under `guarded` (a panic must never unwind into the JVM), and converts the result.
//! The plain functions are what the tests exercise.

use std::panic::{catch_unwind, AssertUnwindSafe};

use jni::objects::{JClass, JObject, JString};
use jni::sys::{jboolean, jint, jlong, jshort, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use tracing::error;

use crate::incoming::parse_hex as parse_key;
use crate::jni_storage::{file_from_fd, JniStorage};
use crate::outgoing::OutItem;

/// Run `f`, returning `fallback` if it panics.
fn guarded<R>(entry: &str, fallback: R, f: impl FnOnce() -> R) -> R {
    catch_unwind(AssertUnwindSafe(f)).unwrap_or_else(|_| {
        error!(entry, "panic caught at the JNI boundary");
        fallback
    })
}

/// Like `guarded`, for the entries that return a Java string: a panic yields `fallback`, never null,
/// because Kotlin declares those results non-null.
fn guarded_text(entry: &str, fallback: &str, f: impl FnOnce() -> String) -> String {
    guarded(entry, fallback.to_owned(), f)
}

const fn jbool(value: bool) -> jboolean {
    if value {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

fn read_string(env: &mut JNIEnv<'_>, s: &JString<'_>) -> Option<String> {
    env.get_string(s).ok().map(Into::into)
}

/// Null only when the string cannot be created, in which case a Java exception is pending.
fn new_jstring(env: &JNIEnv<'_>, text: &str) -> jstring {
    env.new_string(text)
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

/// The engine's id for a transfer id Kotlin holds: the same 64 bits read as unsigned, as events
/// carry them (`events::kotlin_long`), so the PC's ids above `Long.MAX_VALUE` come back intact.
pub const fn id_from_kotlin(id: i64) -> u64 {
    id.cast_unsigned()
}

/// Plain-Rust implementation of every JNI call, over the process-wide engine.
pub mod calls {
    use std::fs::File;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, OnceLock, RwLock};

    use synk_core::logging::report::write_bug_report;
    use synk_core::protocol::MODIFIER_CTRL;
    use tracing::{error, info};

    use crate::engine::Engine;
    use crate::outgoing::OutItem;
    use crate::storage::Storage;
    use crate::{read, write};

    static ENGINE: RwLock<Option<Arc<Engine>>> = RwLock::new(None);
    static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

    fn engine() -> Option<Arc<Engine>> {
        read(&ENGINE).clone()
    }

    /// Start the engine; true when it is running afterwards, including when it already was.
    #[expect(
        clippy::significant_drop_tightening,
        reason = "the write lock stays held across the start, so two callers cannot both start an engine"
    )]
    pub fn init_engine(data_dir: &str, cache_dir: &str, device_name: &str) -> bool {
        let mut slot = write(&ENGINE);
        if slot.is_some() {
            return true;
        }
        let data_dir = Path::new(data_dir);
        let _ = DATA_DIR.set(data_dir.to_owned());
        init_logging(data_dir);
        #[cfg(target_os = "android")]
        crate::crash::install();
        match Engine::start(data_dir, Path::new(cache_dir), device_name) {
            Ok(engine) => {
                *slot = Some(Arc::new(engine));
                true
            }
            Err(err) => {
                error!(error = %err, "failed to start the engine");
                false
            }
        }
    }

    /// Stop the engine and wake `wait_next_event_json`, which then returns `""` for good.
    pub fn shutdown_engine() {
        let engine = write(&ENGINE).take();
        if let Some(engine) = engine {
            engine.shutdown();
        }
    }

    pub fn set_debug_logging(enabled: bool) -> bool {
        let level = if enabled { "debug" } else { "info" };
        let ok = synk_core::logging::set_runtime_level(level);
        info!(level, ok, "updated the runtime log verbosity");
        ok
    }

    /// Path of a fresh bug report, or `""` when none could be written.
    pub fn export_bug_report() -> String {
        let Some(dir) = DATA_DIR.get() else {
            return String::new();
        };
        let (device_name, status) = match engine() {
            Some(engine) => {
                let snapshot = engine.snapshot();
                let status = format!(
                    "connected={}, trusted_hosts={}, discovered_hosts={}",
                    snapshot.connected_host.is_some(),
                    snapshot.trusted_hosts.len(),
                    snapshot.discovered_hosts.len()
                );
                (snapshot.device_name, status)
            }
            None => ("Android".to_owned(), "engine_not_running".to_owned()),
        };
        let log_file = synk_core::logging::current_log_file();
        let report = dir.join("logs").join("synk-bug-report.txt");
        match write_bug_report(
            "Android",
            &device_name,
            &status,
            log_file.as_deref(),
            &report,
        ) {
            Ok(path) => path.display().to_string(),
            Err(err) => {
                error!(error = %err, "failed to write the bug report");
                String::new()
            }
        }
    }

    pub fn snapshot_json() -> String {
        engine()
            .and_then(|engine| serde_json::to_string(&engine.snapshot()).ok())
            .unwrap_or_else(|| "{}".to_owned())
    }

    /// Block for the next event as JSON. `""` (immediately, every time) when the engine is not
    /// running or was shut down; the caller's loop ends on it.
    pub fn wait_next_event_json() -> String {
        engine()
            .and_then(|engine| engine.wait_next_event())
            .map_or_default(|event| {
                serde_json::to_string(&event).unwrap_or_else(|_| "{}".to_owned())
            })
    }

    pub fn connect_host(ip: &str, port: u16, pairing_mode: bool, user_initiated: bool) -> u64 {
        engine().map_or(0, |engine| {
            engine.connect_with_intent(ip, port, pairing_mode, user_initiated)
        })
    }

    pub fn cancel_pairing_attempt(generation: u64) {
        if let Some(engine) = engine() {
            engine.cancel_pairing_attempt(generation);
        }
    }

    pub fn respond_pairing(approve: bool) {
        if let Some(engine) = engine() {
            engine.respond_pairing(approve);
        }
    }

    pub fn disconnect_host() {
        if let Some(engine) = engine() {
            engine.disconnect();
        }
    }

    pub fn forget_host(device_id: &str) {
        if let Some(engine) = engine() {
            if let Err(err) = engine.forget_host(device_id) {
                error!(error = %err, "failed to forget the host");
            }
        }
    }

    pub fn set_clipboard_receive(enabled: bool) {
        if let Some(engine) = engine() {
            engine.set_clipboard_receive(enabled);
        }
    }

    #[expect(
        clippy::cast_sign_loss,
        clippy::cast_possible_truncation,
        reason = "JNI passes the unsigned MotionEvent time in a signed `long`, a negative value is never sent; the modifiers are a bit set of which only defined low bits are kept"
    )]
    pub fn send_pointer(
        dx8: i16,
        dy8: i16,
        wheel_x: i16,
        wheel_y: i16,
        event_nanos: i64,
        modifiers: i32,
    ) -> bool {
        engine().is_some_and(|engine| {
            engine.send_pointer(
                dx8,
                dy8,
                wheel_x,
                wheel_y,
                event_nanos as u64,
                modifiers as u8 & MODIFIER_CTRL,
            )
        })
    }

    #[expect(
        clippy::cast_sign_loss,
        reason = "the mask is a bit set that JNI passes in a signed `int`; `set_buttons` keeps only its low three bits"
    )]
    pub fn set_buttons(mask: i32) -> bool {
        engine().is_some_and(|engine| engine.set_buttons(mask as u32))
    }

    pub fn send_key_text(text: &str) -> bool {
        engine().is_some_and(|engine| engine.send_key_text(text))
    }

    pub fn send_virtual_key(vk: i32, is_down: bool) -> bool {
        u16::try_from(vk)
            .is_ok_and(|vk| engine().is_some_and(|engine| engine.send_virtual_key(vk, is_down)))
    }

    #[must_use]
    pub fn send_clipboard_text(text: String, sensitive: bool) -> bool {
        engine().is_some_and(|engine| engine.send_clipboard_text(text, sensitive))
    }

    pub fn send_image(file: File, size_hint: i64) -> bool {
        engine().is_some_and(|engine| engine.send_image(file, size_hint))
    }

    pub fn set_storage(storage: Arc<dyn Storage>) {
        if let Some(engine) = engine() {
            engine.set_storage(storage);
        }
    }

    pub fn set_files_receive(enabled: bool) {
        if let Some(engine) = engine() {
            engine.set_files_receive(enabled);
        }
    }

    pub fn send_item(item: OutItem) -> bool {
        engine().is_some_and(|engine| engine.send_item(item))
    }

    pub fn stop_transfer(transfer_id: i64, incoming: bool, keep: bool) -> bool {
        let id = super::id_from_kotlin(transfer_id);
        engine().is_some_and(|engine| engine.stop_transfer(id, incoming, keep))
    }

    pub fn stop_group(group_key: [u8; 16], incoming: bool, keep: bool) -> bool {
        engine().is_some_and(|engine| engine.stop_group(group_key, incoming, keep))
    }

    /// `action`: 1 resume, 2 retry, 3 cancel (the wire's `AskAction` numbers).
    pub fn ask(key: [u8; 16], whole_group: bool, action: i32) -> bool {
        let action = match action {
            1 => synk_core::protocol::AskAction::Resume,
            2 => synk_core::protocol::AskAction::Retry,
            3 => synk_core::protocol::AskAction::Cancel,
            _ => return false,
        };
        engine().is_some_and(|engine| engine.ask(key, whole_group, action))
    }

    pub fn finish_group(key: [u8; 16]) {
        if let Some(engine) = engine() {
            engine.finish_group(key);
        }
    }

    pub fn discard_kept(key: [u8; 16], whole_group: bool) {
        if let Some(engine) = engine() {
            engine.discard_kept(key, whole_group);
        }
    }

    pub fn unavailable(key: [u8; 16], whole_group: bool, reason: &str) -> bool {
        engine().is_some_and(|engine| engine.unavailable(key, whole_group, reason))
    }

    /// The kept partials' locations, one per line; `None` while no engine runs.
    pub fn kept_partials() -> Option<String> {
        engine().map(|engine| engine.kept_partials().join("\n"))
    }

    #[cfg(target_os = "android")]
    fn init_logging(data_dir: &Path) {
        use synk_core::logging::file_sink::RotatingFileWriter;
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::reload;
        use tracing_subscriber::util::SubscriberInitExt;

        let log_path = data_dir.join("logs").join("synk.log");
        let (filter_layer, handle) =
            reload::Layer::new(synk_core::logging::build_env_filter("info"));
        let file_layer = tracing_subscriber::fmt::layer()
            .with_ansi(false)
            .with_target(true)
            .with_file(true)
            .with_line_number(true)
            .with_writer(RotatingFileWriter::new(log_path.clone()));
        let android_layer = tracing_android::layer("SynkRust").ok();
        if tracing_subscriber::registry()
            .with(filter_layer)
            .with(file_layer)
            .with(android_layer)
            .try_init()
            .is_ok()
        {
            synk_core::logging::register_external_logger(handle, log_path);
        }
    }

    #[cfg(not(target_os = "android"))]
    fn init_logging(data_dir: &Path) {
        synk_core::logging::init_logging_with_file(
            &synk_core::config::LogConfig {
                level: "info".to_owned(),
                color: true,
                show_targets: false,
            },
            Some(data_dir.join("logs").join("synk.log")),
        );
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_initEngine(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    data_dir: JString<'_>,
    cache_dir: JString<'_>,
    device_name: JString<'_>,
) -> jboolean {
    guarded("initEngine", JNI_FALSE, || {
        let (Some(data_dir), Some(cache_dir)) = (
            read_string(&mut env, &data_dir),
            read_string(&mut env, &cache_dir),
        ) else {
            return JNI_FALSE;
        };
        let name = read_string(&mut env, &device_name).unwrap_or_else(|| "Android".to_owned());
        jbool(calls::init_engine(&data_dir, &cache_dir, &name))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_shutdownEngine(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    guarded("shutdownEngine", (), calls::shutdown_engine);
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_setDebugLogging(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    enabled: jboolean,
) -> jboolean {
    guarded("setDebugLogging", JNI_FALSE, || {
        jbool(calls::set_debug_logging(enabled == JNI_TRUE))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_exportBugReport(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let path = guarded_text("exportBugReport", "", calls::export_bug_report);
    new_jstring(&env, &path)
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_getSnapshotJson(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let json = guarded_text("getSnapshotJson", "{}", calls::snapshot_json);
    new_jstring(&env, &json)
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_waitNextEventJson(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let json = guarded_text("waitNextEventJson", "", calls::wait_next_event_json);
    new_jstring(&env, &json)
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_connectHost(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    ip: JString<'_>,
    port: jint,
    pairing_mode: jboolean,
    user_initiated: jboolean,
) -> jlong {
    guarded("connectHost", 0, || {
        if let (Some(ip), Ok(port)) = (read_string(&mut env, &ip), u16::try_from(port)) {
            calls::connect_host(
                &ip,
                port,
                pairing_mode == JNI_TRUE,
                user_initiated == JNI_TRUE,
            )
            .cast_signed()
        } else {
            0
        }
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_cancelPairingAttempt(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    generation: jlong,
) {
    guarded("cancelPairingAttempt", (), || {
        calls::cancel_pairing_attempt(generation.cast_unsigned());
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_respondPairing(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    approve: jboolean,
) {
    guarded("respondPairing", (), || {
        calls::respond_pairing(approve == JNI_TRUE);
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_disconnectHost(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    guarded("disconnectHost", (), calls::disconnect_host);
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_forgetHost(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
) {
    guarded("forgetHost", (), || {
        if let Some(id) = read_string(&mut env, &device_id) {
            calls::forget_host(&id);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_setClipboardReceive(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    enabled: jboolean,
) {
    guarded("setClipboardReceive", (), || {
        calls::set_clipboard_receive(enabled == JNI_TRUE);
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendPointer(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    dx8: jshort,
    dy8: jshort,
    wheel_x: jshort,
    wheel_y: jshort,
    event_time_nanos: jlong,
    modifiers: jint,
) -> jboolean {
    guarded("sendPointer", JNI_FALSE, || {
        jbool(calls::send_pointer(
            dx8,
            dy8,
            wheel_x,
            wheel_y,
            event_time_nanos,
            modifiers,
        ))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_setButtons(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    mask: jint,
) -> jboolean {
    guarded("setButtons", JNI_FALSE, || jbool(calls::set_buttons(mask)))
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendKeyText(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) -> jboolean {
    guarded("sendKeyText", JNI_FALSE, || {
        jbool(read_string(&mut env, &text).is_some_and(|text| calls::send_key_text(&text)))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendVirtualKey(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    vk: jint,
    is_down: jboolean,
) -> jboolean {
    guarded("sendVirtualKey", JNI_FALSE, || {
        jbool(calls::send_virtual_key(vk, is_down == JNI_TRUE))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendClipboardText(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
    sensitive: jboolean,
) -> jboolean {
    guarded("sendClipboardText", JNI_FALSE, || {
        jbool(
            read_string(&mut env, &text)
                .is_some_and(|text| calls::send_clipboard_text(text, sensitive == JNI_TRUE)),
        )
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendImageFd(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    fd: jint,
    size_hint: jlong,
) -> jboolean {
    // The descriptor is owned (and so closed on every path) from this line on.
    let file = file_from_fd(fd);
    guarded("sendImageFd", JNI_FALSE, || {
        jbool(file.is_some_and(|file| calls::send_image(file, size_hint)))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_setFileStore(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    files: JObject<'_>,
) {
    guarded("setFileStore", (), || match JniStorage::new(&env, &files) {
        Ok(storage) => calls::set_storage(std::sync::Arc::new(storage)),
        Err(err) => error!(error = %err, "could not keep the file store"),
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_setFilesReceive(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    enabled: jboolean,
) {
    guarded("setFilesReceive", (), || {
        calls::set_files_receive(enabled == JNI_TRUE);
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendItem(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    transfer_id: jlong,
    directory: jboolean,
    to_clipboard: jboolean,
    file_key: JString<'_>,
    name: JString<'_>,
    uri: JString<'_>,
    size: jlong,
    mtime_ms: jlong,
    group_key: JString<'_>,
    group_folder: JString<'_>,
    group_files: jlong,
    group_bytes: jlong,
) -> jboolean {
    guarded("sendItem", JNI_FALSE, || {
        let texts = [&file_key, &name, &uri, &group_key, &group_folder]
            .map(|text| read_string(&mut env, text));
        let [Some(file_key), Some(name), Some(uri), Some(group_key), Some(group_folder)] = texts
        else {
            return JNI_FALSE;
        };
        let (Ok(transfer_id), Ok(size), Some(file_key)) = (
            u64::try_from(transfer_id),
            u64::try_from(size),
            parse_key(&file_key),
        ) else {
            return JNI_FALSE;
        };
        let group = if group_key.is_empty() {
            None
        } else {
            let Some(key) = parse_key(&group_key) else {
                return JNI_FALSE;
            };
            Some(synk_core::protocol::TransferGroup {
                key,
                folder: group_folder,
                files: u64::try_from(group_files).unwrap_or(0),
                bytes: u64::try_from(group_bytes).unwrap_or(0),
            })
        };
        jbool(calls::send_item(OutItem {
            transfer_id,
            directory: directory == JNI_TRUE,
            to_clipboard: to_clipboard == JNI_TRUE,
            file_key,
            name,
            uri,
            size,
            mtime_ms: u64::try_from(mtime_ms).unwrap_or(0),
            group,
        }))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_stopTransfer(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    transfer_id: jlong,
    incoming: jboolean,
    keep: jboolean,
) -> jboolean {
    guarded("stopTransfer", JNI_FALSE, || {
        jbool(calls::stop_transfer(
            transfer_id,
            incoming == JNI_TRUE,
            keep == JNI_TRUE,
        ))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_askTransfer(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    key: JString<'_>,
    whole_group: jboolean,
    action: jint,
) -> jboolean {
    guarded("askTransfer", JNI_FALSE, || {
        let key = read_string(&mut env, &key).and_then(|hex| parse_key(&hex));
        jbool(key.is_some_and(|key| calls::ask(key, whole_group == JNI_TRUE, action)))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_answerUnavailable(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    key: JString<'_>,
    whole_group: jboolean,
    reason: JString<'_>,
) -> jboolean {
    guarded("answerUnavailable", JNI_FALSE, || {
        let key = read_string(&mut env, &key).and_then(|hex| parse_key(&hex));
        let reason = read_string(&mut env, &reason).unwrap_or_default();
        jbool(key.is_some_and(|key| calls::unavailable(key, whole_group == JNI_TRUE, &reason)))
    })
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_finishGroup(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    key: JString<'_>,
) {
    guarded("finishGroup", (), || {
        if let Some(key) = read_string(&mut env, &key).and_then(|hex| parse_key(&hex)) {
            calls::finish_group(key);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_discardKept(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    key: JString<'_>,
    whole_group: jboolean,
) {
    guarded("discardKept", (), || {
        if let Some(key) = read_string(&mut env, &key).and_then(|hex| parse_key(&hex)) {
            calls::discard_kept(key, whole_group == JNI_TRUE);
        }
    });
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_keptPartials(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    match guarded("keptPartials", None, calls::kept_partials) {
        Some(text) => new_jstring(&env, &text),
        None => std::ptr::null_mut(),
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_categoryOf(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    name: JString<'_>,
) -> jstring {
    let key = guarded("categoryOf", "other", || {
        read_string(&mut env, &name).map_or("other", |name| {
            synk_core::transfer::category_of(&name).key()
        })
    });
    new_jstring(&env, key)
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_stopGroup(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    group_key: JString<'_>,
    incoming: jboolean,
    keep: jboolean,
) -> jboolean {
    guarded("stopGroup", JNI_FALSE, || {
        let key = read_string(&mut env, &group_key).and_then(|hex| parse_key(&hex));
        jbool(key.is_some_and(|key| calls::stop_group(key, incoming == JNI_TRUE, keep == JNI_TRUE)))
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_panic_inside_an_entry_point_is_caught_and_yields_the_fallback() {
        assert!(!guarded("test", false, || panic!("injected")));
        assert_eq!(guarded("test", 7, || 3), 3);
    }

    #[test]
    fn a_panic_in_a_string_entry_yields_its_fallback_text_not_null() {
        let panics = || -> String { panic!("injected") };
        assert_eq!(guarded_text("exportBugReport", "", panics), "");
        assert_eq!(guarded_text("getSnapshotJson", "{}", panics), "{}");
        assert_eq!(guarded_text("waitNextEventJson", "", panics), "");
        assert_eq!(
            guarded_text("getSnapshotJson", "{}", || "{\"a\":1}".into()),
            "{\"a\":1}"
        );
    }

    /// The process-wide engine is shared state, so its whole lifecycle is one test.
    #[test]
    fn the_engine_lifecycle_never_blocks_or_spins_when_it_is_not_running() {
        let started = Instant::now();
        assert_eq!(calls::wait_next_event_json(), "");
        assert_eq!(calls::wait_next_event_json(), "");
        assert_eq!(calls::snapshot_json(), "{}");
        assert!(!calls::send_pointer(1, 1, 0, 0, 0, 1));
        assert!(!calls::set_buttons(1));
        assert!(!calls::send_key_text("x"));
        calls::connect_host("127.0.0.1", 1, false, false);
        calls::disconnect_host();
        calls::shutdown_engine();
        assert!(started.elapsed() < Duration::from_millis(500));

        let root = std::env::temp_dir().join(format!("synk-ffi-jni-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("data").display().to_string();
        let cache = root.join("cache").display().to_string();
        assert!(calls::init_engine(&data, &cache, "Test phone"));
        assert!(
            calls::init_engine(&data, &cache, "Test phone"),
            "idempotent"
        );

        let snapshot: serde_json::Value = serde_json::from_str(&calls::snapshot_json()).unwrap();
        assert_eq!(snapshot["device_name"], "Test phone");
        assert!(snapshot["connected_host"].is_null());

        // A blocked waiter is released by shutdown, and stays released.
        let waiter = std::thread::spawn(calls::wait_next_event_json);
        std::thread::sleep(Duration::from_millis(100));
        assert!(!waiter.is_finished());
        calls::shutdown_engine();
        assert_eq!(waiter.join().unwrap(), "");
        let after = Instant::now();
        assert_eq!(calls::wait_next_event_json(), "");
        assert!(after.elapsed() < Duration::from_millis(100));

        // The engine can be started again after a shutdown.
        assert!(calls::init_engine(&data, &cache, "Test phone"));
        calls::shutdown_engine();
        let _ = std::fs::remove_dir_all(&root);
    }
}
