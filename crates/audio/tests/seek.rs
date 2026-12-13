use std::thread;
use std::time::Duration;

use audio::ClipPlayback;

/// A minimal 16-bit PCM mono WAV at 8kHz lasting `seconds`.
fn test_wav(seconds: u32) -> Vec<u8> {
    let sample_rate = 8000u32;
    let sample_count = sample_rate * seconds;
    let data_len = sample_count * 2;
    let mut wav = Vec::new();
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1u16.to_le_bytes()); // mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    wav.extend_from_slice(&2u16.to_le_bytes()); // block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..sample_count {
        // 440Hz sine so the seek is audible
        let sample = (0.2
            * f64::sin(2.0 * std::f64::consts::PI * 440.0 * (i as f64) / 8000.0)
            * i16::MAX as f64) as i16;
        wav.extend_from_slice(&sample.to_le_bytes());
    }
    wav
}

#[test]
#[ignore = "requires an audio output device"]
fn seek_while_playing_jumps_position() {
    let wav = test_wav(5);
    let playback =
        ClipPlayback::start(wav.into(), None, Duration::ZERO).expect("playback should start");
    assert_eq!(playback.duration(), Some(Duration::from_secs(5)));

    thread::sleep(Duration::from_millis(600));
    let before = playback.position();
    assert!(before > Duration::ZERO, "playback should have advanced");

    let result = playback.seek(Duration::from_secs(2));
    println!("seek(2s) result: {result:?}");
    thread::sleep(Duration::from_millis(300));
    let after = playback.position();
    println!("position before={before:?} after={after:?}");

    assert!(
        after >= Duration::from_millis(1800) && after <= Duration::from_millis(2500),
        "seek did not take effect: before={before:?} after={after:?}"
    );

    let result = playback.seek(Duration::from_millis(500));
    println!("seek(500ms) result: {result:?}");
    thread::sleep(Duration::from_millis(300));
    let after = playback.position();
    println!("position after backward seek={after:?}");
    // 500ms target plus the time spent waiting for the sample above.
    assert!(
        after >= Duration::from_millis(450) && after <= Duration::from_millis(1000),
        "backward seek did not take effect: {after:?}"
    );
}
