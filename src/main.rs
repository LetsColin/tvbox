use std::io::Read;
use std::net::UdpSocket;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use slint::{Color, Image, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

/// Hier steuert die TV-Box den Videoplayer mpv fern (Pause, Spulen, Lautstärke ...)
const MPV_SOCKET: &str = "/tmp/tvbox-mpv.sock";
/// Port der Handy-Fernbedienung
const REMOTE_PORT: u16 = 8080;
/// Verschlüsselte Fernbedienung (nötig fürs Mikrofon am iPhone)
const REMOTE_HTTPS_PORT: u16 = 8443;
/// Die Webseite für die Handy-Fernbedienung
const REMOTE_HTML: &str = include_str!("remote.html");
/// Hier werden Vorschaubilder zwischengespeichert
const THUMB_DIR: &str = "/tmp/tvbox-thumbs";
/// Twitch: höchstens 1080p mit 30 fps, sonst 720p
/// YouTube-Format: H.264 bis 1080p mit 30 fps (das kann die Grafikkarte beschleunigen)
const YT_FORMAT: &str = "bestvideo[height<=1080][fps<=30][vcodec^=avc1]+bestaudio/best[height<=1080]";
/// So lange bleiben YouTube-Listen im Zwischenspeicher
const YT_CACHE_TIME: Duration = Duration::from_secs(30 * 60);
/// So lange sind vorab ermittelte Video-Adressen gültig (YouTube erlaubt einige Stunden)
const URL_CACHE_TIME: Duration = Duration::from_secs(2 * 60 * 60);
/// Mit dieser Version gibt sich die Box bei YouTube als Webseite aus
const YT_CLIENT_VERSION: &str = "2.20251201.01.00";
/// Öffentliche Client-ID der Twitch-Webseite (wird auch von yt-dlp und streamlink benutzt)
const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TWITCH_FORMAT: &str = "--ytdl-format=best[height<=1080][fps<=30]/best[height<=720]/best";
/// Das Laufwerk für CDs, DVDs und Blu-rays
const DISC_DEVICE: &str = "/dev/sr0";
/// Position der Disc-Kachel auf dem Startbildschirm
const DISC_APP: usize = 3;
/// So heißt die Box in der AirPlay-Liste am iPhone
const AIRPLAY_NAME: &str = "TV-Box";
/// Die echte YouTube-Oberfläche für Fernseher
const YT_TV_URL: &str = "https://www.youtube.com/tv";
/// Damit gibt sich der Browser als Smart-TV aus (sonst zeigt YouTube die TV-Oberfläche nicht)
const TV_USER_AGENT: &str = "Mozilla/5.0 (SMART-TV; LINUX; Tizen 6.0) AppleWebKit/537.36 (KHTML, like Gecko) 76.0.3809.146/6.0 TV Safari/537.36";
/// Port, über den die Box den Browser fernsteuert (nur intern erreichbar)
const CDP_PORT: u16 = 9222;
/// Kleines Skript für die Webseite: sagt YouTube, dass nur H.264 geht (wie die Erweiterung "h264ify").
/// Das kann der alte PC viel leichter abspielen als VP9/AV1.
const H264_ONLY_JS: &str = "(function(){const bad=/vp0?9|av01/i;if(window.MediaSource){const o=MediaSource.isTypeSupported.bind(MediaSource);MediaSource.isTypeSupported=function(t){return !bad.test(t)&&o(t);};}const c=HTMLMediaElement.prototype.canPlayType;HTMLMediaElement.prototype.canPlayType=function(t){return bad.test(t)?'':c.call(this,t);};})();";
/// Position der YouTube-TV-Kachel
const YT_TV_APP: i32 = 7;
/// Position der Einstellungen-Kachel
const SETTINGS_APP: i32 = 8;
/// Der Startton: ein kurzer Akkord (C-E-G-C), mit ffmpeg-Formeln erzeugt – ganz ohne Sounddatei
const START_SOUND: &str = "av://lavfi:aevalsrc=0.22*sin(2*PI*523.25*t)*exp(-3*t)+0.2*(1+sgn(t-0.12))/2*sin(2*PI*659.25*t)*exp(-3*(t-0.12))+0.2*(1+sgn(t-0.24))/2*sin(2*PI*783.99*t)*exp(-3*(t-0.24))+0.18*(1+sgn(t-0.36))/2*sin(2*PI*1046.5*t)*exp(-2.5*(t-0.36)):d=2.4";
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
    browser: Player,
    airplay: Player,
    updating: Arc<AtomicBool>,
    shutting_down: Arc<AtomicBool>,
    /// Zwischenspeicher: Suchbegriff -> (Zeitpunkt, Ergebnisse)
    yt_cache: Arc<Mutex<HashMap<String, (Instant, Vec<ItemData>)>>>,
    /// Zwischenspeicher: Video -> (Zeitpunkt, direkte Stream-Adressen)
    url_cache: Arc<Mutex<HashMap<String, (Instant, Vec<String>)>>>,
    /// Welches Video gerade ausgewählt ist (für das Vorladen)
    hover: Arc<AtomicI32>,
    resolving: Arc<AtomicBool>,
    tw_updated: Arc<Mutex<Option<Instant>>>,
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
            browser: Arc::new(Mutex::new(None)),
            airplay: Arc::new(Mutex::new(None)),
            updating: Arc::new(AtomicBool::new(false)),
            shutting_down: Arc::new(AtomicBool::new(false)),
            yt_cache: Arc::new(Mutex::new(HashMap::new())),
            url_cache: Arc::new(Mutex::new(HashMap::new())),
            hover: Arc::new(AtomicI32::new(-1)),
            resolving: Arc::new(AtomicBool::new(false)),
            tw_updated: Arc::new(Mutex::new(None)),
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
        app("YouTube TV", "▶", "Die echte YouTube-Oberfläche mit deinem Konto und deinen Abos", 0xffffff, 0x8a0a12, true),
        app("Einstellungen", "⚙", "IP-Adresse, Updates, Startton, Neustart und Ausschalten", 0x8e8e93, 0x3a3a3c, true),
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

/// Sucht auf YouTube: zuerst direkt (schnell), sonst über yt-dlp (langsam, aber robust)
fn youtube_search(query: &str) -> Vec<ItemData> {
    match youtube_search_fast(query) {
        Some(items) => items,
        None => youtube_search_ytdlp(query),
    }
}

/// Fragt YouTube direkt – über dieselbe interne Schnittstelle ("InnerTube"), die auch die Webseite benutzt.
/// Kein Python, kein yt-dlp: nur eine einzige Anfrage.
fn youtube_search_fast(query: &str) -> Option<Vec<ItemData>> {
    let body = serde_json::json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": YT_CLIENT_VERSION,
                "hl": "de",
                "gl": "DE",
            }
        },
        "query": query,
    })
    .to_string();

    let output = Command::new("curl")
        .args([
            "-s",
            "--compressed",
            "--max-time",
            "10",
            "-H",
            "Content-Type: application/json",
            "-H",
            "User-Agent: Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0 Safari/537.36",
            "--data-binary",
        ])
        .arg(&body)
        .arg("https://www.youtube.com/youtubei/v1/search?prettyPrint=false")
        .output()
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;

    // Alle Videos in der (verschachtelten) Antwort einsammeln
    let mut renderers = Vec::new();
    collect_key(&json, "videoRenderer", &mut renderers);
    let items: Vec<ItemData> = renderers.into_iter().filter_map(video_item).take(20).collect();
    if items.is_empty() { None } else { Some(items) }
}

/// Sucht in der JSON-Antwort überall nach einem bestimmten Schlüssel (egal wie tief)
fn collect_key<'a>(value: &'a serde_json::Value, key: &str, out: &mut Vec<&'a serde_json::Value>) {
    match value {
        serde_json::Value::Object(map) => {
            for (k, child) in map {
                if k == key {
                    out.push(child);
                } else {
                    collect_key(child, key, out);
                }
            }
        }
        serde_json::Value::Array(list) => {
            for child in list {
                collect_key(child, key, out);
            }
        }
        _ => {}
    }
}

/// YouTube speichert Texte entweder als "simpleText" oder als Liste von "runs"
fn text_of(value: Option<&serde_json::Value>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if let Some(text) = value.get("simpleText").and_then(|t| t.as_str()) {
        return text.to_string();
    }
    value
        .get("runs")
        .and_then(|r| r.as_array())
        .map(|runs| runs.iter().filter_map(|r| r.get("text").and_then(|t| t.as_str())).collect())
        .unwrap_or_default()
}

/// Macht aus einem "videoRenderer" einen Eintrag für die Box
fn video_item(r: &serde_json::Value) -> Option<ItemData> {
    let id = r.get("videoId")?.as_str()?;
    let title = text_of(r.get("title"));
    let mut channel = text_of(r.get("ownerText"));
    if channel.is_empty() {
        channel = text_of(r.get("longBylineText"));
    }
    let duration = text_of(r.get("lengthText"));
    // Ohne Länge ist es meistens ein Livestream
    let live = duration.is_empty();
    Some(ItemData {
        title,
        subtitle: channel,
        badge: if live { "LIVE".to_string() } else { duration },
        live,
        thumb_url: format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"),
        thumb_path: PathBuf::from(THUMB_DIR).join(format!("yt-{id}.jpg")),
        play_url: format!("https://www.youtube.com/watch?v={id}"),
    })
}

/// Sucht auf YouTube über yt-dlp (langsame Ersatzlösung)
fn youtube_search_ytdlp(query: &str) -> Vec<ItemData> {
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

/// Fragt Twitch in EINER Anfrage, wer von den Kanälen live ist (viel schneller als einzeln)
fn twitch_status_fast(channels: &[String]) -> Option<Vec<ItemData>> {
    let list = serde_json::to_string(channels).ok()?;
    let query = format!(
        "query{{users(logins:{list}){{login displayName stream{{title viewersCount game{{name}}}}}}}}"
    );
    let body = serde_json::json!({ "query": query }).to_string();
    let output = Command::new("curl")
        .args(["-s", "--max-time", "10", "-H"])
        .arg(format!("Client-Id: {TWITCH_CLIENT_ID}"))
        .args(["-H", "Content-Type: application/json", "--data-binary"])
        .arg(&body)
        .arg("https://gql.twitch.tv/gql")
        .output()
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).ok()?;
    let users = json.get("data")?.get("users")?.as_array()?;

    let mut items = Vec::new();
    for user in users {
        let Some(login) = user.get("login").and_then(|v| v.as_str()) else {
            continue; // Kanal gibt es nicht
        };
        let name = user.get("displayName").and_then(|v| v.as_str()).unwrap_or(login).to_string();
        let url = format!("https://www.twitch.tv/{login}");
        let thumb_path = PathBuf::from(THUMB_DIR).join(format!("tw-{login}.jpg"));
        let stream = user.get("stream").filter(|s| !s.is_null());
        items.push(match stream {
            Some(stream) => {
                let title = stream.get("title").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let viewers = stream.get("viewersCount").and_then(|v| v.as_i64()).unwrap_or(0);
                let game = stream
                    .get("game")
                    .and_then(|g| g.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let subtitle = if game.is_empty() {
                    format!("{name} · {viewers} Zuschauer")
                } else {
                    format!("{name} · {game} · {viewers} Zuschauer")
                };
                ItemData {
                    title: if title.is_empty() { name.clone() } else { title },
                    subtitle,
                    badge: "LIVE".to_string(),
                    live: true,
                    thumb_url: format!("https://static-cdn.jtvnw.net/previews-ttv/live_user_{login}-440x248.jpg"),
                    thumb_path,
                    play_url: url,
                }
            }
            None => ItemData {
                title: name,
                subtitle: "Gerade offline".to_string(),
                badge: "Offline".to_string(),
                live: false,
                thumb_url: String::new(),
                thumb_path,
                play_url: url,
            },
        });
    }
    Some(items)
}

/// Twitch-Status holen: erst schnell, sonst langsam über yt-dlp
fn fetch_twitch() -> Vec<ItemData> {
    let channels = twitch_channels();
    let mut items = match twitch_status_fast(&channels) {
        Some(items) => items,
        None => {
            let handles: Vec<_> = channels
                .into_iter()
                .map(|name| thread::spawn(move || check_twitch(&name)))
                .collect();
            handles.into_iter().filter_map(|h| h.join().ok()).collect()
        }
    };
    // Wer live ist, kommt nach vorne
    items.sort_by_key(|i| !i.live);
    download_thumbs(&items);
    items
}

/// Hält die Twitch-Liste im Hintergrund aktuell (alle 3 Minuten)
fn twitch_background(shared: Shared, ui: slint::Weak<AppWindow>) {
    thread::sleep(Duration::from_secs(5));
    loop {
        let generation = shared.tw_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let items = fetch_twitch();
        *shared.tw_updated.lock().unwrap() = Some(Instant::now());
        publish(ui.clone(), shared.clone(), items, true, generation);
        thread::sleep(Duration::from_secs(3 * 60));
    }
}

/// Prüft, ob ein Twitch-Kanal gerade live ist (langsame Variante über yt-dlp)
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
    let list: Vec<&ItemData> = items
        .iter()
        .filter(|i| !i.thumb_url.is_empty() && (i.live || !i.thumb_path.exists()))
        .collect();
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
        apply_items(&ui, &shared, items, twitch);
    });
}

/// Zeigt Inhalte im Menü an (UI-Thread)
fn apply_items(ui: &AppWindow, shared: &Shared, items: Vec<ItemData>, twitch: bool) {
    {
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
    }
}

fn load_youtube(ui: &AppWindow, shared: &Shared, query: String, heading: String) {
    ui.set_yt_heading(heading.into());
    ui.set_yt_selected(0);
    let generation = shared.yt_generation.fetch_add(1, Ordering::SeqCst) + 1;

    // Schon im Zwischenspeicher? Dann sofort anzeigen.
    let cached = shared
        .yt_cache
        .lock()
        .unwrap()
        .get(&query)
        .filter(|(time, _)| time.elapsed() < YT_CACHE_TIME)
        .map(|(_, items)| items.clone());
    if let Some(items) = cached {
        apply_items(ui, shared, items, false);
        return;
    }

    ui.set_yt_status("Lädt …".into());
    ui.set_yt_items(ModelRc::new(VecModel::from(Vec::<MediaItem>::new())));
    shared.yt_items.lock().unwrap().clear();

    let shared = shared.clone();
    let weak = ui.as_weak();
    thread::spawn(move || {
        let items = fetch_youtube(&shared, &query);
        publish(weak, shared, items, false, generation);
    });
}

/// Sucht auf YouTube, lädt Vorschaubilder und merkt sich das Ergebnis
fn fetch_youtube(shared: &Shared, query: &str) -> Vec<ItemData> {
    let items = youtube_search(query);
    download_thumbs(&items);
    if !items.is_empty() {
        shared
            .yt_cache
            .lock()
            .unwrap()
            .insert(query.to_string(), (Instant::now(), items.clone()));
    }
    items
}

/// Lädt im Hintergrund alle YouTube-Kategorien vor, damit sie sofort da sind
fn prefetch_youtube(shared: Shared) {
    thread::sleep(Duration::from_secs(8));
    loop {
        for (_, query) in YT_TABS {
            let fresh = shared
                .yt_cache
                .lock()
                .unwrap()
                .get(*query)
                .is_some_and(|(time, _)| time.elapsed() < YT_CACHE_TIME / 2);
            if !fresh {
                fetch_youtube(&shared, query);
            }
        }
        thread::sleep(Duration::from_secs(10 * 60));
    }
}

/// Ermittelt die direkten Stream-Adressen eines Videos vorab (dann startet es sofort)
fn resolve_video(shared: &Shared, url: &str) {
    let fresh = shared
        .url_cache
        .lock()
        .unwrap()
        .get(url)
        .is_some_and(|(time, _)| time.elapsed() < URL_CACHE_TIME);
    if fresh || shared.resolving.swap(true, Ordering::SeqCst) {
        return;
    }
    let output = Command::new("yt-dlp")
        .args(["--no-warnings", "-f", YT_FORMAT, "-g", url])
        .output();
    shared.resolving.store(false, Ordering::SeqCst);
    if let Ok(o) = output {
        if o.status.success() {
            let urls: Vec<String> = String::from_utf8_lossy(&o.stdout)
                .lines()
                .map(|l| l.trim().to_string())
                .filter(|l| l.starts_with("http"))
                .collect();
            if !urls.is_empty() {
                shared.url_cache.lock().unwrap().insert(url.to_string(), (Instant::now(), urls));
            }
        }
    }
}

/// Spielt ein YouTube-Video ab – vorab ermittelt sofort, sonst ganz normal über yt-dlp
fn play_youtube(shared: &Shared, item: &ItemData) {
    let cached = shared
        .url_cache
        .lock()
        .unwrap()
        .get(&item.play_url)
        .filter(|(time, _)| time.elapsed() < URL_CACHE_TIME)
        .map(|(_, urls)| urls.clone());

    let Some(urls) = cached else {
        start_mpv(&shared.player, &[item.play_url.clone()]);
        return;
    };

    let mut args = vec![format!("--force-media-title={}", item.title)];
    if urls.len() >= 2 {
        args.push(format!("--audio-file={}", urls[1]));
    }
    args.push(urls[0].clone());
    start_mpv(&shared.player, &args);

    // Falls die direkte Adresse doch nicht klappt: normal über yt-dlp nochmal versuchen
    let shared = shared.clone();
    let url = item.play_url.clone();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(4));
        if !player_running(&shared.player) {
            shared.url_cache.lock().unwrap().remove(&url);
            start_mpv(&shared.player, &[url]);
        }
    });
}

fn load_twitch(ui: &AppWindow, shared: &Shared) {
    ui.set_tw_status(if shared.tw_items.lock().unwrap().is_empty() {
        "Prüfe, wer gerade live ist …".into()
    } else {
        SharedString::new()
    });

    // Gerade erst aktualisiert? Dann reicht die vorhandene Liste.
    let recent = shared
        .tw_updated
        .lock()
        .unwrap()
        .is_some_and(|time| time.elapsed() < Duration::from_secs(60));
    if recent {
        return;
    }

    let generation = shared.tw_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let shared = shared.clone();
    let weak = ui.as_weak();
    thread::spawn(move || {
        let items = fetch_twitch();
        *shared.tw_updated.lock().unwrap() = Some(Instant::now());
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
// YouTube TV (Chromium im Vollbild, ferngesteuert über das DevTools-Protokoll)
// ---------------------------------------------------------------------------

fn start_browser(shared: &Shared, url: &str) {
    stop_player(shared);
    let profile = std::env::var("HOME")
        .map(|h| format!("{h}/.config/tvbox/chromium"))
        .unwrap_or_else(|_| "/tmp/tvbox-chromium".to_string());
    let args: Vec<String> = vec![
        "--ozone-platform=wayland".to_string(),
        "--kiosk".to_string(),
        "--no-first-run".to_string(),
        "--noerrdialogs".to_string(),
        "--disable-translate".to_string(),
        "--disable-session-crashed-bubble".to_string(),
        "--autoplay-policy=no-user-gesture-required".to_string(),
        "--ignore-gpu-blocklist".to_string(),
        "--enable-features=VaapiVideoDecoder,VaapiVideoDecodeLinuxGL,VaapiIgnoreDriverChecks".to_string(),
        format!("--remote-debugging-port={CDP_PORT}"),
        format!("--user-agent={TV_USER_AGENT}"),
        format!("--user-data-dir={profile}"),
        url.to_string(),
    ];
    match Command::new("chromium").args(&args).spawn() {
        Ok(child) => {
            *shared.browser.lock().unwrap() = Some(child);
            thread::spawn(cdp_session);
        }
        Err(e) => eprintln!("Chromium konnte nicht gestartet werden: {e}"),
    }
}

/// Fragt Chromium nach der Adresse, über die man die Seite steuern kann
fn cdp_page_url() -> Option<String> {
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", CDP_PORT)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    stream.write_all(b"GET /json HTTP/1.0\r\nHost: 127.0.0.1\r\n\r\n").ok()?;
    let mut text = String::new();
    let _ = stream.read_to_string(&mut text);

    let mut rest = text.as_str();
    while let Some(pos) = rest.find("ws://") {
        let tail = &rest[pos..];
        let end = tail.find('"')?;
        let url = &tail[..end];
        if url.contains("/devtools/page/") {
            return Some(url.to_string());
        }
        rest = &tail[end..];
    }
    None
}

fn cdp_call<S: std::io::Read + std::io::Write>(
    socket: &mut tungstenite::WebSocket<S>,
    id: u32,
    method: &str,
    params: &str,
) -> bool {
    let msg = format!(r#"{{"id":{id},"method":"{method}","params":{params}}}"#);
    socket.send(tungstenite::Message::Text(msg.into())).is_ok()
}

/// Bleibt verbunden, solange der Browser läuft, und sorgt dafür, dass YouTube H.264 liefert
fn cdp_session() {
    let mut url = None;
    for _ in 0..60 {
        if let Some(u) = cdp_page_url() {
            url = Some(u);
            break;
        }
        thread::sleep(Duration::from_millis(500));
    }
    let Some(url) = url else {
        return;
    };
    let Ok((mut socket, _)) = tungstenite::connect(url.as_str()) else {
        return;
    };
    let params = format!(r#"{{"source":"{H264_ONLY_JS}"}}"#);
    cdp_call(&mut socket, 1, "Page.addScriptToEvaluateOnNewDocument", &params);
    cdp_call(&mut socket, 2, "Page.reload", "{}");
    // Verbindung offen halten, sonst wird das Skript wieder entfernt
    while socket.read().is_ok() {}
}

/// Schickt einen Tastendruck der Fernbedienung an den Browser
fn browser_key(key: &str) {
    let (code, name) = match key {
        "left" => (37, "ArrowLeft"),
        "up" => (38, "ArrowUp"),
        "right" => (39, "ArrowRight"),
        "down" => (40, "ArrowDown"),
        "ok" => (13, "Enter"),
        "back" => (27, "Escape"),
        "playpause" => (179, "MediaPlayPause"),
        _ => return,
    };
    let Some(url) = cdp_page_url() else {
        return;
    };
    let Ok((mut socket, _)) = tungstenite::connect(url.as_str()) else {
        return;
    };
    for (i, kind) in ["rawKeyDown", "keyUp"].iter().enumerate() {
        let params = format!(
            r#"{{"type":"{kind}","windowsVirtualKeyCode":{code},"nativeVirtualKeyCode":{code},"key":"{name}","code":"{name}"}}"#
        );
        cdp_call(&mut socket, i as u32 + 1, "Input.dispatchKeyEvent", &params);
    }
    let _ = socket.close(None);
    let _ = socket.flush();
}

// ---------------------------------------------------------------------------
// AirPlay (UxPlay)
// ---------------------------------------------------------------------------

/// Hält den AirPlay-Empfänger am Laufen. Sobald das iPhone spiegelt, erscheint das Bild im Vollbild.
fn run_airplay(shared: Shared) {
    loop {
        // -nofreeze: Fenster schließen, wenn das iPhone weg ist (statt eingefrorenem Bild)
        // -nohold: ein neues iPhone darf die Verbindung übernehmen
        let child = Command::new("uxplay")
            .args([
                "-n", AIRPLAY_NAME, "-nh", "-fs", "-nofreeze", "-nohold", "-vs", "waylandsink", "-as", "alsasink",
            ])
            .spawn();
        match child {
            Ok(child) => *shared.airplay.lock().unwrap() = Some(child),
            Err(e) => {
                eprintln!("AirPlay (uxplay) konnte nicht gestartet werden: {e}");
                return;
            }
        }
        // Warten, bis uxplay endet (oder per Home-Taste beendet wird)
        while player_running(&shared.airplay) {
            thread::sleep(Duration::from_millis(500));
        }
        thread::sleep(Duration::from_secs(2));
        if shared.shutting_down.load(Ordering::SeqCst) {
            return;
        }
    }
}

/// Schließt ein hängendes AirPlay-Bild. uxplay wird danach automatisch neu gestartet.
fn restart_airplay(shared: &Shared) {
    let mut guard = shared.airplay.lock().unwrap();
    if let Some(child) = guard.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    *guard = None;
}

/// Alles beenden und zurück zum Startbildschirm
fn go_home(shared: &Shared, ui: &slint::Weak<AppWindow>) {
    stop_player(shared);
    restart_airplay(shared);
    on_ui(ui, shared, |ui, _| ui.set_screen(0));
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
    stop_browser(shared);
}

/// Schließt den Browser (YouTube TV)
fn stop_browser(shared: &Shared) {
    let mut guard = shared.browser.lock().unwrap();
    if let Some(child) = guard.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    *guard = None;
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
        go_home(shared, ui);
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
    } else if full == "einstellungen" || full == "öffne einstellungen" {
        stop_player(shared);
        on_ui(ui, shared, |ui, shared| open_settings(ui, shared));
        "Einstellungen werden geöffnet".to_string()
    } else if full == "youtube tv" || full == "öffne youtube tv" {
        start_browser(shared, YT_TV_URL);
        "YouTube TV wird geöffnet".to_string()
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
    // Home: egal was läuft, zurück zum Startbildschirm (schließt auch AirPlay)
    if key == "home" {
        go_home(shared, ui);
        return;
    }
    // YouTube TV ist offen (und kein Video von mpv) -> Tasten gehen an den Browser
    if player_running(&shared.browser) && !player_running(&shared.player) {
        // Am besten über die virtuelle Tastatur, sonst über das DevTools-Protokoll
        if !vkbd::press(key) {
            let key = key.to_string();
            thread::spawn(move || browser_key(&key));
        }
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
    match tiny_http::Server::http(("0.0.0.0", REMOTE_PORT)) {
        Ok(server) => serve(server, shared, ui),
        Err(e) => eprintln!("Fernbedienung konnte nicht gestartet werden: {e}"),
    }
}

/// Verschlüsselte Variante (https), damit das iPhone das Mikrofon freigibt
#[cfg(target_os = "linux")]
fn run_https_server(shared: Shared, ui: slint::Weak<AppWindow>, ip: String) {
    let Some((certificate, private_key)) = ensure_tls(&ip) else {
        eprintln!("Zertifikat konnte nicht erstellt werden (ist openssl installiert?)");
        return;
    };
    let config = tiny_http::SslConfig { certificate, private_key };
    match tiny_http::Server::https(("0.0.0.0", REMOTE_HTTPS_PORT), config) {
        Ok(server) => serve(server, shared, ui),
        Err(e) => eprintln!("HTTPS-Fernbedienung konnte nicht gestartet werden: {e}"),
    }
}

#[cfg(not(target_os = "linux"))]
fn run_https_server(_shared: Shared, _ui: slint::Weak<AppWindow>, _ip: String) {}

fn tls_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(PathBuf::from(home).join(".config/tvbox/tls"))
}

/// Erstellt einmalig eine eigene Zertifizierungsstelle ("TV-Box CA") und ein Zertifikat für die Box.
/// Die CA wird einmal am iPhone installiert, danach vertraut es der Box.
#[cfg(target_os = "linux")]
fn ensure_tls(ip: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let dir = tls_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let run = |args: &[&str]| {
        Command::new("openssl")
            .args(args)
            .current_dir(&dir)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    };

    if !dir.join("ca.crt").exists() {
        let ok = run(&[
            "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-keyout", "ca.key", "-out", "ca.crt", "-days", "3650",
            "-subj", "/CN=TV-Box CA",
            "-addext", "basicConstraints=critical,CA:TRUE",
            "-addext", "keyUsage=critical,keyCertSign,cRLSign",
        ]);
        if !ok {
            return None;
        }
    }

    // Server-Zertifikat neu machen, wenn es fehlt oder sich die IP geändert hat
    let old_ip = std::fs::read_to_string(dir.join("ip.txt")).unwrap_or_default();
    if !dir.join("server.crt").exists() || old_ip.trim() != ip {
        let ext = format!(
            "subjectAltName=IP:{ip},DNS:tvbox.local\nbasicConstraints=CA:FALSE\nkeyUsage=critical,digitalSignature,keyEncipherment\nextendedKeyUsage=serverAuth\n"
        );
        std::fs::write(dir.join("ext.cnf"), ext).ok()?;
        let ok = run(&[
            "req", "-newkey", "rsa:2048", "-nodes", "-keyout", "server.key", "-out", "server.csr", "-subj", "/CN=tvbox.local",
        ]) && run(&[
            "x509", "-req", "-in", "server.csr", "-CA", "ca.crt", "-CAkey", "ca.key", "-CAcreateserial", "-out",
            "server.crt", "-days", "800", "-sha256", "-extfile", "ext.cnf",
        ]);
        if !ok {
            return None;
        }
        let _ = std::fs::write(dir.join("ip.txt"), ip);
    }

    Some((std::fs::read(dir.join("server.crt")).ok()?, std::fs::read(dir.join("server.key")).ok()?))
}

fn serve(server: tiny_http::Server, shared: Shared, ui: slint::Weak<AppWindow>) {
    for mut request in server.incoming_requests() {
        let url = request.url().to_string();
        let is_post = *request.method() == tiny_http::Method::Post;

        let response = if url == "/" {
            let header =
                tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
            tiny_http::Response::from_string(REMOTE_HTML).with_header(header)
        } else if url == "/ca.crt" {
            // Zertifikat zum Installieren am iPhone
            let data = tls_dir().and_then(|d| std::fs::read(d.join("ca.crt")).ok()).unwrap_or_default();
            let header =
                tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/x-x509-ca-cert"[..]).unwrap();
            tiny_http::Response::from_data(data).with_header(header)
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
// Einstellungen
// ---------------------------------------------------------------------------

fn config_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(PathBuf::from(home).join(".config/tvbox"))
}

fn repo_dir() -> Option<PathBuf> {
    let home = std::env::var("HOME").ok()?;
    Some(PathBuf::from(home).join("tvbox"))
}

/// Ist der Startton eingeschaltet? (Standard: ja)
fn startsound_enabled() -> bool {
    config_dir()
        .and_then(|d| std::fs::read_to_string(d.join("startton.txt")).ok())
        .map(|t| t.trim() != "aus")
        .unwrap_or(true)
}

fn set_startsound(on: bool) {
    if let Some(dir) = config_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join("startton.txt"), if on { "an" } else { "aus" });
    }
}

fn play_start_sound() {
    let _ = Command::new("mpv")
        .args(["--no-video", "--really-quiet", "--no-config", START_SOUND])
        .spawn();
}

/// Aktuelle Version (letzter Git-Stand)
fn app_version() -> String {
    let Some(repo) = repo_dir() else {
        return "unbekannt".to_string();
    };
    Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args(["log", "-1", "--format=%h vom %cd", "--date=format:%d.%m.%Y %H:%M"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unbekannt".to_string())
}

fn row(label: &str, value: &str) -> SettingRow {
    SettingRow { label: label.into(), value: value.into() }
}

fn settings_rows() -> Vec<SettingRow> {
    let ip = local_ip();
    let ip_text = ip.clone().unwrap_or_else(|| "keine Verbindung".to_string());
    let remote = ip.map(|ip| format!("http://{ip}:{REMOTE_PORT}")).unwrap_or_default();
    vec![
        row("IP-Adresse", &ip_text),
        row("Fernbedienung", &remote),
        row("Fernbedienung mit Sprachtaste", &format!("https://tvbox.local:{REMOTE_HTTPS_PORT}")),
        row("Version", &app_version()),
        row("Startton", if startsound_enabled() { "An" } else { "Aus" }),
        row("Update installieren", "OK drücken"),
        row("Menü neu starten", ""),
        row("Box neu starten", ""),
        row("Ausschalten", ""),
    ]
}

fn refresh_settings(ui: &AppWindow) {
    ui.set_settings_items(ModelRc::new(VecModel::from(settings_rows())));
    if let Some(ip) = local_ip() {
        ui.set_remote_url(format!("http://{ip}:{REMOTE_PORT}").into());
    }
}

fn open_settings(ui: &AppWindow, shared: &Shared) {
    ui.set_screen(3);
    ui.set_settings_selected(0);
    if !shared.updating.load(Ordering::SeqCst) {
        ui.set_settings_status(SharedString::new());
    }
    refresh_settings(ui);
}

fn set_settings_status(ui: &slint::Weak<AppWindow>, text: &str) {
    let text = text.to_string();
    let ui = ui.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(ui) = ui.upgrade() {
            ui.set_settings_status(text.into());
        }
    });
}

/// Beendet das Menü sauber. Der Autostart startet es danach automatisch neu.
fn quit_app(shared: &Shared) {
    shared.shutting_down.store(true, Ordering::SeqCst);
    stop_player(shared);
    restart_airplay(shared);
    let _ = slint::invoke_from_event_loop(|| {
        let _ = slint::quit_event_loop();
    });
}

/// Holt die neue Version von GitHub, baut sie und startet das Menü neu
fn run_update(shared: Shared, ui: slint::Weak<AppWindow>) {
    if shared.updating.swap(true, Ordering::SeqCst) {
        return; // läuft schon
    }
    thread::spawn(move || {
        let finish = |text: &str| {
            set_settings_status(&ui, text);
            shared.updating.store(false, Ordering::SeqCst);
        };
        let Some(repo) = repo_dir() else {
            finish("Projektordner nicht gefunden");
            return;
        };
        let head = || {
            Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["rev-parse", "HEAD"])
                .output()
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
                .unwrap_or_default()
        };

        set_settings_status(&ui, "Suche nach Updates …");
        let before = head();
        let pulled = Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["pull", "--ff-only"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !pulled {
            finish("Update fehlgeschlagen – ist die Box online?");
            return;
        }
        if head() == before {
            finish("Du hast schon die neueste Version");
            return;
        }

        set_settings_status(&ui, "Neue Version wird gebaut … das kann ein paar Minuten dauern");
        let cargo = std::env::var("HOME")
            .map(|h| format!("{h}/.cargo/bin/cargo"))
            .unwrap_or_else(|_| "cargo".to_string());
        let built = Command::new(cargo)
            .args(["build", "--release", "-j", "2"])
            .current_dir(&repo)
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !built {
            finish("Bauen fehlgeschlagen – Details per SSH mit ~/update.sh");
            return;
        }

        set_settings_status(&ui, "Update fertig – das Menü startet neu …");
        thread::sleep(Duration::from_secs(2));
        quit_app(&shared);
    });
}

/// Eine Zeile in den Einstellungen wurde mit OK gewählt
fn settings_activate(index: i32, ui: &AppWindow, shared: &Shared) {
    match index {
        4 => {
            let on = !startsound_enabled();
            set_startsound(on);
            if on {
                play_start_sound();
            }
            refresh_settings(ui);
        }
        5 => run_update(shared.clone(), ui.as_weak()),
        6 => {
            ui.set_settings_status("Menü startet neu …".into());
            quit_app(shared);
        }
        7 | 8 => {
            let action = if index == 7 { "reboot" } else { "poweroff" };
            ui.set_settings_status(if index == 7 { "Box startet neu …".into() } else { "Box wird ausgeschaltet …".into() });
            stop_player(shared);
            let ok = Command::new("systemctl").arg(action).status().map(|s| s.success()).unwrap_or(false);
            if !ok {
                ui.set_settings_status(format!("Nicht erlaubt – per SSH: sudo systemctl {action}").into());
            }
        }
        _ => {}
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

    // Virtuelle Tastatur, damit die Fernbedienung auch YouTube TV steuern kann
    vkbd::init();

    // Adresse der Fernbedienung unten im Menü anzeigen
    if let Some(ip) = local_ip() {
        ui.set_remote_url(format!("http://{ip}:{REMOTE_PORT}").into());
        let shared = shared.clone();
        let weak = ui.as_weak();
        thread::spawn(move || run_https_server(shared, weak, ip));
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
                YT_TV_APP => {
                    show_toast(&ui, "YouTube TV wird gestartet …");
                    start_browser(&shared, YT_TV_URL);
                }
                SETTINGS_APP => open_settings(&ui, &shared),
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
            let item = shared.yt_items.lock().unwrap().get(index as usize).cloned();
            if let Some(item) = item {
                play_youtube(&shared, &item);
            }
        });
    }

    // YouTube: Video ausgewählt -> nach kurzem Verweilen schon mal vorladen
    {
        let shared = shared.clone();
        ui.on_yt_hover(move |index| {
            shared.hover.store(index, Ordering::SeqCst);
            let shared = shared.clone();
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(900));
                if shared.hover.load(Ordering::SeqCst) != index {
                    return; // inzwischen weitergeblättert
                }
                let url = shared.yt_items.lock().unwrap().get(index as usize).map(|it| it.play_url.clone());
                if let Some(url) = url {
                    resolve_video(&shared, &url);
                }
            });
        });
    }

    // Inhalte im Hintergrund vorladen
    {
        let shared = shared.clone();
        thread::spawn(move || prefetch_youtube(shared));
    }
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        thread::spawn(move || twitch_background(shared, weak));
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

    // Einstellungen: Zeile gewählt
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        ui.on_setting_activate(move |index| {
            if let Some(ui) = weak.upgrade() {
                settings_activate(index, &ui, &shared);
            }
        });
    }

    // Bootanimation: Logo erscheint, Startton, dann geht's ins Menü
    {
        let weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(150), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_intro(true);
            }
            if startsound_enabled() {
                play_start_sound();
            }
        });
        let weak = ui.as_weak();
        Timer::single_shot(Duration::from_millis(2900), move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_booting(false);
            }
        });
    }

    // AirPlay-Empfänger im Hintergrund starten
    {
        let shared = shared.clone();
        thread::spawn(move || run_airplay(shared));
    }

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

// ---------------------------------------------------------------------------
// Virtuelle Tastatur (Linux uinput)
// Die Fernbedienung "drückt" damit echte Tasten – funktioniert in jedem Programm,
// z. B. in YouTube TV.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod vkbd {
    use std::fs::{File, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::sync::OnceLock;

    const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
    const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
    const UI_DEV_CREATE: libc::c_ulong = 0x5501;
    const EV_SYN: u16 = 0;
    const EV_KEY: u16 = 1;

    const KEY_ESC: u16 = 1;
    const KEY_ENTER: u16 = 28;
    const KEY_UP: u16 = 103;
    const KEY_LEFT: u16 = 105;
    const KEY_RIGHT: u16 = 106;
    const KEY_DOWN: u16 = 108;
    const KEY_PLAYPAUSE: u16 = 164;
    const ALL_KEYS: [u16; 7] = [KEY_ESC, KEY_ENTER, KEY_UP, KEY_LEFT, KEY_RIGHT, KEY_DOWN, KEY_PLAYPAUSE];

    struct VirtualKeyboard {
        file: File,
    }

    static KEYBOARD: OnceLock<Option<VirtualKeyboard>> = OnceLock::new();

    impl VirtualKeyboard {
        fn new() -> std::io::Result<Self> {
            let file = OpenOptions::new()
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open("/dev/uinput")?;
            let fd = file.as_raw_fd();
            unsafe {
                if libc::ioctl(fd, UI_SET_EVBIT, EV_KEY as libc::c_int) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                for key in ALL_KEYS {
                    libc::ioctl(fd, UI_SET_KEYBIT, key as libc::c_int);
                }
            }

            // struct uinput_user_dev: Name (80 Bytes), input_id (8), ff_effects_max (4), 4 x 64 Achsenwerte
            let mut dev = vec![0u8; 80 + 8 + 4 + 4 * 64 * 4];
            let name = b"TV-Box Fernbedienung";
            dev[..name.len()].copy_from_slice(name);
            dev[80..82].copy_from_slice(&0x06u16.to_ne_bytes()); // BUS_VIRTUAL
            dev[82..84].copy_from_slice(&0x1234u16.to_ne_bytes());
            dev[84..86].copy_from_slice(&0x5678u16.to_ne_bytes());
            dev[86..88].copy_from_slice(&1u16.to_ne_bytes());
            (&file).write_all(&dev)?;

            unsafe {
                if libc::ioctl(fd, UI_DEV_CREATE) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            Ok(VirtualKeyboard { file })
        }

        fn emit(&self, kind: u16, code: u16, value: i32) {
            // struct input_event: Zeit (16 Bytes, darf 0 sein), Typ, Code, Wert
            let mut ev = [0u8; 24];
            ev[16..18].copy_from_slice(&kind.to_ne_bytes());
            ev[18..20].copy_from_slice(&code.to_ne_bytes());
            ev[20..24].copy_from_slice(&value.to_ne_bytes());
            let _ = (&self.file).write_all(&ev);
        }

        fn tap(&self, code: u16) {
            self.emit(EV_KEY, code, 1);
            self.emit(EV_SYN, 0, 0);
            std::thread::sleep(std::time::Duration::from_millis(20));
            self.emit(EV_KEY, code, 0);
            self.emit(EV_SYN, 0, 0);
        }
    }

    pub fn init() {
        KEYBOARD.get_or_init(|| match VirtualKeyboard::new() {
            Ok(keyboard) => Some(keyboard),
            Err(e) => {
                eprintln!("Virtuelle Tastatur nicht verfügbar ({e}) – ist /dev/uinput freigegeben?");
                None
            }
        });
    }

    /// Drückt die passende Taste. Gibt false zurück, wenn es keine virtuelle Tastatur gibt.
    pub fn press(key: &str) -> bool {
        let code = match key {
            "left" => KEY_LEFT,
            "right" => KEY_RIGHT,
            "up" => KEY_UP,
            "down" => KEY_DOWN,
            "ok" => KEY_ENTER,
            "back" => KEY_ESC,
            "playpause" => KEY_PLAYPAUSE,
            _ => return false,
        };
        match KEYBOARD.get().and_then(|k| k.as_ref()) {
            Some(keyboard) => {
                keyboard.tap(code);
                true
            }
            None => false,
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod vkbd {
    pub fn init() {}
    pub fn press(_key: &str) -> bool {
        false
    }
}
