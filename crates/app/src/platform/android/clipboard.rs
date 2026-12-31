use super::*;
use crate::service::{
    self,
    clipboard::{Data, included},
};
use std::{
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

pub(crate) fn monitor_clipboard(_: std::sync::Weak<service::Engine>) {
    // Android only delivers reads to the focused activity.
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_ClipboardBridge_nativeSince(_: JNIEnv, _: JObject) -> i64 {
    service::engine().map_or(0, |e| e.clip_since() as i64)
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_ClipboardBridge_nativeCurrent(
    _: JNIEnv,
    _: JObject,
    serial: i64,
) -> jni::sys::jboolean {
    service::engine()
        .is_ok_and(|e| e.current_clip(serial as u64))
        .into()
}

fn copied_at(at: i64) -> SystemTime {
    UNIX_EPOCH
        .checked_add(Duration::from_millis(at.max(0) as u64))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_ClipboardBridge_nativeChanged(_: JNIEnv, _: JObject, at: i64) {
    if let Ok(e) = service::engine() {
        e.clip_changed(copied_at(at));
    }
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_ClipboardBridge_nativeMask(_: JNIEnv, _: JObject) -> i32 {
    service::engine().map_or(0, |e| e.clip_mask().into())
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_ClipboardBridge_nativeIncluded(
    mut env: JNIEnv,
    _: JObject,
    mask: i32,
    name: JString,
    dir: jni::sys::jboolean,
) -> jni::sys::jboolean {
    let Ok(name) = env.get_string(&name) else {
        return 0;
    };
    included(mask as u8, &String::from(name), dir != 0).into()
}

#[unsafe(no_mangle)]
extern "system" fn Java_io_n2k_sync_ClipboardBridge_nativeCapture(
    mut env: JNIEnv,
    _: JObject,
    at: i64,
    text: JString,
    paths: JString,
    sensitive: jni::sys::jboolean,
) {
    let Ok(engine) = service::engine() else {
        return;
    };
    let event = (|| -> Result<Data> {
        if sensitive != 0 {
            return Ok(Data::Sensitive);
        }
        let paths: String = env.get_string(&paths)?.into();
        if paths.is_empty() {
            let text: String = env.get_string(&text)?.into();
            return Ok(Data::Text(text.into()));
        }
        let paths: Vec<PathBuf> = serde_json::from_str(&paths)?;
        let cache = clip_cache(&engine.platform)?;
        let home = paths
            .first()
            .and_then(|p| p.parent())
            .context("共有ファイルがない")?;
        ensure!(
            paths.len() <= 4096
                && home.parent() == Some(cache.as_path())
                && home
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("n2k-clip-") && n.len() == 25)
                && paths.iter().all(|p| p.is_absolute()
                    && p.parent() == Some(home)
                    && p.canonicalize().is_ok_and(|real| real == *p)),
            "共有ファイルの範囲が不正"
        );
        // Take ownership without copying bytes. The worker drops the original
        // staging directory as soon as this call returns.
        let temp = Arc::new(engine.clip_temp()?);
        let mut captured = Vec::new();
        for path in paths {
            let file = temp
                .path()
                .join(path.file_name().context("ファイル名がない")?);
            std::fs::rename(path, &file)?;
            captured.push(file);
        }
        Ok(Data::Paths(captured, Some(temp)))
    })();
    let when = copied_at(at);
    match event {
        Ok(event) => engine.capture(when, event),
        Err(_) => engine.clip_notice("コピーを読み取れなかった"),
    }
}

pub(crate) fn clip_serial() -> u64 {
    device(|env, app| Ok(env.call_method(app, "clipSerial", "()J", &[])?.j()? as u64))
        .unwrap_or_default()
}

pub(crate) fn clip_cache(_: &Platform) -> Result<PathBuf> {
    device(|env, app| {
        let path = env
            .call_method(app, "clipCache", "()Ljava/lang/String;", &[])?
            .l()?;
        let path: String = env.get_string(&JString::from(path))?.into();
        Ok(path.into())
    })
}

pub(crate) fn clip_notice(message: &str) {
    let _ = device(|env, app| {
        let msg = env.new_string(message)?;
        env.call_method(
            app,
            "clipNotice",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&msg)],
        )?;
        Ok(())
    });
}

pub(crate) fn apply_clip(
    serial: u64,
    event: &Data,
    stop: &std::sync::atomic::AtomicBool,
) -> Result<bool> {
    device(|env, app| {
        let (text, paths) = match event {
            Data::Text(s) => (&**s, String::new()),
            Data::Paths(paths, _) => ("", serde_json::to_string(paths)?),
            Data::Sensitive => return Ok(false),
        };
        let text = env.new_string(text)?;
        let paths = env.new_string(paths)?;
        if stop.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(false);
        }
        Ok(env
            .call_method(
                app,
                "applyClip",
                "(JLjava/lang/String;Ljava/lang/String;)Z",
                &[
                    JValue::Long(serial as i64),
                    JValue::Object(&text),
                    JValue::Object(&paths),
                ],
            )?
            .z()?)
    })
}

pub fn share_clip() -> Result<()> {
    action("shareClip")
}
pub fn send_clip_folder() -> Result<()> {
    action("sendClipFolder")
}
pub fn save_clip() -> Result<()> {
    action("saveClip")
}
