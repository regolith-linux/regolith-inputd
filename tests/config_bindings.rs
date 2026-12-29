//! A shortcut from Settings never takes a key combination that sway's own
//! configuration binds in the default mode, as in the X11 session: sway
//! keeps only the latest of two bindings for one combination, and unbinding
//! the shortcut later would leave the combination dead.

mod common;

use common::{Daemon, FakeSway, INPUTS};
use std::process::Command;

const MEDIA_KEYS: &str = "org.gnome.settings-daemon.plugins.media-keys";
const CUSTOM_KEYBINDING: &str = "org.gnome.settings-daemon.plugins.media-keys.custom-keybinding";
const CUSTOM_KEYBINDINGS_DIR: &str =
    "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings";

/// The shortcuts handler needs gnome-settings-daemon's schemas.
fn have_media_keys_schema() -> bool {
    let output = Command::new("gsettings")
        .arg("list-schemas")
        .output()
        .unwrap();
    let found = String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|schema| schema == MEDIA_KEYS);
    if !found {
        eprintln!("skipping: {MEDIA_KEYS} is not installed");
    }
    found
}

/// The settings path of custom shortcut `i`.
fn custom_path(i: usize) -> String {
    format!("{CUSTOM_KEYBINDINGS_DIR}/custom{i}/")
}

/// The schema argument `gsettings` takes for custom shortcut `i`.
fn custom_schema(i: usize) -> String {
    format!("{CUSTOM_KEYBINDING}:{}", custom_path(i))
}

/// Settings with the media-keys entries `media_keys` (keyfile lines) and the
/// custom shortcuts `custom`, each `(binding, command)`, as `custom0`,
/// `custom1` and so on.
fn keyfile(media_keys: &str, custom: &[(&str, &str)]) -> String {
    let paths: Vec<String> = (0..custom.len())
        .map(|i| format!("'{}'", custom_path(i)))
        .collect();
    let mut keyfile = format!(
        "[org/gnome/settings-daemon/plugins/media-keys]\n{media_keys}custom-keybindings=[{}]\n",
        paths.join(", ")
    );
    for (i, (binding, command)) in custom.iter().enumerate() {
        keyfile += &format!(
            "\n[{}]\nname='Shortcut {i}'\nbinding='{binding}'\ncommand='{command}'\n",
            custom_path(i).trim_matches('/')
        );
    }
    keyfile
}

/// The bind and unbind commands for `combo` that sway got from the `skip`th
/// command on.
fn commands_for(sway: &FakeSway, skip: usize, combo: &str) -> Vec<String> {
    sway.commands()
        .into_iter()
        .skip(skip)
        .filter(|c| {
            let mut args = c.split(' ');
            matches!(args.next(), Some("bindsym" | "unbindsym"))
                && args.find(|a| !a.starts_with("--")) == Some(combo)
        })
        .collect()
}

/// A configuration that binds Super+Return and, in an included file,
/// Super+Prior (the keysym of Page_Up). Super+F7 is bound in a mode only.
const CONFIG: &str = "set $mod Mod4\n\
                      bindsym $mod+Return exec foot\n\
                      include keys.d/*.conf\n\
                      mode \"resize\" {\n\
                          bindsym $mod+F7 exec resize-only\n\
                      }\n";
const KEYS: &str = "bindsym $mod+Prior exec page-up\n";

#[test]
fn shortcuts_leave_the_configurations_combinations_alone() {
    if !have_media_keys_schema() {
        return;
    }
    let keyfile = keyfile(
        "screensaver=['<Super>Page_Up']\n",
        &[
            ("<Super>Return", "gnome-terminal"),
            ("<Super>F7", "gnome-calculator"),
            ("<Super>z", "nautilus"),
        ],
    );
    let (sway, _daemon) = Daemon::start_with_config(
        "config-bindings-startup",
        &keyfile,
        INPUTS,
        &[("config", CONFIG), ("keys.d/10-keys.conf", KEYS)],
    );
    sway.wait_for_startup();
    assert_eq!(commands_for(&sway, 0, "Mod4+Return"), Vec::<String>::new());
    assert_eq!(commands_for(&sway, 0, "Mod4+Page_Up"), Vec::<String>::new());
    // Free in the default mode: bound as before.
    let commands = sway.commands();
    for expected in [
        "bindsym Mod4+F7 exec gnome-calculator",
        "bindsym Mod4+z exec nautilus",
    ] {
        assert!(
            commands.contains(&expected.to_string()),
            "missing {expected:?}; sway got {commands:?}"
        );
    }
}

#[test]
fn moving_a_shortcut_never_unbinds_a_configured_combination() {
    if !have_media_keys_schema() {
        return;
    }
    let keyfile = keyfile(
        "",
        &[
            ("<Super>Return", "gnome-terminal"),
            ("<Super>z", "nautilus"),
        ],
    );
    let (sway, daemon) = Daemon::start_with_config(
        "config-bindings-move",
        &keyfile,
        INPUTS,
        &[("config", CONFIG)],
    );
    sway.wait_for_startup();
    assert_eq!(commands_for(&sway, 0, "Mod4+Return"), Vec::<String>::new());

    // Off the configuration's combination: bound on the new one, and the
    // configuration's binding is left as it is.
    let seen = sway.commands().len();
    daemon.gsettings_set(&custom_schema(0), "binding", "'<Super>F8'");
    assert_eq!(
        sway.wait_for(seen, "bindsym Mod4+F8").as_deref(),
        Some("bindsym Mod4+F8 exec gnome-terminal")
    );
    assert_eq!(
        commands_for(&sway, seen, "Mod4+Return"),
        Vec::<String>::new()
    );

    // Back onto it: unbound from the free combination and not bound over the
    // configuration's. The change to `custom1` afterwards is a fence: once
    // it arrives, the first change has been applied in full.
    let seen = sway.commands().len();
    daemon.gsettings_set(&custom_schema(0), "binding", "'<Super>Return'");
    assert_eq!(
        sway.wait_for(seen, "unbindsym").as_deref(),
        Some("unbindsym Mod4+F8")
    );
    daemon.gsettings_set(&custom_schema(1), "command", "'nautilus --new-window'");
    assert!(sway
        .wait_for(seen, "bindsym Mod4+z exec nautilus --new-window")
        .is_some());
    assert_eq!(
        commands_for(&sway, seen, "Mod4+Return"),
        Vec::<String>::new()
    );

    // Cleared: there is nothing to unbind.
    let seen = sway.commands().len();
    daemon.gsettings_set(&custom_schema(0), "binding", "''");
    daemon.gsettings_set(&custom_schema(1), "command", "'nautilus'");
    assert!(sway
        .wait_for(seen, "bindsym Mod4+z exec nautilus")
        .is_some());
    assert_eq!(
        commands_for(&sway, seen, "Mod4+Return"),
        Vec::<String>::new()
    );
}

#[test]
fn a_reload_applies_the_rule_to_the_configuration_sway_loaded() {
    if !have_media_keys_schema() {
        return;
    }
    let keyfile = keyfile(
        "",
        &[
            ("<Super>Return", "gnome-terminal"),
            ("<Super>z", "nautilus"),
        ],
    );
    let (sway, daemon) = Daemon::start_with_config(
        "config-bindings-reload",
        &keyfile,
        INPUTS,
        &[("config", CONFIG)],
    );
    sway.wait_for_startup();
    sway.wait_for_subscription("workspace");
    assert_eq!(commands_for(&sway, 0, "Mod4+Return"), Vec::<String>::new());

    // Edited but not reloaded: still judged against what sway loaded.
    daemon.write_sway_config("config", "set $mod Mod4\n");
    let seen = sway.commands().len();
    daemon.gsettings_set(&custom_schema(1), "command", "'nautilus --new-window'");
    assert!(sway
        .wait_for(seen, "bindsym Mod4+z exec nautilus --new-window")
        .is_some());
    assert_eq!(
        commands_for(&sway, seen, "Mod4+Return"),
        Vec::<String>::new()
    );

    // Reloaded: the combination is free now, and the shortcut takes it.
    let seen = sway.commands().len();
    sway.reload();
    assert_eq!(
        sway.wait_for(seen, "bindsym Mod4+Return").as_deref(),
        Some("bindsym Mod4+Return exec gnome-terminal")
    );

    // Bound by the configuration again: the reload dropped the shortcut's
    // binding, and it is not bound again. Every free shortcut is bound again
    // after a reload, in order, `Mod4+z` after `Mod4+Return`.
    daemon.write_sway_config("config", CONFIG);
    let seen = sway.commands().len();
    sway.reload();
    assert!(sway
        .wait_for(seen, "bindsym Mod4+z exec nautilus --new-window")
        .is_some());
    assert_eq!(
        commands_for(&sway, seen, "Mod4+Return"),
        Vec::<String>::new()
    );
}
