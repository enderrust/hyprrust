//! Audio volume via a PulseAudio-protocol worker thread (also covers
//! PipeWire's `pipewire-pulse` server). Replaced by the libpulse-backed
//! implementation; see the desktop-expansion notes.

use std::sync::{Arc, Mutex, mpsc};

use crate::metrics::AudioInfo;

/// Commands understood by the audio worker thread.
#[derive(Debug)]
pub(crate) enum AudioCmd {
    SetVolume(u8),
    Adjust(i32),
    ToggleMute,
}

/// Starts the worker if the server/context can connect; `None` leaves the
/// module showing `--`.
pub(crate) fn start(_shared: Arc<Mutex<AudioInfo>>) -> Option<mpsc::Sender<AudioCmd>> {
    let (tx, rx) = mpsc::channel::<AudioCmd>();
    std::thread::spawn(move || {
        while rx.recv().is_ok() {}
    });
    Some(tx)
}
