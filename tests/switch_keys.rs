//! The input-source switching shortcuts of Settings > Keyboard are bound in
//! sway and walk the sources in usage order, as in the X11 session.
//!
//! These tests run without a Wayland compositor, so the daemon can't follow
//! the shortcut's modifiers and takes each press as a whole gesture: a tap.

mod common;

use common::{Daemon, FakeSway};
use std::thread;
use std::time::{Duration, Instant};

const SOURCES: &str = "org.gnome.desktop.input-sources";
const KEYBINDINGS: &str = "org.gnome.desktop.wm.keybindings";
const FORWARD: &str = "nop regolith-inputd switch-input-source";
const BACKWARD: &str = "nop regolith-inputd switch-input-source-backward";
const THREE: &str = "[('xkb', 'us'), ('xkb', 'de'), ('xkb', 'fr')]";

/// A keyboard with GNOME's default single layout, as sway reports it.
const INPUTS: &str = r#"[
  {"identifier": "1:1:AT_Translated_Set_2_keyboard", "name": "AT Translated Set 2 keyboard",
   "vendor": 1, "product": 1, "type": "keyboard",
   "xkb_active_layout_name": "English (US)", "xkb_layout_names": ["English (US)"],
   "xkb_active_layout_index": 0, "libinput": {"send_events": "enabled"}}
]"#;

fn keyfile(sources: &str, mru: &str, forward: &str, backward: &str) -> String {
    format!(
        "[org/gnome/desktop/input-sources]\nsources={sources}\nmru-sources={mru}\n\
         [org/gnome/desktop/wm/keybindings]\n\
         switch-input-source={forward}\nswitch-input-source-backward={backward}\n"
    )
}

/// Wait for a command starting with `prefix` after the first `skip`.
fn expect(sway: &FakeSway, skip: usize, prefix: &str) {
    let sent = sway.wait_for(skip, prefix);
    assert!(
        sent.is_some(),
        "no {prefix}; sway got {:?}",
        sway.commands()
    );
}

/// Start the daemon and wait until it has bound the forward shortcut to
/// `forward`, which it does once it follows sway's events.
fn start(name: &str, keyfile: &str, forward: &str) -> (FakeSway, Daemon) {
    let (sway, daemon) = Daemon::start_with_inputs(name, keyfile, INPUTS);
    sway.wait_for_startup();
    expect(&sway, 0, &format!("bindsym --to-code {forward} {FORWARD}"));
    (sway, daemon)
}

fn wait_for_mru(daemon: &Daemon, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let mru = daemon.gsettings_get(SOURCES, "mru-sources");
        if mru == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "mru-sources is {mru}, expected {expected}"
        );
        thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn both_shortcuts_are_bound_by_key_code_with_their_exact_modifiers() {
    let (sway, _daemon) = start(
        "switch-bound",
        &keyfile(
            THREE,
            "@a(ss) []",
            "['<Alt><Super>BackSpace']",
            "['<Shift><Alt><Super>BackSpace']",
        ),
        "Mod1+Mod4+backspace",
    );
    let backward = format!("bindsym --to-code Shift+Mod1+Mod4+backspace {BACKWARD}");
    expect(&sway, 0, &backward);
}

#[test]
fn the_first_valid_accelerator_is_the_shortcut() {
    // GTK 3 takes neither a key name in another case nor a numeric keysym.
    let (sway, _daemon) = start(
        "switch-first-valid",
        &keyfile(
            THREE,
            "@a(ss) []",
            "['<Super>SPACE', '<Super>U0020', '<Super>0x20', '', '<Ctrl><Super>k', '<Super>space']",
            "@as []",
        ),
        "Control+Mod4+k",
    );
    let others: Vec<String> = sway
        .commands()
        .into_iter()
        .filter(|c| c.ends_with(FORWARD) && !c.contains("Control+Mod4+k"))
        .collect();
    assert!(others.is_empty(), "{others:?}");
}

#[test]
fn a_tap_toggles_between_the_two_most_recent_sources() {
    let (sway, daemon) = start(
        "switch-tap",
        &keyfile(
            THREE,
            "[('xkb', 'de'), ('xkb', 'us'), ('xkb', 'fr')]",
            "['<Super>space']",
            "['<Shift><Super>space']",
        ),
        "Mod4+space",
    );
    sway.wait_for_layout(&["us", "de", "fr"], 1);
    sway.binding_event(FORWARD);
    sway.wait_for_layout(&["us", "de", "fr"], 0);
    wait_for_mru(&daemon, "[('xkb', 'us'), ('xkb', 'de'), ('xkb', 'fr')]");
    sway.binding_event(FORWARD);
    sway.wait_for_layout(&["us", "de", "fr"], 1);
    wait_for_mru(&daemon, "[('xkb', 'de'), ('xkb', 'us'), ('xkb', 'fr')]");
}

#[test]
fn a_backward_tap_goes_to_the_source_used_longest_ago() {
    let (sway, daemon) = start(
        "switch-backward",
        &keyfile(
            THREE,
            "[('xkb', 'de'), ('xkb', 'us'), ('xkb', 'fr')]",
            "['<Super>space']",
            "['<Shift><Super>space']",
        ),
        "Mod4+space",
    );
    sway.wait_for_layout(&["us", "de", "fr"], 1);
    sway.binding_event(BACKWARD);
    sway.wait_for_layout(&["us", "de", "fr"], 2);
    wait_for_mru(&daemon, "[('xkb', 'fr'), ('xkb', 'de'), ('xkb', 'us')]");
}

#[test]
fn nothing_switches_with_a_single_source() {
    let (sway, daemon) = start(
        "switch-single",
        &keyfile("[('xkb', 'us')]", "@a(ss) []", "['<Super>space']", "@as []"),
        "Mod4+space",
    );
    let seen = sway.commands().len();
    sway.binding_event(FORWARD);
    thread::sleep(Duration::from_millis(500));
    let switched: Vec<String> = sway.commands()[seen..]
        .iter()
        .filter(|c| c.contains("xkb_switch_layout"))
        .cloned()
        .collect();
    assert!(switched.is_empty(), "{switched:?}");
    assert_eq!(daemon.gsettings_get(SOURCES, "mru-sources"), "@a(ss) []");
}

#[test]
fn a_shortcut_follows_settings_live() {
    let (sway, daemon) = start(
        "switch-live",
        &keyfile(
            THREE,
            "@a(ss) []",
            "['<Super>space']",
            "['<Shift><Super>space']",
        ),
        "Mod4+space",
    );
    let seen = sway.commands().len();
    daemon.gsettings_set(KEYBINDINGS, "switch-input-source", "['<Control>space']");
    expect(&sway, seen, "unbindsym --to-code Mod4+space");
    let bound = format!("bindsym --to-code Control+space {FORWARD}");
    expect(&sway, seen, &bound);
    // An empty list means no shortcut.
    let seen = sway.commands().len();
    daemon.gsettings_set(KEYBINDINGS, "switch-input-source", "@as []");
    expect(&sway, seen, "unbindsym --to-code Control+space");
}

#[test]
fn the_shortcuts_are_bound_again_after_a_reload() {
    let (sway, _daemon) = start(
        "switch-reload",
        &keyfile(
            THREE,
            "@a(ss) []",
            "['<Super>space']",
            "['<Shift><Super>space']",
        ),
        "Mod4+space",
    );
    let seen = sway.commands().len();
    sway.send_tick(r#"{"status": "reload_done"}"#);
    let forward = format!("bindsym --to-code Mod4+space {FORWARD}");
    expect(&sway, seen, &forward);
    let backward = format!("bindsym --to-code Shift+Mod4+space {BACKWARD}");
    expect(&sway, seen, &backward);
}
