//! `Storage` backed by Kotlin's `aa.synk.nativebridge.NativeFiles`.
//!
//! Kotlin saves to `MediaStore` `Download/Synk` or to the folder the user picked. Called from
//! engine threads, which attach to the JVM once and stay attached; every call runs in its own
//! local frame, and a Java exception is cleared and becomes an error.

use std::fs::File;
use std::io;

use jni::objects::{GlobalRef, JObject, JString, JValue, JValueOwned};
use jni::{JNIEnv, JavaVM};

use crate::storage::{ReadAt, Storage};

const STRING_TO_STRING: &str = "(Ljava/lang/String;)Ljava/lang/String;";
const STRING_TO_INT: &str = "(Ljava/lang/String;)I";

pub(crate) struct JniStorage {
    vm: JavaVM,
    files: GlobalRef,
}

impl JniStorage {
    pub(crate) fn new(env: &JNIEnv<'_>, files: &JObject<'_>) -> jni::errors::Result<Self> {
        Ok(Self {
            vm: env.get_java_vm()?,
            files: env.new_global_ref(files)?,
        })
    }

    /// Call `name` with `args` (strings first, then longs) and hand its result to `read`.
    fn call<T>(
        &self,
        name: &str,
        signature: &str,
        strings: &[&str],
        longs: &[i64],
        read: impl FnOnce(&mut JNIEnv<'_>, JValueOwned<'_>) -> jni::errors::Result<T>,
    ) -> io::Result<T> {
        let mut env = self
            .vm
            .attach_current_thread_permanently()
            .map_err(|err| io::Error::other(err.to_string()))?;
        let result = env.with_local_frame(8, |env| {
            let mut texts = Vec::with_capacity(strings.len());
            for text in strings {
                texts.push(env.new_string(text)?);
            }
            let mut args: Vec<JValue<'_, '_>> = texts.iter().map(|t| JValue::Object(t)).collect();
            args.extend(longs.iter().map(|&n| JValue::Long(n)));
            env.call_method(self.files.as_obj(), name, signature, &args)
                .and_then(|value| read(env, value))
        });
        // Whichever step threw (the frame, a string, the call), nothing stays pending on this
        // permanently attached thread.
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        result.map_err(|err: jni::errors::Error| io::Error::other(format!("{name}: {err}")))
    }

    fn text(
        &self,
        name: &str,
        signature: &str,
        strings: &[&str],
        longs: &[i64],
    ) -> io::Result<String> {
        let text = self.call(name, signature, strings, longs, |env, value| {
            let object = value.l()?;
            if object.is_null() {
                return Ok(String::new());
            }
            Ok(env.get_string(&JString::from(object))?.into())
        })?;
        if text.is_empty() {
            return Err(io::Error::other(format!("{name} failed")));
        }
        Ok(text)
    }

    fn descriptor(&self, name: &str, location: &str) -> io::Result<File> {
        let fd = self.call(name, STRING_TO_INT, &[location], &[], |_, value| value.i())?;
        file_from_fd(fd).ok_or_else(|| io::Error::other(format!("{name} failed")))
    }
}

impl Storage for JniStorage {
    fn free_bytes(&self) -> Option<u64> {
        let free = self.call("freeBytes", "()J", &[], &[], |_, value| value.j());
        free.ok().and_then(|n| u64::try_from(n).ok())
    }

    fn create_partial(&self, rel_path: &str) -> io::Result<String> {
        self.text("createPartial", STRING_TO_STRING, &[rel_path], &[])
    }

    fn open_partial(&self, location: &str) -> io::Result<File> {
        self.descriptor("openPartial", location)
    }

    fn delete_partial(&self, location: &str) {
        let _ = self.call(
            "deletePartial",
            "(Ljava/lang/String;)V",
            &[location],
            &[],
            |_, _| Ok(()),
        );
    }

    fn publish(&self, location: &str, rel_path: &str, mtime_ms: u64) -> io::Result<String> {
        self.text(
            "publish",
            "(Ljava/lang/String;Ljava/lang/String;J)Ljava/lang/String;",
            &[location, rel_path],
            &[i64::try_from(mtime_ms).unwrap_or(0)],
        )
    }

    fn make_dir(&self, rel_path: &str, mtime_ms: u64) -> io::Result<()> {
        let made = self.call(
            "makeDir",
            "(Ljava/lang/String;J)Z",
            &[rel_path],
            &[i64::try_from(mtime_ms).unwrap_or(0)],
            |_, value| value.z(),
        )?;
        if made {
            Ok(())
        } else {
            Err(io::Error::other("makeDir failed"))
        }
    }

    fn exists(&self, rel_path: &str) -> bool {
        self.call(
            "exists",
            "(Ljava/lang/String;)Z",
            &[rel_path],
            &[],
            |_, value| value.z(),
        )
        .unwrap_or(false)
    }

    fn open_read(&self, uri: &str) -> io::Result<Box<dyn ReadAt>> {
        Ok(Box::new(self.descriptor("openRead", uri)?))
    }
}

/// Take ownership of a descriptor Kotlin detached from its `ParcelFileDescriptor`.
#[cfg(unix)]
pub(crate) fn file_from_fd(fd: i32) -> Option<File> {
    use std::os::fd::FromRawFd;
    // SAFETY: Kotlin hands over a detached, open descriptor that nothing else will close.
    (fd >= 0).then(|| unsafe { File::from_raw_fd(fd) })
}

#[cfg(not(unix))]
pub(crate) const fn file_from_fd(_fd: i32) -> Option<File> {
    None
}
