use std::io::Read;
use std::net::UdpSocket;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use slint::{Color, ModelRc, SharedString, Timer, TimerMode, VecModel};

slint::include_modules!();

/// Hier steuert die TV-Box den Videoplayer mpv fern (Pause, Spulen, Lautstärke ...)
const MPV_SOCKET: &str = "/tmp/tvbox-mpv.sock";
/// Port der Handy-Fernbedienung
const REMOTE_PORT: u16 = 8080;
/// Die Webseite für die Handy-Fernbedienung
const REMOTE_HTML: &str = include_str!("remote.html");

type Player = Arc<Mutex<Option<Child>>>;

// ---------------------------------------------------------------------------
// Apps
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
        app("YouTube", "▶", "Videos schauen – suchen kannst du über die Handy-Fernbedienung", 0xff3b30, 0x8a0a12, true),
        app("Musik", "♫", "Chillige Musik zum Nebenbeihören", 0xff2d92, 0x6b21d6, true),
        app("Filme", "■", "Deine Filme und Serien von Jellyfin", 0x0a84ff, 0x00347a, false),
        app("Radio", "◉", "Tausende Radiosender aus aller Welt", 0xff9f0a, 0xa84300, false),
        app("AirPlay", "▲", "Dein iPhone auf dem Fernseher", 0x8e8e93, 0x2c2c2e, false),
        app("Fraktal", "✦", "Ein hypnotisches Mandelbrot-Fraktal zum Testen", 0x30d158, 0x0b5e28, true),
    ]
}

/// Was beim Starten einer App passiert. `None` = App gibt es noch nicht.
fn app_command(index: i32) -> Option<Vec<String>> {
    let args: &[&str] = match index {
        0 => &["ytdl://ytsearch:lofi hip hop"],
        1 => &["--force-window=yes", "--no-video", "ytdl://ytsearch:chill music mix"],
        5 => &["av://lavfi:mandelbrot"],
        _ => return None,
    };
    Some(args.iter().map(|s| s.to_string()).collect())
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
// Handy-Fernbedienung
// ---------------------------------------------------------------------------

/// Eigene IP-Adresse im Heimnetz herausfinden (es wird nichts verschickt)
fn local_ip() -> Option<String> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    Some(socket.local_addr().ok()?.ip().to_string())
}

fn handle_key(key: &str, player: &Player, ui: &slint::Weak<AppWindow>) {
    if player_running(player) {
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
                ui.invoke_nav(SharedString::from(key));
            }
        });
    }
}

fn run_remote_server(player: Player, ui: slint::Weak<AppWindow>) {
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
            let header = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..]).unwrap();
            tiny_http::Response::from_string(REMOTE_HTML).with_header(header)
        } else if is_post && url.starts_with("/key/") {
            handle_key(&url["/key/".len()..], &player, &ui);
            tiny_http::Response::from_string("ok")
        } else if is_post && url == "/search" {
            let mut query = String::new();
            let _ = request.as_reader().read_to_string(&mut query);
            let query = query.trim();
            if !query.is_empty() {
                start_mpv(&player, &[format!("ytdl://ytsearch:{query}")]);
            }
            tiny_http::Response::from_string("ok")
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
    Timer::single_shot(Duration::from_secs(2), move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_toast(SharedString::new());
        }
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;
    ui.set_apps(ModelRc::new(VecModel::from(apps())));

    let player: Player = Arc::new(Mutex::new(None));

    // Adresse der Fernbedienung unten im Menü anzeigen
    if let Some(ip) = local_ip() {
        ui.set_remote_url(format!("http://{ip}:{REMOTE_PORT}").into());
    }

    // App starten (Enter / OK)
    {
        let player = player.clone();
        let weak = ui.as_weak();
        ui.on_launch(move |index| match app_command(index) {
            Some(args) => start_mpv(&player, &args),
            None => {
                if let Some(ui) = weak.upgrade() {
                    show_toast(&ui, "Diese App kommt bald!");
                }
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

    // Handy-Fernbedienung im Hintergrund starten
    {
        let player = player.clone();
        let weak = ui.as_weak();
        thread::spawn(move || run_remote_server(player, weak));
    }

    ui.run()
}
