//! Audio volume via libpulse on one worker thread (covers PipeWire's
//! `pipewire-pulse`). Hand-written FFI over `libc` — no binding crate:
//! the dozen entry points below are the whole surface we use. The
//! thread owns the mainloop/context; the event loop reads snapshots
//! from the shared `AudioInfo` and sends `AudioCmd`s. Started only
//! when an `audio`/`mic` module is configured.

#![allow(unsafe_op_in_unsafe_fn)]

use std::{
    ffi::{CString, c_char, c_int, c_void},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use crate::metrics::AudioInfo;

mod ffi {
    use super::*;
    pub enum PaMainloop {}
    pub enum PaMainloopApi {}
    pub enum PaContext {}
    pub enum PaOperation {}
    #[repr(C)]
    pub struct PaSampleSpec {
        pub format: c_int,
        pub rate: u32,
        pub channels: u8,
    }
    #[repr(C)]
    pub struct PaChannelMap {
        pub channels: u8,
        pub map: [c_int; 32],
    }
    #[repr(C)]
    pub struct PaCvolume {
        pub channels: u8,
        pub values: [u32; 32],
    }
    #[repr(C)]
    pub struct PaSinkInfo {
        pub name: *const c_char,
        pub index: u32,
        pub description: *const c_char,
        pub sample_spec: PaSampleSpec,
        pub channel_map: PaChannelMap,
        pub owner_module: u32,
        pub volume: PaCvolume,
        pub mute: c_int,
    }
    #[repr(C)]
    pub struct PaServerInfo {
        pub user_name: *const c_char,
        pub host_name: *const c_char,
        pub server_version: *const c_char,
        pub server_name: *const c_char,
        pub sample_spec: PaSampleSpec,
        pub default_sink_name: *const c_char,
        pub default_source_name: *const c_char,
    }
    pub type PaSinkInfoCb =
        unsafe extern "C" fn(*mut PaContext, *const PaSinkInfo, c_int, *mut c_void);
    pub type PaSourceInfoCb =
        unsafe extern "C" fn(*mut PaContext, *const PaSinkInfo, c_int, *mut c_void);
    pub type PaServerInfoCb =
        unsafe extern "C" fn(*mut PaContext, *const PaServerInfo, *mut c_void);
    pub type PaSubscribeCb = unsafe extern "C" fn(*mut PaContext, u32, u32, *mut c_void);
    pub type PaSuccessCb =
        unsafe extern "C" fn(*mut PaContext, *mut PaOperation, c_int, *mut c_void);

    #[link(name = "pulse")]
    unsafe extern "C" {
        pub fn pa_mainloop_new() -> *mut PaMainloop;
        pub fn pa_mainloop_free(m: *mut PaMainloop);
        pub fn pa_mainloop_get_api(m: *mut PaMainloop) -> *const PaMainloopApi;
        pub fn pa_mainloop_prepare(m: *mut PaMainloop, timeout_usec: c_int) -> c_int;
        pub fn pa_mainloop_poll(m: *mut PaMainloop) -> c_int;
        pub fn pa_mainloop_dispatch(m: *mut PaMainloop) -> c_int;
        pub fn pa_context_new(api: *const PaMainloopApi, name: *const c_char) -> *mut PaContext;
        pub fn pa_context_unref(c: *mut PaContext);
        pub fn pa_context_disconnect(c: *mut PaContext);
        pub fn pa_context_connect(
            c: *mut PaContext,
            server: *const c_char,
            flags: u32,
            api: *const c_void,
        ) -> c_int;
        pub fn pa_context_get_state(c: *const PaContext) -> c_int;
        pub fn pa_context_set_subscribe_callback(
            c: *mut PaContext,
            cb: Option<PaSubscribeCb>,
            userdata: *mut c_void,
        );
        pub fn pa_context_subscribe(
            c: *mut PaContext,
            mask: u32,
            cb: Option<PaSuccessCb>,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_context_get_server_info(
            c: *mut PaContext,
            cb: PaServerInfoCb,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_context_get_sink_info_by_name(
            c: *mut PaContext,
            name: *const c_char,
            cb: PaSinkInfoCb,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_context_get_source_info_by_name(
            c: *mut PaContext,
            name: *const c_char,
            cb: PaSourceInfoCb,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_context_set_sink_volume_by_index(
            c: *mut PaContext,
            idx: u32,
            volume: *const PaCvolume,
            cb: Option<PaSuccessCb>,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_context_set_sink_mute_by_index(
            c: *mut PaContext,
            idx: u32,
            mute: c_int,
            cb: Option<PaSuccessCb>,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_context_set_source_volume_by_index(
            c: *mut PaContext,
            idx: u32,
            volume: *const PaCvolume,
            cb: Option<PaSuccessCb>,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_context_set_source_mute_by_index(
            c: *mut PaContext,
            idx: u32,
            mute: c_int,
            cb: Option<PaSuccessCb>,
            userdata: *mut c_void,
        ) -> *mut PaOperation;
        pub fn pa_operation_unref(op: *mut PaOperation);
    }
}

use ffi::*;

/// Commands understood by the audio worker thread.
#[derive(Debug)]
pub(crate) enum AudioCmd {
    Adjust(i32),
    ToggleMute,
    AdjustSource(i32),
    ToggleSourceMute,
    SetMax(u32),
}

const VOLUME_NORMAL: u32 = 65_536;
const CONTEXT_READY: c_int = 4;
const CONTEXT_FAILED: c_int = 5;
const CONTEXT_TERMINATED: c_int = 6;
const SUBSCRIPTION_MASK_SINK: u32 = 0x0001;
const SUBSCRIPTION_MASK_SOURCE: u32 = 0x0002;
const PA_FLAG_NOAUTOSPAWN: u32 = 0x0001;

/// Starts the worker. The sender is returned immediately; if connecting
/// fails the shared snapshot simply stays unavailable.
pub(crate) fn start(
    shared: Arc<Mutex<AudioInfo>>,
    max_volume: u32,
) -> Option<mpsc::Sender<AudioCmd>> {
    let (tx, rx) = mpsc::channel::<AudioCmd>();
    std::thread::spawn(move || {
        unsafe { run(shared, rx, max_volume) };
    });
    Some(tx)
}

type SinkSnapshot = (u32, u32, bool, u8);

struct ServerSlots {
    sink: Arc<Mutex<Option<String>>>,
    source: Arc<Mutex<Option<String>>>,
}

unsafe fn cstr(ptr: *const c_char) -> Option<String> {
    if ptr.is_null() {
        return None;
    }
    let s = unsafe { std::ffi::CStr::from_ptr(ptr) };
    Some(s.to_string_lossy().into_owned())
}

unsafe extern "C" fn on_server_info(
    _c: *mut PaContext,
    info: *const PaServerInfo,
    userdata: *mut c_void,
) {
    if userdata.is_null() {
        return;
    }
    // One-shot callback: reclaim (and drop) the boxed slots.
    let slots = unsafe { Box::from_raw(userdata.cast::<ServerSlots>()) };
    if info.is_null() {
        return;
    }
    let info = unsafe { &*info };
    if let Some(name) = unsafe { cstr(info.default_sink_name) }
        && !name.is_empty()
        && let Ok(mut g) = slots.sink.lock()
    {
        *g = Some(name);
    }
    if let Some(name) = unsafe { cstr(info.default_source_name) }
        && !name.is_empty()
        && let Ok(mut g) = slots.source.lock()
    {
        *g = Some(name);
    }
}

unsafe extern "C" fn on_sink_info(
    _c: *mut PaContext,
    info: *const PaSinkInfo,
    eol: c_int,
    userdata: *mut c_void,
) {
    if userdata.is_null() {
        return;
    }
    if eol == 0 && !info.is_null() {
        let info = unsafe { &*info };
        let slot = unsafe { &*userdata.cast::<Arc<Mutex<Option<SinkSnapshot>>>>() };
        if let Ok(mut g) = slot.lock() {
            let n = info.volume.channels.max(1) as usize;
            let sum: u64 = info.volume.values[..n.min(32)]
                .iter()
                .map(|v| *v as u64)
                .sum();
            let avg = (sum / n as u64) as u32;
            let pct = (avg as u64 * 100 / VOLUME_NORMAL as u64) as u32;
            *g = Some((info.index, pct, info.mute != 0, info.volume.channels));
        }
    }
    if eol != 0 {
        // Final call: reclaim the boxed Arc clone.
        drop(unsafe { Box::from_raw(userdata.cast::<Arc<Mutex<Option<SinkSnapshot>>>>()) });
    }
}

unsafe extern "C" fn on_subscribe(
    _c: *mut PaContext,
    _facility: u32,
    _idx: u32,
    userdata: *mut c_void,
) {
    if userdata.is_null() {
        return;
    }
    let flag = unsafe { &*userdata.cast::<Arc<AtomicBool>>() };
    flag.store(true, Ordering::Relaxed);
}

fn volume_for(pct: u32, channels: u8) -> PaCvolume {
    let raw = (pct as u64 * VOLUME_NORMAL as u64 / 100) as u32;
    // values has room for 32 channels; clamp so a bogus channel count
    // from server info can never panic the slice.
    let channels = channels.clamp(1, 32);
    let mut vol = PaCvolume {
        channels,
        values: [0; 32],
    };
    for v in &mut vol.values[..channels as usize] {
        *v = raw;
    }
    vol
}

fn unref(op: *mut PaOperation) {
    if !op.is_null() {
        unsafe { pa_operation_unref(op) };
    }
}

unsafe fn run(shared: Arc<Mutex<AudioInfo>>, rx: mpsc::Receiver<AudioCmd>, mut max_volume: u32) {
    let mainloop = unsafe { pa_mainloop_new() };
    if mainloop.is_null() {
        return;
    }
    let api = unsafe { pa_mainloop_get_api(mainloop) };
    let name = CString::new("hyprrust").expect("static name");
    let context = unsafe { pa_context_new(api, name.as_ptr()) };
    if context.is_null() {
        unsafe { pa_mainloop_free(mainloop) };
        return;
    }
    // Intentionally leaked once per thread: subscribe callback userdata
    // must stay valid for the context's lifetime.
    let refresh_needed = Arc::new(AtomicBool::new(true));
    let sub_userdata = Box::into_raw(Box::new(refresh_needed.clone())).cast::<c_void>();

    let mut connected = false;
    let mut subscribed = false;
    let mut local_index = u32::MAX;
    let mut local_pct: u32 = 0;
    let mut local_muted = false;
    let mut local_channels: u8 = 2;
    let mut src_index = u32::MAX;
    let mut src_pct: u32 = 0;
    let mut src_muted = false;
    let mut src_channels: u8 = 2;

    let sink_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let source_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let sink_info: Arc<Mutex<Option<SinkSnapshot>>> = Arc::new(Mutex::new(None));
    let source_info: Arc<Mutex<Option<SinkSnapshot>>> = Arc::new(Mutex::new(None));
    let mut server_asked = false;
    let mut server_asked_at: Option<std::time::Instant> = None;
    let mut sink_asked_for: Option<String> = None;
    let mut source_asked_for: Option<String> = None;

    if unsafe {
        pa_context_connect(
            context,
            std::ptr::null(),
            PA_FLAG_NOAUTOSPAWN,
            std::ptr::null(),
        )
    } < 0
    {
        unsafe {
            pa_context_disconnect(context);
            pa_context_unref(context);
            pa_mainloop_free(mainloop);
        }
        return;
    }

    'outer: loop {
        // Apply queued commands (bounded by the 250 ms poll below).
        while let Ok(cmd) = rx.try_recv() {
            if !connected {
                continue;
            }
            match cmd {
                AudioCmd::Adjust(delta) => {
                    if local_index != u32::MAX {
                        let pct = (local_pct as i32 + delta).clamp(0, max_volume as i32) as u32;
                        let vol = volume_for(pct, local_channels);
                        unref(unsafe {
                            pa_context_set_sink_volume_by_index(
                                context,
                                local_index,
                                &vol,
                                None,
                                std::ptr::null_mut(),
                            )
                        });
                    }
                }
                AudioCmd::SetMax(max) => {
                    max_volume = max.clamp(100, 150);
                }
                AudioCmd::ToggleMute => {
                    if local_index != u32::MAX {
                        unref(unsafe {
                            pa_context_set_sink_mute_by_index(
                                context,
                                local_index,
                                (!local_muted) as c_int,
                                None,
                                std::ptr::null_mut(),
                            )
                        });
                    }
                }
                AudioCmd::AdjustSource(delta) => {
                    if src_index != u32::MAX {
                        let pct = (src_pct as i32 + delta).clamp(0, max_volume as i32) as u32;
                        let vol = volume_for(pct, src_channels);
                        unref(unsafe {
                            pa_context_set_source_volume_by_index(
                                context,
                                src_index,
                                &vol,
                                None,
                                std::ptr::null_mut(),
                            )
                        });
                    }
                }
                AudioCmd::ToggleSourceMute => {
                    if src_index != u32::MAX {
                        unref(unsafe {
                            pa_context_set_source_mute_by_index(
                                context,
                                src_index,
                                (!src_muted) as c_int,
                                None,
                                std::ptr::null_mut(),
                            )
                        });
                    }
                }
            }
            refresh_needed.store(true, Ordering::Relaxed);
        }

        if !connected {
            match unsafe { pa_context_get_state(context) } {
                CONTEXT_READY => {
                    connected = true;
                    if !subscribed {
                        subscribed = true;
                        unsafe {
                            pa_context_set_subscribe_callback(
                                context,
                                Some(on_subscribe),
                                sub_userdata,
                            );
                            let op = pa_context_subscribe(
                                context,
                                SUBSCRIPTION_MASK_SINK | SUBSCRIPTION_MASK_SOURCE,
                                None,
                                std::ptr::null_mut(),
                            );
                            unref(op);
                        }
                    }
                }
                CONTEXT_FAILED | CONTEXT_TERMINATED => break 'outer,
                _ => {}
            }
        }

        // Retry server-info if it produced no names within 2 s.
        if server_asked
            && server_asked_at.is_some_and(|at| at.elapsed() > std::time::Duration::from_secs(2))
            && sink_name.lock().map(|g| g.is_none()).unwrap_or(false)
        {
            server_asked = false;
            server_asked_at = None;
            sink_asked_for = None;
            source_asked_for = None;
            refresh_needed.store(true, Ordering::Relaxed);
        }

        if connected && refresh_needed.load(Ordering::Relaxed) && !server_asked {
            // Subscription refresh: also re-ask sink/source info, or
            // external volume/mute changes (fn keys, other apps) never
            // reach the snapshot — the by-name guards below would
            // otherwise see the same name and skip.
            sink_asked_for = None;
            source_asked_for = None;
            server_asked = true;
            server_asked_at = Some(std::time::Instant::now());
            let slots = Box::new(ServerSlots {
                sink: sink_name.clone(),
                source: source_name.clone(),
            });
            let op = unsafe {
                pa_context_get_server_info(
                    context,
                    on_server_info,
                    Box::into_raw(slots).cast::<c_void>(),
                )
            };
            unref(op);
        }

        if connected {
            // Compare under the lock; clone only on an actual change so
            // idle iterations allocate nothing.
            let want_sink = sink_name.lock().ok().and_then(|g| match g.as_ref() {
                Some(name) if sink_asked_for.as_ref() != Some(name) => Some(name.clone()),
                _ => None,
            });
            if let Some(name) = want_sink.as_ref()
                && let Ok(c_name) = CString::new(name.as_str())
            {
                sink_asked_for = Some(name.clone());
                let boxed: Box<Arc<Mutex<Option<SinkSnapshot>>>> = Box::new(sink_info.clone());
                let op = unsafe {
                    pa_context_get_sink_info_by_name(
                        context,
                        c_name.as_ptr(),
                        on_sink_info,
                        Box::into_raw(boxed).cast::<c_void>(),
                    )
                };
                unref(op);
            }
            let want_source = source_name.lock().ok().and_then(|g| match g.as_ref() {
                Some(name) if source_asked_for.as_ref() != Some(name) => Some(name.clone()),
                _ => None,
            });
            if let Some(name) = want_source.as_ref()
                && let Ok(c_name) = CString::new(name.as_str())
            {
                source_asked_for = Some(name.clone());
                let boxed: Box<Arc<Mutex<Option<SinkSnapshot>>>> = Box::new(source_info.clone());
                let op = unsafe {
                    pa_context_get_source_info_by_name(
                        context,
                        c_name.as_ptr(),
                        on_sink_info,
                        Box::into_raw(boxed).cast::<c_void>(),
                    )
                };
                unref(op);
            }
        }

        if let Ok(mut guard) = sink_info.lock()
            && let Some((index, pct, muted, channels)) = guard.take()
        {
            local_index = index;
            local_pct = pct;
            local_muted = muted;
            local_channels = channels.max(1);
            if let Ok(mut info) = shared.lock() {
                info.available = true;
                info.volume = pct;
                info.muted = muted;
            }
            server_asked = false;
            refresh_needed.store(false, Ordering::Relaxed);
        }
        if let Ok(mut guard) = source_info.lock()
            && let Some((index, pct, muted, channels)) = guard.take()
        {
            src_index = index;
            src_pct = pct;
            src_muted = muted;
            src_channels = channels.max(1);
            if let Ok(mut info) = shared.lock() {
                info.source_available = true;
                info.source_volume = pct;
                info.source_muted = muted;
            }
        }

        // Block in poll with a 250 ms timeout: pulse events wake us
        // immediately, commands apply within one timeout at worst.
        unsafe {
            if pa_mainloop_prepare(mainloop, 250_000) < 0 {
                break 'outer;
            }
            if pa_mainloop_poll(mainloop) < 0 {
                break 'outer;
            }
            if pa_mainloop_dispatch(mainloop) < 0 {
                break 'outer;
            }
        }
    }

    unsafe {
        pa_context_disconnect(context);
        pa_context_unref(context);
        pa_mainloop_free(mainloop);
    }
}

#[cfg(test)]
mod tests {
    use super::volume_for;

    #[test]
    fn volume_for_clamps_channels() {
        let vol = volume_for(100, 2);
        assert_eq!(vol.channels, 2);
        assert_eq!(vol.values[0], super::VOLUME_NORMAL);
        assert_eq!(vol.values[1], super::VOLUME_NORMAL);
        // Bogus channel counts must not panic or overflow the array.
        let vol = volume_for(50, 255);
        assert_eq!(vol.channels, 32);
        let vol = volume_for(u32::MAX, 0);
        assert_eq!(vol.channels, 1);
    }
}
