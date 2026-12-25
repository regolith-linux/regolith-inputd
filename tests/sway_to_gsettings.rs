//! Changes made in sway (with swaymsg) are mirrored back to GSettings, so
//! that the Settings panels show them. What sway does on its own (a reload
//! resetting the devices, a device being plugged in) and what the daemon
//! itself applies to sway are never written to GSettings.
//!
//! Each scenario runs against a sway with Regolith's request ids and
//! against one without (upstream sway), where the daemon marks its own
//! changes with ticks instead.

mod common;

use common::{change, Daemon, FakeSway, FaultKind, Ipc};
use serde_json::json;
use std::thread;
use std::time::Duration;

const MOUSE: &str = "org.gnome.desktop.peripherals.mouse";
const TOUCHPAD: &str = "org.gnome.desktop.peripherals.touchpad";
const PAD: &str = "1267:12445:ELAN0001:00_04F3:309D_Touchpad";
const MOUSE_ID: &str = "1133:49970:Logitech_Gaming_Mouse_G502";

/// The harness's keyboard and clickpad, plus a mouse.
const INPUTS: &str = r#"[
  {"identifier": "1:1:AT_Translated_Set_2_keyboard", "name": "AT Translated Set 2 keyboard",
   "vendor": 1, "product": 1, "type": "keyboard",
   "xkb_active_layout_name": "English (US)", "xkb_layout_names": ["English (US)"],
   "xkb_active_layout_index": 0, "libinput": {"send_events": "enabled"}},
  {"identifier": "1267:12445:ELAN0001:00_04F3:309D_Touchpad", "name": "ELAN0001:00 04F3:309D Touchpad",
   "vendor": 1267, "product": 12445, "type": "touchpad",
   "libinput": {"send_events": "enabled", "tap": "disabled", "tap_button_map": "lrm",
                "tap_drag": "enabled", "tap_drag_lock": "disabled", "accel_speed": 0.0,
                "accel_profile": "adaptive", "natural_scroll": "disabled", "left_handed": "disabled",
                "click_method": "button_areas", "middle_emulation": "disabled",
                "scroll_method": "two_finger", "dwt": "enabled"}},
  {"identifier": "1133:49970:Logitech_Gaming_Mouse_G502", "name": "Logitech Gaming Mouse G502",
   "vendor": 1133, "product": 49970, "type": "pointer",
   "libinput": {"send_events": "enabled", "accel_speed": 0.0, "accel_profile": "adaptive",
                "natural_scroll": "disabled", "left_handed": "disabled",
                "middle_emulation": "disabled", "scroll_method": "none"}}
]"#;

const KEYFILE: &str = "[org/gnome/desktop/input-sources]\n\
                       sources=[('xkb', 'us')]\n\
                       [org/gnome/desktop/peripherals/touchpad]\n\
                       tap-to-click=false\n";

/// Run each scenario on both kinds of sway.
macro_rules! on_both_sways {
    ($($scenario:ident),* $(,)?) => {
        mod with_request_ids {
            $(#[test]
            fn $scenario() {
                super::$scenario(super::Ipc::RequestIds)
            })*
        }
        mod without_request_ids {
            $(#[test]
            fn $scenario() {
                super::$scenario(super::Ipc::Plain)
            })*
        }
    };
}

on_both_sways!(
    a_touchpad_change_in_sway_reaches_gsettings,
    a_mouse_change_in_sway_reaches_gsettings,
    speeds_are_mirrored_without_float_noise,
    both_directions_keep_working_after_each_other,
    touchpad_off_with_an_external_mouse_is_mirrored_as_such,
    other_devices_are_ignored,
    a_plugged_in_device_does_not_change_gsettings,
    an_event_that_reports_no_change_writes_nothing,
    a_regolith_reload_keeps_gsettings,
    a_bare_reload_keeps_gsettings,
    a_change_right_after_a_reload_is_mirrored,
    a_reload_pending_tick_without_a_reload_changes_nothing,
    a_device_without_a_setting_does_not_block_mirroring,
    a_burst_of_changes_is_mirrored_as_its_final_value,
    a_change_to_one_of_two_touchpads_waits_for_agreement,
    a_change_right_after_a_plug_in_is_mirrored,
    a_pending_sway_change_survives_a_settings_change,
    a_settings_change_wins_over_a_pending_sway_change_to_the_same_key,
    a_refused_settings_change_still_wins_over_a_pending_sway_change,
    a_failed_apply_is_tried_again,
    repeated_apply_failures_exit_without_mirroring_the_pending_change,
    losing_sways_events_exits,
    a_mirrored_value_is_not_applied_back,
);

fn start(name: &str, keyfile: &str, ipc: Ipc) -> (FakeSway, Daemon) {
    let (sway, daemon) = Daemon::start_with_ipc(&format!("{name}-{ipc:?}"), keyfile, INPUTS, ipc);
    sway.wait_for_startup();
    (sway, daemon)
}

/// Long enough for the daemon to have handled what it was sent.
fn settle() {
    thread::sleep(Duration::from_millis(1000));
}

/// A change made in sway after startup reaches GSettings, once, and isn't
/// answered by applying every GSettings key to sway again.
fn a_touchpad_change_in_sway_reaches_gsettings(ipc: Ipc) {
    let (sway, daemon) = start("sway-touchpad", KEYFILE, ipc);
    let monitor = daemon.monitor(TOUCHPAD);
    let seen = sway.commands().len();

    sway.user_command("input type:touchpad tap enabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true",
        "sway got {:?}",
        sway.commands()
    );
    settle();
    assert_eq!(monitor.changes(), ["tap-to-click: true"]);
    let answered: Vec<String> = sway.commands().into_iter().skip(seen).collect();
    assert!(
        !answered
            .iter()
            .any(|c| c.contains("scroll_method") || c.contains("dwt")),
        "a sway change was answered with GSettings for every key: {answered:?}"
    );
    // The daemon sent sway only messages it knows.
    assert!(
        !sway
            .commands()
            .iter()
            .any(|c| c.starts_with("unknown message type")),
        "sway got {:?}",
        sway.commands()
    );
}

fn a_mouse_change_in_sway_reaches_gsettings(ipc: Ipc) {
    let (sway, daemon) = start("sway-mouse", KEYFILE, ipc);
    sway.user_command("input type:pointer left_handed enabled");
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "left-handed", "true"),
        "true"
    );
    sway.user_command(&format!("input \"{MOUSE_ID}\" natural_scroll enabled"));
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "natural-scroll", "true"),
        "true"
    );
    sway.user_command("input type:pointer left_handed disabled");
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "left-handed", "false"),
        "false"
    );
}

/// sway keeps the speed as a float: 0.1 comes back as 0.10000000149011612.
/// It is mirrored as 0.1, written once, and the daemon's own speed
/// command doesn't come back to GSettings either.
fn speeds_are_mirrored_without_float_noise(ipc: Ipc) {
    let (sway, daemon) = start("sway-speed", KEYFILE, ipc);
    let monitor = daemon.monitor(MOUSE);
    sway.user_command("input type:pointer pointer_accel 0.1");
    // GVariant prints 0.1 as 0.10000000000000001.
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "speed", "0.10000000000000001"),
        "0.10000000000000001"
    );
    settle();
    // A value from a Settings slider, with more digits than a float has.
    daemon.gsettings_set(MOUSE, "speed", "0.31578947368421");
    settle();
    assert_eq!(
        monitor.changes(),
        ["speed: 0.10000000000000001", "speed: 0.31578947368421001"]
    );
    assert_eq!(
        sway.libinput(MOUSE_ID, "accel_speed"),
        json!(0.31578946_f32 as f64)
    );
}

/// Applying a GSettings change doesn't stop sway changes from being
/// mirrored afterwards, and vice versa.
fn both_directions_keep_working_after_each_other(ipc: Ipc) {
    let (sway, daemon) = start("sway-both", KEYFILE, ipc);
    assert_eq!(
        change(
            &sway,
            &daemon,
            (TOUCHPAD, "tap-and-drag", "false"),
            "input type:touchpad drag"
        )
        .as_deref(),
        Some("input type:touchpad drag disabled")
    );
    sway.wait_for_own_changes_done();
    sway.user_command("input type:touchpad tap enabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true"
    );
    assert_eq!(
        change(
            &sway,
            &daemon,
            (TOUCHPAD, "natural-scroll", "true"),
            "input type:touchpad natural_scroll"
        )
        .as_deref(),
        Some("input type:touchpad natural_scroll enabled")
    );
    sway.wait_for_own_changes_done();
    sway.user_command("input type:touchpad drag enabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-and-drag", "true"),
        "true"
    );
}

/// sway spells it disabled_on_external_mouse; GNOME disabled-on-external-mouse.
/// Mirroring it as "disabled" would switch the touchpad off.
fn touchpad_off_with_an_external_mouse_is_mirrored_as_such(ipc: Ipc) {
    let (sway, daemon) = start("sway-send-events", KEYFILE, ipc);
    sway.user_command("input type:touchpad events disabled_on_external_mouse");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "send-events", "'disabled-on-external-mouse'"),
        "'disabled-on-external-mouse'"
    );
}

/// Events about devices the daemon has no settings for (here a lid switch)
/// are ignored, and the daemon keeps mirroring the others.
fn other_devices_are_ignored(ipc: Ipc) {
    let (sway, mut daemon) = start("sway-switch", KEYFILE, ipc);
    sway.add_device(json!({"identifier": "0:5:Lid_Switch", "name": "Lid Switch",
                           "vendor": 0, "product": 5, "type": "switch",
                           "libinput": {"send_events": "enabled"}}));
    sway.wait_for_own_changes_done();
    sway.user_command("input type:touchpad tap enabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true"
    );
    assert!(daemon.is_running());
}

/// A device that is plugged in comes with its own settings. They are not
/// the user's choice and must not reach GSettings, also not when it is
/// unplugged again.
fn a_plugged_in_device_does_not_change_gsettings(ipc: Ipc) {
    let (sway, daemon) = start("sway-hotplug", KEYFILE, ipc);
    let monitor = daemon.monitor(MOUSE);
    let second = json!({"identifier": "1:2:Second_Mouse", "name": "Second Mouse",
                        "vendor": 1, "product": 2, "type": "pointer",
                        "libinput": {"send_events": "enabled", "accel_speed": 0.5,
                                     "natural_scroll": "enabled", "left_handed": "enabled"}});
    sway.add_device(second.clone());
    sway.remove_device(MOUSE_ID);
    sway.remove_device("1:2:Second_Mouse");
    sway.add_device(second);
    settle();
    assert_eq!(monitor.changes(), Vec::<String>::new());
    // Changes to all pointers still reach GSettings.
    sway.user_command("input type:pointer left_handed disabled");
    settle();
    assert_eq!(daemon.gsettings_get(MOUSE, "left-handed"), "false");
    assert_eq!(monitor.changes(), Vec::<String>::new());
    sway.user_command("input type:pointer natural_scroll disabled");
    sway.user_command("input type:pointer left_handed enabled");
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "left-handed", "true"),
        "true"
    );
    settle();
    assert_eq!(monitor.changes(), ["left-handed: true"]);
}

/// An event that describes a device as the daemon already knows it, such
/// as sway reporting a configuration that changed nothing mirrored,
/// writes nothing.
fn an_event_that_reports_no_change_writes_nothing(ipc: Ipc) {
    let (sway, daemon) = start(
        "sway-no-change",
        "[org/gnome/desktop/input-sources]\nsources=[('xkb', 'us')]\n\
         [org/gnome/desktop/peripherals/touchpad]\ntap-to-click=true\n",
        ipc,
    );
    let monitor = daemon.monitor(TOUCHPAD);
    settle();
    sway.send_input_event("libinput_config", sway.device(PAD));
    settle();
    assert_eq!(monitor.changes(), Vec::<String>::new());
    assert_eq!(daemon.gsettings_get(TOUCHPAD, "tap-to-click"), "true");
}

/// The reload's resets: every touchpad and mouse setting back to libinput's
/// defaults.
const RESETS: [&str; 4] = [
    "input type:touchpad tap disabled",
    "input type:touchpad natural_scroll disabled",
    "input type:pointer left_handed disabled",
    "input type:pointer pointer_accel 0",
];

const CHOSEN: &str = "[org/gnome/desktop/input-sources]\nsources=[('xkb', 'us')]\n\
                      [org/gnome/desktop/peripherals/touchpad]\n\
                      tap-to-click=true\nnatural-scroll=true\n\
                      [org/gnome/desktop/peripherals/mouse]\n\
                      left-handed=true\nspeed=-0.5\n";

/// After a reload sway has the user's GSettings again, and GSettings was
/// never written.
fn assert_reload_kept_gsettings(sway: &FakeSway, daemon: &Daemon) {
    assert_eq!(daemon.gsettings_get(TOUCHPAD, "tap-to-click"), "true");
    assert_eq!(daemon.gsettings_get(TOUCHPAD, "natural-scroll"), "true");
    assert_eq!(daemon.gsettings_get(MOUSE, "left-handed"), "true");
    assert_eq!(daemon.gsettings_get(MOUSE, "speed"), "-0.5");
    assert_eq!(sway.libinput(PAD, "tap"), "enabled");
    assert_eq!(sway.libinput(PAD, "natural_scroll"), "enabled");
    assert_eq!(sway.libinput(MOUSE_ID, "left_handed"), "enabled");
    assert_eq!(sway.libinput(MOUSE_ID, "accel_speed"), -0.5);
}

/// Regolith's reload binding: a reload_pending tick, the reload, which
/// resets the devices and ends with sway's workspace "reload" event, then
/// the reload_done tick from the config.
fn a_regolith_reload_keeps_gsettings(ipc: Ipc) {
    let (sway, daemon) = start("sway-reload", CHOSEN, ipc);
    let touchpad = daemon.monitor(TOUCHPAD);
    let mouse = daemon.monitor(MOUSE);
    for _ in 0..3 {
        let seen = sway.commands().len();
        sway.send_tick(r#"{"status": "reload_pending"}"#);
        sway.reload(&RESETS);
        sway.send_tick(r#"{"status": "reload_done"}"#);
        assert_eq!(
            sway.wait_for(seen, "input type:touchpad tap").as_deref(),
            Some("input type:touchpad tap enabled"),
            "GSettings were not applied after the reload"
        );
        settle();
        assert_reload_kept_gsettings(&sway, &daemon);
    }
    assert_eq!(touchpad.changes(), Vec::<String>::new());
    assert_eq!(mouse.changes(), Vec::<String>::new());
}

/// `swaymsg reload` sends no tick before the reload; sway's resets come
/// first and only then its workspace "reload" event.
fn a_bare_reload_keeps_gsettings(ipc: Ipc) {
    let (sway, daemon) = start("sway-bare-reload", CHOSEN, ipc);
    let touchpad = daemon.monitor(TOUCHPAD);
    let mouse = daemon.monitor(MOUSE);
    let seen = sway.commands().len();
    sway.reload(&RESETS);
    assert_eq!(
        sway.wait_for(seen, "input type:touchpad tap").as_deref(),
        Some("input type:touchpad tap enabled"),
        "GSettings were not applied after the reload"
    );
    settle();
    assert_reload_kept_gsettings(&sway, &daemon);
    assert_eq!(touchpad.changes(), Vec::<String>::new());
    assert_eq!(mouse.changes(), Vec::<String>::new());
    // The user's changes are mirrored again after the reload.
    sway.user_command("input type:touchpad tap disabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "false"),
        "false"
    );
}

/// A change the user makes right after a reload, as soon as GSettings has
/// been applied over the reload's resets, is the user's: no time window
/// after a reload swallows it.
fn a_change_right_after_a_reload_is_mirrored(ipc: Ipc) {
    let (sway, daemon) = start("sway-after-reload", CHOSEN, ipc);
    let mouse = daemon.monitor(MOUSE);
    let seen = sway.commands().len();
    sway.reload(&RESETS);
    // The shortcuts are the last settings applied again.
    sway.wait_for(seen, "bindsym");
    sway.wait_for_own_changes_done();
    sway.user_command("input type:pointer natural_scroll enabled");
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "natural-scroll", "true"),
        "true"
    );
    settle();
    assert_reload_kept_gsettings(&sway, &daemon);
    assert_eq!(mouse.changes(), ["natural-scroll: true"]);
}

/// A reload_pending tick whose reload never comes (its configuration
/// failed to load) holds nothing up: the user's changes are mirrored, and a
/// later reload keeps GSettings.
fn a_reload_pending_tick_without_a_reload_changes_nothing(ipc: Ipc) {
    let (sway, daemon) = start("sway-reload-pending", CHOSEN, ipc);
    sway.send_tick(r#"{"status": "reload_pending"}"#);
    sway.user_command("input type:touchpad tap disabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "false"),
        "false"
    );
    daemon.gsettings_set(TOUCHPAD, "tap-to-click", "true");
    settle();
    let touchpad = daemon.monitor(TOUCHPAD);
    let mouse = daemon.monitor(MOUSE);
    sway.send_tick(r#"{"status": "reload_pending"}"#);
    let seen = sway.commands().len();
    sway.reload(&RESETS);
    sway.send_tick(r#"{"status": "reload_done"}"#);
    assert_eq!(
        sway.wait_for(seen, "input type:touchpad tap").as_deref(),
        Some("input type:touchpad tap enabled"),
        "GSettings were not applied after the reload"
    );
    settle();
    assert_reload_kept_gsettings(&sway, &daemon);
    assert_eq!(touchpad.changes(), Vec::<String>::new());
    assert_eq!(mouse.changes(), Vec::<String>::new());
}

/// sway lists only the settings a device supports: VMware's mouse has an
/// absolute node, without acceleration, next to its relative one, under
/// the same identifier. The absolute node takes no part in the speed
/// agreement, and keeps taking part in the others.
fn a_device_without_a_setting_does_not_block_mirroring(ipc: Ipc) {
    const VMMOUSE: &str = "2:19:VirtualPS/2_VMware_VMMouse";
    let mut inputs: serde_json::Value = serde_json::from_str(INPUTS).unwrap();
    for libinput in [
        json!({"send_events": "enabled", "natural_scroll": "disabled",
               "left_handed": "disabled", "middle_emulation": "disabled"}),
        json!({"send_events": "enabled", "accel_speed": 0.0, "accel_profile": "adaptive",
               "natural_scroll": "disabled", "left_handed": "disabled",
               "scroll_method": "none"}),
    ] {
        inputs.as_array_mut().unwrap().push(json!({
            "identifier": VMMOUSE, "name": "VirtualPS/2 VMware VMMouse",
            "vendor": 2, "product": 19, "type": "pointer", "libinput": libinput}));
    }
    let name = format!("sway-absent-{ipc:?}");
    let (sway, daemon) = Daemon::start_with_ipc(&name, KEYFILE, &inputs.to_string(), ipc);
    sway.wait_for_startup();
    let monitor = daemon.monitor(MOUSE);
    sway.user_command("input type:pointer pointer_accel 0.25");
    assert_eq!(daemon.wait_for_gsetting(MOUSE, "speed", "0.25"), "0.25");
    sway.user_command("input type:pointer natural_scroll enabled");
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "natural-scroll", "true"),
        "true"
    );
    settle();
    assert_eq!(monitor.changes(), ["speed: 0.25", "natural-scroll: true"]);
}

/// Several changes in one swaymsg command list are mirrored as the value
/// they end on, once; changes that end where they started are not
/// written at all.
fn a_burst_of_changes_is_mirrored_as_its_final_value(ipc: Ipc) {
    let (sway, daemon) = start("sway-burst", KEYFILE, ipc);
    let touchpad = daemon.monitor(TOUCHPAD);
    sway.user_command_list(&[
        "input type:touchpad tap enabled",
        "input type:touchpad tap disabled",
    ]);
    settle();
    assert_eq!(touchpad.changes(), Vec::<String>::new());
    sway.user_command_list(&[
        "input type:touchpad tap enabled",
        "input type:touchpad tap disabled",
        "input type:touchpad tap enabled",
        "input type:touchpad pointer_accel 0.5",
        "input type:touchpad pointer_accel -0.25",
        "input type:touchpad pointer_accel 0.75",
    ]);
    assert_eq!(daemon.wait_for_gsetting(TOUCHPAD, "speed", "0.75"), "0.75");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true"
    );
    settle();
    assert_eq!(touchpad.changes(), ["speed: 0.75", "tap-to-click: true"]);
}

/// With two touchpads, a change to one of them stays that device's: there
/// is no one value for GSettings. Once both agree, it is mirrored.
fn a_change_to_one_of_two_touchpads_waits_for_agreement(ipc: Ipc) {
    const SECOND: &str = "1739:52710:SYNA_Touchpad";
    let (sway, daemon) = start("sway-two-pads", KEYFILE, ipc);
    let mut second: serde_json::Value = serde_json::from_str(INPUTS).unwrap();
    let mut second = second[1].take();
    second["identifier"] = json!(SECOND);
    sway.add_device(second);
    settle();
    let touchpad = daemon.monitor(TOUCHPAD);
    sway.user_command(&format!("input \"{PAD}\" tap enabled"));
    settle();
    assert_eq!(touchpad.changes(), Vec::<String>::new());
    assert_eq!(sway.libinput(SECOND, "tap"), "disabled");
    sway.user_command(&format!("input \"{SECOND}\" tap enabled"));
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true"
    );
    settle();
    assert_eq!(touchpad.changes(), ["tap-to-click: true"]);
}

/// A change made right after a device is plugged in is mirrored: the new
/// device is known at once. What the new device came with (here natural
/// scrolling) is still not mirrored.
fn a_change_right_after_a_plug_in_is_mirrored(ipc: Ipc) {
    let (sway, daemon) = start("sway-hotplug-change", KEYFILE, ipc);
    let monitor = daemon.monitor(MOUSE);
    sway.add_device(
        json!({"identifier": "1:2:Second_Mouse", "name": "Second Mouse",
                           "vendor": 1, "product": 2, "type": "pointer",
                           "libinput": {"send_events": "enabled", "accel_speed": 0.0,
                                        "natural_scroll": "enabled",
                                        "left_handed": "disabled"}}),
    );
    sway.wait_for_own_changes_done();
    sway.user_command("input type:pointer left_handed enabled");
    assert_eq!(
        daemon.wait_for_gsetting(MOUSE, "left-handed", "true"),
        "true"
    );
    settle();
    assert_eq!(monitor.changes(), ["left-handed: true"]);
}

/// A sway change the daemon hasn't handled yet is not lost when a Settings
/// change to another key comes in first.
fn a_pending_sway_change_survives_a_settings_change(ipc: Ipc) {
    let (sway, daemon) = start("sway-pending", KEYFILE, ipc);
    let touchpad = daemon.monitor(TOUCHPAD);
    sway.hold_fences();
    sway.user_command("input type:touchpad tap enabled");
    sway.wait_for_held_fences(1);
    let seen = sway.commands().len();
    daemon.gsettings_set(MOUSE, "left-handed", "true");
    sway.wait_for(seen, "input type:pointer left_handed");
    sway.release_fences();
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true",
        "sway got {:?}",
        sway.commands()
    );
    settle();
    assert_eq!(touchpad.changes(), ["tap-to-click: true"]);
    assert_eq!(sway.libinput(MOUSE_ID, "left_handed"), "enabled");
    assert_eq!(sway.libinput(PAD, "tap"), "enabled");
}

/// A Settings change to the same setting as a pending sway change wins:
/// the sway change is not written back over it.
fn a_settings_change_wins_over_a_pending_sway_change_to_the_same_key(ipc: Ipc) {
    let (sway, daemon) = start("sway-pending-same", KEYFILE, ipc);
    let mouse = daemon.monitor(MOUSE);
    sway.hold_fences();
    sway.user_command("input type:pointer pointer_accel 0.5");
    sway.wait_for_held_fences(1);
    let seen = sway.commands().len();
    daemon.gsettings_set(MOUSE, "speed", "-0.5");
    sway.wait_for(seen, "input type:pointer pointer_accel");
    sway.release_fences();
    settle();
    assert_eq!(daemon.gsettings_get(MOUSE, "speed"), "-0.5");
    assert_eq!(sway.libinput(MOUSE_ID, "accel_speed"), -0.5);
    assert_eq!(mouse.changes(), ["speed: -0.5"]);
}

/// A Settings change wins over a pending sway change to the same setting
/// also when sway refuses the change: the pending change is not mirrored
/// over the user's choice in Settings.
fn a_refused_settings_change_still_wins_over_a_pending_sway_change(ipc: Ipc) {
    let (sway, mut daemon) = start("sway-refused", KEYFILE, ipc);
    let mouse = daemon.monitor(MOUSE);
    sway.fail_daemon_command("input type:pointer pointer_accel", FaultKind::Refuse, 1);
    sway.hold_fences();
    sway.user_command("input type:pointer pointer_accel 0.5");
    sway.wait_for_held_fences(1);
    let seen = sway.commands().len();
    daemon.gsettings_set(MOUSE, "speed", "-0.5");
    sway.wait_for(seen, "input type:pointer pointer_accel");
    sway.release_fences();
    settle();
    assert_eq!(daemon.gsettings_get(MOUSE, "speed"), "-0.5");
    assert_eq!(mouse.changes(), ["speed: -0.5"]);
    // sway refused it, so it keeps the user's value, and the daemon goes on.
    assert_eq!(sway.libinput(MOUSE_ID, "accel_speed"), 0.5);
    assert!(daemon.is_running());
}

/// A change that fails to reach sway is tried again, on a new connection.
fn a_failed_apply_is_tried_again(ipc: Ipc) {
    let (sway, mut daemon) = start("sway-retry", KEYFILE, ipc);
    let seen = sway.commands().len();
    sway.fail_daemon_command(
        "input type:touchpad natural_scroll",
        FaultKind::Disconnect,
        2,
    );
    daemon.gsettings_set(TOUCHPAD, "natural-scroll", "false");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while sway.libinput(PAD, "natural_scroll") != "disabled" {
        assert!(
            std::time::Instant::now() < deadline,
            "sway got {:?}",
            sway.commands()
        );
        thread::sleep(Duration::from_millis(50));
    }
    let tries = sway
        .commands()
        .iter()
        .skip(seen)
        .filter(|c| c.starts_with("input type:touchpad natural_scroll"))
        .count();
    assert_eq!(tries, 3, "sway got {:?}", sway.commands());
    assert!(daemon.is_running());
}

/// When a Settings change can't be applied however often it is tried, the
/// daemon exits, for systemd to start it again; the sway change pending
/// meanwhile is never mirrored over the Settings change.
fn repeated_apply_failures_exit_without_mirroring_the_pending_change(ipc: Ipc) {
    let (sway, mut daemon) = start("sway-give-up", KEYFILE, ipc);
    let mouse = daemon.monitor(MOUSE);
    sway.fail_daemon_command(
        "input type:pointer pointer_accel",
        FaultKind::Disconnect,
        100,
    );
    sway.hold_fences();
    sway.user_command("input type:pointer pointer_accel 0.5");
    sway.wait_for_held_fences(1);
    daemon.gsettings_set(MOUSE, "speed", "-0.5");
    let status = daemon.wait_for_exit(Duration::from_secs(10));
    assert!(
        status.is_some_and(|s| !s.success()),
        "the daemon didn't exit with a failure: {status:?}; sway got {:?}",
        sway.commands()
    );
    sway.release_fences();
    settle();
    assert_eq!(daemon.gsettings_get(MOUSE, "speed"), "-0.5");
    assert_eq!(mouse.changes(), ["speed: -0.5"]);
}

/// Without sway's events the daemon can't mirror anything, so it exits for
/// systemd to start it again rather than run on deaf.
fn losing_sways_events_exits(ipc: Ipc) {
    let (sway, mut daemon) = start("sway-lost-events", KEYFILE, ipc);
    sway.drop_subscribers();
    let status = daemon.wait_for_exit(Duration::from_secs(10));
    assert!(
        status.is_some_and(|s| !s.success()),
        "the daemon didn't exit with a failure: {status:?}"
    );
}

/// The daemon's own write to GSettings comes back as a change
/// notification. sway already has the value, so it isn't sent back.
fn a_mirrored_value_is_not_applied_back(ipc: Ipc) {
    let (sway, daemon) = start("sway-echo", KEYFILE, ipc);
    let seen = sway.commands().len();
    sway.user_command("input type:touchpad tap enabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true"
    );
    settle();
    let sent: Vec<String> = sway.commands().into_iter().skip(seen).collect();
    assert!(
        !sent
            .iter()
            .any(|c| c.starts_with("input type:touchpad tap ")),
        "the mirrored value was sent back to sway: {sent:?}"
    );
    // A later change in Settings is applied as usual.
    daemon.gsettings_set(TOUCHPAD, "tap-to-click", "false");
    assert_eq!(
        sway.wait_for(seen, "input type:touchpad tap ").as_deref(),
        Some("input type:touchpad tap disabled")
    );
}

/// With request ids, a change the user makes in sway while the daemon
/// applies a Settings change is the user's, and is mirrored.
#[test]
fn a_user_change_amid_the_daemons_own_is_mirrored_with_request_ids() {
    let (sway, daemon) = start("sway-amid", KEYFILE, Ipc::RequestIds);
    let touchpad = daemon.monitor(TOUCHPAD);
    sway.interject(
        "input type:pointer left_handed",
        "input type:touchpad tap enabled",
    );
    daemon.gsettings_set(MOUSE, "left-handed", "true");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "tap-to-click", "true"),
        "true",
        "sway got {:?}",
        sway.commands()
    );
    settle();
    assert_eq!(touchpad.changes(), ["tap-to-click: true"]);
    assert_eq!(sway.libinput(MOUSE_ID, "left_handed"), "enabled");
}

/// Without request ids, a change the user makes in sway while the daemon
/// applies a Settings change comes between the daemon's ticks, and is taken
/// for the daemon's: sway keeps it, but it isn't mirrored. This is what a
/// sway without request ids gives up.
#[test]
fn a_user_change_amid_the_daemons_own_is_not_mirrored_without_request_ids() {
    let (sway, daemon) = start("sway-amid", KEYFILE, Ipc::Plain);
    let touchpad = daemon.monitor(TOUCHPAD);
    sway.interject(
        "input type:pointer left_handed",
        "input type:touchpad tap enabled",
    );
    let seen = sway.commands().len();
    daemon.gsettings_set(MOUSE, "left-handed", "true");
    sway.wait_for(seen, "input type:pointer left_handed");
    settle();
    assert_eq!(touchpad.changes(), Vec::<String>::new());
    assert_eq!(sway.libinput(PAD, "tap"), "enabled");
    // Changes made outside the daemon's own are mirrored as usual.
    sway.user_command("input type:touchpad natural_scroll enabled");
    assert_eq!(
        daemon.wait_for_gsetting(TOUCHPAD, "natural-scroll", "true"),
        "true"
    );
}

/// Commands carry the daemon's request id only on a sway that has them.
#[test]
fn request_ids_are_used_only_where_sway_has_them() {
    for ipc in [Ipc::RequestIds, Ipc::Plain] {
        let (sway, daemon) = start("sway-which-ipc", KEYFILE, ipc);
        let seen = sway.commands().len();
        daemon.gsettings_set(TOUCHPAD, "natural-scroll", "true");
        sway.wait_for(seen, "input type:touchpad natural_scroll");
        assert_eq!(sway.request_ids_seen() > 0, ipc == Ipc::RequestIds);
    }
}
