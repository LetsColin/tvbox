//! Fernseher-Steuerung über RS-232 (Protokoll der LG-Fernseher)
//!
//! Ein Befehl sieht so aus: "kf 01 1E\r"
//!   kf = Funktion (hier Lautstärke), 01 = Geräte-Nummer, 1E = Wert als Hexzahl (30)
//! Der Fernseher antwortet z. B. mit "f 01 OK1E x".

use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

/// Immer nur ein Befehl gleichzeitig über das Kabel
static LOCK: Mutex<()> = Mutex::new(());

/// Welcher Anschluss? USB-Adapter bevorzugt, sonst der eingebaute COM-Anschluss
pub fn device() -> Option<String> {
    ["/dev/ttyUSB0", "/dev/ttyS0"]
        .into_iter()
        .find(|d| Path::new(d).exists())
        .map(String::from)
}

/// Ist die Fernseher-Steuerung eingeschaltet und ein Anschluss da?
pub fn enabled() -> bool {
    crate::flag("rs232", false) && device().is_some()
}

/// Schickt einen Befehl und gibt die Antwort des Fernsehers zurück
pub fn send(command: &str, data: &str) -> Option<String> {
    let _guard = LOCK.lock().ok()?;
    let dev = device()?;
    // 9600 Baud, 8 Bit, keine Parität, 1 Stoppbit; beim Lesen höchstens 0,5 s warten
    let _ = Command::new("stty")
        .args(["-F", &dev, "9600", "cs8", "-cstopb", "-parenb", "raw", "-echo", "min", "0", "time", "5"])
        .status();
    let mut port = std::fs::OpenOptions::new().read(true).write(true).open(&dev).ok()?;
    port.write_all(format!("{command} 01 {data}\r").as_bytes()).ok()?;
    std::thread::sleep(Duration::from_millis(120));

    let mut answer = String::new();
    let mut buf = [0u8; 64];
    for _ in 0..4 {
        match port.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => answer.push_str(&String::from_utf8_lossy(&buf[..n])),
        }
        if answer.contains('x') {
            break;
        }
    }
    Some(answer)
}

/// Liest den Wert aus einer Antwort wie "f 01 OK1E x" (-> 30)
fn ok_value(answer: &str) -> Option<u8> {
    let pos = answer.find("OK")?;
    let hex = answer.get(pos + 2..pos + 4)?;
    u8::from_str_radix(hex, 16).ok()
}

/// Antwortet der Fernseher überhaupt?
pub fn test() -> bool {
    send("kf", "FF").as_deref().and_then(ok_value).is_some()
}

/// Lautstärke um `delta` ändern, gibt die neue Lautstärke zurück
pub fn volume_step(delta: i32) -> Option<u8> {
    let current = send("kf", "FF").as_deref().and_then(ok_value)?;
    let new = (current as i32 + delta).clamp(0, 100) as u8;
    send("kf", &format!("{new:02X}"));
    Some(new)
}

/// Ton aus (true) oder wieder an (false)
pub fn mute(on: bool) {
    send("ke", if on { "00" } else { "01" });
}

/// Fernseher ein- oder ausschalten
pub fn power(on: bool) {
    send("ka", if on { "01" } else { "00" });
}
