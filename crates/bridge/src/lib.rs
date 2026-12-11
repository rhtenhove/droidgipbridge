//! Native side of the droidgipbridge app.
//!
//! Java calls `Bridge.nativeStart(fd, epIn, epOut, port, token)` once it has
//! opened the controller and claimed its GIP interface, and `nativeStop(handle)`
//! when the controller goes away. `nativeTone(handle, freq, ms)` plays a test
//! tone into the headset jack; `nativePower(handle, mode)` sets the pad's GIP
//! power mode.
//! The methods are bound in `JNI_OnLoad`, so the
//! Java class name appears only there.

pub mod audio;
pub mod session;
pub mod usb;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::Arc;
use std::thread::JoinHandle;

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JClass, JString};
use jni::sys::{jboolean, jint, jlong, JNI_ERR, JNI_VERSION_1_6};
use jni::{jni_str, EnvUnowned, JavaVM, NativeMethod};

struct Running {
    stop: Arc<AtomicBool>,
    commands: Sender<session::Command>,
    thread: Option<JoinHandle<()>>,
}

extern "system" fn native_start<'local>(
    mut unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    fd: jint,
    ep_in: jint,
    ep_out: jint,
    port: jint,
    token: JString<'local>,
) -> jlong {
    unowned_env
        .with_env(|env| -> jni::errors::Result<jlong> {
            let token = token.try_to_string(env)?;
            let usb = usb::Usb {
                fd,
                ep_in: ep_in as u8,
                ep_out: ep_out as u8,
            };
            let cfg = session::Config {
                port: port as u16,
                token,
            };
            let stop = Arc::new(AtomicBool::new(false));
            let stop2 = stop.clone();
            let (commands, rx) = mpsc::channel();
            let thread = std::thread::Builder::new()
                .name("droidgipbridge".into())
                .spawn(move || session::run(usb, cfg, stop2, rx))
                .ok();
            if thread.is_none() {
                return Ok(0);
            }
            Ok(Box::into_raw(Box::new(Running {
                stop,
                commands,
                thread,
            })) as jlong)
        })
        .resolve::<ThrowRuntimeExAndDefault>()
}

extern "system" fn native_stop<'local>(
    _unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) {
    if handle == 0 {
        return;
    }
    // SAFETY: handle came from Box::into_raw in native_start and Java hands
    // it back exactly once.
    let mut running = unsafe { Box::from_raw(handle as *mut Running) };
    running.stop.store(true, Ordering::Relaxed);
    if let Some(t) = running.thread.take() {
        let _ = t.join();
    }
}

extern "system" fn native_tone<'local>(
    _unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    freq: jint,
    ms: jint,
) -> jboolean {
    if handle == 0 || freq <= 0 || ms <= 0 {
        return false;
    }
    // SAFETY: handle came from native_start and stays valid until
    // native_stop, which Java never calls concurrently with this.
    let running = unsafe { &*(handle as *const Running) };
    running
        .commands
        .send(session::Command::Tone {
            freq: freq as f32,
            ms: ms as u32,
        })
        .is_ok()
}

extern "system" fn native_power<'local>(
    _unowned_env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    mode: jint,
) -> jboolean {
    if handle == 0 || !(0..=0xff).contains(&mode) {
        return false;
    }
    // SAFETY: as in native_tone.
    let running = unsafe { &*(handle as *const Running) };
    running
        .commands
        .send(session::Command::Power(mode as u8))
        .is_ok()
}

/// Binds Bridge's native methods. Runs on the thread that called
/// System.loadLibrary, whose class loader can see the app's classes.
///
/// # Safety
///
/// Only the Java VM may call this, with a valid pointer to itself.
#[no_mangle]
pub unsafe extern "system" fn JNI_OnLoad(
    raw_vm: *mut jni::sys::JavaVM,
    _reserved: *mut c_void,
) -> jint {
    // SAFETY: the VM calls JNI_OnLoad with a valid pointer to itself.
    let vm = unsafe { JavaVM::from_raw(raw_vm) };
    #[cfg(target_os = "android")]
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("droidgipbridge"),
    );
    // SAFETY: each function pointer matches its JNI signature: static
    // methods taking (EnvUnowned, JClass, args...).
    let methods = unsafe {
        [
            NativeMethod::from_raw_parts(
                jni_str!("nativeStart"),
                jni_str!("(IIIILjava/lang/String;)J"),
                native_start as *mut c_void,
            ),
            NativeMethod::from_raw_parts(
                jni_str!("nativeStop"),
                jni_str!("(J)V"),
                native_stop as *mut c_void,
            ),
            NativeMethod::from_raw_parts(
                jni_str!("nativeTone"),
                jni_str!("(JII)Z"),
                native_tone as *mut c_void,
            ),
            NativeMethod::from_raw_parts(
                jni_str!("nativePower"),
                jni_str!("(JI)Z"),
                native_power as *mut c_void,
            ),
        ]
    };
    let registered = vm.attach_current_thread(|env| -> jni::errors::Result<()> {
        let class = env.find_class(jni_str!("nl/rhtenhove/droidgipbridge/Bridge"))?;
        // SAFETY: see `methods` above.
        unsafe { env.register_native_methods(class, &methods) }
    });
    match registered {
        Ok(()) => JNI_VERSION_1_6,
        Err(e) => {
            log::error!("registering native methods failed: {e}");
            JNI_ERR
        }
    }
}
