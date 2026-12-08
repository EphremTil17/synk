//! Thin JNI exports bridging Kotlin (`aa.synk.nativebridge.SynkNative`) to `MobileEngine`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jboolean, jint, jshort, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use synk_core::logging::file_sink::RotatingFileWriter;
use synk_core::logging::report::write_bug_report;
use tracing::{error, info};

use crate::engine::MobileEngine;

static ENGINE: OnceLock<Arc<MobileEngine>> = OnceLock::new();
static DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

fn init_android_logging(data_dir: &Path) {
    let log_path = data_dir.join("logs").join("synk.log");
    #[cfg(target_os = "android")]
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::reload;
        use tracing_subscriber::util::SubscriberInitExt;

        let filter = synk_core::logging::build_env_filter("info");
        let (filter_layer, handle) = reload::Layer::new(filter);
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
    {
        let _ = RotatingFileWriter::new(log_path.clone());
        synk_core::logging::init_logging_with_file(
            &synk_core::config::LogConfig {
                level: "info".to_string(),
                color: true,
                show_targets: false,
            },
            Some(log_path),
        );
    }
}

fn get_string(env: &mut JNIEnv<'_>, s: JString<'_>) -> Option<String> {
    env.get_string(&s).ok().map(|js| js.into())
}

fn to_jstring(env: &mut JNIEnv<'_>, text: &str) -> jstring {
    env.new_string(text)
        .map(|s| s.into_raw())
        .unwrap_or(std::ptr::null_mut())
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_initEngine(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    data_dir: JString<'_>,
    device_name: JString<'_>,
) -> jboolean {
    if ENGINE.get().is_some() {
        return JNI_TRUE;
    }

    let Some(dir) = get_string(&mut env, data_dir) else {
        return JNI_FALSE;
    };
    let dir_path = PathBuf::from(&dir);
    let _ = DATA_DIR.set(dir_path.clone());
    init_android_logging(&dir_path);

    let name = get_string(&mut env, device_name).unwrap_or_else(|| "Android-Device".to_string());

    match MobileEngine::start(dir_path, name) {
        Ok(engine) => {
            let _ = ENGINE.set(engine);
            JNI_TRUE
        }
        Err(err) => {
            error!(error = %err, "failed to initialize MobileEngine");
            JNI_FALSE
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_setDebugLogging(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    enabled: jboolean,
) -> jboolean {
    let level = if enabled == JNI_TRUE { "debug" } else { "info" };
    let ok = synk_core::logging::set_runtime_level(level);
    info!(level, ok, "updated Android runtime log verbosity");
    if ok { JNI_TRUE } else { JNI_FALSE }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_exportBugReport(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let Some(dir) = DATA_DIR.get() else {
        return to_jstring(&mut env, "");
    };
    let (device_name, status) = match ENGINE.get() {
        Some(engine) => {
            let snap = engine.snapshot();
            let summary = format!(
                "connected_host={:?}, trusted_hosts={}, discovered_hosts={}",
                snap.connected_host,
                snap.trusted_hosts.len(),
                snap.discovered_hosts.len()
            );
            (snap.device_name, summary)
        }
        None => ("Android".to_string(), "engine_uninitialized".to_string()),
    };

    let log_file = synk_core::logging::current_log_file();
    let report_path = dir.join("logs").join("synk-bug-report.txt");
    match write_bug_report(
        "Android",
        &device_name,
        &status,
        log_file.as_deref(),
        &report_path,
    ) {
        Ok(path) => to_jstring(&mut env, &path.display().to_string()),
        Err(err) => {
            error!(error = %err, "failed to write Android bug report");
            to_jstring(&mut env, "")
        }
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_getSnapshotJson(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let json = match ENGINE.get() {
        Some(engine) => serde_json::to_string(&engine.snapshot()).unwrap_or_else(|_| "{}".into()),
        None => "{}".into(),
    };
    to_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_drainEventsJson(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let json = match ENGINE.get() {
        Some(engine) => {
            serde_json::to_string(&engine.drain_events()).unwrap_or_else(|_| "[]".into())
        }
        None => "[]".into(),
    };
    to_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_waitNextEventJson(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let json = match ENGINE.get() {
        Some(engine) => {
            let ev = engine.wait_next_event();
            serde_json::to_string(&ev).unwrap_or_else(|_| "{}".into())
        }
        None => "{}".into(),
    };
    to_jstring(&mut env, &json)
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_connectHost(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    ip: JString<'_>,
    port: jint,
    pairing_mode: jboolean,
) {
    if let (Some(engine), Some(ip_str)) = (ENGINE.get(), get_string(&mut env, ip)) {
        engine.connect(ip_str, port as u16, pairing_mode == JNI_TRUE);
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_respondPairing(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    approve: jboolean,
) {
    if let Some(engine) = ENGINE.get() {
        engine.respond_pairing(approve == JNI_TRUE);
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_disconnectHost(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) {
    if let Some(engine) = ENGINE.get() {
        engine.disconnect();
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_forgetHost(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    device_id: JString<'_>,
) {
    if let (Some(engine), Some(id)) = (ENGINE.get(), get_string(&mut env, device_id)) {
        let _ = engine.forget_host(&id);
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendPointerDelta(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    dx: jshort,
    dy: jshort,
    scroll_x: jshort,
    scroll_y: jshort,
) -> jboolean {
    match ENGINE.get() {
        Some(engine) if engine.send_pointer_delta(dx, dy, scroll_x, scroll_y) => JNI_TRUE,
        _ => JNI_FALSE,
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendMouseButton(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    action_code: jint,
) -> jboolean {
    match ENGINE.get() {
        Some(engine) if engine.send_mouse_button(action_code as u8) => JNI_TRUE,
        _ => JNI_FALSE,
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendKeyText(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
) -> jboolean {
    if let (Some(engine), Some(s)) = (ENGINE.get(), get_string(&mut env, text)) {
        if engine.send_key_text(s) {
            return JNI_TRUE;
        }
    }
    JNI_FALSE
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendVirtualKey(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
    vk: jint,
    is_down: jboolean,
) -> jboolean {
    match ENGINE.get() {
        Some(engine) if engine.send_virtual_key(vk as u16, is_down == JNI_TRUE) => JNI_TRUE,
        _ => JNI_FALSE,
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendClipboardText(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    text: JString<'_>,
    is_otp: jboolean,
) -> jboolean {
    if let (Some(engine), Some(s)) = (ENGINE.get(), get_string(&mut env, text)) {
        if engine.send_clipboard_text(s, is_otp == JNI_TRUE).is_ok() {
            return JNI_TRUE;
        }
    }
    JNI_FALSE
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendClipboardImage(
    env: JNIEnv<'_>,
    _class: JClass<'_>,
    data: JByteArray<'_>,
) -> jboolean {
    let Some(engine) = ENGINE.get() else {
        return JNI_FALSE;
    };
    let Ok(bytes) = env.convert_byte_array(data) else {
        return JNI_FALSE;
    };
    if engine.send_clipboard_image(&bytes).is_ok() {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendFileBytes(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    file_name: JString<'_>,
    data: JByteArray<'_>,
) -> jboolean {
    let Some(engine) = ENGINE.get() else {
        return JNI_FALSE;
    };
    let Some(name) = get_string(&mut env, file_name) else {
        return JNI_FALSE;
    };
    let Ok(bytes) = env.convert_byte_array(data) else {
        return JNI_FALSE;
    };
    if engine.send_file_bytes(&name, &bytes).is_ok() {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
pub extern "system" fn Java_aa_synk_nativebridge_SynkNative_sendPing(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jboolean {
    match ENGINE.get() {
        Some(engine) if engine.send_ping() => JNI_TRUE,
        _ => JNI_FALSE,
    }
}
