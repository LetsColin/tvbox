use std::io::Read;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use slint::{Color, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

/// Hier steuert die TV-Box den Videoplayer mpv fern (Pause, Spulen, Lautstärke ...)
const MPV_SOCKET: &str = "/tmp/tvbox-mpv.sock";
/// Port der Handy-Fernbedienung
const REMOTE_PORT: u16 = 8080;
/// Die Webseite für die Handy-Fernbedienung
const REMOTE_HTML: &str = include_str!("remote.html");
/// Hier werden Vorschaubilder zwischengespeichert
const THUMB_DIR: &str = "/tmp/tvbox-thumbs";
/// Twitch: höchstens 1080p mit 30 fps, sonst 720p
const TWITCH_FORMAT: &str = "--ytdl-format=best[height<=1080][fps<=30]/best[height<=720]/best";
/// Das Laufwerk für CDs, DVDs und Blu-rays
const DISC_DEVICE: &str = "/dev/sr0";
/// Position der Disc-Kachel auf dem Startbildschirm
const DISC_APP: usize = 3;
/// So heißt die Box in der AirPlay-Liste am iPhone
const AIRPLAY_NAME: &str = "TV-Box";
/// Wörter, die bei Sprachbefehlen ignoriert werden
const FILLER: &[&str] = &["bitte", "mal", "doch", "auf", "youtube", "von", "ein", "eine", "einen", "das", "die", "den", "der"];

/// YouTube-Kategorien: (Name im Menü, Suchbegriff)
const YT_TABS: &[(&str, &str)] = &[
    ("Empfohlen", "beliebte videos deutschland"),
    ("Musik", "neue musik"),
    ("Gaming", "gaming deutsch"),
    ("Nachrichten", "nachrichten heute"),
    ("Sport", "sport highlights"),
    ("Comedy", "comedy deutsch"),
    ("Wissen", "dokumentation wissen"),
];

/// Standard-Favoriten für Twitch (änderbar in ~/.config/tvbox/twitch.txt)
const TWITCH_DEFAULTS: &[&str] = &[
    "papaplatte",
    "montanablack88",
    "trymacs",
    "handofblood",
    "eliasn97",
    "gronkh",
    "rewinside",
    "staiy",
];

type Player = Arc<Mutex<Option<Child>>>;

/// Was gerade im Laufwerk liegt
#[derive(Clone, Copy, PartialEq, Debug)]
enum Disc {
    None,
    Audio,
    Dvd,
    Bluray,
    Data,
}

/// Ein Video oder Stream, so wie Rust es kennt
#[derive(Clone, Default)]
struct ItemData {
    title: String,
    subtitle: String,
    badge: String,
    live: bool,
    thumb_url: String,
    thumb_path: PathBuf,
    play_url: String,
}

/// Alles, was zwischen Menü, Fernbedienung und Hintergrund-Threads geteilt wird
#[derive(Clone)]
struct Shared {
    player: Player,
    yt_generation: Arc<AtomicU64>,
    tw_generation: Arc<AtomicU64>,
    yt_items: Arc<Mutex<Vec<ItemData>>>,
    tw_items: Arc<Mutex<Vec<ItemData>>>,
    disc: Arc<Mutex<Disc>>,
}

impl Shared {
    fn new() -> Self {
        Shared {
            player: Arc::new(Mutex::new(None)),
            yt_generation: Arc::new(AtomicU64::new(0)),
            tw_generation: Arc::new(AtomicU64::new(0)),
            yt_items: Arc::new(Mutex::new(Vec::new())),
            tw_items: Arc::new(Mutex::new(Vec::new())),
            disc: Arc::new(Mutex::new(Disc::None)),
        }
    }
}

// ---------------------------------------------------------------------------
// Apps auf dem Startbildschirm
// ---------------------------------------------------------------------------

fn app(name: &str, icon: &str, subtitle: &str, a: u32, b: u32, ready: bool) -> AppInfo {
    AppInfo {
        name: name.into(),
        icon: icon.into(),
        subtitle: subtitle.into(),
        color_a: Color::from_argb_encoded(0xff000000 | a),
        color_b: Color::from_argb_encoded(0xff000000 | b),
        ready,
    }
}

fn apps() -> Vec<AppInfo> {
    vec![
        app("YouTube", "▶", "Videos entdecken, suchen und schauen", 0xff3b30, 0x8a0a12, true),
        app("Twitch", "◆", "Deine Lieblings-Streamer live", 0x9146ff, 0x3b1d8f, true),
        app("Musik", "♫", "Chillige Musik zum Nebenbeihören", 0xff2d92, 0x6b21d6, true),
        app("Disc", "◎", "Keine Disc eingelegt", 0xffd60a, 0x9a6a00, true),
        app("Filme", "■", "Deine Filme und Serien von Jellyfin", 0x0a84ff, 0x00347a, false),
        app("Radio", "◉", "Tausende Radiosender aus aller Welt", 0xff9f0a, 0xa84300, false),
        app("AirPlay", "▲", "iPhone: Kontrollzentrum → Bildschirmsynchronisierung → TV-Box", 0x8e8e93, 0x2c2c2e, true),
    ]
}

// ---------------------------------------------------------------------------
// Videoplayer (mpv)
// ---------------------------------------------------------------------------

fn start_mpv(player: &Player, args: &[String]) {
    let mut guard = player.lock().unwrap();
    // Läuft schon ein Video? Dann vorher beenden.
    if let Some(child) = guard.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let mut cmd = Command::new("mpv");
    cmd.arg("--fs");
    if cfg!(unix) {
        cmd.arg(format!("--input-ipc-server={MPV_SOCKET}"));
    }
    cmd.args(args);
    match cmd.spawn() {
        Ok(child) => *guard = Some(child),
        Err(e) => eprintln!("mpv konnte nicht gestartet werden: {e}"),
    }
}

fn player_running(player: &Player) -> bool {
    let mut guard = player.lock().unwrap();
    let running = match guard.as_mut() {
        Some(child) => matches!(child.try_wait(), Ok(None)),
        None => false,
    };
    if !running {
        *guard = None;
    }
    running
}

/// Schickt einen Befehl an das laufende mpv
#[cfg(unix)]
fn mpv_command(json: &str) {
    use std::io::Write;
    use std::os::unix::net::UnixStream;
    if let Ok(mut stream) = UnixStream::connect(MPV_SOCKET) {
        let _ = stream.write_all(json.as_bytes());
        let _ = stream.write_all(b"\n");
    }
}

#[cfg(not(unix))]
fn mpv_command(_json: &str) {}

// ---------------------------------------------------------------------------
// Inhalte laden (YouTube, Twitch, Vorschaubilder)
// ---------------------------------------------------------------------------

/// Sucht auf YouTube über yt-dlp (ohne Konto, ohne API-Schlüssel)
fn youtube_search(query: &str) -> Vec<ItemData> {
    let output = Command::new("yt-dlp")
        .args([
            "--flat-playlist",
            "--no-warnings",
            "--print",
            "%(id)s\t%(title)s\t%(channel,uploader|)s\t%(duration_string|)s",
        ])
        .arg(format!("ytsearch20:{query}"))
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };

    String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let id = parts.next()?.trim().to_string();
            let title = parts.next().unwrap_or("").to_string();
            let channel = parts.next().unwrap_or("").to_string();
            let duration = parts.next().unwrap_or("").trim().to_string();
            if id.is_empty() || id == "NA" {
                return None;
            }
            Some(ItemData {
                title,
                subtitle: if channel == "NA" { String::new() } else { channel },
                badge: if duration == "NA" { String::new() } else { duration },
                live: false,
                thumb_url: format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
                thumb_path: PathBuf::from(THUMB_DIR).join(format!("yt-{id}.jpg")),
                play_url: format!("https://www.youtube.com/watch?v={id}"),
            })
        })
        .collect()
}

/// Liest die Twitch-Favoriten (eine Zeile pro Kanal)
fn twitch_channels() -> Vec<String> {
    let defaults: Vec<String> = TWITCH_DEFAULTS.iter().map(|s| s.to_string()).collect();
    let Ok(home) = std::env::var("HOME") else {
        return defaults;
    };
    let path = PathBuf::from(home).join(".config/tvbox/twitch.txt");
    match std::fs::read_to_string(&path) {
        Ok(text) => text
            .lines()
            .map(|l| l.trim().to_lowercase())
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .collect(),
        Err(_) => {
            // Datei gibt es noch nicht -> mit Standard-Kanälen anlegen
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let text = format!("# Ein Twitch-Kanal pro Zeile\n{}\n", defaults.join("\n"));
            let _ = std::fs::write(&path, text);
            defaults
        }
    }
}

/// Prüft, ob ein Twitch-Kanal gerade live ist
fn check_twitch(name: &str) -> ItemData {
    let url = format!("https://www.twitch.tv/{name}");
    let output = Command::new("yt-dlp")
        .args([
            "--no-warnings",
            "--skip-download",
            "--print",
            "%(description,title|)s\t%(uploader|)s",
        ])
        .arg(&url)
        .output();

    let text = match &output {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => String::new(),
    };
    let live = !text.is_empty();
    let mut parts = text.split('\t');
    let stream_title = parts.next().unwrap_or("").to_string();
    let display_name = parts.next().unwrap_or("").trim().to_string();
    let display_name = if display_name.is_empty() || display_name == "NA" {
        name.to_string()
    } else {
        display_name
    };

    ItemData {
        title: if live { stream_title } else { display_name.clone() },
        subtitle: if live { display_name } else { "Gerade offline".to_string() },
        badge: if live { "LIVE".to_string() } else { "Offline".to_string() },
        live,
        thumb_url: if live {
            format!("https://static-cdn.jtvnw.net/previews-ttv/live_user_{name}-440x248.jpg")
        } else {
            String::new()
        },
        thumb_path: PathBuf::from(THUMB_DIR).join(format!("tw-{name}.jpg")),
        play_url: url,
    }
}

/// Lädt alle Vorschaubilder auf einmal (parallel) mit curl herunter
fn download_thumbs(items: &[ItemData]) {
    let list: Vec<&ItemData> = items.iter().filter(|i| !i.thumb_url.is_empty()).collect();
    if list.is_empty() {
        return;
    }
    let _ = std::fs::create_dir_all(THUMB_DIR);
    let mut cmd = Command::new("curl");
    cmd.args(["-s", "-L", "-Z", "--max-time", "20"]);
    for item in list {
        cmd.arg("-o").arg(&item.thumb_path).arg(&item.thumb_url);
    }
    let _ = cmd.status();
}

/// Macht aus den Rust-Daten eine Liste fürs Menü (muss im UI-Thread laufen)
fn to_model(items: &[ItemData]) -> ModelRc<MediaItem> {
    let list: Vec<MediaItem> = items
        .iter()
        .map(|it| MediaItem {
            title: it.title.as_str().into(),
            subtitle: it.subtitle.as_str().into(),
            badge: it.badge.as_str().into(),
            live: it.live,
            thumb: if it.thumb_url.is_empty() {
                Image::default()
            } else {
                Image::load_from_path(&it.thumb_path).unwrap_or_default()
            },
        })
        .collect();
    ModelRc::new(VecModel::from(list))
}

/// Schickt fertig geladene Inhalte an das Menü
fn publish(weak: slint::Weak<AppWindow>, shared: Shared, items: Vec<ItemData>, twitch: bool, generation: u64) {
    let _ = slint::invoke_from_event_loop(move || {
        let counter = if twitch { &shared.tw_generation } else { &shared.yt_generation };
        // Inzwischen wurde schon etwas Neues angefordert -> veraltetes Ergebnis wegwerfen
        if counter.load(Ordering::SeqCst) != generation {
            return;
        }
        let Some(ui) = weak.upgrade() else {
            return;
        };
        let model = to_model(&items);
        let empty = items.is_empty();
        if twitch {
            ui.set_tw_items(model);
            ui.set_tw_status(if empty { "Keine Kanäle gefunden".into() } else { SharedString::new() });
            if ui.get_tw_selected() >= items.len() as i32 {
                ui.set_tw_selected(0);
            }
            *shared.tw_items.lock().unwrap() = items;
        } else {
            ui.set_yt_items(model);
            ui.set_yt_status(if empty {
                "Nichts gefunden – ist die Box mit dem Internet verbunden?".into()
            } else {
                SharedString::new()
            });
            *shared.yt_items.lock().unwrap() = items;
        }
    });
}

fn load_youtube(ui: &AppWindow, shared: &Shared, query: String, heading: String) {
    ui.set_yt_heading(heading.into());
    ui.set_yt_status("Lädt …".into());
    ui.set_yt_items(ModelRc::new(VecModel::from(Vec::<MediaItem>::new())));
    ui.set_yt_selected(0);
    shared.yt_items.lock().unwrap().clear();

    let generation = shared.yt_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let shared = shared.clone();
    let weak = ui.as_weak();
    thread::spawn(move || {
        let items = youtube_search(&query);
        download_thumbs(&items);
        publish(weak, shared, items, false, generation);
    });
}

fn load_twitch(ui: &AppWindow, shared: &Shared) {
    ui.set_tw_status(if shared.tw_items.lock().unwrap().is_empty() {
        "Prüfe, wer gerade live ist …".into()
    } else {
        SharedString::new()
    });

    let generation = shared.tw_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let shared = shared.clone();
    let weak = ui.as_weak();
    thread::spawn(move || {
        // Alle Kanäle gleichzeitig prüfen
        let handles: Vec<_> = twitch_channels()
            .into_iter()
            .map(|name| thread::spawn(move || check_twitch(&name)))
            .collect();
        let mut items: Vec<ItemData> = handles.into_iter().filter_map(|h| h.join().ok()).collect();
        // Wer live ist, kommt nach vorne
        items.sort_by_key(|i| !i.live);
        download_thumbs(&items);
        publish(weak, shared, items, true, generation);
    });
}

// ---------------------------------------------------------------------------
// CD / DVD / Blu-ray
// ---------------------------------------------------------------------------

/// Fragt das Laufwerk, was eingelegt ist (mit dem Linux-Hilfsprogramm cdrom_id)
fn detect_disc() -> Disc {
    let tool = ["/usr/lib/udev/cdrom_id", "/lib/udev/cdrom_id"]
        .into_iter()
        .find(|p| std::path::Path::new(p).exists());
    let Some(tool) = tool else {
        return Disc::None;
    };
    let Ok(output) = Command::new(tool).arg(DISC_DEVICE).output() else {
        return Disc::None;
    };
    let text = String::from_utf8_lossy(&output.stdout).to_string();

    // z. B. "ID_CDROM_MEDIA_DVD=1" oder "ID_CDROM_MEDIA_DVD_R=1"
    let has = |prefix: &str| {
        text.lines()
            .any(|l| l.starts_with(prefix) && l.trim_end().ends_with("=1"))
    };
    let audio_tracks = text
        .lines()
        .find_map(|l| l.strip_prefix("ID_CDROM_MEDIA_TRACK_COUNT_AUDIO="))
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(0);

    if !text.lines().any(|l| l.trim() == "ID_CDROM_MEDIA=1") {
        Disc::None
    } else if has("ID_CDROM_MEDIA_BD") {
        Disc::Bluray
    } else if has("ID_CDROM_MEDIA_DVD") {
        Disc::Dvd
    } else if audio_tracks > 0 {
        Disc::Audio
    } else {
        Disc::Data
    }
}

fn disc_text(disc: Disc) -> &'static str {
    match disc {
        Disc::None => "Keine Disc eingelegt",
        Disc::Audio => "Musik-CD eingelegt – OK zum Abspielen",
        Disc::Dvd => "DVD eingelegt – OK zum Abspielen",
        Disc::Bluray => "Blu-ray eingelegt – OK zum Abspielen",
        Disc::Data => "Daten-Disc eingelegt",
    }
}

fn disc_name(disc: Disc) -> &'static str {
    match disc {
        Disc::None => "Keine Disc",
        Disc::Audio => "Musik-CD",
        Disc::Dvd => "DVD",
        Disc::Bluray => "Blu-ray",
        Disc::Data => "Daten-Disc",
    }
}

/// Wird aufgerufen, wenn eine Disc eingelegt oder herausgenommen wurde (UI-Thread)
fn disc_changed(ui: &AppWindow, disc: Disc) {
    let apps = ui.get_apps();
    if let Some(mut info) = apps.row_data(DISC_APP) {
        info.subtitle = disc_text(disc).into();
        apps.set_row_data(DISC_APP, info);
    }
    if disc != Disc::None {
        show_toast(ui, &format!("{} erkannt", disc_name(disc)));
        // Auf dem Startbildschirm direkt die Disc-Kachel auswählen
        if ui.get_screen() == 0 {
            ui.set_selected(DISC_APP as i32);
        }
    }
}

/// Schaut alle 3 Sekunden ins Laufwerk (nicht, während etwas abgespielt wird)
fn watch_disc(shared: Shared, ui: slint::Weak<AppWindow>) {
    let mut last = Disc::None;
    loop {
        if !player_running(&shared.player) {
            let now = detect_disc();
            if now != last {
                last = now;
                *shared.disc.lock().unwrap() = now;
                let ui = ui.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = ui.upgrade() {
                        disc_changed(&ui, now);
                    }
                });
            }
        }
        thread::sleep(Duration::from_secs(3));
    }
}

/// Spielt die eingelegte Disc ab
fn play_disc(ui: &AppWindow, shared: &Shared) {
    let disc = *shared.disc.lock().unwrap();
    let args: Vec<String> = match disc {
        Disc::Audio => vec![
            "--force-window=yes".to_string(),
            format!("--cdrom-device={DISC_DEVICE}"),
            "cdda://".to_string(),
        ],
        Disc::Dvd => vec![format!("--dvd-device={DISC_DEVICE}"), "dvd://".to_string()],
        Disc::Bluray => vec![format!("--bluray-device={DISC_DEVICE}"), "bd://".to_string()],
        Disc::Data => {
            show_toast(ui, "Daten-Discs werden noch nicht unterstützt");
            return;
        }
        Disc::None => {
            show_toast(ui, "Keine Disc eingelegt");
            return;
        }
    };
    start_mpv(&shared.player, &args);

    // Wenn mpv sofort wieder zu ist, konnte die Disc nicht gelesen werden
    let shared = shared.clone();
    let weak = ui.as_weak();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(6));
        if !player_running(&shared.player) {
            let _ = slint::invoke_from_event_loop(move || {
                if let Some(ui) = weak.upgrade() {
                    show_toast(&ui, "Disc konnte nicht abgespielt werden");
                }
            });
        }
    });
}

// ---------------------------------------------------------------------------
// AirPlay (UxPlay)
// ---------------------------------------------------------------------------

/// Hält den AirPlay-Empfänger am Laufen. Sobald das iPhone spiegelt, erscheint das Bild im Vollbild.
fn run_airplay() {
    loop {
        let child = Command::new("uxplay")
            .args(["-n", AIRPLAY_NAME, "-nh", "-fs", "-vs", "waylandsink", "-as", "alsasink"])
            .spawn();
        match child {
            Ok(mut child) => {
                let _ = child.wait();
            }
            Err(e) => {
                eprintln!("AirPlay (uxplay) konnte nicht gestartet werden: {e}");
                return;
            }
        }
        // Abgestürzt oder beendet -> kurz warten und neu starten
        thread::sleep(Duration::from_secs(3));
    }
}

// ---------------------------------------------------------------------------
// Handy-Fernbedienung
// ---------------------------------------------------------------------------

/// Eigene IP-Adresse im Heimnetz herausfinden (es wird nichts verschickt)
fn local_ip() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

/// Beendet ein laufendes Video
fn stop_player(shared: &Shared) {
    if player_running(&shared.player) {
        mpv_command(r#"{"command":["quit"]}"#);
        thread::sleep(Duration::from_millis(300));
    }
}

/// Fährt die Laufwerks-Lade aus
fn eject_disc(shared: &Shared) {
    stop_player(shared);
    let _ = Command::new("eject").arg(DISC_DEVICE).spawn();
}

/// Spielt einen Twitch-Kanal ab
fn play_twitch(shared: &Shared, channel: &str) {
    let name = channel.to_lowercase().replace(' ', "");
    if !name.is_empty() {
        start_mpv(&shared.player, &[TWITCH_FORMAT.to_string(), format!("https://www.twitch.tv/{name}")]);
    }
}

/// Öffnet YouTube und zeigt Suchergebnisse auf dem Fernseher
fn show_search(shared: &Shared, ui: &slint::Weak<AppWindow>, query: String) {
    if query.is_empty() {
        return;
    }
    stop_player(shared);
    let shared = shared.clone();
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_screen(1);
            ui.set_yt_tab(-1);
            ui.set_yt_tab_focus(false);
            let heading = format!("Suche: {query}");
            load_youtube(&ui, &shared, query, heading);
        }
    });
}

/// Öffnet die YouTube-Startseite (UI-Thread)
fn open_youtube(ui: &AppWindow, shared: &Shared) {
    ui.set_screen(1);
    if shared.yt_items.lock().unwrap().is_empty() {
        ui.set_yt_tab(0);
        ui.set_yt_tab_focus(true);
        load_youtube(ui, shared, YT_TABS[0].1.to_string(), "YouTube".to_string());
    }
}

/// Führt etwas im UI-Thread aus (für Befehle von der Fernbedienung)
fn on_ui(ui: &slint::Weak<AppWindow>, shared: &Shared, f: impl FnOnce(&AppWindow, &Shared) + Send + 'static) {
    let ui = ui.clone();
    let shared = shared.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            f(&ui, &shared);
        }
    });
}

/// Zeigt eine Rückmeldung auf dem Fernseher (über dem Video oder im Menü)
fn feedback(shared: &Shared, ui: &slint::Weak<AppWindow>, text: &str) {
    if player_running(&shared.player) {
        let msg = text.replace('\\', "").replace('"', "'");
        mpv_command(&format!(r#"{{"command":["show-text","{msg}",3000]}}"#));
    } else {
        let text = text.to_string();
        on_ui(ui, shared, move |ui, _| show_toast(ui, &text));
    }
}

/// Versteht einfache Sprachbefehle (vom Diktieren am iPhone) und gibt zurück, was erkannt wurde
fn handle_voice(input: &str, shared: &Shared, ui: &slint::Weak<AppWindow>) -> String {
    let text = input
        .to_lowercase()
        .replace(['.', '!', '?', ',', '„', '“', '"'], " ");
    let words: Vec<&str> = text.split_whitespace().collect();
    let full = words.join(" ");
    let first = words.first().copied().unwrap_or("");
    // Alles nach dem ersten Wort, ohne Füllwörter
    let rest: String = words
        .iter()
        .skip(1)
        .copied()
        .filter(|w| !FILLER.contains(w))
        .collect::<Vec<_>>()
        .join(" ");
    let has = |w: &str| words.iter().any(|x| *x == w);

    let answer: String = if full.is_empty() {
        "Nichts verstanden".to_string()
    } else if has("pause") || has("pausieren") || has("anhalten") {
        mpv_command(r#"{"command":["set_property","pause",true]}"#);
        "Pause".to_string()
    } else if has("weiter") || has("fortsetzen") {
        mpv_command(r#"{"command":["set_property","pause",false]}"#);
        "Weiter".to_string()
    } else if has("lauter") {
        mpv_command(r#"{"command":["add","volume",10]}"#);
        "Lauter".to_string()
    } else if has("leiser") {
        mpv_command(r#"{"command":["add","volume",-10]}"#);
        "Leiser".to_string()
    } else if has("auswerfen") {
        eject_disc(shared);
        "Disc wird ausgeworfen".to_string()
    } else if has("stopp") || has("stop") || has("beenden") || has("startseite") || has("home") || has("menü") || has("zurück") {
        stop_player(shared);
        on_ui(ui, shared, |ui, _| ui.set_screen(0));
        "Zurück zum Startbildschirm".to_string()
    } else if first == "twitch" && !rest.is_empty() {
        play_twitch(shared, &rest);
        format!("Twitch: {rest}")
    } else if full == "twitch" || full == "öffne twitch" {
        stop_player(shared);
        on_ui(ui, shared, |ui, shared| {
            ui.set_screen(2);
            load_twitch(ui, shared);
        });
        "Twitch wird geöffnet".to_string()
    } else if full == "youtube" || full == "öffne youtube" {
        stop_player(shared);
        on_ui(ui, shared, |ui, shared| open_youtube(ui, shared));
        "YouTube wird geöffnet".to_string()
    } else if has("disc") || has("dvd") || has("cd") || has("blu-ray") || has("bluray") {
        stop_player(shared);
        on_ui(ui, shared, |ui, shared| play_disc(ui, shared));
        "Disc wird abgespielt".to_string()
    } else if matches!(first, "such" | "suche" | "zeig" | "zeige" | "finde") && !rest.is_empty() {
        show_search(shared, ui, rest.clone());
        format!("Suche: {rest}")
    } else if matches!(first, "spiel" | "spiele" | "play" | "starte" | "start" | "hör" | "höre") && !rest.is_empty() {
        start_mpv(&shared.player, &[format!("ytdl://ytsearch:{rest}")]);
        format!("Spiele: {rest}")
    } else {
        // Alles andere: als YouTube-Suche behandeln
        show_search(shared, ui, full.clone());
        format!("Suche: {full}")
    };

    feedback(shared, ui, &answer);
    answer
}

fn handle_key(key: &str, shared: &Shared, ui: &slint::Weak<AppWindow>) {
    if key == "eject" {
        eject_disc(shared);
        return;
    }
    if player_running(&shared.player) {
        // Ein Video läuft -> Tasten steuern den Player
        let cmd = match key {
            "left" => r#"{"command":["seek",-10]}"#,
            "right" => r#"{"command":["seek",10]}"#,
            "up" | "volup" => r#"{"command":["add","volume",5]}"#,
            "down" | "voldown" => r#"{"command":["add","volume",-5]}"#,
            "ok" | "playpause" => r#"{"command":["cycle","pause"]}"#,
            "back" | "home" => r#"{"command":["quit"]}"#,
            _ => return,
        };
        mpv_command(cmd);
    } else {
        // Kein Video -> Tasten steuern das Menü
        let key = key.to_string();
        let ui = ui.clone();
        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = ui.upgrade() {
                if key == "home" {
                    ui.set_screen(0);
                } else {
                    ui.invoke_nav(SharedString::from(key));
                }
            }
        });
    }
}

fn read_body(request: &mut tiny_http::Request) -> String {
    let mut body = String::new();
    let _ = request.as_reader().read_to_string(&mut body);
    body.trim().to_string()
}

fn run_remote_server(shared: Shared, ui: slint::Weak<AppWindow>) {
    let server = match tiny_http::Server::http(("0.0.0.0", REMOTE_PORT)) {
        Ok(server) => server,
        Err(e) => {
            eprintln!("Fernbedienung konnte nicht gestartet werden: {e}");
            return;
        }
    };

    for mut request in server.incoming_requests() {
        let url = request.url().to_string();
        let is_post = *request.method() == tiny_http::Method::Post;

        let response = if url == "/" {
            let header =
                tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
            tiny_http::Response::from_string(REMOTE_HTML).with_header(header)
        } else if is_post && url.starts_with("/key/") {
            handle_key(&url["/key/".len()..], &shared, &ui);
            tiny_http::Response::from_string("ok")
        } else if is_post && url == "/search" {
            // YouTube-Suche: Ergebnisse im Menü anzeigen
            let query = read_body(&mut request);
            show_search(&shared, &ui, query);
            tiny_http::Response::from_string("ok")
        } else if is_post && url == "/twitch" {
            // Twitch-Kanal direkt abspielen
            let name = read_body(&mut request);
            play_twitch(&shared, &name);
            tiny_http::Response::from_string("ok")
        } else if is_post && url == "/voice" {
            // Sprachbefehl
            let text = read_body(&mut request);
            let answer = handle_voice(&text, &shared, &ui);
            tiny_http::Response::from_string(answer)
        } else {
            tiny_http::Response::from_string("nicht gefunden").with_status_code(tiny_http::StatusCode(404))
        };

        let _ = request.respond(response);
    }
}

// ---------------------------------------------------------------------------
// Start
// ---------------------------------------------------------------------------

fn show_toast(ui: &AppWindow, text: &str) {
    ui.set_toast(text.into());
    let weak = ui.as_weak();
    let secs = if text.chars().count() > 30 { 5 } else { 2 };
    Timer::single_shot(Duration::from_secs(secs), move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_toast(SharedString::new());
        }
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    ui.set_apps(ModelRc::new(VecModel::from(apps())));

    let tabs: Vec<SharedString> = YT_TABS.iter().map(|(name, _)| SharedString::from(*name)).collect();
    ui.set_yt_tabs(ModelRc::new(VecModel::from(tabs)));

    let shared = Shared::new();

    // Adresse der Fernbedienung unten im Menü anzeigen
    if let Some(ip) = local_ip() {
        ui.set_remote_url(format!("http://{ip}:{REMOTE_PORT}").into());
    }

    // App auf dem Startbildschirm geöffnet (Enter / OK)
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        ui.on_launch(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match index {
                0 => open_youtube(&ui, &shared),
                1 => {
                    ui.set_screen(2);
                    load_twitch(&ui, &shared);
                }
                2 => start_mpv(
                    &shared.player,
                    &[
                        "--force-window=yes".to_string(),
                        "--no-video".to_string(),
                        "ytdl://ytsearch:chill music mix".to_string(),
                    ],
                ),
                3 => play_disc(&ui, &shared),
                6 => show_toast(&ui, "Am iPhone: Kontrollzentrum → Bildschirmsynchronisierung → TV-Box"),
                _ => show_toast(&ui, "Diese App kommt bald!"),
            }
        });
    }

    // YouTube: andere Kategorie gewählt
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        ui.on_yt_load(move |tab| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if let Some((_, query)) = YT_TABS.get(tab as usize) {
                load_youtube(&ui, &shared, query.to_string(), "YouTube".to_string());
            }
        });
    }

    // YouTube: Video abspielen
    {
        let shared = shared.clone();
        ui.on_yt_play(move |index| {
            let url = shared.yt_items.lock().unwrap().get(index as usize).map(|it| it.play_url.clone());
            if let Some(url) = url {
                start_mpv(&shared.player, &[url]);
            }
        });
    }

    // Twitch: Stream abspielen
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        ui.on_tw_play(move |index| {
            let item = shared.tw_items.lock().unwrap().get(index as usize).cloned();
            match item {
                Some(it) if it.live => start_mpv(&shared.player, &[TWITCH_FORMAT.to_string(), it.play_url]),
                Some(_) => {
                    if let Some(ui) = weak.upgrade() {
                        show_toast(&ui, "Der Kanal ist gerade offline");
                    }
                }
                None => {}
            }
        });
    }

    // Uhr oben rechts
    let clock_timer = Timer::default();
    {
        let weak = ui.as_weak();
        let update = move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_clock(chrono::Local::now().format("%H:%M").to_string().into());
            }
        };
        update();
        clock_timer.start(TimerMode::Repeated, Duration::from_secs(1), update);
    }

    // AirPlay-Empfänger im Hintergrund starten
    thread::spawn(run_airplay);

    // Laufwerk im Hintergrund beobachten
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        thread::spawn(move || watch_disc(shared, weak));
    }

    // Handy-Fernbedienung im Hintergrund starten
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        thread::spawn(move || run_remote_server(shared, weak));
    }

    ui.run()
}
