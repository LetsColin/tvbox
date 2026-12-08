#!/usr/bin/env python3
"""
yt-dlp als Dauer-Dienst für die TV-Box.

Statt yt-dlp für jedes Video neu zu starten (Python laden, aufwärmen, ...),
läuft dieses Programm ständig im Hintergrund. Die Box fragt über eine lokale
Verbindung (Unix-Socket) nach der Adresse eines Videos und bekommt sofort die Antwort.

Anfrage (eine Zeile JSON):  {"url": "https://www.youtube.com/watch?v=...", "format": "..."}
Antwort (eine Zeile JSON):  {"urls": ["https://...video", "https://...audio"], "title": "..."}
"""
import json
import os
import socket
import sys
import threading

SOCKET = "/tmp/tvbox-ytdlp.sock"
YTDLP = "/usr/local/bin/yt-dlp"  # diese Datei ist ein Zip-Archiv mit dem Python-Modul
WARMUP_VIDEO = "https://www.youtube.com/watch?v=aqz-KE-bpKQ"

sys.path.insert(0, YTDLP)
import yt_dlp  # noqa: E402


def already_running():
    s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    try:
        s.connect(SOCKET)
        return True
    except OSError:
        return False
    finally:
        s.close()


lock = threading.Lock()
instances = {}


def ydl_for(fmt):
    """Ein yt-dlp pro Format – einmal erstellt, dann immer wiederverwendet (bleibt warm)."""
    if fmt not in instances:
        args = ["--js-runtimes", "node", "-q", "--no-warnings"]
        if fmt:
            args += ["-f", fmt]
        opts = yt_dlp.parse_options(args).ydl_opts
        # Fehler nicht verschlucken, sondern als Meldung zurückgeben
        opts["ignoreerrors"] = False
        instances[fmt] = yt_dlp.YoutubeDL(opts)
    return instances[fmt]


def resolve(url, fmt):
    with lock:
        info = ydl_for(fmt).extract_info(url, download=False)
    if not info:
        raise RuntimeError("yt-dlp hat keine Infos geliefert")
    if info.get("requested_formats"):
        urls = [f["url"] for f in info["requested_formats"] if f.get("url")]
    elif info.get("url"):
        urls = [info["url"]]
    else:
        urls = []
    return {"urls": urls, "title": info.get("title", "")}


def handle(conn):
    with conn:
        data = b""
        while not data.endswith(b"\n"):
            chunk = conn.recv(65536)
            if not chunk:
                break
            data += chunk
        try:
            req = json.loads(data.decode("utf-8"))
            resp = resolve(req["url"], req.get("format", ""))
        except Exception as e:  # Fehler an die Box zurückgeben statt abzustürzen
            resp = {"error": str(e)}
        try:
            conn.sendall((json.dumps(resp) + "\n").encode("utf-8"))
        except OSError:
            pass


def warmup():
    """Lädt einmal YouTubes Player-Code, damit schon das erste echte Video schnell geht."""
    try:
        resolve(WARMUP_VIDEO, "bestvideo[height<=1080][fps<=30][vcodec^=avc1]+bestaudio/best[height<=1080]")
    except Exception:
        pass


def main():
    if already_running():
        return  # läuft schon (z. B. nach einem Neustart des Menüs)
    try:
        os.unlink(SOCKET)
    except FileNotFoundError:
        pass

    server = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    server.bind(SOCKET)
    server.listen(8)
    threading.Thread(target=warmup, daemon=True).start()

    while True:
        conn, _ = server.accept()
        threading.Thread(target=handle, args=(conn,), daemon=True).start()


if __name__ == "__main__":
    main()
