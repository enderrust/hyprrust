//! Audio volume via libpulse on one worker thread (covers PipeWire's
//! `pipewire-pulse` server). The thread owns the pulse mainloop/context;
//! the event loop reads snapshots from the shared `AudioInfo` and sends
//! `AudioCmd`s. Started only when an `audio` module is configured.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc,
};

use libpulse_binding::{
    context::{Context, FlagSet, State, subscribe::InterestMaskSet},
    mainloop::standard::Mainloop,
    volume::{ChannelVolumes, Volume},
};

use crate::metrics::AudioInfo;

/// Commands understood by the audio worker thread.
#[derive(Debug)]
pub(crate) enum AudioCmd {
    Adjust(i32),
    ToggleMute,
    AdjustSource(i32),
    ToggleSourceMute,
}

const VOLUME_NORMAL: u32 = 65_536;

/// Starts the worker. The sender is returned immediately; if connecting
/// fails the shared snapshot simply stays unavailable.
pub(crate) fn start(shared: Arc<Mutex<AudioInfo>>) -> Option<mpsc::Sender<AudioCmd>> {
    let (tx, rx) = mpsc::channel::<AudioCmd>();
    std::thread::spawn(move || {
        run(shared, rx);
    });
    Some(tx)
}

type SinkSnapshot = (u32, u32, bool, u8);

struct Local {
    sink_index: u32,
    volume_pct: u32,
    muted: bool,
    channels: u8,
    source_index: u32,
    source_volume_pct: u32,
    source_muted: bool,
    source_channels: u8,
}

fn run(shared: Arc<Mutex<AudioInfo>>, rx: mpsc::Receiver<AudioCmd>) {
    let mut mainloop = match Mainloop::new() {
        Some(m) => m,
        None => return,
    };
    let mut context = match Context::new(&mainloop, "hyprrust") {
        Some(c) => c,
        None => return,
    };
    if context.connect(None, FlagSet::NOAUTOSPAWN, None).is_err() {
        return;
    }

    let refresh_needed = Arc::new(AtomicBool::new(true));
    let mut subscribed = false;

    // Server-info / sink-info results arrive via callbacks into these slots.
    let sink_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let source_name: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let source_info: Arc<Mutex<Option<SinkSnapshot>>> = Arc::new(Mutex::new(None));
    let mut source_asked_for: Option<String> = None;
    let sink_info: Arc<Mutex<Option<SinkSnapshot>>> = Arc::new(Mutex::new(None));

    let mut local = Local {
        sink_index: u32::MAX,
        volume_pct: 0,
        muted: false,
        channels: 2,
        source_index: u32::MAX,
        source_volume_pct: 0,
        source_muted: false,
        source_channels: 2,
    };
    let mut connected = false;
    let mut server_asked = false;
    let mut server_asked_at: Option<std::time::Instant> = None;
    let mut sink_asked_for: Option<String> = None;

    loop {
        // Apply queued commands (50 ms mainloop timeout bounds latency).
        while let Ok(cmd) = rx.try_recv() {
            if !connected {
                continue;
            }
            let mut introspector = context.introspect();
            match cmd {
                AudioCmd::Adjust(delta) => {
                    if local.sink_index == u32::MAX {
                        continue;
                    }
                    let pct = (local.volume_pct as i32 + delta).clamp(0, 100) as u32;
                    let raw = (pct as u64 * VOLUME_NORMAL as u64 / 100) as u32;
                    let _ = introspector.set_sink_volume_by_index(
                        local.sink_index,
                        &ChannelVolumes::default()
                            .set(local.channels, Volume(raw))
                            .clone(),
                        None,
                    );
                }
                AudioCmd::ToggleMute => {
                    if local.sink_index != u32::MAX {
                        let _ = introspector.set_sink_mute_by_index(
                            local.sink_index,
                            !local.muted,
                            None,
                        );
                    }
                }
                AudioCmd::AdjustSource(delta) => {
                    if local.source_index != u32::MAX {
                        let pct = (local.source_volume_pct as i32 + delta).clamp(0, 100) as u32;
                        let raw = (pct as u64 * VOLUME_NORMAL as u64 / 100) as u32;
                        let _ = introspector.set_source_volume_by_index(
                            local.source_index,
                            &ChannelVolumes::default()
                                .set(local.source_channels, Volume(raw))
                                .clone(),
                            None,
                        );
                    }
                }
                AudioCmd::ToggleSourceMute => {
                    if local.source_index != u32::MAX {
                        let _ = introspector.set_source_mute_by_index(
                            local.source_index,
                            !local.source_muted,
                            None,
                        );
                    }
                }
            }
            refresh_needed.store(true, Ordering::Relaxed);
        }

        if !connected {
            match context.get_state() {
                State::Ready => {
                    connected = true;
                    // Subscribing before Ready returns a null operation and
                    // the binding panics; only subscribe once ready.
                    if !subscribed {
                        subscribed = true;
                        let flag = refresh_needed.clone();
                        context.set_subscribe_callback(Some(Box::new(move |_, _, _| {
                            flag.store(true, Ordering::Relaxed);
                        })));
                        let _ = context.subscribe(InterestMaskSet::SINK, |_| {});
                    }
                }
                State::Failed | State::Terminated => return,
                _ => {}
            }
        }

        // Retry the server-info query if it produced no sink name within
        // 2 s (empty name, lost reply) instead of latching forever.
        if server_asked
            && server_asked_at.is_some_and(|at| at.elapsed() > std::time::Duration::from_secs(2))
            && sink_name.lock().map(|g| g.is_none()).unwrap_or(false)
        {
            server_asked = false;
            server_asked_at = None;
            sink_asked_for = None;
            refresh_needed.store(true, Ordering::Relaxed);
        }

        if connected && refresh_needed.load(Ordering::Relaxed) && !server_asked {
            server_asked = true;
            server_asked_at = Some(std::time::Instant::now());
            let slot = sink_name.clone();
            let source_slot = source_name.clone();
            let _ = context.introspect().get_server_info(move |info| {
                if let Ok(mut guard) = source_slot.lock()
                    && let Some(name) = info.default_source_name.as_ref()
                    && !name.is_empty()
                {
                    *guard = Some(name.clone().into_owned());
                }
                if let Ok(mut guard) = slot.lock() {
                    // default_sink_name may be empty before server init.
                    if let Some(name) = info.default_sink_name.as_ref()
                        && !name.is_empty()
                    {
                        *guard = Some(name.clone().into_owned());
                    }
                }
            });
        }

        if connected {
            let want = sink_name.lock().ok().and_then(|g| g.clone());
            if let Some(name) = want.as_ref()
                && sink_asked_for.as_ref() != Some(name)
            {
                sink_asked_for = Some(name.clone());
                let slot = sink_info.clone();
                let _ = context
                    .introspect()
                    .get_sink_info_by_name(name, move |result| {
                        if let libpulse_binding::callbacks::ListResult::Item(sink) = result
                            && let Ok(mut guard) = slot.lock()
                        {
                            let pct =
                                (sink.volume.avg().0 as u64 * 100 / VOLUME_NORMAL as u64) as u32;
                            *guard = Some((sink.index, pct, sink.mute, sink.volume.len()));
                        }
                    });
            }
        }

        if let Ok(mut guard) = sink_info.lock()
            && let Some((index, pct, muted, channels)) = guard.take()
        {
            local.sink_index = index;
            local.volume_pct = pct;
            local.muted = muted;
            local.channels = channels.max(1);
            if let Ok(mut info) = shared.lock() {
                info.available = true;
                info.volume = pct;
                info.muted = muted;
            }
            server_asked = false;
            refresh_needed.store(false, Ordering::Relaxed);
        }

        // Block in poll with a 250 ms timeout: pulse events wake us
        // immediately, commands are applied within one timeout at worst.
        // (iterate(false) + sleep polling burned ~50 wakeups/sec.)
        if connected {
            let want = source_name.lock().ok().and_then(|g| g.clone());
            if let Some(name) = want.as_ref()
                && source_asked_for.as_ref() != Some(name)
            {
                source_asked_for = Some(name.clone());
                let slot = source_info.clone();
                let _ = context
                    .introspect()
                    .get_source_info_by_name(name, move |result| {
                        if let libpulse_binding::callbacks::ListResult::Item(source) = result
                            && let Ok(mut guard) = slot.lock()
                        {
                            let pct =
                                (source.volume.avg().0 as u64 * 100 / VOLUME_NORMAL as u64) as u32;
                            *guard = Some((source.index, pct, source.mute, source.volume.len()));
                        }
                    });
            }
        }
        if let Ok(mut guard) = source_info.lock()
            && let Some((index, pct, muted, channels)) = guard.take()
        {
            local.source_index = index;
            local.source_volume_pct = pct;
            local.source_muted = muted;
            local.source_channels = channels.max(1);
            if let Ok(mut info) = shared.lock() {
                info.source_available = true;
                info.source_volume = pct;
                info.source_muted = muted;
            }
        }

        match mainloop.prepare(Some(libpulse_binding::time::MicroSeconds(250_000))) {
            Ok(()) => {
                let _ = mainloop.poll();
                let _ = mainloop.dispatch();
            }
            Err(_) => return,
        }
    }
}
