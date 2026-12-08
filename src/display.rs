//! Bildrate an Filme anpassen (wie beim Apple TV): Kinofilme haben 24 Bilder pro Sekunde,
//! deutsche DVDs 25. Der Fernseher wird dafür kurz auf 24 bzw. 50 Hz umgestellt, damit
//! Kameraschwenks nicht ruckeln – und danach wieder zurück.
//! Benutzt das Programm "wlr-randr".

use std::process::Command;
use std::sync::Mutex;

/// Bildwiederholrate vor dem Umschalten (zum Zurückstellen)
static ORIGINAL: Mutex<Option<(String, String)>> = Mutex::new(None);

struct Output {
    name: String,
    resolution: String,
    current: f64,
    rates: Vec<f64>,
}

/// Liest aus, was "wlr-randr" über den Bildschirm sagt
fn read_output() -> Option<Output> {
    let out = Command::new("wlr-randr").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let name = text.lines().find(|l| !l.starts_with(' ') && !l.is_empty())?.split_whitespace().next()?.to_string();

    // Zeilen wie "    1920x1080 px, 60.000000 Hz (preferred, current)"
    let modes: Vec<(String, f64, bool)> = text
        .lines()
        .filter(|l| l.contains(" px, ") && l.contains(" Hz"))
        .filter_map(|l| {
            let l = l.trim();
            let resolution = l.split_whitespace().next()?.to_string();
            let rate: f64 = l.split(", ").nth(1)?.split_whitespace().next()?.parse().ok()?;
            Some((resolution, rate, l.contains("current")))
        })
        .collect();

    let (resolution, current, _) = modes.iter().find(|m| m.2)?.clone();
    let rates = modes.iter().filter(|m| m.0 == resolution).map(|m| m.1).collect();
    Some(Output { name, resolution, current, rates })
}

/// Stellt den Fernseher passend zur Bildrate des Films ein
pub fn match_film(fps: f64) {
    if fps < 20.0 || fps > 31.0 || !crate::flag("bildrate", true) {
        return; // nur bei Filmen (23,976 / 24 / 25 / 29,97 / 30 Bilder pro Sekunde)
    }
    let Some(output) = read_output() else {
        return;
    };
    // Beste Rate: ein ganzzahliges Vielfaches der Film-Bildrate, mindestens 47 Hz (sonst flimmert es)
    let best = output
        .rates
        .iter()
        .copied()
        .filter(|&r| r >= 47.0)
        .filter(|&r| {
            let ratio = r / fps;
            (ratio - ratio.round()).abs() < 0.01
        })
        .fold(None::<f64>, |best, r| match best {
            Some(b) if b <= r => Some(b),
            _ => Some(r),
        });
    let Some(target) = best else {
        return;
    };
    if (target - output.current).abs() < 0.01 {
        return; // passt schon
    }
    let original = format!("{}@{:.3}", output.resolution, output.current);
    let ok = Command::new("wlr-randr")
        .args(["--output", &output.name, "--mode", &format!("{}@{:.3}", output.resolution, target)])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if ok {
        *ORIGINAL.lock().unwrap() = Some((output.name, original));
    }
}

/// Nach dem Film: zurück zur alten Bildrate
pub fn restore() {
    let Some((name, mode)) = ORIGINAL.lock().unwrap().take() else {
        return;
    };
    let _ = Command::new("wlr-randr").args(["--output", &name, "--mode", &mode]).status();
}
