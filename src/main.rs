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

mod display;
mod sounds;
mod tv;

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
/// Einstellungen für schnelles Spulen bei Online-Videos:
/// - viel vorausladen und Bereits-Gesehenes behalten -> Spulen im geladenen Bereich ist sofort da
/// - zum nächsten Schlüsselbild springen statt auf die exakte Sekunde (viel weniger Rechenarbeit)
const MPV_STREAM_OPTS: &[(&str, &str)] = &[
    ("cache", "yes"),
    ("demuxer-max-bytes", "150MiB"),
    ("demuxer-max-back-bytes", "75MiB"),
    ("demuxer-readahead-secs", "60"),
    ("hr-seek", "no"),
];
/// Hier lauscht der yt-dlp-Dauer-Dienst (tools/ytdlp_dienst.py)
const YTDLP_SOCKET: &str = "/tmp/tvbox-ytdlp.sock";
/// Mit dieser Version gibt sich die Box bei YouTube als Webseite aus
const YT_CLIENT_VERSION: &str = "2.20251201.01.00";
/// Öffentliche Client-ID der Twitch-Webseite (wird auch von yt-dlp und streamlink benutzt)
const TWITCH_CLIENT_ID: &str = "kimne78kx3ncx6brgo4mv6wki5h1ko";
const TWITCH_FORMAT: &str = "--ytdl-format=best[height<=1080][fps<=30]/best[height<=720]/best";
/// Das Laufwerk für CDs, DVDs und Blu-rays
const DISC_DEVICE: &str = "/dev/sr0";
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
    /// Vorschaubild von dem, was gerade läuft (für "Läuft gerade" am Handy)
    now_thumb: Arc<Mutex<String>>,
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
            now_thumb: Arc::new(Mutex::new(String::new())),
        }
    }
}

// ---------------------------------------------------------------------------
// Apps auf dem Startbildschirm
// ---------------------------------------------------------------------------

fn app(id: &str, name: &str, icon: &str, subtitle: &str, a: u32, b: u32, ready: bool) -> AppInfo {
    AppInfo {
        id: id.into(),
        name: name.into(),
        icon: icon.into(),
        subtitle: subtitle.into(),
        color_a: Color::from_argb_encoded(0xff000000 | a),
        color_b: Color::from_argb_encoded(0xff000000 | b),
        ready,
    }
}

/// Die Apps auf dem Startbildschirm. Die ersten 5 liegen im Dock, der Rest im Raster darunter.
fn apps() -> Vec<AppInfo> {
    vec![
        // Dock
        app("youtube", "YouTube", "▶", "Videos entdecken, suchen und schauen", 0xff3b30, 0x8a0a12, true),
        app("youtube-tv", "YouTube TV", "▶", "Die echte YouTube-Oberfläche mit deinem Konto und deinen Abos", 0xe5e5ea, 0xff3b30, true),
        app("twitch", "Twitch", "◆", "Deine Lieblings-Streamer live", 0x9146ff, 0x3b1d8f, true),
        app("musik", "Musik", "♫", "Chillige Musik zum Nebenbeihören", 0xff2d92, 0x6b21d6, true),
        app("airplay", "AirPlay", "▲", "iPhone: Kontrollzentrum → Bildschirmsynchronisierung → TV-Box", 0x8e8e93, 0x2c2c2e, true),
        // Raster
        app("disc", "Disc", "◎", "Keine Disc eingelegt", 0xffd60a, 0x9a6a00, true),
        app("filme", "Filme", "■", "Deine Filme und Serien von Jellyfin", 0x0a84ff, 0x00347a, false),
        app("radio", "Radio", "◉", "Tausende Radiosender aus aller Welt", 0xff9f0a, 0xa84300, false),
        app("einstellungen", "Einstellungen", "⚙", "IP-Adresse, Updates, Startton, Neustart und Ausschalten", 0x8e8e93, 0x3a3a3c, true),
    ]
}

/// Position einer App auf dem Startbildschirm
fn app_index(ui: &AppWindow, id: &str) -> Option<usize> {
    let apps = ui.get_apps();
    (0..apps.row_count()).find(|&i| apps.row_data(i).is_some_and(|a| a.id.as_str() == id))
}

/// Begrüßung je nach Tageszeit, mit dem Namen des Benutzers
fn greeting_text() -> String {
    use chrono::Timelike;
    let hour = chrono::Local::now().hour();
    let part = match hour {
        5..=10 => "Guten Morgen",
        11..=17 => "Guten Tag",
        _ => "Guten Abend",
    };
    let name = std::env::var("USER").unwrap_or_default();
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("{part}, {}{}", first.to_uppercase(), chars.as_str()),
        None => part.to_string(),
    }
}

/// Datum auf Deutsch, z. B. "Dienstag, 8. Dezember"
fn date_text() -> String {
    use chrono::Datelike;
    let now = chrono::Local::now();
    let weekdays = ["Montag", "Dienstag", "Mittwoch", "Donnerstag", "Freitag", "Samstag", "Sonntag"];
    let months = [
        "Januar", "Februar", "März", "April", "Mai", "Juni", "Juli", "August", "September", "Oktober", "November",
        "Dezember",
    ];
    format!(
        "{}, {}. {}",
        weekdays[now.weekday().num_days_from_monday() as usize],
        now.day(),
        months[now.month0() as usize]
    )
}

fn network_text() -> String {
    match local_ip() {
        Some(ip) => format!("LAN · {ip}"),
        None => "Kein Netzwerk".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Videoplayer (mpv)
// ---------------------------------------------------------------------------

fn start_mpv(player: &Player, args: &[String]) {
    // Eingebauter Player aktiv? Dann spielt das Menü selbst ab.
    if embedded::load(args) {
        return;
    }
    let mut guard = player.lock().unwrap();
    // Läuft schon ein Video? Dann vorher beenden.
    if let Some(child) = guard.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    let mut cmd = Command::new("mpv");
    cmd.arg("--fs");
    for (key, value) in MPV_STREAM_OPTS {
        cmd.arg(format!("--{key}={value}"));
    }
    if cfg!(unix) {
        cmd.arg(format!("--input-ipc-server={MPV_SOCKET}"));
    }
    cmd.args(args);
    match cmd.spawn() {
        Ok(child) => *guard = Some(child),
        Err(e) => eprintln!("mpv konnte nicht gestartet werden: {e}"),
    }
}

/// Läuft gerade ein Video – egal ob im eingebauten Player oder im externen mpv?
fn video_running(shared: &Shared) -> bool {
    embedded::is_active() || player_running(&shared.player)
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
    if embedded::command(json) {
        return;
    }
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
            prefetch_first_videos(shared, &items);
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
    // Erst den schnellen Dauer-Dienst fragen, sonst yt-dlp neu starten
    let urls = ytdlp_service_resolve(url).or_else(|| ytdlp_cli_resolve(url));
    shared.resolving.store(false, Ordering::SeqCst);
    if let Some(urls) = urls {
        shared.url_cache.lock().unwrap().insert(url.to_string(), (Instant::now(), urls));
    }
}

fn cached_urls(shared: &Shared, url: &str) -> Option<Vec<String>> {
    shared
        .url_cache
        .lock()
        .unwrap()
        .get(url)
        .filter(|(time, _)| time.elapsed() < URL_CACHE_TIME)
        .map(|(_, urls)| urls.clone())
}

/// Fragt den yt-dlp-Dauer-Dienst (schnell, weil er schon geladen und aufgewärmt ist)
#[cfg(unix)]
fn ytdlp_service_resolve(url: &str) -> Option<Vec<String>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mut stream = UnixStream::connect(YTDLP_SOCKET).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(45))).ok()?;
    let request = serde_json::json!({ "url": url, "format": YT_FORMAT }).to_string();
    stream.write_all(request.as_bytes()).ok()?;
    stream.write_all(b"\n").ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    let answer: serde_json::Value = serde_json::from_str(&line).ok()?;
    let urls: Vec<String> = answer
        .get("urls")?
        .as_array()?
        .iter()
        .filter_map(|u| u.as_str().map(String::from))
        .collect();
    if urls.is_empty() { None } else { Some(urls) }
}

#[cfg(not(unix))]
fn ytdlp_service_resolve(_url: &str) -> Option<Vec<String>> {
    None
}

/// Langsame Ersatzlösung: yt-dlp einmal neu starten
fn ytdlp_cli_resolve(url: &str) -> Option<Vec<String>> {
    let output = Command::new("yt-dlp")
        .args(["--no-warnings", "-f", YT_FORMAT, "-g", url])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let urls: Vec<String> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| l.starts_with("http"))
        .collect();
    if urls.is_empty() { None } else { Some(urls) }
}

/// Startet den yt-dlp-Dauer-Dienst (falls er nicht schon läuft)
fn start_ytdlp_service() {
    let Some(script) = repo_dir().map(|d| d.join("tools/ytdlp_dienst.py")) else {
        return;
    };
    if script.exists() {
        let _ = Command::new("python3")
            .arg(script)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn();
    }
}

/// Lädt die Adressen der ersten Videos einer Liste vorab – die werden am häufigsten angeklickt
fn prefetch_first_videos(shared: &Shared, items: &[ItemData]) {
    let urls: Vec<String> = items.iter().filter(|i| !i.live).take(4).map(|i| i.play_url.clone()).collect();
    if urls.is_empty() {
        return;
    }
    let shared = shared.clone();
    thread::spawn(move || {
        for url in urls {
            // Warten, bis gerade nichts anderes vorgeladen wird (z. B. das ausgewählte Video)
            for _ in 0..300 {
                if !shared.resolving.load(Ordering::SeqCst) {
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
            // Läuft schon ein Video? Dann nicht dazwischenfunken.
            if video_running(&shared) {
                return;
            }
            resolve_video(&shared, &url);
        }
    });
}

/// Spielt ein YouTube-Video ab – vorab ermittelt sofort, sonst ganz normal über yt-dlp
fn play_youtube(shared: &Shared, item: &ItemData) {
    *shared.now_thumb.lock().unwrap() = item.thumb_url.clone();
    let shared = shared.clone();
    let item = item.clone();
    thread::spawn(move || play_youtube_now(&shared, &item));
}

fn play_youtube_now(shared: &Shared, item: &ItemData) {
    // Wird das Video gerade schon vorgeladen? Dann kurz darauf warten.
    for _ in 0..150 {
        if !shared.resolving.load(Ordering::SeqCst) {
            break;
        }
        thread::sleep(Duration::from_millis(200));
    }
    if cached_urls(shared, &item.play_url).is_none() {
        resolve_video(shared, &item.play_url);
    }
    let Some(urls) = cached_urls(shared, &item.play_url) else {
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
        if !video_running(&shared) {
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
    let Some(index) = app_index(ui, "disc") else {
        return;
    };
    let apps = ui.get_apps();
    if let Some(mut info) = apps.row_data(index) {
        info.subtitle = disc_text(disc).into();
        apps.set_row_data(index, info);
    }
    if disc != Disc::None {
        show_toast(ui, &format!("{} erkannt", disc_name(disc)));
        // Auf dem Startbildschirm direkt die Disc-Kachel auswählen
        if ui.get_screen() == 0 {
            ui.set_home_area(1);
            ui.set_selected(index as i32);
        }
    }
}

/// Schaut alle 3 Sekunden ins Laufwerk (nicht, während etwas abgespielt wird)
fn watch_disc(shared: Shared, ui: slint::Weak<AppWindow>) {
    let mut last = Disc::None;
    loop {
        if !video_running(&shared) {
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
    shared.now_thumb.lock().unwrap().clear();
    start_mpv(&shared.player, &args);

    // Filme (DVD/Blu-ray): Fernseher an die Bildrate anpassen und danach zurückstellen
    if matches!(disc, Disc::Dvd | Disc::Bluray) {
        let shared = shared.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_secs(5));
            let fps = if embedded::is_active() { embedded::get_f64("container-fps") } else { mpv_get_f64("container-fps") };
            if let Some(fps) = fps {
                display::match_film(fps);
            }
            while video_running(&shared) {
                thread::sleep(Duration::from_secs(1));
            }
            display::restore();
        });
    }

    // Wenn mpv sofort wieder zu ist, konnte die Disc nicht gelesen werden
    let shared = shared.clone();
    let weak = ui.as_weak();
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(6));
        if !video_running(&shared) {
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
    if video_running(&shared) {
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
        *shared.now_thumb.lock().unwrap() =
            format!("https://static-cdn.jtvnw.net/previews-ttv/live_user_{name}-440x248.jpg");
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
    if video_running(&shared) {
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
    } else if (has("lauter") || has("leiser")) && tv::enabled() {
        let delta = if has("lauter") { 5 } else { -5 };
        match tv::volume_step(delta) {
            Some(volume) => format!("Lautstärke {volume}"),
            None => "Fernseher antwortet nicht".to_string(),
        }
    } else if has("lauter") {
        mpv_command(r#"{"command":["add","volume",10]}"#);
        "Lauter".to_string()
    } else if has("leiser") {
        mpv_command(r#"{"command":["add","volume",-10]}"#);
        "Leiser".to_string()
    } else if has("stumm") && tv::enabled() {
        tv::mute(true);
        "Ton aus".to_string()
    } else if full == "ton an" && tv::enabled() {
        tv::mute(false);
        "Ton an".to_string()
    } else if has("fernseher") && (has("aus") || has("ausschalten")) && tv::enabled() {
        tv::power(false);
        "Fernseher wird ausgeschaltet".to_string()
    } else if has("fernseher") && (has("an") || has("einschalten")) && tv::enabled() {
        tv::power(true);
        "Fernseher wird eingeschaltet".to_string()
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

/// Was läuft gerade? (für die Fernbedienung)
fn now_playing(shared: &Shared) -> serde_json::Value {
    let (title, pos, duration, paused) = if embedded::is_active() {
        embedded::status()
    } else if player_running(&shared.player) {
        let values = mpv_get(&["media-title", "time-pos", "duration", "pause"]);
        (
            values[0].as_ref().and_then(|v| v.as_str()).unwrap_or("").to_string(),
            values[1].as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0),
            values[2].as_ref().and_then(|v| v.as_f64()).unwrap_or(0.0),
            values[3].as_ref().and_then(|v| v.as_bool()).unwrap_or(false),
        )
    } else {
        return serde_json::json!({ "active": false });
    };
    serde_json::json!({
        "active": true,
        "title": title,
        "pos": pos,
        "duration": duration,
        "paused": paused,
        "thumb": shared.now_thumb.lock().unwrap().clone(),
    })
}

/// Fragt das externe mpv nach mehreren Werten (über seine Fernsteuer-Schnittstelle)
#[cfg(unix)]
fn mpv_get(props: &[&str]) -> Vec<Option<serde_json::Value>> {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::net::UnixStream;
    let mut result = vec![None; props.len()];
    let Ok(mut stream) = UnixStream::connect(MPV_SOCKET) else {
        return result;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let Ok(reader_stream) = stream.try_clone() else {
        return result;
    };
    let mut reader = BufReader::new(reader_stream);
    for (i, prop) in props.iter().enumerate() {
        let id = 1000 + i;
        let request = serde_json::json!({ "command": ["get_property", prop], "request_id": id });
        if stream.write_all(format!("{request}\n").as_bytes()).is_err() {
            break;
        }
        // mpv schickt nebenbei auch Ereignisse – nur die passende Antwort nehmen
        for _ in 0..20 {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            let Ok(answer) = serde_json::from_str::<serde_json::Value>(&line) else {
                continue;
            };
            if answer.get("request_id").and_then(|v| v.as_u64()) == Some(id as u64) {
                result[i] = answer.get("data").cloned();
                break;
            }
        }
    }
    result
}

#[cfg(not(unix))]
fn mpv_get(props: &[&str]) -> Vec<Option<serde_json::Value>> {
    vec![None; props.len()]
}

fn mpv_get_f64(prop: &str) -> Option<f64> {
    mpv_get(&[prop]).into_iter().next().flatten().and_then(|v| v.as_f64())
}

/// Welche Taste was im Video macht
fn player_key_command(key: &str) -> Option<&'static str> {
    Some(match key {
        "left" => r#"{"command":["seek",-10,"relative+keyframes"]}"#,
        "right" => r#"{"command":["seek",10,"relative+keyframes"]}"#,
        "up" | "volup" => r#"{"command":["add","volume",5]}"#,
        "down" | "voldown" => r#"{"command":["add","volume",-5]}"#,
        "ok" | "playpause" => r#"{"command":["cycle","pause"]}"#,
        "back" | "home" => r#"{"command":["quit"]}"#,
        _ => return None,
    })
}

fn handle_key(key: &str, shared: &Shared, ui: &slint::Weak<AppWindow>) {
    if key == "eject" {
        eject_disc(shared);
        return;
    }
    // Lautstärke direkt am Fernseher (RS-232), wenn eingeschaltet
    if (key == "volup" || key == "voldown") && tv::enabled() {
        let delta = if key == "volup" { 2 } else { -2 };
        if let Some(volume) = tv::volume_step(delta) {
            feedback(shared, ui, &format!("Lautstärke {volume}"));
        }
        return;
    }
    // Home: egal was läuft, zurück zum Startbildschirm (schließt auch AirPlay)
    if key == "home" {
        go_home(shared, ui);
        return;
    }
    // YouTube TV ist offen (und kein Video von mpv) -> Tasten gehen an den Browser
    if player_running(&shared.browser) && !video_running(&shared) {
        // Am besten über die virtuelle Tastatur, sonst über das DevTools-Protokoll
        if !vkbd::press(key) {
            let key = key.to_string();
            thread::spawn(move || browser_key(&key));
        }
        return;
    }
    if video_running(&shared) {
        // Ein Video läuft -> Tasten steuern den Player
        if let Some(cmd) = player_key_command(key) {
            mpv_command(cmd);
            on_ui(ui, shared, |ui, _| embedded::show_osd(ui));
        }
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
        } else if url == "/status" {
            // "Läuft gerade" für die Fernbedienung
            let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..]).unwrap();
            tiny_http::Response::from_string(now_playing(&shared).to_string()).with_header(header)
        } else if is_post && url == "/seek" {
            // Zu einer Stelle springen (Prozent)
            if let Ok(percent) = read_body(&mut request).parse::<f64>() {
                let percent = percent.clamp(0.0, 100.0);
                mpv_command(&format!(r#"{{"command":["seek",{percent},"absolute-percent+keyframes"]}}"#));
            }
            tiny_http::Response::from_string("ok")
        } else if is_post && url == "/tilt" {
            // Parallax: Fingerposition auf dem Touchpad ("x,y" je -1..1)
            let body = read_body(&mut request);
            let mut parts = body.split(',').map(|v| v.trim().parse::<f32>().unwrap_or(0.0));
            let (x, y) = (parts.next().unwrap_or(0.0).clamp(-1.0, 1.0), parts.next().unwrap_or(0.0).clamp(-1.0, 1.0));
            on_ui(&ui, &shared, move |ui, _| {
                ui.set_tilt_x(x);
                ui.set_tilt_y(y);
            });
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
/// Liest einen An/Aus-Schalter aus ~/.config/tvbox/<name>.txt
fn flag(name: &str, default: bool) -> bool {
    config_dir()
        .and_then(|d| std::fs::read_to_string(d.join(format!("{name}.txt"))).ok())
        .map(|t| t.trim() == "an")
        .unwrap_or(default)
}

fn set_flag(name: &str, on: bool) {
    if let Some(dir) = config_dir() {
        let _ = std::fs::create_dir_all(&dir);
        let _ = std::fs::write(dir.join(format!("{name}.txt")), if on { "an" } else { "aus" });
    }
}

fn startsound_enabled() -> bool {
    flag("startton", true)
}

fn set_startsound(on: bool) {
    set_flag("startton", on);
}

fn an_aus(on: bool) -> &'static str {
    if on { "An" } else { "Aus" }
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

/// Alle Zeilen der Einstellungen: (Kennung, Anzeige)
fn settings_entries() -> Vec<(&'static str, SettingRow)> {
    let ip = local_ip();
    let ip_text = ip.clone().unwrap_or_else(|| "keine Verbindung".to_string());
    let remote = ip.map(|ip| format!("http://{ip}:{REMOTE_PORT}")).unwrap_or_default();
    let player = if embedded::is_ready() {
        "An".to_string()
    } else if flag("player", false) {
        "An (nach Neustart)".to_string()
    } else {
        "Aus".to_string()
    };
    vec![
        ("ip", row("IP-Adresse", &ip_text)),
        ("remote", row("Fernbedienung", &remote)),
        ("remote-https", row("Fernbedienung mit Sprachtaste", &format!("https://tvbox.local:{REMOTE_HTTPS_PORT}"))),
        ("version", row("Version", &app_version())),
        ("startton", row("Startton", an_aus(startsound_enabled()))),
        ("player", row("Eingebauter Player (Beta)", &player)),
        ("toene", row("Navigations-Töne", an_aus(flag("toene", true)))),
        ("bildrate", row("Bildrate an Filme anpassen", an_aus(flag("bildrate", true)))),
        ("rs232", row("Fernseher-Steuerung (RS-232)", &match tv::device() {
            None => "Kein Anschluss".to_string(),
            Some(_) => an_aus(flag("rs232", false)).to_string(),
        })),
        ("dev", row("Entwicklermodus", an_aus(flag("entwickler", false)))),
        ("update", row("Update installieren", "OK drücken")),
        ("restart", row("Menü neu starten", "")),
        ("reboot", row("Box neu starten", "")),
        ("poweroff", row("Ausschalten", "")),
    ]
}

fn settings_rows() -> Vec<SettingRow> {
    settings_entries().into_iter().map(|(_, row)| row).collect()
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

/// Kopiert Schriftarten aus dem Projektordner (fonts/*.ttf) in die Schriften des Benutzers
fn install_fonts(repo: &std::path::Path) {
    let Ok(entries) = std::fs::read_dir(repo.join("fonts")) else {
        return;
    };
    let Ok(home) = std::env::var("HOME") else {
        return;
    };
    let target = PathBuf::from(home).join(".local/share/fonts");
    let _ = std::fs::create_dir_all(&target);
    let mut copied = false;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "ttf" || e == "otf") {
            if let Some(name) = path.file_name() {
                copied |= std::fs::copy(&path, target.join(name)).is_ok();
            }
        }
    }
    if copied {
        let _ = Command::new("fc-cache").arg("-f").status();
    }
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

        install_fonts(&repo);
        // Den yt-dlp-Dienst beenden, damit nach dem Neustart die neue Version läuft
        let _ = Command::new("pkill").args(["-f", "ytdlp_dienst.py"]).status();
        set_settings_status(&ui, "Update fertig – das Menü startet neu …");
        thread::sleep(Duration::from_secs(2));
        quit_app(&shared);
    });
}

/// Eine Zeile in den Einstellungen wurde mit OK gewählt
fn settings_activate(index: i32, ui: &AppWindow, shared: &Shared) {
    let id = settings_entries().get(index as usize).map(|(id, _)| *id).unwrap_or("");
    match id {
        "player" => {
            set_flag("player", !flag("player", false));
            ui.set_settings_status("Wirkt nach „Menü neu starten“".into());
            refresh_settings(ui);
        }
        "toene" => {
            set_flag("toene", !flag("toene", true));
            sounds::play("select");
            refresh_settings(ui);
        }
        "bildrate" => {
            set_flag("bildrate", !flag("bildrate", true));
            refresh_settings(ui);
        }
        "rs232" => {
            if tv::device().is_none() {
                ui.set_settings_status("Kein serieller Anschluss gefunden".into());
                return;
            }
            let on = !flag("rs232", false);
            set_flag("rs232", on);
            refresh_settings(ui);
            if on {
                ui.set_settings_status("Teste Verbindung zum Fernseher …".into());
                let weak = ui.as_weak();
                thread::spawn(move || {
                    let text = if tv::test() {
                        "Fernseher antwortet ✓ – Lauter/Leiser steuern jetzt den Fernseher"
                    } else {
                        "Keine Antwort vom Fernseher – Kabel und Berechtigung (dialout) prüfen"
                    };
                    set_settings_status(&weak, text);
                });
            } else {
                ui.set_settings_status(SharedString::new());
            }
        }
        "dev" => {
            set_flag("entwickler", !flag("entwickler", false));
            ui.set_dev_visible(flag("entwickler", false));
            refresh_settings(ui);
        }
        "startton" => {
            let on = !startsound_enabled();
            set_startsound(on);
            if on {
                play_start_sound();
            }
            refresh_settings(ui);
        }
        "update" => run_update(shared.clone(), ui.as_weak()),
        "restart" => {
            ui.set_settings_status("Menü startet neu …".into());
            quit_app(shared);
        }
        "reboot" | "poweroff" => {
            let action = id;
            ui.set_settings_status(if id == "reboot" { "Box startet neu …".into() } else { "Box wird ausgeschaltet …".into() });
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
// Entwicklermodus: Bilder pro Sekunde, CPU, RAM
// ---------------------------------------------------------------------------

thread_local! {
    /// Wie oft das Menü seit der letzten Messung neu gezeichnet wurde
    static FRAMES: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// Letzte CPU-Messung (gesamt, untätig)
    static LAST_CPU: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

/// Liest die CPU-Zeiten aus /proc/stat: (gesamt, untätig)
fn read_cpu() -> Option<(u64, u64)> {
    let text = std::fs::read_to_string("/proc/stat").ok()?;
    let line = text.lines().next()?;
    let values: Vec<u64> = line.split_whitespace().skip(1).filter_map(|v| v.parse().ok()).collect();
    if values.len() < 5 {
        return None;
    }
    let total: u64 = values.iter().take(8).sum();
    let idle = values[3] + values[4];
    Some((total, idle))
}

/// Liest einen Wert in kB aus einer /proc-Datei, z. B. "MemAvailable:"
fn proc_kb(file: &str, key: &str) -> Option<u64> {
    let text = std::fs::read_to_string(file).ok()?;
    text.lines()
        .find(|l| l.starts_with(key))?
        .split_whitespace()
        .nth(1)?
        .parse()
        .ok()
}

fn dev_stats_text() -> String {
    let fps = FRAMES.with(|f| f.replace(0));

    let cpu = match read_cpu() {
        Some((total, idle)) => {
            let (last_total, last_idle) = LAST_CPU.with(|c| c.replace((total, idle)));
            let dt = total.saturating_sub(last_total);
            let di = idle.saturating_sub(last_idle);
            if last_total == 0 || dt == 0 { "–".to_string() } else { format!("{} %", 100 - di * 100 / dt) }
        }
        None => "–".to_string(),
    };

    let ram = match (proc_kb("/proc/meminfo", "MemTotal:"), proc_kb("/proc/meminfo", "MemAvailable:")) {
        (Some(total), Some(avail)) => format!("{} / {} MB", (total - avail) / 1024, total / 1024),
        _ => "–".to_string(),
    };
    let app = proc_kb("/proc/self/status", "VmRSS:")
        .map(|kb| format!("{} MB", kb / 1024))
        .unwrap_or_else(|| "–".to_string());

    let player = if embedded::is_ready() {
        format!("eingebaut ({})", embedded::hwdec().unwrap_or_else(|| "–".to_string()))
    } else {
        "extern (mpv)".to_string()
    };

    format!("FPS {fps}   ·   CPU {cpu}   ·   RAM {ram}   ·   Menü {app}   ·   Player: {player}")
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

    // yt-dlp-Dauer-Dienst starten (bleibt im Hintergrund wach)
    start_ytdlp_service();

    // Navigations-Töne vorbereiten
    sounds::init();
    ui.on_sound(|kind| sounds::play(&kind));

    // Eingebauter Player (wenn in den Einstellungen eingeschaltet)
    if flag("player", false) && !embedded::init() {
        eprintln!("Eingebauter Player nicht verfügbar – nutze externes mpv");
    }

    // Beim Zeichnen: Video unter das Menü malen und Bilder zählen
    {
        let weak = ui.as_weak();
        let _ = ui.window().set_rendering_notifier(move |state, api| match state {
            slint::RenderingState::BeforeRendering => embedded::render(api, &weak),
            slint::RenderingState::AfterRendering => FRAMES.with(|f| f.set(f.get() + 1)),
            _ => {}
        });
    }

    // Player-Anzeige aktualisieren (2x pro Sekunde)
    let player_timer = Timer::default();
    {
        let weak = ui.as_weak();
        player_timer.start(TimerMode::Repeated, Duration::from_millis(500), move || {
            if let Some(ui) = weak.upgrade() {
                embedded::poll(&ui);
            }
        });
    }

    // Entwicklermodus (1x pro Sekunde)
    ui.set_dev_visible(flag("entwickler", false));
    let dev_timer = Timer::default();
    {
        let weak = ui.as_weak();
        dev_timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
            if let Some(ui) = weak.upgrade() {
                if ui.get_dev_visible() {
                    ui.set_dev_text(dev_stats_text().into());
                    ui.window().request_redraw();
                }
            }
        });
    }

    // Tasten an der Box, während ein Video im eingebauten Player läuft
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        ui.on_player_key(move |key| {
            let key = key.to_string();
            if key == "home" {
                go_home(&shared, &weak);
                return;
            }
            if let Some(cmd) = player_key_command(&key) {
                mpv_command(cmd);
            }
            if let Some(ui) = weak.upgrade() {
                embedded::show_osd(&ui);
            }
        });
    }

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
            let id = ui
                .get_apps()
                .row_data(index as usize)
                .map(|a| a.id.to_string())
                .unwrap_or_default();
            match id.as_str() {
                "youtube" => open_youtube(&ui, &shared),
                "twitch" => {
                    ui.set_screen(2);
                    load_twitch(&ui, &shared);
                }
                "musik" => start_mpv(
                    &shared.player,
                    &[
                        "--force-window=yes".to_string(),
                        "--no-video".to_string(),
                        "ytdl://ytsearch:chill music mix".to_string(),
                    ],
                ),
                "disc" => play_disc(&ui, &shared),
                "airplay" => show_toast(&ui, "Am iPhone: Kontrollzentrum → Bildschirmsynchronisierung → TV-Box"),
                "youtube-tv" => {
                    show_toast(&ui, "YouTube TV wird gestartet …");
                    start_browser(&shared, YT_TV_URL);
                }
                "einstellungen" => open_settings(&ui, &shared),
                _ => show_toast(&ui, "Diese App kommt bald!"),
            }
        });
    }

    // Glas-Knöpfe oben rechts
    {
        let shared = shared.clone();
        let weak = ui.as_weak();
        ui.on_pill(move |index| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match index {
                0 => show_toast(&ui, "Eingänge am Fernseher wechseln – kommt mit dem RS-232-Kabel"),
                1 => {
                    let text = network_text();
                    ui.set_network_text(text.clone().into());
                    show_toast(&ui, &format!("Verbunden über {text}"));
                }
                _ => open_settings(&ui, &shared),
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
        let weak = ui.as_weak();
        ui.on_yt_play(move |index| {
            let item = shared.yt_items.lock().unwrap().get(index as usize).cloned();
            if let Some(item) = item {
                if let Some(ui) = weak.upgrade() {
                    let ready = cached_urls(&shared, &item.play_url).is_some();
                    show_toast(&ui, if ready { "Video startet …" } else { "Video wird geladen …" });
                }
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
                Some(it) if it.live => {
                    *shared.now_thumb.lock().unwrap() = it.thumb_url.clone();
                    start_mpv(&shared.player, &[TWITCH_FORMAT.to_string(), it.play_url]);
                }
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
        let ticks = std::cell::Cell::new(0u32);
        let update = move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_clock(chrono::Local::now().format("%H:%M").to_string().into());
                // Begrüßung, Datum und Netzwerk reichen alle 30 Sekunden
                if ticks.get() % 30 == 0 {
                    ui.set_greeting(greeting_text().into());
                    ui.set_date_text(date_text().into());
                    ui.set_network_text(network_text().into());
                }
                ticks.set(ticks.get() + 1);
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

// ---------------------------------------------------------------------------
// Eingebauter Player (libmpv)
// Das Video wird direkt UNTER das Menü gezeichnet – wie beim Apple TV gehört der
// Player dann zur Oberfläche, statt ein eigenes Programm zu sein.
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod embedded {
    use super::{AppWindow, YT_FORMAT};
    use libmpv2::Mpv;
    use libmpv2::render::{OpenGLInitParams, RenderContext, RenderParam, RenderParamApiType};
    use slint::ComponentHandle;
    use std::cell::{Cell, RefCell};
    use std::ffi::{CString, c_void};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    static MPV: OnceLock<Mpv> = OnceLock::new();
    /// Adresse von eglGetProcAddress (damit findet mpv die OpenGL-Funktionen)
    static EGL_GET_PROC: OnceLock<usize> = OnceLock::new();
    /// Soll gerade ein Video gezeigt werden?
    static ACTIVE: AtomicBool = AtomicBool::new(false);
    /// Hat das aktuelle Video schon wirklich angefangen?
    static PLAYED: AtomicBool = AtomicBool::new(false);
    static LOADED_AT: Mutex<Option<Instant>> = Mutex::new(None);

    thread_local! {
        static RENDER: RefCell<Option<RenderContext>> = const { RefCell::new(None) };
        static OSD_GENERATION: Cell<u64> = const { Cell::new(0) };
    }

    fn load_egl() -> Option<usize> {
        unsafe {
            let lib = libc::dlopen(c"libEGL.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_GLOBAL);
            if lib.is_null() {
                return None;
            }
            let sym = libc::dlsym(lib, c"eglGetProcAddress".as_ptr());
            if sym.is_null() { None } else { Some(sym as usize) }
        }
    }

    fn gl_proc(egl_get_proc: &usize, name: &str) -> *mut c_void {
        let Ok(name) = CString::new(name) else {
            return std::ptr::null_mut();
        };
        let f: extern "C" fn(*const std::ffi::c_char) -> *mut c_void = unsafe { std::mem::transmute(*egl_get_proc) };
        f(name.as_ptr())
    }

    /// Einmal beim Start: mpv als Bibliothek laden
    pub fn init() -> bool {
        if MPV.get().is_some() {
            return true;
        }
        let Some(egl) = load_egl() else {
            return false;
        };
        let _ = EGL_GET_PROC.set(egl);
        let mpv = Mpv::with_initializer(|init| {
            init.set_property("vo", "libmpv")?;
            let _ = init.set_property("hwdec", "auto-safe");
            let _ = init.set_property("ytdl", "yes");
            let _ = init.set_property("ytdl-format", YT_FORMAT);
            let _ = init.set_property("ytdl-raw-options", "js-runtimes=node");
            // Nicht auf den richtigen Moment für das nächste Bild warten – das Menü soll flüssig bleiben
            let _ = init.set_property("video-timing-offset", "0");
            let _ = init.set_property("idle", "yes");
            let _ = init.set_property("keep-open", "no");
            // Keine mpv-Einblendungen – wir zeichnen unsere eigene Anzeige
            let _ = init.set_property("osd-level", "0");
            for (key, value) in super::MPV_STREAM_OPTS {
                let _ = init.set_property(key, *value);
            }
            Ok(())
        });
        match mpv {
            Ok(mpv) => MPV.set(mpv).is_ok(),
            Err(e) => {
                eprintln!("libmpv konnte nicht gestartet werden: {e:?}");
                false
            }
        }
    }

    pub fn is_ready() -> bool {
        MPV.get().is_some()
    }

    pub fn is_active() -> bool {
        ACTIVE.load(Ordering::SeqCst)
    }

    pub fn hwdec() -> Option<String> {
        MPV.get()?.get_property::<String>("hwdec-current").ok()
    }

    pub fn get_f64(prop: &str) -> Option<f64> {
        MPV.get()?.get_property::<f64>(prop).ok()
    }

    /// (Titel, Position, Länge, pausiert)
    pub fn status() -> (String, f64, f64, bool) {
        let Some(mpv) = MPV.get() else {
            return (String::new(), 0.0, 0.0, false);
        };
        (
            mpv.get_property::<String>("media-title").unwrap_or_default(),
            mpv.get_property::<f64>("time-pos").unwrap_or(0.0),
            mpv.get_property::<f64>("duration").unwrap_or(0.0),
            mpv.get_property::<bool>("pause").unwrap_or(false),
        )
    }

    /// Spielt etwas ab. Gibt false zurück, wenn der eingebaute Player aus ist.
    pub fn load(args: &[String]) -> bool {
        let Some(mpv) = MPV.get() else {
            return false;
        };
        // Einstellungen vom letzten Video zurücksetzen
        let _ = mpv.set_property("vid", "auto");
        let _ = mpv.set_property("audio-files", "");
        let _ = mpv.set_property("force-media-title", "");
        let _ = mpv.set_property("ytdl-format", YT_FORMAT);

        let mut url = None;
        for arg in args {
            let Some(option) = arg.strip_prefix("--") else {
                url = Some(arg.as_str());
                continue;
            };
            let (key, value) = match option.split_once('=') {
                Some((k, v)) => (k, v),
                None => match option.strip_prefix("no-") {
                    Some(k) => (k, "no"),
                    None => (option, "yes"),
                },
            };
            match key {
                "fs" | "force-window" | "input-ipc-server" => {}
                "audio-file" => {
                    let _ = mpv.set_property("audio-files", value);
                }
                _ => {
                    let _ = mpv.set_property(key, value);
                }
            }
        }
        let Some(url) = url else {
            return false;
        };

        *LOADED_AT.lock().unwrap() = Some(Instant::now());
        PLAYED.store(false, Ordering::SeqCst);
        ACTIVE.store(true, Ordering::SeqCst);
        if mpv.command("loadfile", &[url, "replace"]).is_err() {
            ACTIVE.store(false, Ordering::SeqCst);
        }
        true
    }

    /// Nimmt einen Befehl im mpv-JSON-Format entgegen. false = eingebauter Player ist aus.
    pub fn command(json: &str) -> bool {
        let Some(mpv) = MPV.get() else {
            return false;
        };
        let Ok(value) = serde_json::from_str::<serde_json::Value>(json) else {
            return true;
        };
        let Some(list) = value.get("command").and_then(|c| c.as_array()) else {
            return true;
        };
        let parts: Vec<String> = list
            .iter()
            .map(|v| match v {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Bool(b) => if *b { "yes".to_string() } else { "no".to_string() },
                other => other.to_string(),
            })
            .collect();
        let Some((name, args)) = parts.split_first() else {
            return true;
        };
        // "quit" würde mpv komplett beenden – im eingebauten Player heißt das nur "stoppen"
        let name = match name.as_str() {
            "quit" => "stop",
            "set_property" => "set",
            other => other,
        };
        let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let _ = mpv.command(name, &args);
        if name == "stop" {
            ACTIVE.store(false, Ordering::SeqCst);
        }
        true
    }

    /// Wird vor jedem Bild des Menüs aufgerufen: malt das Video darunter
    pub fn render(api: &slint::GraphicsAPI<'_>, weak: &slint::Weak<AppWindow>) {
        let slint::GraphicsAPI::NativeOpenGL { .. } = api else {
            return;
        };
        let Some(mpv) = MPV.get() else {
            return;
        };
        RENDER.with(|cell| {
            let mut render = cell.borrow_mut();
            if render.is_none() {
                let Some(&egl) = EGL_GET_PROC.get() else {
                    return;
                };
                let mut handle = mpv.ctx;
                let created = RenderContext::new(
                    unsafe { handle.as_mut() },
                    vec![
                        RenderParam::ApiType(RenderParamApiType::OpenGl),
                        RenderParam::InitParams(OpenGLInitParams { get_proc_address: gl_proc, ctx: egl }),
                    ],
                );
                match created {
                    Ok(mut ctx) => {
                        // Neues Videobild fertig -> Menü neu zeichnen lassen
                        let weak = weak.clone();
                        ctx.set_update_callback(move || {
                            let weak = weak.clone();
                            let _ = slint::invoke_from_event_loop(move || {
                                if let Some(ui) = weak.upgrade() {
                                    ui.window().request_redraw();
                                }
                            });
                        });
                        *render = Some(ctx);
                    }
                    Err(e) => {
                        eprintln!("Video-Zeichnen nicht möglich: {e:?}");
                        return;
                    }
                }
            }
            if !ACTIVE.load(Ordering::SeqCst) {
                return;
            }
            let (Some(ctx), Some(ui)) = (render.as_ref(), weak.upgrade()) else {
                return;
            };
            let size = ui.window().size();
            let (w, h) = (size.width as i32, size.height as i32);
            let _ = ctx.render::<usize>(0, w, h, true);
            restore_gl(w, h);
        });
    }

    /// mpv verstellt beim Zeichnen ein paar OpenGL-Einstellungen – für das Menü zurücksetzen
    fn restore_gl(w: i32, h: i32) {
        let Some(egl) = EGL_GET_PROC.get() else {
            return;
        };
        let bind = gl_proc(egl, "glBindFramebuffer");
        let viewport = gl_proc(egl, "glViewport");
        unsafe {
            if !bind.is_null() {
                let f: extern "C" fn(u32, u32) = std::mem::transmute(bind);
                f(0x8D40, 0); // GL_FRAMEBUFFER -> Bildschirm
            }
            if !viewport.is_null() {
                let f: extern "C" fn(i32, i32, i32, i32) = std::mem::transmute(viewport);
                f(0, 0, w, h);
            }
        }
    }

    fn time_text(seconds: f64) -> String {
        let s = seconds.max(0.0) as u64;
        if s >= 3600 {
            format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
        } else {
            format!("{}:{:02}", s / 60, s % 60)
        }
    }

    /// Fragt mpv regelmäßig nach dem Stand und aktualisiert die Anzeige
    pub fn poll(ui: &AppWindow) {
        let Some(mpv) = MPV.get() else {
            return;
        };
        let idle = mpv.get_property::<bool>("idle-active").unwrap_or(true);
        if !idle {
            PLAYED.store(true, Ordering::SeqCst);
        }
        let since = LOADED_AT.lock().unwrap().map(|t| t.elapsed()).unwrap_or(Duration::MAX);
        let mut active = ACTIVE.load(Ordering::SeqCst);
        if active && idle && (PLAYED.load(Ordering::SeqCst) || since > Duration::from_secs(25)) {
            // Video zu Ende (oder ließ sich nicht laden)
            active = false;
            ACTIVE.store(false, Ordering::SeqCst);
        }
        if ui.get_video_active() != active {
            ui.set_video_active(active);
            if active {
                show_osd(ui);
            }
        }
        if !active {
            return;
        }

        let pos = mpv.get_property::<f64>("time-pos").unwrap_or(0.0);
        let duration = mpv.get_property::<f64>("duration").unwrap_or(0.0);
        let paused = mpv.get_property::<bool>("pause").unwrap_or(false);
        let title = mpv.get_property::<String>("media-title").unwrap_or_default();

        ui.set_video_loading(idle || (pos <= 0.0 && duration <= 0.0 && !paused));
        ui.set_video_paused(paused);
        ui.set_video_title(title.into());
        ui.set_video_time(time_text(pos).into());
        if duration > 0.0 {
            ui.set_video_progress((pos / duration).clamp(0.0, 1.0) as f32);
            ui.set_video_remaining(format!("-{}", time_text(duration - pos)).into());
        } else {
            ui.set_video_progress(0.0);
            ui.set_video_remaining("LIVE".into());
        }
    }

    /// Zeigt Titel und Fortschrittsbalken für ein paar Sekunden
    pub fn show_osd(ui: &AppWindow) {
        let generation = OSD_GENERATION.with(|g| {
            g.set(g.get() + 1);
            g.get()
        });
        ui.set_osd_visible(true);
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_secs(4), move || {
            if OSD_GENERATION.with(|g| g.get()) == generation {
                if let Some(ui) = weak.upgrade() {
                    ui.set_osd_visible(false);
                }
            }
        });
    }
}

/// Auf Windows gibt es den eingebauten Player (noch) nicht
#[cfg(not(target_os = "linux"))]
mod embedded {
    use super::AppWindow;
    pub fn init() -> bool {
        false
    }
    pub fn is_ready() -> bool {
        false
    }
    pub fn is_active() -> bool {
        false
    }
    pub fn hwdec() -> Option<String> {
        None
    }
    pub fn get_f64(_prop: &str) -> Option<f64> {
        None
    }
    pub fn status() -> (String, f64, f64, bool) {
        (String::new(), 0.0, 0.0, false)
    }
    pub fn load(_args: &[String]) -> bool {
        false
    }
    pub fn command(_json: &str) -> bool {
        false
    }
    pub fn render(_api: &slint::GraphicsAPI<'_>, _weak: &slint::Weak<AppWindow>) {}
    pub fn poll(_ui: &AppWindow) {}
    pub fn show_osd(_ui: &AppWindow) {}
}
