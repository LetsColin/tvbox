//! Leise Navigations-Töne wie beim Apple TV.
//! Die Töne werden beim Start einmal als WAV-Dateien erzeugt und dann mit "aplay" abgespielt
//! (das ist viel leichter als jedes Mal mpv zu starten).

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const RATE: u32 = 44100;

fn dir() -> PathBuf {
    PathBuf::from("/tmp/tvbox-sounds")
}

/// Ein kurzer Ton: Frequenz, Länge, wie schnell er ausklingt, Lautstärke (0..1)
fn tone(freq: f32, ms: u32, decay: f32, volume: f32) -> Vec<i16> {
    let count = RATE * ms / 1000;
    (0..count)
        .map(|n| {
            let t = n as f32 / RATE as f32;
            let envelope = (-decay * t).exp() * (t * 2000.0).min(1.0); // weicher Einsatz, dann ausklingen
            let value = (2.0 * std::f32::consts::PI * freq * t).sin() * envelope * volume;
            (value * i16::MAX as f32) as i16
        })
        .collect()
}

fn write_wav(path: &Path, samples: &[i16]) -> std::io::Result<()> {
    let data_len = (samples.len() * 2) as u32;
    let mut bytes = Vec::with_capacity(44 + data_len as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data_len).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes()); // Größe des fmt-Blocks
    bytes.extend_from_slice(&1u16.to_le_bytes()); // PCM
    bytes.extend_from_slice(&1u16.to_le_bytes()); // Mono
    bytes.extend_from_slice(&RATE.to_le_bytes());
    bytes.extend_from_slice(&(RATE * 2).to_le_bytes()); // Bytes pro Sekunde
    bytes.extend_from_slice(&2u16.to_le_bytes()); // Bytes pro Abtastwert
    bytes.extend_from_slice(&16u16.to_le_bytes()); // Bits
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        bytes.extend_from_slice(&s.to_le_bytes());
    }
    std::fs::write(path, bytes)
}

/// Einmal beim Start: Töne erzeugen
pub fn init() {
    let _ = std::fs::create_dir_all(dir());
    // Kurzes, helles "Tick" beim Bewegen
    let _ = write_wav(&dir().join("move.wav"), &tone(2200.0, 35, 140.0, 0.10));
    // Zwei weiche Töne beim Auswählen
    let mut select = tone(880.0, 60, 45.0, 0.14);
    select.extend(tone(1320.0, 90, 35.0, 0.12));
    let _ = write_wav(&dir().join("select.wav"), &select);
}

/// Spielt "move" oder "select" ab (wenn in den Einstellungen eingeschaltet)
pub fn play(kind: &str) {
    if !crate::flag("toene", true) {
        return;
    }
    let path = dir().join(format!("{kind}.wav"));
    if !path.exists() {
        return;
    }
    if let Ok(mut child) = Command::new("aplay")
        .arg("-q")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        // Im Hintergrund aufräumen, sobald der Ton fertig ist
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}
