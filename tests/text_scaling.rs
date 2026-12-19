//! Large Text in sway: the daemon keeps the window titles and the bars at
//! their configured font sizes times `text-scaling-factor`.

mod common;

use common::{Daemon, FakeSway};
use std::thread;
use std::time::Duration;

/// The Regolith way of setting the title font: from the GTK font resource
/// (trawld does not run here, so it takes its default, Sans 13).
const CONFIG: &str = "\
set_from_resource $wm.font gtk.font_name Sans 13
font pango:$wm.font
bar {
    font pango:DejaVu Sans Mono 12
}
";

/// The bars and fonts sway reports: one with a size, and one with a family
/// list and no size, which pango draws at 12 points.
const BARS: &[(&str, &str)] = &[
    ("bar-0", "DejaVu Sans Mono 12"),
    ("bar-1", "Noto Sans, Symbols"),
];

const INTERFACE: &str = "org.gnome.desktop.interface";
const KEY: &str = "text-scaling-factor";

/// The fonts at 1.0: the configured descriptions, as they are.
const CONFIGURED: &str = "font \"pango:Sans 13\"; \
    bar \"bar-0\" font \"pango:DejaVu Sans Mono 12\"; \
    bar \"bar-1\" font \"pango:Noto Sans, Symbols\"";

/// The fonts at 1.25.
const AT_1_25: &str = "font \"pango:Sans 16.25\"; \
    bar \"bar-0\" font \"pango:DejaVu Sans Mono 15\"; \
    bar \"bar-1\" font \"pango:Noto Sans, Symbols 15\"";

fn keyfile(factor: &str) -> String {
    format!("[org/gnome/desktop/interface]\n{KEY}={factor}\n")
}

fn start(name: &str, keyfile: &str) -> (FakeSway, Daemon) {
    let (sway, daemon) = Daemon::start_with_bars(name, keyfile, CONFIG, BARS);
    sway.wait_for_startup();
    (sway, daemon)
}

/// Wait for the next font commands after the `skip`th command, and check
/// they are `expected`.
fn expect_fonts(sway: &FakeSway, skip: usize, expected: &str) {
    let got = sway.wait_for(skip, "font ");
    assert_eq!(
        got.as_deref(),
        Some(expected),
        "sway got {:?}",
        sway.commands()
    );
}

/// Check that sway got no font commands after the `skip`th command.
fn expect_no_fonts(sway: &FakeSway, skip: usize) {
    thread::sleep(Duration::from_millis(500));
    let fonts: Vec<String> = sway
        .commands()
        .iter()
        .skip(skip)
        .flat_map(|list| list.split("; "))
        .filter(|c| c.starts_with("font ") || c.starts_with("bar "))
        .map(String::from)
        .collect();
    assert!(fonts.is_empty(), "sway got {fonts:?}");
}

#[test]
fn large_text_scales_titles_and_bars_from_the_start() {
    let (sway, _daemon) = start("text-scale-start", &keyfile("1.25"));
    expect_fonts(&sway, 0, AT_1_25);
    assert_eq!(sway.title_font().as_deref(), Some("Sans 16.25"));
    assert_eq!(sway.bar_font("bar-0"), "DejaVu Sans Mono 15");
    assert_eq!(sway.bar_font("bar-1"), "Noto Sans, Symbols 15");
}

#[test]
fn nothing_is_sent_at_one_until_the_setting_changes_and_back() {
    let (sway, daemon) = start("text-scale-change", "");
    // The configured fonts are read at start, and nothing is sent.
    sway.wait_for_bar_config_requests(0);
    expect_no_fonts(&sway, 0);
    // Nor after a reload.
    let requests = sway.bar_config_requests();
    sway.reload();
    sway.wait_for_bar_config_requests(requests);
    expect_no_fonts(&sway, 0);

    let seen = sway.commands().len();
    daemon.gsettings_set(INTERFACE, KEY, "1.5");
    expect_fonts(
        &sway,
        seen,
        "font \"pango:Sans 19.5\"; \
         bar \"bar-0\" font \"pango:DejaVu Sans Mono 18\"; \
         bar \"bar-1\" font \"pango:Noto Sans, Symbols 18\"",
    );

    // Back to 1.0: the configured descriptions, verbatim.
    let seen = sway.commands().len();
    daemon.gsettings_set(INTERFACE, KEY, "1.0");
    expect_fonts(&sway, seen, CONFIGURED);
    assert_eq!(sway.bar_font("bar-1"), "Noto Sans, Symbols");
}

#[test]
fn reloads_get_the_scaled_fonts_back_from_the_new_configuration() {
    let (sway, _daemon) = start("text-scale-reload", &keyfile("1.25"));
    expect_fonts(&sway, 0, AT_1_25);

    // A reload puts the configured fonts back; the daemon scales them
    // again, from the configuration as it is now.
    sway.set_config(&format!("{CONFIG}font pango:DejaVu Sans 10\n"));
    let seen = sway.commands().len();
    sway.reload();
    expect_fonts(
        &sway,
        seen,
        "font \"pango:DejaVu Sans 12.5\"; \
         bar \"bar-0\" font \"pango:DejaVu Sans Mono 15\"; \
         bar \"bar-1\" font \"pango:Noto Sans, Symbols 15\"",
    );
    assert_eq!(sway.bar_font("bar-0"), "DejaVu Sans Mono 15");
}

#[test]
fn fonts_set_by_hand_stay_until_the_next_change() {
    let (sway, daemon) = start("text-scale-by-hand", &keyfile("1.25"));
    expect_fonts(&sway, 0, AT_1_25);

    let seen = sway.commands().len();
    sway.by_hand("font \"pango:Hand 20\"; bar \"bar-0\" font \"pango:Hand 20\"");
    expect_no_fonts(&sway, seen);
    assert_eq!(sway.title_font().as_deref(), Some("Hand 20"));
    assert_eq!(sway.bar_font("bar-0"), "Hand 20");

    // The next change scales the configured fonts, not the hand-set ones.
    daemon.gsettings_set(INTERFACE, KEY, "2.0");
    expect_fonts(
        &sway,
        seen,
        "font \"pango:Sans 26\"; \
         bar \"bar-0\" font \"pango:DejaVu Sans Mono 24\"; \
         bar \"bar-1\" font \"pango:Noto Sans, Symbols 24\"",
    );
}

#[test]
fn a_restarted_daemon_scales_bars_from_their_configured_fonts() {
    let (sway, mut daemon) = start("text-scale-restart", &keyfile("1.25"));
    expect_fonts(&sway, 0, AT_1_25);

    // sway still shows the scaled bar fonts when the daemon comes back.
    daemon.stop();
    let seen = sway.commands().len();
    daemon.start_again();
    expect_fonts(&sway, seen, AT_1_25);
    assert_eq!(sway.bar_font("bar-0"), "DejaVu Sans Mono 15");

    // Large Text was turned off while the daemon was down: it puts the
    // configured fonts back, though the factor is 1.0.
    daemon.stop();
    daemon.gsettings_set(INTERFACE, KEY, "1.0");
    let seen = sway.commands().len();
    daemon.start_again();
    expect_fonts(&sway, seen, CONFIGURED);

    // Once they are back, a later restart at 1.0 sends nothing.
    daemon.stop();
    let seen = sway.commands().len();
    let requests = sway.bar_config_requests();
    daemon.start_again();
    sway.wait_for_bar_config_requests(requests);
    expect_no_fonts(&sway, seen);
}

#[test]
fn values_gsettings_rejects_are_read_from_dconf() {
    let (sway, daemon) = start("text-scale-dconf", &keyfile("1.25"));
    expect_fonts(&sway, 0, AT_1_25);
    // A stand-in `dconf` that prints what a raw `dconf write` stored.
    let stored = daemon.install_script("dconf-value", "5.0");
    daemon.install_script(
        "bin/dconf",
        &format!(
            "#!/bin/sh\n\
             [ \"$*\" = 'read /org/gnome/desktop/interface/text-scaling-factor' ] || exit 1\n\
             cat '{}'\n",
            stored.display()
        ),
    );

    // Out of range: clamped to 3.0.
    let seen = sway.commands().len();
    daemon.write_settings(&keyfile("5.0"));
    expect_fonts(
        &sway,
        seen,
        "font \"pango:Sans 39\"; \
         bar \"bar-0\" font \"pango:DejaVu Sans Mono 36\"; \
         bar \"bar-1\" font \"pango:Noto Sans, Symbols 36\"",
    );

    // Not a number: ignored, the previous factor stays.
    daemon.install_script("dconf-value", "'big'");
    let seen = sway.commands().len();
    daemon.write_settings(&keyfile("'big'"));
    expect_no_fonts(&sway, seen);

    daemon.gsettings_set(INTERFACE, KEY, "1.25");
    expect_fonts(&sway, seen, AT_1_25);
}
