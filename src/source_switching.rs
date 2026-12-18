//! GNOME's input-source switching rules for sway.
//!
//! One owner on the GLib main loop holds the switching state. sway's window,
//! workspace, input and tick events and the input-sources settings changes
//! reach it as messages through one channel and are processed in order. A
//! new engine list from IBus, which can change which sources count, what
//! they apply and how they are labelled, reaches it on the same loop.
//! Commands this module sends are fenced with a SEND_TICK: layout events seen
//! before the fence's tick are the daemon's own and are never taken for a
//! user's switch.
//!
//! The owner also answers the input-source service (see
//! [`crate::sources_service`]): its method calls join the same queue, and
//! after each message it announces a change of the listed sources or of the
//! current source, and keeps the `current` key on the current source's
//! position in the list. Others' writes to `current` are not followed.
//!
//! The owner of the handlers tells it about every sway the daemon reaches,
//! once the source list is applied there. Each starts afresh, as at a first
//! launch: nothing the module knew about an earlier sway (its windows, its
//! keyboards) is kept, and an earlier sway's events are left alone.

use crate::ibus_engines;
use crate::input_sources::{self, effective_sources, EffectiveSource};
use crate::sources_service::{self, Call, Entry};
use crate::sway::{self, Sway};
use crate::xkb_rules::XkbRules;
use gio::prelude::*;
use gio::{BusType, DBusConnection, DBusMethodInvocation, Settings};
use glib::thread_guard::ThreadGuard;
use glib::ToVariant;
use log::{debug, info, warn};
use serde::Deserialize;
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use swayipc::{
    Event, EventType, Fallible, InputChange, Node, NodeType, WindowChange, WorkspaceChange,
};

const FENCE: &str = "regolith-inputd:sources:";

/// sway's input event type, without the event bit.
const INPUT_EVENT: u32 = 21;

/// A source's identity: its type and id, as in the `sources` setting. The
/// list may repeat one; each occurrence is then an entry of its own,
/// selected by its layout index.
type Source = (String, String);

/// An input device as sway describes it. Decoded leniently: keyboards
/// without vendor/product ids (virtual keyboards, the wlroots X11/Wayland
/// backends' keyboards) are keyboards like any other.
#[derive(Deserialize)]
struct Device {
    identifier: String,
    #[serde(rename = "type")]
    input_type: String,
    #[serde(default)]
    xkb_layout_names: Vec<String>,
    xkb_active_layout_index: Option<i64>,
}

#[derive(Deserialize)]
struct DeviceEvent {
    change: InputChange,
    input: Device,
}

/// What the owner hears, in order. Events name the sway instance they come
/// from.
enum Msg {
    Sway(u64, Event),
    Input(u64, DeviceEvent),
    Setting(String),
    /// A call of the input-source service. It is answered on the thread
    /// that received it, which also runs the owner.
    Call(Call, ThreadGuard<DBusMethodInvocation>),
    /// A newly reached sway, with the source list applied.
    Connected(Arc<Sway>),
}

/// Tells the source switching rules about every sway the daemon reaches.
pub struct SourceSwitching(glib::Sender<Msg>);

impl SourceSwitching {
    /// Follow `sway`, whose source list was just applied, as at a first
    /// launch.
    pub(crate) fn follow(&self, sway: Arc<Sway>) {
        let _ = self.0.send(Msg::Connected(sway));
    }
}

struct Keyboard {
    /// The names of the keyboard's layouts, as sway reports them.
    names: Vec<String>,
    index: i64,
}

/// A keymap the daemon sent to sway.
struct Sent {
    /// Its `xkb_layout` and `xkb_variant` values.
    keymap: (String, String),
    /// Whether sway took every command.
    taken: bool,
    /// The layout names sway reports for it, read once the fence after it
    /// came back.
    names: Option<Vec<String>>,
}

/// Virtual keyboards (an input method's, a remote desktop's) keep the
/// keymap of the program driving them.
fn is_virtual(identifier: &str) -> bool {
    identifier.contains("virtual_keyboard")
}

struct Switcher {
    settings: Settings,
    /// The sway followed, if any.
    sway: Option<Arc<Sway>>,
    /// The owner's queue, which a new sway's events join.
    queue: glib::Sender<Msg>,
    /// The effective source list, with each source's position in `sources`.
    listed: Vec<EffectiveSource>,
    /// Their identities.
    sources: Vec<Source>,
    /// Listed sources that were chosen or made current, most recent first,
    /// once each. The never-chosen ones are not in it.
    recent: Vec<Source>,
    /// The layout index of the current entry.
    current: Option<usize>,
    per_window: bool,
    /// The layout index of each window's entry.
    windows: HashMap<i64, usize>,
    focused: Option<i64>,
    keyboards: HashMap<String, Keyboard>,
    fence_sent: u64,
    fence_seen: u64,
    rules: XkbRules,
    /// The locale's layout, kept in every keymap.
    locale: (String, String),
    /// The keymap last sent, until the list changes or something else
    /// changes the keyboards' keymap.
    sent: Option<Sent>,
    bus: Option<DBusConnection>,
    /// What the service last announced: the entries and the current one.
    published: (Vec<Entry>, Option<usize>),
    /// The current entry's position in `sources` and its source, as last
    /// announced. `current` is stored when either changes.
    published_current: Option<(u32, Source)>,
}

fn is_view(n: &Node) -> bool {
    matches!(n.node_type, NodeType::Con | NodeType::FloatingCon)
        && n.nodes.is_empty()
        && n.floating_nodes.is_empty()
        && (n.pid.is_some() || n.window.is_some() || n.app_id.is_some())
}

fn find_focused(n: &Node) -> Option<&Node> {
    if n.focused {
        return Some(n);
    }
    n.nodes
        .iter()
        .chain(n.floating_nodes.iter())
        .find_map(find_focused)
}

/// Whether an edit of the list from `old` to `new` put a source above the
/// first one, which stays listed. Removing the first source doesn't count:
/// the most recent source still listed takes over then.
fn put_on_top(old: &[Source], new: &[Source]) -> bool {
    match (old.first(), new.first()) {
        (Some(was), Some(is)) => was != is && new.contains(was),
        _ => false,
    }
}

fn has_views(n: &Node) -> bool {
    n.nodes
        .iter()
        .chain(n.floating_nodes.iter())
        .any(|c| is_view(c) || has_views(c))
}

impl Switcher {
    fn new(queue: glib::Sender<Msg>) -> Switcher {
        let settings = Settings::new("org.gnome.desktop.input-sources");
        let rules = XkbRules::load();
        let locale = input_sources::locale_layout(&rules);
        // The keys written for one message (`mru-sources`, `current`) are
        // applied together after it: a reader never sees one without the
        // other, and with a file backend no write lands between them.
        settings.delay();
        Switcher {
            settings,
            sway: None,
            queue,
            listed: Vec::new(),
            sources: Vec::new(),
            recent: Vec::new(),
            current: None,
            per_window: false,
            windows: HashMap::new(),
            focused: None,
            keyboards: HashMap::new(),
            fence_sent: 0,
            fence_seen: 0,
            rules,
            locale,
            sent: None,
            bus: None,
            published: (Vec::new(), None),
            published_current: None,
        }
    }

    /// Read the effective source list: the usable sources, with the keymap
    /// group and the index in it of each. Returns whether `sources` lists
    /// any source at all, usable or not.
    fn read_sources(&mut self) -> bool {
        let configured: Vec<Source> = self.settings.get("sources");
        let any = !configured.is_empty();
        self.listed = effective_sources(configured, &self.rules);
        self.sources = self.listed.iter().map(|e| e.source.clone()).collect();
        any
    }

    /// When sources are configured but none is usable, apply GNOME's
    /// default layout, as GNOME does.
    fn apply_default_layout(&mut self) {
        info!("No usable input source, applying the default layout");
        self.load_keymap(input_sources::DEFAULT_LAYOUT, "");
    }

    /// The names sway reports for the keymap of the group `group`, as the
    /// rules describe its layouts.
    fn group_names(&self, group: usize) -> Vec<String> {
        input_sources::group_layout_names(&self.listed, group, &self.locale, &self.rules)
    }

    /// Whether a keyboard with the layouts `names` has the keymap of the
    /// group `group`: sway names its layouts as the rules describe them, or
    /// sway took that keymap from the daemon and reports it under these
    /// names. libxkbcommon names some layouts unlike their description (the
    /// Sun type 6 variants, ru(ruintl_en)), and without a rules description
    /// no name is known in advance. `known` asks for names seen from sway:
    /// before the fence after the keymap comes back, every keyboard counts.
    fn has_keymap(&self, group: usize, names: &[String], known: bool) -> bool {
        if names == self.group_names(group) {
            return true;
        }
        let Some(sent) = &self.sent else {
            return false;
        };
        let seen = match &sent.names {
            Some(seen) => seen == names,
            None => !known,
        };
        sent.taken
            && seen
            && sent.keymap == input_sources::group_keymap(&self.listed, group, &self.locale)
    }

    /// Once every event the keymap's commands caused has come, read the
    /// names sway gives the keymap it took from a keyboard sway configures.
    /// Names for another number of layouts mean the keymap was replaced in
    /// the meantime (a reload): it is forgotten, and sent again.
    fn learn_sent_names(&mut self) {
        let Some(sent) = self.sent.as_ref() else {
            return;
        };
        if !sent.taken || sent.names.is_some() {
            return;
        }
        let mut keyboards: Vec<(&String, &Keyboard)> = self
            .keyboards
            .iter()
            .filter(|(id, _)| !is_virtual(id))
            .collect();
        keyboards.sort_by_key(|(id, _)| *id);
        let Some(names) = keyboards.first().map(|(_, k)| k.names.clone()) else {
            return;
        };
        if names.len() == sent.keymap.0.split(',').count() {
            if let Some(sent) = self.sent.as_mut() {
                sent.names = Some(names);
            }
        } else {
            self.sent = None;
        }
    }

    /// Send the keymap of `layouts` and `variants` to every keyboard. sway
    /// compiles every input command against the other stored field, so a
    /// new variant next to the old layouts (or new layouts next to the old
    /// variants) can be rejected. Clear the variants, then set the layouts,
    /// then their variants: each step is valid on its own. The values are
    /// quoted so that sway receives them intact; a keymap that can't be is
    /// not sent. Returns whether sway took every command.
    fn load_keymap(&mut self, layouts: &str, variants: &str) -> bool {
        let quoted = input_sources::sway_layout_argument(layouts)
            .and_then(|l| Ok((l, input_sources::sway_layout_argument(variants)?)));
        let (layouts_arg, variants_arg) = match quoted {
            Ok(args) => args,
            Err(e) => {
                warn!("Keymap {layouts:?} ({variants:?}) not sent: sway can't receive it, {e}");
                return false;
            }
        };
        let cmds = [
            String::from("input type:keyboard xkb_variant ''"),
            format!("input type:keyboard xkb_layout {layouts_arg}"),
            format!("input type:keyboard xkb_variant {variants_arg}"),
        ];
        let mut applied = true;
        let Some(c) = self.sway.as_ref() else {
            return false;
        };
        for cmd in cmds {
            info!("{cmd}");
            match c.run_command(&cmd) {
                Ok(outcomes) => {
                    for outcome in outcomes {
                        if let Err(e) = outcome {
                            warn!("{cmd}: {e}");
                            applied = false;
                        }
                    }
                }
                Err(e) => {
                    if !sway::is_gone(&e) {
                        warn!("{cmd}: {e}");
                    }
                    applied = false;
                }
            }
        }
        applied
    }

    /// The layout index of a source's first entry.
    fn index_of(&self, s: &Source) -> Option<usize> {
        self.sources.iter().position(|x| x == s)
    }

    /// Keep only the listed sources of `history`, once each, in order.
    fn set_recent(&mut self, history: Vec<Source>) {
        let mut recent: Vec<Source> = Vec::new();
        for s in history {
            if self.sources.contains(&s) && !recent.contains(&s) {
                recent.push(s);
            }
        }
        self.recent = recent;
    }

    /// The value `mru-sources` gets: every listed source once, the most
    /// recently chosen first, then the never-chosen ones in list order.
    fn history(&self) -> Vec<Source> {
        let mut h = self.recent.clone();
        for s in &self.sources {
            if !h.contains(s) {
                h.push(s.clone());
            }
        }
        h
    }

    fn startup(&mut self) {
        let configured = self.read_sources();
        self.per_window = self.settings.boolean("per-window");
        let saved: Vec<Source> = self.settings.get::<Vec<Source>>("mru-sources");
        self.set_recent(saved);
        self.refresh_keyboards();
        self.focused = self.query_focused();
        let first = match self.recent.first() {
            Some(s) => self.index_of(s),
            None => (!self.sources.is_empty()).then_some(0),
        };
        if let Some(first) = first {
            info!("Starting on input source {:?}", self.sources[first]);
            self.activate(first, false);
        } else if configured {
            self.apply_default_layout();
        }
    }

    /// Follow a sway that was just reached, forgetting the earlier one.
    fn connected(&mut self, sway: Arc<Sway>) {
        self.sway = None;
        self.current = None;
        self.windows.clear();
        self.focused = None;
        self.keyboards.clear();
        self.fence_sent = 0;
        self.fence_seen = 0;
        // The new sway has none of the keymaps sent to the earlier one.
        self.sent = None;
        // Subscribe before reading the initial state, so no event is missed.
        let generation = sway.generation();
        let queue = self.queue.clone();
        let followed = sway.follow(&subscription(), move |kind, payload| {
            match decode(generation, (kind, payload)) {
                Ok(msg) => queue.send(msg).is_ok(),
                // A message that doesn't decode was still read whole: skip
                // it, the stream stays in step.
                Err(e) => {
                    debug!("{e}");
                    true
                }
            }
        });
        if let Err(e) = followed {
            // The owner of the handlers looks for sway again.
            return debug!("Not following input sources: {e}");
        }
        self.sway = Some(sway);
        self.startup();
    }

    /// Whether events of sway instance `generation` are followed.
    fn follows(&self, generation: u64) -> bool {
        self.sway
            .as_ref()
            .is_some_and(|sway| sway.generation() == generation)
    }

    fn query_focused(&mut self) -> Option<i64> {
        let tree = self.sway.as_ref()?.get_tree().ok()?;
        let n = find_focused(&tree)?;
        if is_view(n) {
            Some(n.id)
        } else {
            None
        }
    }

    fn refresh_keyboards(&mut self) {
        let inputs = match self.sway.as_ref().ok_or_else(sway::gone) {
            Ok(sway) => sway.get_inputs_json(),
            Err(e) => Err(e),
        };
        let inputs = match inputs {
            Ok(i) => i,
            Err(e) => {
                if !sway::is_gone(&e) {
                    warn!("{e}");
                }
                return;
            }
        };
        self.keyboards.clear();
        let devices = inputs
            .into_iter()
            .filter_map(|i| serde_json::from_value::<Device>(i).ok());
        for i in devices.filter(|i| i.input_type == "keyboard") {
            self.keyboards.insert(
                i.identifier,
                Keyboard {
                    names: i.xkb_layout_names,
                    index: i.xkb_active_layout_index.unwrap_or(0),
                },
            );
        }
    }

    fn fenced(&self) -> bool {
        self.fence_seen < self.fence_sent
    }

    fn send_fence(&mut self) {
        self.fence_sent += 1;
        let payload = format!("{FENCE}{}", self.fence_sent);
        if let Some(c) = self.sway.as_ref() {
            if c.send_tick(&payload).is_err() {
                // No tick support (or no sway): nothing will clear it.
                self.fence_seen = self.fence_sent;
            }
        } else {
            self.fence_seen = self.fence_sent;
        }
    }

    /// Put every keyboard on the entry at `index` of the source list. When
    /// sway doesn't have the entry's group's keymap it is loaded first,
    /// then the entry's index in the group is locked.
    fn switch_all(&mut self, index: usize) {
        let Some(entry) = self.listed.get(index).cloned() else {
            return;
        };
        let group = entry.group;
        let keymap = input_sources::group_keymap(&self.listed, group, &self.locale);
        let mut changed = false;
        let has = self
            .keyboards
            .values()
            .any(|k| self.has_keymap(group, &k.names, false));
        // A keymap sway refused, or took without its fence coming back yet,
        // isn't sent again until the list or the keyboards' keymap changes
        // otherwise: sending it on every re-assertion would never end.
        let sent_already = self
            .sent
            .as_ref()
            .is_some_and(|s| s.keymap == keymap && (!s.taken || s.names.is_none()));
        if !has && !sent_already {
            let taken = self.load_keymap(&keymap.0, &keymap.1);
            self.sent = Some(Sent {
                keymap,
                taken,
                names: None,
            });
            // sway keeps the active index when the keymap it gets is the
            // one it has, so the index is unknown and is locked below
            // whatever it is.
            for keyboard in self.keyboards.values_mut() {
                keyboard.index = -1;
            }
            // The fence also marks the keymap's own events.
            changed = true;
        }
        let group_index = entry.group_index as i64;
        let needed = self
            .keyboards
            .values()
            .any(|k| self.has_keymap(group, &k.names, false) && k.index != group_index);
        if needed {
            let cmd = format!("input type:keyboard xkb_switch_layout {group_index}");
            debug!("{cmd}");
            if let Some(c) = self.sway.as_ref() {
                match c.run_command(&cmd) {
                    Err(e) if !sway::is_gone(&e) => warn!("{e}"),
                    _ => (),
                }
            }
            changed = true;
        }
        if changed {
            self.send_fence();
        }
    }

    /// Make the entry at layout index `index` the current one. Its source
    /// becomes the most recent, even when another entry of it was current.
    fn activate(&mut self, index: usize, interactive: bool) {
        let Some(s) = self.sources.get(index).cloned() else {
            return;
        };
        self.current = Some(index);
        self.recent.retain(|x| x != &s);
        self.recent.insert(0, s);
        if interactive {
            let v = self.history().to_variant();
            if let Err(e) = self.settings.set_value("mru-sources", &v) {
                warn!("{e}");
            }
        }
        if self.per_window {
            if let Some(w) = self.focused {
                self.windows.insert(w, index);
            }
        }
        self.switch_all(index);
    }

    /// The layout index of the entry a window had, or the first entry.
    fn window_source(&self, id: i64) -> Option<usize> {
        match self.windows.get(&id) {
            Some(&i) => Some(i),
            None => (!self.sources.is_empty()).then_some(0),
        }
    }

    fn reassert(&mut self) {
        if let Some(i) = self.current {
            self.switch_all(i);
        }
    }

    /// Follow an edit of the source list. As in GNOME Shell, the current
    /// entry and the windows' entries follow their source to its first
    /// entry in the new list; a window whose source is gone gets the first
    /// entry when it is focused again.
    ///
    /// One exception: a source put above the first one, as Settings' "Move
    /// up" does, becomes the current source and the most recent one. It is
    /// how a user makes a source the default there, sway starts on the
    /// first layout, and Settings records the old first source as the most
    /// recent the first time the list is edited. It applies to edits of the
    /// list only (`edited`): when IBus reports its engines, a source that
    /// becomes usable at the top doesn't replace the current one.
    fn sources_changed(&mut self, edited: bool) {
        let old = std::mem::take(&mut self.sources);
        let current = self.current.take().and_then(|i| old.get(i).cloned());
        let configured = self.read_sources();
        // A keymap sway refused may be fine next to the new list's.
        if self.sent.as_ref().is_some_and(|s| !s.taken) {
            self.sent = None;
        }
        let windows = std::mem::take(&mut self.windows);
        for (w, i) in windows {
            if let Some(i) = old.get(i).and_then(|s| self.index_of(s)) {
                self.windows.insert(w, i);
            }
        }
        let history = std::mem::take(&mut self.recent);
        self.set_recent(history);
        if edited && put_on_top(&old, &self.sources) {
            info!("{:?} was put first, making it current", self.sources[0]);
            self.activate(0, true);
            self.send_fence();
            return;
        }
        let keep = current.and_then(|s| self.index_of(&s));
        let fallback = || match self.recent.first() {
            Some(s) => self.index_of(s),
            None => (!self.sources.is_empty()).then_some(0),
        };
        if let Some(i) = keep.or_else(fallback) {
            self.activate(i, false);
        } else if configured {
            self.apply_default_layout();
        }
        // The keymap event (or the fence) re-asserts once sway has the new list.
        self.send_fence();
    }

    /// IBus reported a new engine list: follow it when it changes which
    /// sources count, the layout an engine's source applies (and with it
    /// the keymap of its group) or the label it is listed with.
    fn engine_list_changed(&mut self) {
        let configured: Vec<Source> = self.settings.get("sources");
        if effective_sources(configured, &self.rules) != self.listed {
            self.sources_changed(false);
        }
    }

    fn per_window_changed(&mut self) {
        self.per_window = self.settings.boolean("per-window");
        self.windows.clear();
    }

    /// Announce a change of the listed entries or of the current source.
    /// When the current entry's position or its source changes, `current`
    /// follows it.
    fn publish(&mut self) {
        let current = self.current;
        let active = current.map(|i| (self.listed[i].position, self.sources[i].clone()));
        if active != self.published_current {
            if let Some((position, _)) = &active {
                self.store_position(*position);
            }
            self.published_current = active;
        }
        let view = (sources_service::entries(&self.listed, &self.rules), current);
        if view != self.published {
            self.published = view;
            if let Some(bus) = self.bus.as_ref() {
                sources_service::emit_changed(bus);
            }
        }
    }

    /// Store the current source's position in `current`, unless it is there.
    fn store_position(&self, position: u32) {
        if self.settings.uint("current") == position {
            return;
        }
        debug!("current = {position}");
        if let Err(e) = self.settings.set_uint("current", position) {
            warn!("{e}");
        }
    }

    /// Answer a call of the service. An activation that switched is
    /// returned, to be answered once the settings it changed are stored.
    fn on_call(
        &mut self,
        call: Call,
        invocation: DBusMethodInvocation,
    ) -> Option<DBusMethodInvocation> {
        match call {
            Call::GetInputSources => {
                let (entries, current) = &self.published;
                let reply = sources_service::input_sources_reply(entries, *current);
                invocation.return_value(Some(&reply));
            }
            Call::Activate(position) => {
                let Some(i) = self.listed.iter().position(|e| e.position == position) else {
                    sources_service::refuse_index(invocation, position);
                    return None;
                };
                if self.current == Some(i) {
                    invocation.return_value(None);
                    return None;
                }
                info!("Activating {:?} at {position}", self.sources[i]);
                self.activate(i, true);
                return Some(invocation);
            }
            Call::ActivateProperty => sources_service::refuse_property(invocation),
        }
        None
    }

    fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Window(w) => match w.change {
                WindowChange::Focus => {
                    self.focused = Some(w.container.id);
                    if self.per_window {
                        if let Some(i) = self.window_source(w.container.id) {
                            self.activate(i, false);
                        }
                    }
                }
                WindowChange::Close => {
                    self.windows.remove(&w.container.id);
                    if self.focused == Some(w.container.id) {
                        self.focused = None;
                    }
                }
                _ => {}
            },
            Event::Workspace(ws) => {
                if ws.change == WorkspaceChange::Focus {
                    if let Some(cur) = ws.current.as_ref() {
                        if !has_views(cur) {
                            self.focused = None;
                        }
                    }
                }
            }
            Event::Tick(t) => {
                if let Some(n) = t.payload.strip_prefix(FENCE) {
                    if let Ok(n) = n.parse::<u64>() {
                        self.fence_seen = self.fence_seen.max(n);
                        if !self.fenced() {
                            self.learn_sent_names();
                            self.reassert();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn on_input(&mut self, ie: DeviceEvent) {
        if ie.input.input_type != "keyboard" {
            return;
        }
        let id = ie.input.identifier;
        let names = ie.input.xkb_layout_names;
        let index = ie.input.xkb_active_layout_index.unwrap_or(0);
        match ie.change {
            InputChange::Removed => {
                self.keyboards.remove(&id);
            }
            InputChange::Added | InputChange::XkbKeymap => {
                // Hotplug or a new keymap: sway may have reset layouts. While
                // a fence is out, its tick comes after this event (sway sends
                // events in order) and re-asserts then: a keymap the daemon
                // sent itself needs no fence of its own. Otherwise someone
                // else changed the keymap: the one sent may be gone.
                if !self.fenced() {
                    if !is_virtual(&id) {
                        self.sent = None;
                    }
                    self.send_fence();
                }
                self.keyboards.insert(id, Keyboard { names, index });
            }
            InputChange::XkbLayout => {
                self.keyboards.insert(
                    id,
                    Keyboard {
                        names: names.clone(),
                        index,
                    },
                );
                if self.fenced() {
                    return;
                }
                // A user's switch is an index in the keymap the daemon
                // loaded for the current source's group. A keymap it didn't
                // apply, and the locale layout's slot in one it did, are no
                // source's.
                let Some(group) = self.current.map(|i| self.listed[i].group) else {
                    return;
                };
                if !self.has_keymap(group, &names, true) {
                    return;
                }
                let members = &input_sources::groups(&self.listed)[group];
                let Some(&source) = members.get(index as usize) else {
                    return;
                };
                if self.current != Some(source) {
                    let s = self.sources[source].clone();
                    info!("User switched to {s:?} at layout {index}");
                    self.activate(source, true);
                }
            }
            _ => {}
        }
    }
}

/// The events the switcher follows. The stream is read by hand rather than
/// through swayipc's `EventStream`, whose typed input events require
/// vendor/product ids.
fn subscription() -> String {
    let events = [
        EventType::Window,
        EventType::Workspace,
        EventType::Input,
        EventType::Tick,
    ];
    serde_json::to_string(&events).unwrap_or_default()
}

fn decode(generation: u64, (kind, payload): (u32, Vec<u8>)) -> Fallible<Msg> {
    if kind & 0x7fff_ffff == INPUT_EVENT {
        Ok(Msg::Input(generation, serde_json::from_slice(&payload)?))
    } else {
        Ok(Msg::Sway(generation, Event::decode((kind, payload))?))
    }
}

/// Start following GNOME's input-source rules, on each sway the returned
/// handle is told about. Must run on the thread that runs the default GLib
/// main loop.
pub fn start() -> SourceSwitching {
    let (tx, rx) = glib::MainContext::channel::<Msg>(glib::PRIORITY_DEFAULT);
    let sw = Rc::new(RefCell::new(Switcher::new(tx.clone())));
    let switching = SourceSwitching(tx.clone());

    // The input-source service's method calls join the queue as well.
    match gio::bus_get_sync(BusType::Session, gio::Cancellable::NONE) {
        Ok(bus) => {
            let call_tx = Mutex::new(tx.clone());
            let exported = sources_service::export(&bus, move |call, invocation| {
                let msg = Msg::Call(call, ThreadGuard::new(invocation));
                let _ = call_tx.lock().map(|tx| tx.send(msg));
            });
            match exported {
                Ok(()) => sw.borrow_mut().bus = Some(bus),
                Err(e) => warn!("Input-source service not published: {e}"),
            }
        }
        Err(e) => warn!("No session bus, input-source service not published: {e}"),
    }

    // Settings changes join the same queue. The owner's own mru-sources write
    // emits "changed" too; only the keys it follows are queued.
    sw.borrow().settings.connect_changed(None, move |_, key| {
        if key == "sources" || key == "per-window" {
            let _ = tx.send(Msg::Setting(key.to_string()));
        }
    });

    // Watch before the source list is first read, so that no engine list
    // IBus reports after that read is missed.
    let owner = sw.clone();
    ibus_engines::watch().attach(None, move |()| {
        let mut s = owner.borrow_mut();
        s.engine_list_changed();
        s.publish();
        s.settings.apply();
        glib::Continue(true)
    });

    let owner = sw;
    rx.attach(None, move |msg| {
        let mut s = owner.borrow_mut();
        let mut activated = None;
        match msg {
            Msg::Sway(generation, ev) if s.follows(generation) => s.on_event(ev),
            Msg::Input(generation, ev) if s.follows(generation) => s.on_input(ev),
            // An earlier sway's.
            Msg::Sway(..) | Msg::Input(..) => (),
            Msg::Setting(key) if key == "sources" => s.sources_changed(true),
            Msg::Setting(_) => s.per_window_changed(),
            Msg::Call(call, invocation) => activated = s.on_call(call, invocation.into_inner()),
            Msg::Connected(sway) => s.connected(sway),
        }
        s.publish();
        s.settings.apply();
        if let Some(invocation) = activated {
            // The caller finds the new source stored when the call returns.
            Settings::sync();
            invocation.return_value(None);
        }
        glib::Continue(true)
    });
    switching
}

#[cfg(test)]
mod tests {
    use super::{put_on_top, Source};

    fn list(ids: &[&str]) -> Vec<Source> {
        ids.iter()
            .map(|id| ("xkb".to_string(), id.to_string()))
            .collect()
    }

    #[test]
    fn a_source_moved_or_added_above_the_first_is_put_on_top() {
        assert!(put_on_top(&list(&["us", "es"]), &list(&["es", "us"])));
        assert!(put_on_top(
            &list(&["us", "es", "de"]),
            &list(&["de", "us", "es"])
        ));
        assert!(put_on_top(&list(&["us"]), &list(&["ru", "us"])));
    }

    #[test]
    fn other_edits_leave_the_first_source_alone() {
        // Added below, moved below the first, or reordered below it.
        assert!(!put_on_top(&list(&["us"]), &list(&["us", "es"])));
        assert!(!put_on_top(
            &list(&["us", "es", "de"]),
            &list(&["us", "de", "es"])
        ));
        // The first source removed: the most recent one takes over.
        assert!(!put_on_top(&list(&["us", "es"]), &list(&["es"])));
        assert!(!put_on_top(&list(&["us", "es"]), &list(&["de", "es"])));
        // From or to an empty list.
        assert!(!put_on_top(&list(&[]), &list(&["es", "us"])));
        assert!(!put_on_top(&list(&["us"]), &list(&[])));
    }
}
