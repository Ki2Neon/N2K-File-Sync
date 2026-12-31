use std::{
    os::fd::{FromRawFd, OwnedFd},
    sync::{
        Arc, LazyLock, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use jni::{
    JNIEnv, JavaVM,
    objects::{GlobalRef, JObject, JString, JValue},
};
use ndk::looper::ForeignLooper;
use tokio::sync::broadcast;

use super::Platform;

mod clipboard;
pub(crate) use clipboard::*;
mod folders;
mod keystore;
pub use folders::{FolderMonitor, open_folder};
mod tree;
pub use tree::{
    choose_folder, choose_inbox, finish_folder, inbox_authorized, inbox_exists, inbox_uri,
    is_legacy_inbox, open_tree, prepare_inbox, retain_folders, take_folder_result, tree_label,
    tree_path, validate_document_file,
};

static VM: OnceLock<JavaVM> = OnceLock::new();
static ACTIVITY: Mutex<Option<GlobalRef>> = Mutex::new(None);
static DEVICE: OnceLock<GlobalRef> = OnceLock::new();
static EVENTS: LazyLock<broadcast::Sender<i32>> = LazyLock::new(|| broadcast::channel(16).0);
static RENDERER: OnceLock<ForeignLooper> = OnceLock::new();

pub fn init_looper() {
    // Tao creates this looper on the Rust thread before calling main().
    if let Some(looper) = ForeignLooper::for_thread() {
        let _ = RENDERER.set(looper);
    }
}

// Resolve application classes from a Java entry point, never from a detached
// worker. This reference keeps neither an Activity nor a Service alive.
fn init_device(env: &mut JNIEnv, owner: &JObject) -> jni::errors::Result<()> {
    if DEVICE.get().is_none() {
        let app = env
            .call_method(
                owner,
                "getApplicationContext",
                "()Landroid/content/Context;",
                &[],
            )?
            .l()?;
        let device = env.new_object(
            "io/n2k/sync/AndroidDevice",
            "(Landroid/content/Context;)V",
            &[JValue::Object(&app)],
        )?;
        let _ = VM.set(env.get_java_vm()?);
        n2k_secure::install_android_keystore(keystore::transform);
        let _ = DEVICE.set(env.new_global_ref(device)?);
    }
    Ok(())
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_SyncService_nativeService(
    mut env: JNIEnv,
    this: JObject,
    running: jni::sys::jboolean,
) {
    if running != 0 && init_device(&mut env, &this).is_ok() {
        std::thread::spawn(|| {
            if let Ok(engine) = crate::service::engine() {
                engine.wake();
            }
        });
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_MainActivity_nativeResident(
    _: JNIEnv,
    _: JObject,
) -> jni::sys::jboolean {
    crate::service::engine()
        .is_ok_and(|e| e.settings().resident)
        .into()
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_SyncService_nativeStop(mut env: JNIEnv, owner: JObject) {
    if init_device(&mut env, &owner).is_ok()
        && let Ok(engine) = crate::service::engine()
    {
        engine.stop_from_notification();
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_SyncService_nativePowerChanged(_: JNIEnv, _: JObject) {
    if let Ok(engine) = crate::service::engine() {
        engine.power_changed();
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_ScannerBridge_nativeScan(
    mut env: JNIEnv,
    _: JObject,
    text: JString,
) {
    if let Ok(value) = env.get_string(&text)
        && let Ok(engine) = crate::service::engine()
    {
        engine.scanned(value.into());
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_MainActivity_nativeInit(mut env: JNIEnv, activity: JObject) {
    if init_device(&mut env, &activity).is_ok()
        && let Ok(activity) = env.new_global_ref(activity)
        && let Ok(mut current) = ACTIVITY.lock()
    {
        *current = Some(activity);
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_MainActivity_nativeEvent(
    env: JNIEnv,
    activity: JObject,
    event: i32,
) {
    if event == 6 {
        if let Some(looper) = RENDERER.get() {
            looper.wake();
        }
        return;
    }
    if event == 4
        && let Ok(mut current) = ACTIVITY.lock()
        && let Some(app) = current.as_ref()
        && env.is_same_object(app, &activity).unwrap_or(false)
    {
        *current = None;
    }
    let _ = EVENTS.send(event);
}

pub fn events() -> broadcast::Receiver<i32> {
    EVENTS.subscribe()
}

fn device<T>(invoke: impl FnOnce(&mut JNIEnv, &JObject) -> Result<T>) -> Result<T> {
    call(DEVICE.get().context("Android の初期化が未完了")?, invoke)
}

fn current_activity() -> Option<GlobalRef> {
    ACTIVITY.lock().ok().and_then(|v| v.clone())
}

fn activity<T>(invoke: impl FnOnce(&mut JNIEnv, &JObject) -> Result<T>) -> Result<T> {
    let app = current_activity().context("アプリの画面を開いて操作する")?;
    call(&app, invoke)
}

fn call<T>(
    object: &GlobalRef,
    invoke: impl FnOnce(&mut JNIEnv, &JObject) -> Result<T>,
) -> Result<T> {
    let vm = VM.get().context("Android の初期化が未完了")?;
    // Keep worker threads attached until thread exit. A large tree can open
    // thousands of files, each call truncates its JNI local reference frame.
    let mut env = vm.attach_current_thread_permanently()?;
    let result = env.with_local_frame(12, |env| invoke(env, object.as_obj()));
    if env.exception_check()? {
        let detail: Result<String> = env.with_local_frame(6, |env| {
            let exc = env.exception_occurred()?;
            env.exception_clear()?;
            let message = env
                .call_method(exc, "getMessage", "()Ljava/lang/String;", &[])?
                .l()?;
            Ok(env.get_string(&JString::from(message))?.into())
        });
        if env.exception_check()? {
            env.exception_clear()?;
        }
        bail!(
            "{}",
            detail.unwrap_or_else(|_| "Android が操作を拒否した。権限と接続を確認".to_owned())
        );
    }
    result
}

pub fn info() -> Result<Platform> {
    device(|env, app| {
        let value = env
            .call_method(app, "platformInfo", "()Ljava/lang/String;", &[])?
            .l()?;
        let json: String = env.get_string(&JString::from(value))?.into();
        Ok(serde_json::from_str(&json)?)
    })
}

// Unknown power state must not start an expensive background audit.
pub fn charging() -> bool {
    device(|env, app| Ok(env.call_method(app, "isCharging", "()Z", &[])?.z()?)).unwrap_or(false)
}

fn action(name: &str) -> Result<()> {
    activity(|env, app| {
        env.call_method(app, name, "()V", &[])?;
        Ok(())
    })
}

pub fn request_lan() -> Result<()> {
    action("requestLan")
}

pub fn storage_settings() -> Result<()> {
    action("storageSettings")
}

pub fn minimize() {
    let _ = action("minimize");
}

pub fn set_resident(active: bool) -> Result<()> {
    activity(|env, app| {
        env.call_method(app, "setResident", "(Z)V", &[JValue::Bool(active.into())])?;
        Ok(())
    })
}

pub fn set_theme(mode: &str) -> Result<()> {
    activity(|env, app| {
        let value = env.new_string(mode)?;
        env.call_method(
            app,
            "setThemeMode",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&value)],
        )?;
        Ok(())
    })
}

pub fn scan_start() -> Result<()> {
    action("scanStart")
}

pub fn scan_state(step: i32, message: &str) -> Result<()> {
    device(|env, app| {
        let value = env.new_string(message)?;
        env.call_method(
            app,
            "scanState",
            "(ILjava/lang/String;)V",
            &[JValue::Int(step), JValue::Object(&value)],
        )?;
        Ok(())
    })
}

/// An empty title clears the temporary progress or restores the idle notice.
pub fn transfer_progress(
    title: &str,
    text: &str,
    percent: i32,
    live: bool,
    clipboard: bool,
) -> Result<()> {
    device(|env, app| {
        let title = env.new_string(title)?;
        let text = env.new_string(text)?;
        env.call_method(
            app,
            "transferProgress",
            "(Ljava/lang/String;Ljava/lang/String;IZZ)V",
            &[
                JValue::Object(&title),
                JValue::Object(&text),
                JValue::Int(percent),
                JValue::Bool(live.into()),
                JValue::Bool(clipboard.into()),
            ],
        )?;
        Ok(())
    })
}

pub fn bind_wifi(fd: i32) -> Result<()> {
    device(|env, app| {
        let ok = env
            .call_method(app, "bindWifi", "(I)Z", &[JValue::Int(fd)])?
            .z()?;
        ensure!(
            ok,
            "Wi-Fi に接続できない。ネットワークか設定の「Wi-Fi に固定」を確認"
        );
        Ok(())
    })
}

pub fn open_usb(cancel: Arc<AtomicBool>) -> Result<n2k_usb::UsbStream> {
    let start = Instant::now();
    loop {
        ensure!(!cancel.load(Ordering::Relaxed), "USB 接続を中止した");
        ensure!(
            start.elapsed() < Duration::from_secs(120),
            "USB 接続がタイムアウトした。PC 側からやり直す"
        );
        // Only a live Activity may ask for permission. AndroidDevice can
        // still open an authorized accessory after the window is destroyed.
        let activity = current_activity();
        let owner = activity
            .as_ref()
            .or_else(|| DEVICE.get())
            .context("Android の初期化が未完了")?;
        let result = call(owner, |env, app| {
            Ok(env.call_method(app, "openUsb", "()I", &[])?.i()?)
        })?;
        match result {
            -1 | -2 => std::thread::sleep(Duration::from_millis(180)),
            -3 => bail!("USB の利用が許可されなかった"),
            ..=-4 => bail!("USB アクセサリーを開けない。ケーブルをつなぎ直して再試行"),
            fd => {
                // AndroidDevice transfers the sole owner via ParcelFileDescriptor.detachFd().
                let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                return n2k_usb::from_fd(owned, cancel);
            }
        }
    }
}
