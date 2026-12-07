use std::process::Command;

slint::slint! {
    #[edition = "1.19"]
    struct Tile {
        name: string,
        icon: string,
    }

    export component AppWindow inherits Window {
        title: "TV-Box";
        background: #0f0f17;
        preferred-width: 1280px;
        preferred-height: 720px;

        in-out property <int> selected: 0;
        callback launch(int);

        property <[Tile]> tiles: [
            { name: "YouTube", icon: "▶" },
            { name: "Musik", icon: "♫" },
            { name: "Test", icon: "✦" },
        ];

        forward-focus: keys;

        keys := FocusScope {
            width: 100%;
            height: 100%;

            key-pressed(event) => {
                if (event.text == Key.RightArrow) {
                    root.selected = Math.min(root.selected + 1, root.tiles.length - 1);
                } else if (event.text == Key.LeftArrow) {
                    root.selected = Math.max(root.selected - 1, 0);
                } else if (event.text == Key.Return) {
                    root.launch(root.selected);
                } else {
                    return reject;
                }
                accept
            }

            VerticalLayout {
                alignment: center;
                spacing: 48px;

                Text {
                    text: "TV-Box";
                    font-size: 56px;
                    color: white;
                    horizontal-alignment: center;
                }

                HorizontalLayout {
                    alignment: center;
                    spacing: 40px;

                    for tile[i] in root.tiles : Rectangle {
                        width: 220px;
                        height: 220px;
                        border-radius: 24px;
                        background: i == root.selected ? #3a6df0 : #23232f;
                        animate background { duration: 150ms; }

                        VerticalLayout {
                            alignment: center;
                            spacing: 12px;
                            Text { text: tile.icon; font-size: 72px; color: white; horizontal-alignment: center; }
                            Text { text: tile.name; font-size: 28px; color: white; horizontal-alignment: center; }
                        }
                    }
                }

                Text {
                    text: "← → auswählen   ·   Enter starten   ·   q im Video = zurück";
                    font-size: 20px;
                    color: #8888aa;
                    horizontal-alignment: center;
                }
            }
        }
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = AppWindow::new()?;

    ui.on_launch(|index| {
        let args: &[&str] = match index {
            0 => &["--fs", "ytdl://ytsearch:lofi hip hop"],
            1 => &["--fs", "--force-window=yes", "--no-video", "ytdl://ytsearch:chill music mix"],
            _ => &["--fs", "av://lavfi:mandelbrot"],
        };
        if let Err(e) = Command::new("mpv").args(args).spawn() {
            eprintln!("mpv konnte nicht gestartet werden: {e}");
        }
    });

    ui.run()
}
