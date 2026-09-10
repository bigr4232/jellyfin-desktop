//! Browser playback sink. Forwards UI-affecting events to the embedded
//! web view via the exec_js callback installed at boot. Reads only
//! from the event snapshot.

use parking_lot::Mutex;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::Serialize;

use crate::exec_js::call as call_exec_js;
use crate::types::{PlaybackEvent, PlaybackEventKind, PlaybackPhase};

#[derive(Serialize)]
struct BufferedRange {
    start: i64,
    end: i64,
}

type SetHzCb = extern "C" fn(f64);

struct Handlers {
    set_hz: Option<SetHzCb>,
}

fn slot() -> &'static Mutex<Handlers> {
    static SLOT: OnceLock<Mutex<Handlers>> = OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(Handlers { set_hz: None }))
}

/// Install / clear the browsers.setRefreshRate handler.
pub fn jfn_playback_set_browsers_refresh_rate_handler(cb: Option<SetHzCb>) {
    slot().lock().set_hz = cb;
}

// Mirrors maximized-before-fullscreen state so the geometry-save tail in
// main can read it after coordinator shutdown without keeping coord alive.
static WAS_MAXIMIZED: AtomicBool = AtomicBool::new(false);

/// Geometry-save tail reads this at shutdown.
pub fn jfn_playback_was_maximized_before_fullscreen() -> bool {
    WAS_MAXIMIZED.load(Ordering::Relaxed)
}

pub(crate) fn deliver(ev: &PlaybackEvent) {
    let snap = &ev.snapshot;
    match ev.kind {
        PlaybackEventKind::Started => call_exec_js("window._nativeEmit('playing')"),
        PlaybackEventKind::Paused => call_exec_js("window._nativeEmit('paused')"),
        PlaybackEventKind::Finished => call_exec_js("window._nativeEmit('finished')"),
        PlaybackEventKind::Canceled => call_exec_js("window._nativeEmit('canceled')"),
        PlaybackEventKind::Error => {
            let msg = if ev.error_message.is_empty() {
                "Playback error"
            } else {
                ev.error_message.as_str()
            };
            let text = jfn_js_json::to_js_json(msg).unwrap_or_else(|| "\"\"".to_string());
            call_exec_js(&format!("window._nativeEmit('error',{text})"));
        }
        PlaybackEventKind::SeekingChanged => {
            if ev.flag {
                call_exec_js("window._nativeEmit('seeking')");
            } else if matches!(snap.phase, PlaybackPhase::Playing | PlaybackPhase::Paused) {
                // Seek completed; JS re-emits playing so SyncPlay reports Ready.
                call_exec_js("window._nativeEmit('seeked')");
            }
        }
        PlaybackEventKind::TrackLoaded => {
            // Variant switch (same Jellyfin Id): JS's playerLoad path doesn't
            // fire its own pause UI, so drive the pause indicator from here.
            // Cleared on first-frame Started via the Started → 'playing' emit.
            if snap.variant_switch_pending {
                call_exec_js("window._nativeEmit('paused')");
            }
        }
        PlaybackEventKind::PositionChanged => {
            let ms = (snap.position_us / 1000) as i32;
            call_exec_js(&format!("window._nativeUpdatePosition({})", ms));
        }
        PlaybackEventKind::DurationChanged => {
            let ms = (snap.duration_us / 1000) as i32;
            call_exec_js(&format!("window._nativeUpdateDuration({})", ms));
        }
        PlaybackEventKind::RateChanged => {
            call_exec_js(&format!("window._nativeSetRate({})", snap.rate));
        }
        PlaybackEventKind::FullscreenChanged => {
            // Mirror was-maximized so the geometry-save tail in main can
            // read it after coord shutdown without keeping coord alive.
            WAS_MAXIMIZED.store(snap.maximized_before_fullscreen, Ordering::Relaxed);
            call_exec_js(&format!(
                "window._nativeFullscreenChanged({})",
                if snap.fullscreen { "true" } else { "false" }
            ));
        }
        PlaybackEventKind::DisplayHzChanged => {
            if let Some(cb) = slot().lock().set_hz {
                cb(snap.display_hz);
            }
        }
        PlaybackEventKind::BufferedRangesChanged => {
            let ranges: Vec<BufferedRange> = snap
                .buffered
                .iter()
                .map(|r| BufferedRange {
                    start: r.start_ticks,
                    end: r.end_ticks,
                })
                .collect();
            let json = jfn_js_json::to_js_json(&ranges).unwrap_or_else(|| "[]".to_string());
            call_exec_js(&format!("window._nativeUpdateBufferedRanges({json})"));
        }
        PlaybackEventKind::BufferingChanged => {
            // Real stalls surface as `waiting` in JS; SyncPlay reports Buffering.
            call_exec_js(&format!("window._nativeEmit('buffering',{})", ev.flag));
        }
        PlaybackEventKind::MediaTypeChanged
        | PlaybackEventKind::MetadataChanged
        | PlaybackEventKind::ArtworkChanged
        | PlaybackEventKind::QueueCapsChanged
        | PlaybackEventKind::Seeked => {
            // Not surfaced via this sink. JS already owns metadata.
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_js::jfn_playback_set_web_exec_js_handler;
    use std::ffi::CStr;
    use std::os::raw::c_char;

    // parking_lot::Mutex (parent import): lock() without a Result.
    static CAPTURED: Mutex<Vec<String>> = Mutex::new(Vec::new());

    extern "C" fn capture(js: *const c_char) {
        let s = unsafe { CStr::from_ptr(js) }.to_string_lossy().into_owned();
        CAPTURED.lock().push(s);
    }

    fn ev(kind: PlaybackEventKind, flag: bool, phase: PlaybackPhase) -> PlaybackEvent {
        let mut e = PlaybackEvent::new(kind);
        e.flag = flag;
        e.snapshot.phase = phase;
        e
    }

    #[test]
    fn seek_completion_and_buffering_surface_to_js() {
        jfn_playback_set_web_exec_js_handler(Some(capture));
        CAPTURED.lock().clear();

        deliver(&ev(
            PlaybackEventKind::SeekingChanged,
            true,
            PlaybackPhase::Playing,
        ));
        deliver(&ev(
            PlaybackEventKind::SeekingChanged,
            false,
            PlaybackPhase::Playing,
        ));
        deliver(&ev(
            PlaybackEventKind::SeekingChanged,
            false,
            PlaybackPhase::Paused,
        ));
        // EOF force-clear (phase already Stopped) must not report a seeked.
        deliver(&ev(
            PlaybackEventKind::SeekingChanged,
            false,
            PlaybackPhase::Stopped,
        ));
        deliver(&ev(
            PlaybackEventKind::BufferingChanged,
            true,
            PlaybackPhase::Playing,
        ));
        deliver(&ev(
            PlaybackEventKind::BufferingChanged,
            false,
            PlaybackPhase::Playing,
        ));

        jfn_playback_set_web_exec_js_handler(None);
        let captured: Vec<String> = CAPTURED.lock().iter().cloned().collect();
        assert_eq!(
            captured,
            vec![
                "window._nativeEmit('seeking')",
                "window._nativeEmit('seeked')",
                "window._nativeEmit('seeked')",
                "window._nativeEmit('buffering',true)",
                "window._nativeEmit('buffering',false)",
            ]
        );
    }
}
