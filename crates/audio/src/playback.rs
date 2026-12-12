//! Playback of short, in-memory audio clips (e.g. Jupyter notebook outputs).

use std::io::Cursor;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use cpal::DeviceId;
use rodio::{Decoder, DeviceSinkBuilder, MixerDeviceSink, Player, Source};

use crate::audio_pipeline::resolve_device;

/// A single audio clip playing on its own output stream.
///
/// Dropping the playback stops the clip and closes the stream.
pub struct ClipPlayback {
    player: Player,
    // Keeps the output stream alive for as long as the player is in use.
    _output: MixerDeviceSink,
    duration: Option<Duration>,
}

impl ClipPlayback {
    /// Decodes `data` and starts playing it on the given output device.
    pub fn start(data: Arc<[u8]>, device_id: Option<DeviceId>) -> Result<Self> {
        let device = resolve_device(device_id.as_ref(), false)?;
        let output = DeviceSinkBuilder::from_device(device)?
            .with_buffer_size(cpal::BufferSize::Default)
            .open_stream()
            .context("Could not open output stream")?;
        let player = Player::connect_new(output.mixer());
        let decoder = Decoder::new(Cursor::new(data))?;
        let duration = decoder.total_duration();
        player.append(decoder);
        Ok(Self {
            player,
            _output: output,
            duration,
        })
    }

    pub fn pause(&self) {
        self.player.pause();
    }

    pub fn resume(&self) {
        self.player.play();
    }

    pub fn position(&self) -> Duration {
        self.player.get_pos()
    }

    pub fn duration(&self) -> Option<Duration> {
        self.duration
    }

    pub fn is_finished(&self) -> bool {
        self.player.empty()
    }
}

/// Reads the duration of an encoded audio clip without playing it.
pub fn probe_duration(data: Arc<[u8]>) -> Result<Option<Duration>> {
    let decoder = Decoder::new(Cursor::new(data))?;
    Ok(decoder.total_duration())
}
