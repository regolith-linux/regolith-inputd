//! Shared harness for the integration tests: run the real daemon against a
//! fake sway IPC socket and a keyfile GSettings backend, and record which
//! commands it sends to sway.

#![allow(dead_code)]

use regolith_inputd::xkb_rules::XkbRules;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const MAGIC: &[u8; 6] = b"i3-ipc";
const RUN_COMMAND: u32 = 0;
const SUBSCRIBE: u32 = 2;
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;
const GET_BAR_CONFIG: u32 = 6;
const GET_CONFIG: u32 = 9;
const SEND_TICK: u32 = 10;
const GET_BINDING_STATE: u32 = 12;
const GET_INPUTS: u32 = 100;
const WORKSPACE_EVENT: u32 = 0x8000_0000;
const OUTPUT_EVENT: u32 = 0x8000_0001;
const MODE_EVENT: u32 = 0x8000_0002;
const WINDOW_EVENT: u32 = 0x8000_0003;
const TICK_EVENT: u32 = 0x8000_0007;
const INPUT_EVENT: u32 = 0x8000_0015;

/// What sway reports for the attached devices: a keyboard, and a clickpad
/// whose libinput default is software buttons in areas.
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
                "scroll_method": "two_finger", "dwt": "enabled"}}
]"#;

/// What sway reports for the outputs: a laptop's panel.
const OUTPUTS: &str = r#"[{"name": "eDP-1", "active": true, "power": true}]"#;

/// A minimal sway IPC server that records every command it is asked to run.
///
/// It keeps the keyboards' layouts as sway does: `xkb_layout`,
/// `xkb_variant` and `xkb_options` commands compile a new keymap, which
/// starts on the first layout, and `xkb_switch_layout` switches layouts.
/// Each change is sent to the subscribed clients as an input event, and
/// `send_tick` requests come back as tick events.
pub struct FakeSway {
    commands: Arc<Mutex<Vec<String>>>,
    subscribed: Arc<Mutex<bool>>,
    state: Arc<Mutex<State>>,
}

struct State {
    inputs: Value,
    outputs: Value,
    /// The text of the configuration file, as `get_config` reports it.
    config: String,
    /// The binding mode sway is in.
    mode: String,
    /// Subscribed clients, with the events they subscribed to.
    subscribers: Vec<(UnixStream, Vec<String>)>,
    /// How many times a client asked for the tree.
    tree_requests: usize,
    /// How many times a client asked for the outputs.
    output_requests: usize,
    /// The bars' ids and fonts as the configuration sets them, and as they
    /// are now (`get_bar_config` reports them without `pango:`, as sway).
    configured_bars: Vec<(String, String)>,
    bars: Vec<(String, String)>,
    /// The title font the last `font` command set, if any.
    title_font: Option<String>,
    /// How many times a client asked for a bar's configuration.
    bar_config_requests: usize,
    /// The keyboards' layouts and variants as the keymap commands set them.
    xkb_layouts: Vec<String>,
    xkb_variants: Vec<String>,
    /// The rules the keymaps are checked against and named with, as
    /// libxkbcommon does for sway: a keymap naming a layout or variant the
    /// rules don't know is refused whole, and a keymap keeps at most four
    /// layouts (the rest are ignored, successfully).
    rules: XkbRules,
    /// How many keymap changes the clients were sent (a new keymap, a
    /// keyboard plugged in, a layout switch the daemon asked for), and how
    /// many of them came before the source switcher's latest fence tick.
    keymap_changes: u64,
    fenced_changes: u64,
}

/// The payload prefix of the source switcher's fence ticks.
const SWITCHER_FENCE: &str = "regolith-inputd:sources:";

/// The XKB rules description (evdev.xml) the daemon finds on the system,
/// and the one the stand-in sway checks and names keymaps with; none for
/// either by default.
#[derive(Clone, Copy, Default)]
struct Rules<'a> {
    daemon: Option<&'a str>,
    sway: Option<&'a str>,
}

/// The rules description `xml`, or none. Without one nothing can be
/// checked, and every layout passes under its own name.
fn rules_from(xml: Option<&str>) -> XkbRules {
    match xml {
        Some(xml) => XkbRules::from_xml(xml),
        None => XkbRules::default(),
    }
}

impl State {
    /// Send an event to the clients subscribed to `name`.
    fn emit(&mut self, kind: u32, name: &str, payload: &str) {
        let msg = message(kind, payload);
        self.subscribers.retain_mut(|(stream, events)| {
            !events.iter().any(|e| e == name) || stream.write_all(&msg).is_ok()
        });
    }

    fn keyboards(&mut self) -> impl Iterator<Item = &mut Value> {
        self.inputs
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .filter(|i| i["type"] == "keyboard")
    }

    /// Put every keyboard with more than `index` layouts on `index`.
    fn switch_layout(&mut self, index: usize) {
        let mut changed = Vec::new();
        for kbd in self.keyboards() {
            let names = kbd["xkb_layout_names"].as_array().unwrap().clone();
            if index < names.len() && kbd["xkb_active_layout_index"] != index {
                kbd["xkb_active_layout_index"] = index.into();
                kbd["xkb_active_layout_name"] = names[index].clone();
                changed.push(kbd.clone());
            }
        }
        for kbd in changed {
            let event = json!({"change": "xkb_layout", "input": kbd}).to_string();
            self.emit(INPUT_EVENT, "input", &event);
        }
    }

    /// The names libxkbcommon would report for `layouts` with `variants`,
    /// or None when one of them is unknown and sway would refuse the whole
    /// keymap, leaving the old one in place. Only the first four layouts
    /// take part: sway ignores the rest, and answers success.
    fn names_for(&self, layouts: &[String], variants: &[String]) -> Option<Vec<String>> {
        let mut names = Vec::new();
        for (i, layout) in layouts.iter().enumerate() {
            if names.len() == 4 {
                break;
            }
            let variant = variants.get(i).map_or("", String::as_str);
            if self.rules.is_empty() {
                names.push(layout.clone());
            } else {
                names.push(self.rules.describe(layout, variant)?.name);
            }
        }
        Some(names)
    }

    /// Apply a new keymap: reset the active layout to the first one and
    /// tell the subscribed clients, as sway does when it compiles a keymap.
    fn apply_keymap(&mut self, names: Vec<String>) {
        let mut changed = Vec::new();
        for kbd in self.keyboards() {
            kbd["xkb_layout_names"] = names.clone().into();
            kbd["xkb_active_layout_index"] = 0.into();
            kbd["xkb_active_layout_name"] = names[0].clone().into();
            changed.push(kbd.clone());
        }
        self.keymap_changes += 1;
        for kbd in changed {
            let event = json!({"change": "xkb_keymap", "input": kbd}).to_string();
            self.emit(INPUT_EVENT, "input", &event);
        }
    }

    /// Run the keyboard part of a sway command; false when sway would
    /// refuse it.
    fn run(&mut self, cmd: &str) -> bool {
        let Some(arg) = cmd.strip_prefix("input type:keyboard ") else {
            return true;
        };
        if let Some(index) = arg.strip_prefix("xkb_switch_layout ") {
            self.keymap_changes += 1;
            self.switch_layout(index.parse().unwrap());
            return true;
        }
        if let Some(layouts) = arg
            .strip_prefix("xkb_layout '")
            .map(|l| l.trim_end_matches('\''))
        {
            // sway compiles the new layouts against the stored variants.
            let layouts: Vec<String> = layouts.split(',').map(String::from).collect();
            let Some(names) = self.names_for(&layouts, &self.xkb_variants) else {
                return false;
            };
            self.xkb_layouts = layouts;
            self.apply_keymap(names);
            return true;
        }
        if let Some(variants) = arg
            .strip_prefix("xkb_variant '")
            .map(|v| v.trim_end_matches('\''))
        {
            let variants: Vec<String> = variants.split(',').map(String::from).collect();
            let Some(names) = self.names_for(&self.xkb_layouts, &variants) else {
                return false;
            };
            self.xkb_variants = variants;
            self.apply_keymap(names);
            return true;
        }
        if !arg.starts_with("xkb_options ") {
            return true;
        }
        let names = self
            .names_for(&self.xkb_layouts, &self.xkb_variants)
            .unwrap_or_default();
        if names.is_empty() {
            return true;
        }
        self.apply_keymap(names);
        true
    }

    /// Run the `font` and `bar <id> font` commands of a command list, as
    /// the daemon writes them: each argument in double quotes, with `"` and
    /// `\` escaped. sway drops a `pango:` prefix.
    fn run_fonts(&mut self, list: &str) {
        fn unquote(arg: &str) -> String {
            let inner = arg
                .strip_prefix('"')
                .and_then(|a| a.strip_suffix('"'))
                .unwrap_or(arg);
            inner.replace("\\\"", "\"").replace("\\\\", "\\")
        }
        fn font(arg: &str) -> String {
            let font = unquote(arg);
            font.strip_prefix("pango:").unwrap_or(&font).to_string()
        }
        for command in list.split("; ") {
            if let Some(arg) = command.strip_prefix("font ") {
                self.title_font = Some(font(arg));
            } else if let Some((id, arg)) = command
                .strip_prefix("bar ")
                .and_then(|rest| rest.split_once(" font "))
            {
                let id = unquote(id);
                if let Some(bar) = self.bars.iter_mut().find(|(bar, _)| *bar == id) {
                    bar.1 = font(arg);
                }
            }
        }
    }
}

impl FakeSway {
    fn start(
        socket: &Path,
        inputs: &str,
        outputs: &str,
        config: &str,
        rules: Option<&str>,
        bars: &[(&str, &str)],
    ) -> FakeSway {
        let bars: Vec<(String, String)> = bars
            .iter()
            .map(|&(id, font)| (id.to_string(), font.to_string()))
            .collect();
        let listener = UnixListener::bind(socket).unwrap();
        let commands = Arc::new(Mutex::new(Vec::new()));
        let subscribed = Arc::new(Mutex::new(false));
        let state = Arc::new(Mutex::new(State {
            inputs: serde_json::from_str(inputs).unwrap(),
            outputs: serde_json::from_str(outputs).unwrap(),
            config: config.to_string(),
            mode: String::from("default"),
            subscribers: Vec::new(),
            tree_requests: 0,
            output_requests: 0,
            configured_bars: bars.clone(),
            bars,
            title_font: None,
            bar_config_requests: 0,
            xkb_layouts: vec![String::from("us")],
            xkb_variants: vec![String::new()],
            rules: rules_from(rules),
            keymap_changes: 0,
            fenced_changes: 0,
        }));
        let (recorded, flag, shared) = (commands.clone(), subscribed.clone(), state.clone());
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (recorded, flag, shared) = (recorded.clone(), flag.clone(), shared.clone());
                thread::spawn(move || serve(stream, recorded, flag, shared));
            }
        });
        FakeSway {
            commands,
            subscribed,
            state,
        }
    }

    /// Send a tick event to the daemon, as `swaymsg -t send_tick` does. The
    /// Regolith sway config sends `{"status": "reload_done"}` on every
    /// config load. A reload resets the keyboards' keymap, as sway's reload
    /// does when the config names no layouts.
    pub fn send_tick(&self, payload: &str) {
        let event = json!({"first": false, "payload": payload}).to_string();
        let mut state = self.state.lock().unwrap();
        assert!(!state.subscribers.is_empty(), "daemon has not subscribed");
        if payload.contains("reload_done") {
            let mut changed = Vec::new();
            for kbd in state.keyboards() {
                kbd["xkb_layout_names"] = json!(["English (US)"]);
                kbd["xkb_active_layout_index"] = 0.into();
                kbd["xkb_active_layout_name"] = "English (US)".into();
                changed.push(kbd.clone());
            }
            state.keymap_changes += 1;
            for kbd in changed {
                let event = json!({"change": "xkb_keymap", "input": kbd}).to_string();
                state.emit(INPUT_EVENT, "input", &event);
            }
        }
        state.emit(TICK_EVENT, "tick", &event);
    }

    /// Change the outputs to `outputs` (GET_OUTPUTS JSON), as plugging,
    /// unplugging or configuring a monitor does, and send the output event
    /// sway sends for it.
    pub fn set_outputs(&self, outputs: &str) {
        let mut state = self.state.lock().unwrap();
        state.outputs = serde_json::from_str(outputs).unwrap();
        state.emit(OUTPUT_EVENT, "output", r#"{"change": "unspecified"}"#);
    }

    /// Load the configuration again, as `swaymsg reload` does: sway drops the
    /// bindings added at runtime, puts the configured fonts back and
    /// announces the reload.
    pub fn reload(&self) {
        let mut state = self.state.lock().unwrap();
        state.mode = String::from("default");
        state.bars = state.configured_bars.clone();
        state.title_font = None;
        state.emit(WORKSPACE_EVENT, "workspace", r#"{"change": "reload"}"#);
    }

    /// Replace the text of the configuration file, for the next reload.
    pub fn set_config(&self, config: &str) {
        self.state.lock().unwrap().config = config.to_string();
    }

    /// Run a font command from another client, as `swaymsg font …` or
    /// `swaymsg bar <id> font …` typed by the user: not recorded as the
    /// daemon's.
    pub fn by_hand(&self, command: &str) {
        self.state.lock().unwrap().run_fonts(command);
    }

    /// The font `get_bar_config` reports for bar `id`.
    pub fn bar_font(&self, id: &str) -> String {
        let state = self.state.lock().unwrap();
        let bar = state.bars.iter().find(|(bar, _)| bar == id);
        bar.expect("no such bar").1.clone()
    }

    /// The title font the last `font` command set since the last load.
    pub fn title_font(&self) -> Option<String> {
        self.state.lock().unwrap().title_font.clone()
    }

    /// How many times a client asked for a bar's configuration (the list
    /// of bars included).
    pub fn bar_config_requests(&self) -> usize {
        self.state.lock().unwrap().bar_config_requests
    }

    /// Wait until clients asked for bar configurations more than `n` times.
    pub fn wait_for_bar_config_requests(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.bar_config_requests() <= n {
            assert!(
                Instant::now() < deadline,
                "nobody asked for the bars' configuration"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Enter binding mode `mode`, as a binding with `mode <name>` does.
    pub fn enter_mode(&self, mode: &str) {
        let mut state = self.state.lock().unwrap();
        state.mode = mode.to_string();
        let event = json!({"change": mode, "pango_markup": false}).to_string();
        state.emit(MODE_EVENT, "mode", &event);
    }

    /// Switch the keyboards' layout the way the user's key binding does:
    /// in sway itself, not through a command from the daemon.
    ///
    /// The daemon takes the layout events that come before its fence tick
    /// for the effects of its own commands, by design, so the switch is
    /// made only once the source switcher has fenced every keymap change
    /// sent so far: a user can't switch within that round trip.
    pub fn user_switch(&self, index: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let mut state = self.state.lock().unwrap();
            if state.fenced_changes == state.keymap_changes {
                state.switch_layout(index);
                return;
            }
            assert!(
                Instant::now() < deadline,
                "the daemon did not fence its keymap changes; sway got {:?}",
                self.commands()
            );
            drop(state);
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// Focus window `id`, or close it, as sway reports it.
    pub fn window_event(&self, change: &str, id: i64) {
        let rect = json!({"x": 0, "y": 0, "width": 640, "height": 480});
        let container = json!({
            "id": id, "name": "foot", "type": "con", "border": "pixel",
            "current_border_width": 2, "layout": "none", "percent": 1.0,
            "rect": rect, "window_rect": rect, "deco_rect": rect, "geometry": rect,
            "urgent": false, "focused": change == "focus", "focus": [], "nodes": [],
            "floating_nodes": [], "sticky": false, "app_id": "foot", "pid": 1000 + id,
        });
        let event = json!({"change": change, "container": container}).to_string();
        self.state
            .lock()
            .unwrap()
            .emit(WINDOW_EVENT, "window", &event);
    }

    /// Plug in `device` (its GET_INPUTS object): sway lists it and sends an
    /// input event with change `added`.
    pub fn add_input(&self, device: Value) {
        let mut state = self.state.lock().unwrap();
        state.inputs.as_array_mut().unwrap().push(device.clone());
        if device["type"] == "keyboard" {
            state.keymap_changes += 1;
        }
        let event = json!({"change": "added", "input": device}).to_string();
        state.emit(INPUT_EVENT, "input", &event);
    }

    /// The commands sway got, each command of a command list on its own.
    pub fn single_commands(&self) -> Vec<String> {
        self.commands()
            .iter()
            .flat_map(|list| list.split("; ").map(String::from).collect::<Vec<_>>())
            .collect()
    }

    /// Wait until sway has got `command`, alone or in a command list, after
    /// the first `skip` messages. Returns whether it did within 10 s.
    pub fn wait_for_command(&self, skip: usize, command: &str) -> bool {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self
                .commands()
                .iter()
                .skip(skip)
                .any(|list| list.split("; ").any(|c| c == command))
            {
                return true;
            }
            thread::sleep(Duration::from_millis(50));
        }
        false
    }

    /// The first keyboard's layouts and the index of the active one.
    pub fn layouts(&self) -> (Vec<String>, usize) {
        let mut state = self.state.lock().unwrap();
        let kbd = state.keyboards().next().unwrap();
        let names = serde_json::from_value(kbd["xkb_layout_names"].clone()).unwrap();
        (
            names,
            kbd["xkb_active_layout_index"].as_u64().unwrap() as usize,
        )
    }

    /// Wait until the first keyboard is on layout `index` of `layouts`.
    pub fn wait_for_layout(&self, layouts: &[&str], index: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let (names, active) = self.layouts();
            if names == layouts && active == index {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "keyboard on {active} of {names:?}, expected {index} of {layouts:?}; sway got {:?}",
                self.commands()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until `n` clients have subscribed to sway's events.
    pub fn wait_for_subscribers(&self, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let have = self.state.lock().unwrap().subscribers.len();
            if have >= n {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "{have} clients subscribed to sway's events, expected {n}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until a client has asked for the tree.
    pub fn wait_for_get_tree(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.state.lock().unwrap().tree_requests == 0 {
            assert!(Instant::now() < deadline, "no client asked for the tree");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Wait until a client has asked for the outputs.
    pub fn wait_for_get_outputs(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.state.lock().unwrap().output_requests == 0 {
            assert!(Instant::now() < deadline, "no client asked for the outputs");
            thread::sleep(Duration::from_millis(50));
        }
    }

    pub fn commands(&self) -> Vec<String> {
        self.commands.lock().unwrap().clone()
    }

    /// Wait for a command starting with `prefix`, ignoring the first `skip`.
    pub fn wait_for(&self, skip: usize, prefix: &str) -> Option<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if let Some(cmd) = self
                .commands()
                .iter()
                .skip(skip)
                .find(|c| c.starts_with(prefix))
            {
                return Some(cmd.clone());
            }
            thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// Wait until the daemon has applied its settings at startup: it
    /// subscribes to sway's input events only after that.
    pub fn wait_for_startup(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !*self.subscribed.lock().unwrap() {
            assert!(
                Instant::now() < deadline,
                "daemon did not finish starting; sway got {:?}",
                self.commands()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}

fn serve(
    mut stream: UnixStream,
    recorded: Arc<Mutex<Vec<String>>>,
    subscribed: Arc<Mutex<bool>>,
    state: Arc<Mutex<State>>,
) {
    loop {
        let mut header = [0u8; 14];
        if stream.read_exact(&mut header).is_err() {
            return;
        }
        assert_eq!(&header[..6], MAGIC);
        let len = u32::from_ne_bytes(header[6..10].try_into().unwrap()) as usize;
        let kind = u32::from_ne_bytes(header[10..14].try_into().unwrap());
        let mut payload = vec![0u8; len];
        stream.read_exact(&mut payload).unwrap();
        let payload = String::from_utf8(payload).unwrap();
        // Replies are written with the state locked, so that a client never
        // gets the events a command caused before the command's reply
        // (which is what a fence relies on).
        let mut state = state.lock().unwrap();
        let reply = match kind {
            RUN_COMMAND => {
                recorded.lock().unwrap().push(payload.clone());
                state.run_fonts(&payload);
                let ok = state.run(&payload);
                if ok {
                    // One outcome for each command of the list.
                    let outcomes = vec![json!({"success": true}); command_count(&payload)];
                    Value::from(outcomes).to_string()
                } else {
                    r#"[{"success": false, "error": "keymap refused"}]"#.to_string()
                }
            }
            SUBSCRIBE => {
                let events: Vec<String> = serde_json::from_str(&payload).unwrap();
                if let Ok(events_stream) = stream.try_clone() {
                    state.subscribers.push((events_stream, events));
                }
                *subscribed.lock().unwrap() = true;
                r#"{"success": true}"#.to_string()
            }
            SEND_TICK => {
                if payload.starts_with(SWITCHER_FENCE) {
                    state.fenced_changes = state.keymap_changes;
                }
                let event = json!({"first": false, "payload": payload}).to_string();
                state.emit(TICK_EVENT, "tick", &event);
                r#"{"success": true}"#.to_string()
            }
            GET_TREE => {
                state.tree_requests += 1;
                "[]".to_string()
            }
            GET_INPUTS => state.inputs.to_string(),
            GET_OUTPUTS => {
                state.output_requests += 1;
                state.outputs.to_string()
            }
            GET_CONFIG => json!({ "config": state.config }).to_string(),
            GET_BAR_CONFIG => {
                state.bar_config_requests += 1;
                if payload.is_empty() {
                    let ids: Vec<&String> = state.bars.iter().map(|(id, _)| id).collect();
                    json!(ids).to_string()
                } else {
                    let bar = state.bars.iter().find(|(id, _)| *id == payload);
                    match bar {
                        Some((id, font)) => json!({"id": id, "mode": "dock", "font": font}),
                        None => json!({"success": false, "error": "No bar with that ID"}),
                    }
                    .to_string()
                }
            }
            GET_BINDING_STATE => json!({ "name": state.mode }).to_string(),
            _ => "[]".to_string(),
        };
        if stream.write_all(&message(kind, &reply)).is_err() {
            return;
        }
    }
}

/// How many commands a command list holds: they are separated by `;` or
/// `,` outside quotes.
fn command_count(list: &str) -> usize {
    let mut quote = None;
    let mut escaped = false;
    let mut count = 1;
    for c in list.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '"' | '\'' if quote == Some(c) => quote = None,
            '"' | '\'' if quote.is_none() => quote = Some(c),
            ';' | ',' if quote.is_none() => count += 1,
            _ => {}
        }
    }
    count
}

/// An IPC message: a reply, or an event to a subscribed client.
fn message(kind: u32, payload: &str) -> Vec<u8> {
    let mut msg = Vec::from(&MAGIC[..]);
    msg.extend_from_slice(&(payload.len() as u32).to_ne_bytes());
    msg.extend_from_slice(&kind.to_ne_bytes());
    msg.extend_from_slice(payload.as_bytes());
    msg
}

/// The daemon process, killed when dropped.
pub struct Daemon {
    child: Child,
    /// How the daemon was started, for a restart.
    command: Command,
    dir: PathBuf,
    /// The private D-Bus daemon standing in for IBus's bus and the session
    /// bus, if any.
    bus: Option<Child>,
    /// The resources the stand-in trawld was asked for, in order.
    trawl_calls: Arc<Mutex<Vec<String>>>,
    /// The Wayland display the daemon is told it runs on.
    wayland_display: String,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(bus) = &mut self.bus {
            let _ = bus.kill();
            let _ = bus.wait();
        }
        // The stand-in IBus programs exit once their directory is gone.
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// What trawld knows of the resource `regolith.experimental.ibus`.
#[derive(Default)]
pub enum Trawl {
    /// The resource isn't set: trawld answers with an empty value.
    #[default]
    Unset,
    /// The resource is set to this value.
    Value(&'static str),
    /// trawld answers with an error.
    Fails,
    /// No trawld runs on the session bus.
    Missing,
}

/// How the stand-in IBus is set up for a test.
#[derive(Default)]
pub struct Ibus {
    /// What trawld answers when the daemon asks for the resource.
    pub trawl: Trawl,
    /// Whether a Wayland panel the daemon didn't start already runs, as
    /// one an earlier version of the daemon left does.
    pub foreign_panel: bool,
    /// The arguments of an `ibus-daemon` the daemon didn't start that
    /// already serves the session, if any.
    pub foreign_daemon: Option<&'static str>,
}

impl Ibus {
    /// A user who opted in to IBus.
    pub fn opted_in() -> Ibus {
        Ibus {
            trawl: Trawl::Value("true"),
            ..Ibus::default()
        }
    }
}

/// The stand-in IBus programs. Each logs its start, with its arguments, to
/// `ibus.log`, and runs until it is stopped or the test's directory goes.
/// `ibus address` gives the private bus's address once `ibus-daemon` runs;
/// `ibus-daemon --replace` stops the one running first. A panel started
/// with `FOREIGN` set logs itself as a foreign panel.
const FAKE_IBUS: [(&str, &str); 4] = [
    (
        "ibus-daemon",
        "echo \"daemon $$ $*\" >>\"$D/ibus.log\"\n\
         case \" $* \" in *' --replace '*) [ -f \"$D/daemon.pid\" ] && kill \"$(cat \"$D/daemon.pid\")\" 2>/dev/null\n\
         for _ in $(seq 50); do [ -e \"$D/address\" ] || break; sleep 0.05; done;; esac\n\
         echo $$ >\"$D/daemon.pid\"; cp \"$D/bus-address\" \"$D/address\"\n\
         trap 'echo \"stopped $$\" >>\"$D/ibus.log\"; rm -f \"$D/address\"; exit 0' TERM\n",
    ),
    (
        "ibus",
        "[ \"$1\" = address ] || exit 1\ncat \"$D/address\" 2>/dev/null || echo '(null)'\nexit 0\n",
    ),
    (
        "ibus-ui-gtk3",
        "echo \"${FOREIGN:+foreign }panel $$ $*\" >>\"$D/ibus.log\"\n\
         trap 'echo \"stopped $$\" >>\"$D/ibus.log\"; exit 0' TERM\n",
    ),
    ("ibus-x11", "echo \"xim $$ $*\" >>\"$D/ibus.log\"\n"),
];

/// The system's XKB data.
const SYSTEM_XKB: &str = "/usr/share/X11/xkb";

/// Give the test's XKB root `root` the system's XKB data, except for the
/// rules descriptions (`rules/*.xml`): libxkbcommon reads the same
/// `XKB_CONFIG_ROOT` as the daemon, and compiles keymaps from it, while the
/// rules description stays the test's own, or none.
fn link_system_xkb(root: &Path) {
    let system = Path::new(SYSTEM_XKB);
    let Ok(entries) = fs::read_dir(system) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name != "rules" {
            let _ = std::os::unix::fs::symlink(entry.path(), root.join(&name));
        }
    }
    let Ok(rules) = fs::read_dir(system.join("rules")) else {
        return;
    };
    for entry in rules.flatten() {
        let path = entry.path();
        if path.extension().is_some_and(|e| e == "xml") {
            continue;
        }
        let _ = std::os::unix::fs::symlink(&path, root.join("rules").join(entry.file_name()));
    }
}

impl Daemon {
    /// Whether the daemon process is still running.
    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }

    /// Write `keyfile` as the user's GSettings and start the daemon on a
    /// fresh fake sway.
    pub fn start(name: &str, keyfile: &str) -> (FakeSway, Daemon) {
        Daemon::start_with_inputs(name, keyfile, INPUTS)
    }

    /// Like `start`, with sway reporting `inputs` (GET_INPUTS JSON).
    pub fn start_with_inputs(name: &str, keyfile: &str, inputs: &str) -> (FakeSway, Daemon) {
        Daemon::start_with_devices(name, keyfile, inputs, OUTPUTS)
    }

    /// Like `start`, with sway reporting `inputs` (GET_INPUTS JSON) and
    /// `outputs` (GET_OUTPUTS JSON).
    pub fn start_with_devices(
        name: &str,
        keyfile: &str,
        inputs: &str,
        outputs: &str,
    ) -> (FakeSway, Daemon) {
        Daemon::spawn(
            name,
            keyfile,
            inputs,
            outputs,
            "",
            None,
            None,
            Rules::default(),
        )
    }

    /// Like `start`, in a Wayland session with stand-in IBus programs in
    /// `PATH` and a private bus for them, so that the session's own IBus,
    /// if any, is left alone.
    pub fn start_with_ibus(name: &str, keyfile: &str, ibus: Ibus) -> (FakeSway, Daemon) {
        Daemon::spawn(
            name,
            keyfile,
            INPUTS,
            OUTPUTS,
            "",
            Some(ibus),
            None,
            Rules::default(),
        )
    }

    /// Like `start_with_inputs`, with the daemon on the session bus `bus`
    /// and `xkb_rules` as the system's XKB rules description (evdev.xml).
    pub fn start_on_bus(
        name: &str,
        keyfile: &str,
        inputs: &'static str,
        bus: &SessionBus,
        xkb_rules: &str,
    ) -> (FakeSway, Daemon) {
        let rules = Rules {
            daemon: Some(xkb_rules),
            sway: Some(xkb_rules),
        };
        Daemon::spawn(name, keyfile, inputs, OUTPUTS, "", None, Some(bus), rules)
    }

    /// Like `start_with_inputs`, with sway naming the keymaps' layouts after
    /// `sway_rules` while the daemon finds no rules description: it can't
    /// know the names sway reports in advance, as with the layouts
    /// libxkbcommon names unlike their description.
    pub fn start_with_unknown_names(
        name: &str,
        keyfile: &str,
        inputs: &str,
        sway_rules: &str,
    ) -> (FakeSway, Daemon) {
        let rules = Rules {
            daemon: None,
            sway: Some(sway_rules),
        };
        Daemon::spawn(name, keyfile, inputs, OUTPUTS, "", None, None, rules)
    }

    /// Like `start_with_inputs`, with sway reporting `config` as the text
    /// of its configuration file.
    pub fn start_with_config(
        name: &str,
        keyfile: &str,
        inputs: &str,
        config: &str,
    ) -> (FakeSway, Daemon) {
        Daemon::spawn(
            name,
            keyfile,
            inputs,
            OUTPUTS,
            config,
            None,
            None,
            Rules::default(),
        )
    }

    /// Like `start_with_config`, with sway reporting `bars` (id and font
    /// without `pango:`) as its bars and their configured fonts.
    pub fn start_with_bars(
        name: &str,
        keyfile: &str,
        config: &str,
        bars: &[(&str, &str)],
    ) -> (FakeSway, Daemon) {
        Daemon::spawn_with_bars(
            name,
            keyfile,
            INPUTS,
            OUTPUTS,
            config,
            bars,
            None,
            None,
            Rules::default(),
        )
    }

    // One argument per way a test can set the daemon up.
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        name: &str,
        keyfile: &str,
        inputs: &str,
        outputs: &str,
        config: &str,
        ibus: Option<Ibus>,
        session_bus: Option<&SessionBus>,
        rules: Rules,
    ) -> (FakeSway, Daemon) {
        Daemon::spawn_with_bars(
            name,
            keyfile,
            inputs,
            outputs,
            config,
            &[],
            ibus,
            session_bus,
            rules,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with_bars(
        name: &str,
        keyfile: &str,
        inputs: &str,
        outputs: &str,
        config: &str,
        bars: &[(&str, &str)],
        ibus: Option<Ibus>,
        session_bus: Option<&SessionBus>,
        rules: Rules,
    ) -> (FakeSway, Daemon) {
        let dir = std::env::temp_dir().join(format!("inputd-test-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let settings_dir = dir.join("config/glib-2.0/settings");
        fs::create_dir_all(&settings_dir).unwrap();
        fs::write(settings_dir.join("keyfile"), keyfile).unwrap();
        let rules_dir = dir.join("xkb/rules");
        fs::create_dir_all(&rules_dir).unwrap();
        if let Some(xml) = rules.daemon {
            fs::write(rules_dir.join("evdev.xml"), xml).unwrap();
        }
        link_system_xkb(&dir.join("xkb"));
        // Without a bus of their own, daemons get one that doesn't exist, so
        // tests run from a desktop session leave its bus names alone. With
        // stand-in IBus programs, their private bus is the session bus.
        let bus_address = session_bus.map_or_else(
            || format!("unix:path={}", dir.join("no-bus").display()),
            |b| b.address.clone(),
        );

        let socket = dir.join("sway.sock");
        let sway = FakeSway::start(&socket, inputs, outputs, config, rules.sway, bars);
        // The runtime directory is the test's own, and programs a test
        // installs in its `bin` come first.
        let runtime_dir = dir.join("runtime");
        fs::create_dir_all(&runtime_dir).unwrap();
        let mut path = vec![dir.join("bin")];
        path.extend(std::env::split_paths(
            &std::env::var_os("PATH").unwrap_or_default(),
        ));
        let mut command = Command::new(env!("CARGO_BIN_EXE_regolith-inputd"));
        command
            .env("SWAYSOCK", &socket)
            .env("XDG_RUNTIME_DIR", runtime_dir)
            .env("PATH", std::env::join_paths(path).unwrap())
            .env("DBUS_SESSION_BUS_ADDRESS", bus_address)
            .env("HOME", &dir)
            .env("XKB_CONFIG_ROOT", dir.join("xkb"))
            .env("GSETTINGS_BACKEND", "keyfile")
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("IBUS_COMPONENT_PATH", dir.join("ibus"))
            .env("RUST_LOG", "info")
            // The locale's layout is kept in every keymap: the C locale's
            // is us, whatever the session running the tests uses.
            .env("LANG", "C.UTF-8")
            .env_remove("LC_ALL")
            .env_remove("LC_MESSAGES")
            .env_remove("DISPLAY");
        let trawl_calls = Arc::new(Mutex::new(Vec::new()));
        let bus = match ibus {
            // Without a Wayland display the daemon starts no input method, so
            // tests run from a desktop session leave its IBus alone.
            None => {
                command.env_remove("WAYLAND_DISPLAY");
                None
            }
            Some(ibus) => Some(fake_ibus(&dir, name, ibus, &trawl_calls, &mut command)),
        };
        let child = command.spawn().unwrap();
        let daemon = Daemon {
            child,
            command,
            dir,
            bus,
            trawl_calls,
            wayland_display: test_display(name),
        };
        (sway, daemon)
    }

    /// Stop the daemon, as a crash does.
    pub fn stop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Start the stopped daemon again with the same environment, as systemd
    /// does when it fails within the same sway session.
    pub fn start_again(&mut self) {
        self.child = self.command.spawn().unwrap();
    }

    /// Write `keyfile` over the user's GSettings, as a raw write that
    /// bypasses GSettings' checks does.
    pub fn write_settings(&self, keyfile: &str) {
        let keyfile_path = self.dir.join("config/glib-2.0/settings/keyfile");
        let temporary = keyfile_path.with_extension("new");
        fs::write(&temporary, keyfile).unwrap();
        fs::rename(temporary, keyfile_path).unwrap();
    }

    /// The resources the daemon asked trawld for, in order.
    pub fn trawl_calls(&self) -> Vec<String> {
        self.trawl_calls.lock().unwrap().clone()
    }

    /// Wait until the daemon asked trawld for a resource.
    pub fn wait_for_trawl(&self) -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let calls = self.trawl_calls();
            if !calls.is_empty() {
                return calls;
            }
            assert!(Instant::now() < deadline, "the daemon did not ask trawld");
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// What the stand-in IBus programs logged, one line per event.
    pub fn ibus_log(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("ibus.log"))
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect()
    }

    /// The process IDs of the Wayland panels started so far, in order.
    pub fn panels_started(&self) -> Vec<u32> {
        self.ibus_log()
            .iter()
            .filter_map(|line| line.strip_prefix("panel "))
            .map(|rest| {
                assert!(
                    rest.ends_with(" --enable-wayland-im"),
                    "panel started without the Wayland input method: {rest}"
                );
                rest.split(' ').next().unwrap().parse().unwrap()
            })
            .collect()
    }

    /// The process IDs of the programs that were asked to stop, in order.
    pub fn stopped(&self) -> Vec<u32> {
        self.ibus_log()
            .iter()
            .filter_map(|line| line.strip_prefix("stopped "))
            .map(|pid| pid.parse().unwrap())
            .collect()
    }

    /// Start a Wayland panel on the daemon's display, as `ibus restart` or
    /// the user does, with `args`; returns its process ID once it runs.
    pub fn start_foreign_panel(&self, args: &[&str]) -> u32 {
        let mut panel = Command::new(self.dir.join("ibus-bin/ibus-ui-gtk3"))
            .args(args)
            .env("FOREIGN", "1")
            .env("WAYLAND_DISPLAY", &self.wayland_display)
            .spawn()
            .unwrap();
        let pid = panel.id();
        // Reaped once the daemon stops it.
        thread::spawn(move || panel.wait());
        let started = format!("foreign panel {pid}");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.ibus_log().iter().any(|l| l.starts_with(&started)) {
            assert!(Instant::now() < deadline, "the foreign panel did not start");
            thread::sleep(Duration::from_millis(20));
        }
        pid
    }

    /// Wait until `n` Wayland panels were started, and return their IDs.
    pub fn wait_for_panels(&self, n: usize) -> Vec<u32> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let panels = self.panels_started();
            if panels.len() >= n {
                return panels;
            }
            assert!(
                Instant::now() < deadline,
                "{} panels started, expected {n}; IBus log: {:?}",
                panels.len(),
                self.ibus_log()
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Install an IBus component description, as an input method package
    /// does. The daemon reads them when it applies a list with IBus sources.
    pub fn install_ibus_component(&self, name: &str, xml: &str) {
        let dir = self.dir.join("ibus");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(format!("{name}.xml")), xml).unwrap();
    }

    /// Install an executable script at `path` (relative to the test's own
    /// directory), as an input method package installs the command its
    /// component file names; returns its absolute path.
    pub fn install_script(&self, path: &str, script: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// Read a key the way `gsettings get` prints it.
    pub fn gsettings_get(&self, schema: &str, key: &str) -> String {
        let output = Command::new("gsettings")
            .args(["get", schema, key])
            .env("GSETTINGS_BACKEND", "keyfile")
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .output()
            .unwrap();
        assert!(output.status.success(), "gsettings get {schema} {key}");
        String::from_utf8(output.stdout).unwrap().trim().to_string()
    }

    /// Change a key the way a Settings panel does: through GSettings, here
    /// with the `gsettings` tool on the daemon's keyfile backend.
    pub fn gsettings_set(&self, schema: &str, key: &str, value: &str) {
        let status = Command::new("gsettings")
            .args(["set", schema, key, value])
            .env("GSETTINGS_BACKEND", "keyfile")
            .env("XDG_CONFIG_HOME", self.dir.join("config"))
            .status()
            .unwrap();
        assert!(status.success(), "gsettings set {schema} {key} {value}");
    }
}

/// Write the stand-in IBus programs into `dir`, start the private bus with a
/// stand-in trawld on it, and set up `command` to run the daemon with them.
/// Returns the bus process.
fn fake_ibus(
    dir: &Path,
    name: &str,
    ibus: Ibus,
    trawl_calls: &Arc<Mutex<Vec<String>>>,
    command: &mut Command,
) -> Child {
    use std::os::unix::fs::PermissionsExt;

    let bin = dir.join("ibus-bin");
    fs::create_dir_all(&bin).unwrap();
    let quoted = format!("'{}'", dir.display());
    // The stand-ins find the tools they use even when the daemon runs
    // without them in its PATH.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let tools = format!("'{}'", path.to_string_lossy());
    for (program, body) in FAKE_IBUS {
        let body = match program {
            "ibus" => body.to_string(),
            _ => format!("{body}while [ -d \"$D\" ]; do sleep 0.1; done\n"),
        };
        let path = bin.join(program);
        fs::write(
            &path,
            format!("#!/bin/sh\nD={quoted}\nPATH={tools}\n{body}"),
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
    let config = dir.join("bus.conf");
    fs::write(
        &config,
        format!(
            "<busconfig><type>session</type><listen>unix:path={}</listen>\
             <auth>EXTERNAL</auth><policy context=\"default\">\
             <allow send_destination=\"*\" eavesdrop=\"true\"/><allow eavesdrop=\"true\"/>\
             <allow own=\"*\"/></policy></busconfig>",
            dir.join("bus").display()
        ),
    )
    .unwrap();
    let mut bus = Command::new("dbus-daemon")
        .arg(format!("--config-file={}", config.display()))
        .args(["--nofork", "--print-address=1"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("dbus-daemon is needed to stand in for IBus's bus");
    let mut address = String::new();
    std::io::BufReader::new(bus.stdout.take().unwrap())
        .read_line(&mut address)
        .unwrap();
    let address = address.trim();
    fs::write(dir.join("bus-address"), address).unwrap();
    if !matches!(ibus.trawl, Trawl::Missing) {
        fake_trawld(address, ibus.trawl, trawl_calls.clone());
    }

    let mut dirs = vec![bin.clone()];
    dirs.extend(std::env::split_paths(&path));
    let wayland_display = test_display(name);
    if let Some(args) = ibus.foreign_daemon {
        let mut daemon = Command::new(bin.join("ibus-daemon"))
            .args(args.split_whitespace())
            .env("WAYLAND_DISPLAY", &wayland_display)
            .spawn()
            .unwrap();
        // Reaped once it is replaced.
        thread::spawn(move || daemon.wait());
        let deadline = Instant::now() + Duration::from_secs(10);
        while !dir.join("address").exists() {
            assert!(
                Instant::now() < deadline,
                "the foreign ibus-daemon did not start"
            );
            thread::sleep(Duration::from_millis(20));
        }
    }
    if ibus.foreign_panel {
        let mut panel = Command::new(bin.join("ibus-ui-gtk3"))
            .arg("--enable-wayland-im")
            .env("WAYLAND_DISPLAY", &wayland_display)
            .spawn()
            .unwrap();
        // Reaped once the daemon stops it.
        thread::spawn(move || panel.wait());
        let log = dir.join("ibus.log");
        let deadline = Instant::now() + Duration::from_secs(10);
        while !fs::read_to_string(&log).is_ok_and(|l| l.starts_with("panel ")) {
            assert!(Instant::now() < deadline, "the foreign panel did not start");
            thread::sleep(Duration::from_millis(20));
        }
    }
    command
        .env("PATH", std::env::join_paths(dirs).unwrap())
        // The private bus is the daemon's session bus too, so that a trawld
        // of the session running the tests can't answer.
        .env("DBUS_SESSION_BUS_ADDRESS", address)
        // No such display exists: the stand-ins don't need one, and the
        // daemon stops only panels on its own display.
        .env("WAYLAND_DISPLAY", wayland_display);
    bus
}

/// The Wayland display a test's daemon is told it runs on. No such display
/// exists: the stand-ins don't need one.
fn test_display(name: &str) -> String {
    format!("inputd-test-{}-{name}", std::process::id())
}

/// The part of trawld's D-Bus interface the daemon uses.
const TRAWL_INTERFACE: &str = r#"<node>
  <interface name="org.regolith.trawl1">
    <method name="GetResource">
      <arg name="key" type="s" direction="in"/>
      <arg name="value" type="s" direction="out"/>
    </method>
  </interface>
</node>"#;

/// Serve `org.regolith.Trawl` on the bus at `address` until the bus goes,
/// answering `GetResource` for `regolith.experimental.ibus` as `trawl` says
/// and any other resource as unset, as trawld does, and logging each
/// resource asked for to `calls`. Returns once the name is owned.
fn fake_trawld(address: &str, trawl: Trawl, calls: Arc<Mutex<Vec<String>>>) {
    use gio::{Cancellable, DBusCallFlags, DBusConnection, DBusConnectionFlags, DBusNodeInfo};
    use glib::ToVariant;

    let address = address.to_string();
    let (ready, started) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let context = glib::MainContext::new();
        context
            .with_thread_default(|| {
                let connection = DBusConnection::for_address_sync(
                    &address,
                    DBusConnectionFlags::AUTHENTICATION_CLIENT
                        | DBusConnectionFlags::MESSAGE_BUS_CONNECTION,
                    None,
                    Cancellable::NONE,
                )
                .expect("the stand-in trawld cannot connect to the bus");
                let node = DBusNodeInfo::for_xml(TRAWL_INTERFACE).unwrap();
                let interface = node.lookup_interface("org.regolith.trawl1").unwrap();
                connection
                    .register_object(
                        "/org/regolith/Trawl",
                        &interface,
                        move |_, _, _, _, method, parameters, invocation| {
                            let Some((key,)) = parameters.get::<(String,)>() else {
                                invocation.return_dbus_error(
                                    "org.freedesktop.DBus.Error.InvalidArgs",
                                    method,
                                );
                                return;
                            };
                            calls.lock().unwrap().push(key.clone());
                            let value = match &trawl {
                                _ if key != "regolith.experimental.ibus" => "",
                                Trawl::Value(value) => value,
                                Trawl::Fails => {
                                    invocation.return_dbus_error(
                                        "org.freedesktop.DBus.Error.Failed",
                                        "the resources cannot be read",
                                    );
                                    return;
                                }
                                _ => "",
                            };
                            invocation.return_value(Some(&(value,).to_variant()));
                        },
                        |_, _, _, _, _| unreachable!("trawld has no properties"),
                        |_, _, _, _, _, _| false,
                    )
                    .unwrap();
                // DBUS_NAME_FLAG_DO_NOT_QUEUE: the bus is the test's own.
                connection
                    .call_sync(
                        Some("org.freedesktop.DBus"),
                        "/org/freedesktop/DBus",
                        "org.freedesktop.DBus",
                        "RequestName",
                        Some(&("org.regolith.Trawl", 4u32).to_variant()),
                        None,
                        DBusCallFlags::NONE,
                        -1,
                        Cancellable::NONE,
                    )
                    .expect("the stand-in trawld cannot own its name");
                let main_loop = glib::MainLoop::new(Some(&context), false);
                let quit = main_loop.clone();
                connection.connect_closed(move |_, _, _| quit.quit());
                ready.send(()).unwrap();
                main_loop.run();
            })
            .unwrap();
    });
    started.recv().expect("the stand-in trawld did not start");
}

/// A private D-Bus session bus, stopped when dropped.
pub struct SessionBus {
    child: Child,
    pub address: String,
}

impl SessionBus {
    pub fn start() -> SessionBus {
        let mut child = Command::new("dbus-daemon")
            .args(["--session", "--nofork", "--nopidfile", "--print-address=1"])
            .stdout(Stdio::piped())
            .spawn()
            .expect("dbus-daemon runs");
        let mut address = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut address)
            .unwrap();
        assert!(!address.trim().is_empty(), "dbus-daemon printed no address");
        SessionBus {
            child,
            address: address.trim().to_string(),
        }
    }
}

impl Drop for SessionBus {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Whether the installed GSettings schema `schema` has `key`. Keys are added
/// over GNOME releases, so older distributions lack some of them.
pub fn schema_has_key(schema: &str, key: &str) -> bool {
    let output = Command::new("gsettings")
        .args(["list-keys", schema])
        .output()
        .unwrap();
    assert!(output.status.success(), "gsettings list-keys {schema}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .any(|k| k == key)
}

/// Change a key and return the first command sway gets afterwards that
/// starts with `prefix`.
pub fn change(
    sway: &FakeSway,
    daemon: &Daemon,
    (schema, key, value): (&str, &str, &str),
    prefix: &str,
) -> Option<String> {
    let seen = sway.commands().len();
    daemon.gsettings_set(schema, key, value);
    sway.wait_for(seen, prefix)
}
