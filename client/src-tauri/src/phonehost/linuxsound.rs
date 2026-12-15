//! This computer's sound, for a viewer that has Sound on: what the computer
//! plays, as Opus, the way the Android side sends a phone's.
//!
//! It is read from the sound server's "monitor" of the default output (what
//! goes to the speakers or headphones), so the desktop's own volume and mute
//! apply. PulseAudio has one; so has PipeWire, through its PulseAudio service,
//! which is what desktops that use PipeWire run. GStreamer does the reading
//! and the Opus: 48 kHz stereo, 20 ms a packet, as the session sends it.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

use anyhow::{Context, Result, anyhow, bail};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_app as gst_app;
use serde_json::json;

use super::bridge;

/// What plays on the default output, made into Opus packets of 20 ms.
/// `@DEFAULT_MONITOR@` is the sound server's name for the monitor of
/// whichever output is the default when it starts.
const PIPELINE: &str = "pulsesrc device=@DEFAULT_MONITOR@ client-name=OwnDesk do-timestamp=true buffer-time=60000 latency-time=10000 \
    ! audioconvert ! audioresample ! audio/x-raw,rate=48000,channels=2 \
    ! opusenc bitrate=128000 frame-size=20 \
    ! appsink name=out sync=false max-buffers=50 drop=true";

/// Each start or stop gets a number; a capture stops when it is no longer the latest.
static GENERATION: AtomicU64 = AtomicU64::new(0);
static ON: AtomicBool = AtomicBool::new(false);

/// Starts or stops sending this computer's sound (the viewer's Sound button).
pub fn set(on: bool) {
    let generation = GENERATION.fetch_add(1, Relaxed) + 1;
    if !on {
        if ON.swap(false, Relaxed) {
            bridge::deliver_event(json!({ "t": "audio", "on": false }));
        }
        return;
    }
    ON.store(true, Relaxed);
    let spawned = std::thread::Builder::new().name("owndesk-sound".into()).spawn(move || {
        if let Err(e) = capture(generation) {
            eprintln!("sound: {e:#}");
            if GENERATION.load(Relaxed) == generation {
                ON.store(false, Relaxed);
                bridge::deliver_event(json!({ "t": "audio", "on": false, "why": format!("This computer's sound could not be sent: {e:#}") }));
            }
        }
    });
    if spawned.is_err() {
        ON.store(false, Relaxed);
    }
}

/// A GStreamer failure, in words that say what to do about it.
fn explain(error: &str) -> String {
    if error.contains("pulsesrc") {
        "GStreamer's PulseAudio plugin is missing (install gstreamer1.0-pulseaudio)".into()
    } else if error.contains("opusenc") {
        "GStreamer's Opus plugin is missing (install gstreamer1.0-plugins-base)".into()
    } else if error.to_ascii_lowercase().contains("connect") {
        "no sound server (PulseAudio or PipeWire) answered".into()
    } else {
        error.to_string()
    }
}

fn capture(generation: u64) -> Result<()> {
    gst::init().context("GStreamer could not start")?;
    let pipeline = gst::parse::launch(PIPELINE)
        .map_err(|e| anyhow!(explain(&e.to_string())))?
        .downcast::<gst::Pipeline>()
        .map_err(|_| anyhow!("not a pipeline"))?;
    let sink = pipeline
        .by_name("out")
        .and_then(|e| e.downcast::<gst_app::AppSink>().ok())
        .ok_or_else(|| anyhow!("the sound pipeline has no end"))?;
    let bus = pipeline.bus().ok_or_else(|| anyhow!("the sound pipeline has no bus"))?;
    let result = (|| -> Result<()> {
        if pipeline.set_state(gst::State::Playing).is_err() {
            bail!(explain(&bus_error(&bus).unwrap_or_else(|| "the sound could not be opened".into())));
        }
        let mut told = false;
        while GENERATION.load(Relaxed) == generation {
            if let Some(why) = bus_error(&bus) {
                bail!(explain(&why));
            }
            let Some(sample) = sink.try_pull_sample(gst::ClockTime::from_mseconds(100)) else {
                if sink.is_eos() {
                    bail!("the sound server stopped");
                }
                continue;
            };
            let Some(buffer) = sample.buffer() else { continue };
            let Ok(packet) = buffer.map_readable() else { continue };
            if !told {
                told = true;
                bridge::deliver_event(json!({ "t": "audio", "on": true }));
            }
            bridge::deliver_sound(packet.as_slice().to_vec());
        }
        Ok(())
    })();
    let _ = pipeline.set_state(gst::State::Null);
    result
}

/// The first error the pipeline has reported, if any (without waiting).
pub(super) fn bus_error(bus: &gst::Bus) -> Option<String> {
    let message = bus.timed_pop_filtered(gst::ClockTime::ZERO, &[gst::MessageType::Error, gst::MessageType::Eos])?;
    Some(match message.view() {
        gst::MessageView::Error(e) => e.error().to_string(),
        _ => "it ended".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_plugin_is_named() {
        assert!(explain("no element \"pulsesrc\"").contains("gstreamer1.0-pulseaudio"));
        assert!(explain("no element \"opusenc\"").contains("plugins-base"));
        assert!(explain("Failed to connect: Connection refused").contains("sound server"));
        assert_eq!(explain("something else"), "something else");
    }
}
