#!/usr/bin/env python3
"""
Misst, wie schnell YouTube auf der TV-Box ist:
  - heute:  yt-dlp wird für jede Aktion neu gestartet
  - Teil 1: Suche direkt bei YouTube (so schnell wäre die Rust-Version)
  - Teil 2: yt-dlp läuft dauerhaft als Dienst (einmal geladen, dann warm)

Starten auf der Box:  python3 ~/tvbox/tools/messung.py
"""
import json
import statistics
import subprocess
import sys
import time
import urllib.request

SUCHE = "lofi hip hop"
VIDEOS = [
    "https://www.youtube.com/watch?v=aqz-KE-bpKQ",  # Big Buck Bunny (Blender)
    "https://www.youtube.com/watch?v=jNQXAC9IVRw",  # Me at the zoo
    "https://www.youtube.com/watch?v=dQw4w9WgXcQ",
]
FORMAT = "bestvideo[height<=1080][fps<=30][vcodec^=avc1]+bestaudio/best[height<=1080]"
YTDLP = "/usr/local/bin/yt-dlp"
DURCHLAEUFE = 3

ergebnisse = {}


def stoppuhr(name, funktion, durchlaeufe=DURCHLAEUFE):
    zeiten = []
    for i in range(durchlaeufe):
        start = time.perf_counter()
        ok = funktion(i)
        dauer = time.perf_counter() - start
        zeiten.append(dauer)
        print(f"  {name} – Lauf {i + 1}: {dauer:.2f} s {'✓' if ok else '✗ (Fehler)'}", flush=True)
    ergebnisse[name] = zeiten


# ---------------------------------------------------------------- heute
def suche_ytdlp(_):
    r = subprocess.run(
        [YTDLP, "--flat-playlist", "--no-warnings", "--print", "%(id)s", f"ytsearch20:{SUCHE}"],
        capture_output=True, text=True,
    )
    return r.returncode == 0 and len(r.stdout.split()) > 5


def adresse_ytdlp(i):
    r = subprocess.run(
        [YTDLP, "--no-warnings", "-f", FORMAT, "-g", VIDEOS[i % len(VIDEOS)]],
        capture_output=True, text=True,
    )
    return r.returncode == 0 and "http" in r.stdout


# ---------------------------------------------------------------- Teil 1
def suche_direkt(_):
    body = json.dumps({
        "context": {"client": {"clientName": "WEB", "clientVersion": "2.20251201.01.00", "hl": "de", "gl": "DE"}},
        "query": SUCHE,
    }).encode()
    req = urllib.request.Request(
        "https://www.youtube.com/youtubei/v1/search?prettyPrint=false",
        data=body,
        headers={"Content-Type": "application/json", "User-Agent": "Mozilla/5.0"},
    )
    try:
        with urllib.request.urlopen(req, timeout=15) as resp:
            text = resp.read().decode("utf-8", "replace")
        return text.count('"videoRenderer"') > 5
    except Exception as e:
        print(f"    Fehler: {e}")
        return False


# ---------------------------------------------------------------- Teil 2
def teil2():
    print("\n[Teil 2] yt-dlp einmal laden (passiert beim Dienst nur beim Hochfahren) …", flush=True)
    start = time.perf_counter()
    sys.path.insert(0, YTDLP)  # die yt-dlp-Datei ist ein Zip-Archiv mit dem Python-Modul
    try:
        import yt_dlp
    except Exception as e:
        print(f"  yt-dlp konnte nicht als Modul geladen werden: {e}")
        return
    opts = yt_dlp.parse_options(["--js-runtimes", "node", "-f", FORMAT, "--no-warnings", "-q"]).ydl_opts
    ydl = yt_dlp.YoutubeDL(opts)
    print(f"  Laden: {time.perf_counter() - start:.2f} s (einmalig)", flush=True)

    def adresse_warm(i):
        try:
            info = ydl.extract_info(VIDEOS[i % len(VIDEOS)], download=False)
            return bool(info.get("requested_formats") or info.get("url"))
        except Exception as e:
            print(f"    Fehler: {e}")
            return False

    print("  Erste Anfrage nach dem Start (Dienst noch kalt):", flush=True)
    stoppuhr("Teil 2: Video-Adresse (erste Anfrage)", adresse_warm, 1)
    print("  Weitere Anfragen (Dienst warm – so ist es im Alltag):", flush=True)
    stoppuhr("Teil 2: Video-Adresse (Dienst warm)", lambda i: adresse_warm(i + 1))


def main():
    print("=== Messung YouTube-Geschwindigkeit auf der TV-Box ===\n")
    print("[Heute] Suche mit yt-dlp (startet jedes Mal neu):", flush=True)
    stoppuhr("Heute: Suche", suche_ytdlp)
    print("\n[Teil 1] Suche direkt bei YouTube (wie in Rust):", flush=True)
    stoppuhr("Teil 1: Suche direkt", suche_direkt)
    print("\n[Heute] Video-Adresse mit yt-dlp (startet jedes Mal neu):", flush=True)
    stoppuhr("Heute: Video-Adresse", adresse_ytdlp)
    teil2()

    print("\n=== Zusammenfassung (Durchschnitt) ===")
    for name, zeiten in ergebnisse.items():
        print(f"  {name:45s} {statistics.mean(zeiten):6.2f} s")

    def avg(name):
        z = ergebnisse.get(name)
        return statistics.mean(z) if z else None

    s_heute, s_t1 = avg("Heute: Suche"), avg("Teil 1: Suche direkt")
    a_heute, a_t2 = avg("Heute: Video-Adresse"), avg("Teil 2: Video-Adresse (Dienst warm)")
    print("\n=== Was das für dich heißt ===")
    if s_heute and s_t1:
        print(f"  Suche/Kategorien:  {s_heute:.1f} s  →  {s_t1:.1f} s  (Teil 1)")
    if a_heute and a_t2:
        print(f"  Video starten:     {a_heute:.1f} s  →  {a_t2:.1f} s  (Teil 2)")
    print("  (Beim Video kommt noch das Vorladen beim Draufstehen dazu – dann oft fast 0 s.)")


if __name__ == "__main__":
    main()
