mod a11y;
mod cursor;
mod ibus_engines;
mod input_method;
mod input_sources;
mod ipc;
mod keyboard;
mod mouse;
mod quoting;
mod shell;
mod shortcuts;
pub mod source_switching;
mod sources_service;
mod sway_state;
mod text_scaling;
mod touchpad;
mod touchscreen;
mod trackball;
mod traits;
mod utils;
/// Public for the integration tests' stand-in sway, which names keymaps
/// from the same rules descriptions.
#[doc(hidden)]
pub mod xkb_rules;

use a11y::A11yKeyboardHandler;
use cursor::CursorHandler;
use gio::traits::SettingsExt;
use glib::Variant;
use input_sources::InputSourcesHandler;
use keyboard::KeyboardHandler;
use log::{debug, error, info, warn};
use mouse::MouseHandler;
use serde::Deserialize;
use shortcuts::ShortcutsHandler;
use std::collections::BTreeSet;
use std::error::Error;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::Duration;
use sway_state::{Change, SwayState};
use swayipc::Connection as SwayConnection;
use text_scaling::TextScalingHandler;
use touchpad::TouchpadHandler;
use touchscreen::TouchscreenHandler;
use trackball::TrackballHandler;
use traits::InputHandler;
use utils::{InputEvent, SwayEvent};

/// How many times the owner tries to make a change in sway before it gives
/// up and exits, so that systemd starts the daemon again and it applies
/// GSettings from scratch.
const APPLY_ATTEMPTS: u32 = 3;

/// How long the owner waits before trying a failed change again, times the
/// number of attempts so far.
const APPLY_RETRY_DELAY: Duration = Duration::from_millis(200);

type Handlers = Vec<Box<dyn InputHandler + Send>>;

/// What the owner of the handlers is told, in the order it happened.
pub(crate) enum Message {
    /// A key of the schema of handler `handler_index` changed in GSettings.
    GSettingsChanged { handler_index: usize, key: String },
    /// IBus reported a new engine list, which handler `handler_index`
    /// follows.
    EngineListChanged { handler_index: usize },
    /// sway sent an input event.
    SwayInput(InputEvent),
    /// Outputs were connected, disconnected or changed.
    OutputsChanged,
    /// sway loaded its configuration again: its workspace "reload" event.
    SwayReloaded,
    /// The Regolith sway config was loaded: its `reload_done` tick.
    ReloadDone,
    /// One of the owner's own ticks came back from sway.
    OwnTick(OwnTick),
}

/// The ticks the owner sends to sway, and reads back among sway's events.
#[derive(Debug, PartialEq)]
pub(crate) enum OwnTick {
    /// The end of a batch: sway sent every event before it that it sent
    /// before it read the tick.
    Fence(u64),
    /// On a sway without request ids, the input events between these two
    /// are the owner's own changes.
    OwnChangesBegin,
    OwnChangesEnd,
}

impl OwnTick {
    /// The prefix of the owner's tick payloads. The process id keeps a
    /// daemon that is being replaced from reading its successor's ticks.
    fn prefix() -> String {
        format!("regolith-inputd:mirror:{}:", std::process::id())
    }

    fn payload(&self) -> String {
        let prefix = Self::prefix();
        match self {
            OwnTick::Fence(fence) => format!("{prefix}fence:{fence}"),
            OwnTick::OwnChangesBegin => format!("{prefix}own:begin"),
            OwnTick::OwnChangesEnd => format!("{prefix}own:end"),
        }
    }

    fn parse(payload: &str) -> Option<OwnTick> {
        match payload.strip_prefix(&Self::prefix())? {
            "own:begin" => Some(OwnTick::OwnChangesBegin),
            "own:end" => Some(OwnTick::OwnChangesEnd),
            rest => Some(OwnTick::Fence(rest.strip_prefix("fence:")?.parse().ok()?)),
        }
    }
}

// Structs
pub struct SettingsManager {
    handlers: Handlers,
    touchscreens: Option<Arc<TouchscreenHandler>>,
    attribution: Attribution,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
enum SwayReloadStatus {
    #[serde(rename = "reload_pending")]
    ReloadPending,
    #[serde(rename = "reload_done")]
    ReloadDone,
}

#[derive(Deserialize, Debug)]
struct SwayReloadTick {
    status: SwayReloadStatus,
}

/// How the owner tells the input events its own changes cause from the
/// others.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Attribution {
    /// sway puts the request id of the daemon's commands on the events they
    /// cause (Regolith's sway).
    RequestIds,
    /// sway has no request ids. The owner sends a tick before and after its
    /// own changes, and takes the events between the two for its own. A
    /// change the user makes in sway while the owner applies GSettings,
    /// within those few milliseconds, is taken for the owner's too: sway
    /// keeps it, but it is not mirrored.
    OwnChangeTicks,
}

/// The input changes others made in sway since the owner sent fence
/// `fence`. sway sends its events in the order it makes the changes, and
/// sends all the events of one command, one reload or one device plug-in
/// before it reads anything else. A tick the owner sends once it has seen
/// the first event therefore comes back after all the others.
struct Batch {
    fence: u64,
    /// sway loaded its configuration again: the changes are the reload's.
    reload: bool,
    /// Devices plugged in meanwhile. What sway configures on them, from the
    /// settings it keeps for their type, is nobody's change.
    added: SwayState,
    /// GSettings keys applied to sway meanwhile, by handler. GSettings wins
    /// for those, whether sway took the change or not.
    applied: BTreeSet<(usize, String)>,
}

/// The single owner of the handlers. GSettings and sway only send it
/// messages, which it handles one at a time, so applying GSettings to sway
/// and mirroring sway to GSettings never overlap.
///
/// The owner follows sway's input devices through sway's input events,
/// each of which describes the device as it was when sway sent it. The
/// events its own changes cause carry its request id, or on a sway without
/// request ids come between two ticks of its own; they move both what sway
/// has and what GSettings agrees with. The others are someone else's: the
/// owner mirrors what they changed once a fence shows it has all of them,
/// unless sway reloaded in the meantime, in which case it applies GSettings
/// over the reload's resets. No timer decides anything.
struct Owner {
    handlers: Handlers,
    /// Touchscreens are mapped one by one, from settings of their own.
    touchscreens: Option<Arc<TouchscreenHandler>>,
    /// The connection the owner sends its ticks on.
    sway: ipc::Connection,
    attribution: Attribution,
    /// The device types whose settings are mirrored to GSettings.
    mirrored_types: BTreeSet<String>,
    /// sway's devices, as the input events read so far describe them.
    latest: SwayState,
    /// The state GSettings agrees with: `latest` without the changes others
    /// made that the owner hasn't handled yet. Outside a batch, the two are
    /// the same.
    known: SwayState,
    batch: Option<Batch>,
    fences_sent: u64,
    /// On a sway without request ids: whether the events read now come
    /// between the ticks around the owner's own changes.
    in_own_changes: bool,
    /// GSettings values the owner wrote when mirroring sway, by handler and
    /// key, until their change notification comes back.
    echoes: Vec<(usize, String, Variant)>,
    /// The owner applied GSettings after sway's last reload, so the reload's
    /// `reload_done` tick needs nothing more.
    reapplied_after_reload: bool,
}

impl Owner {
    fn run(mut self, messages: Receiver<Message>) {
        for message in messages {
            match message {
                Message::GSettingsChanged { handler_index, key } => {
                    self.apply_gsettings_change(handler_index, &key)
                }
                Message::EngineListChanged { handler_index } => self
                    .own_changes("follow IBus's engine list", |owner| {
                        owner.handlers[handler_index].engine_list_changed()
                    }),
                Message::SwayInput(event) => self.input_event(event),
                Message::OutputsChanged => self.own_changes("remap touchscreens", |owner| {
                    owner
                        .touchscreens
                        .as_ref()
                        .map_or(Ok(()), |t| t.outputs_changed())
                }),
                Message::SwayReloaded => self.open_batch().reload = true,
                Message::ReloadDone => self.reload_done(),
                Message::OwnTick(OwnTick::Fence(fence)) => self.fence_returned(fence),
                Message::OwnTick(OwnTick::OwnChangesBegin) => self.in_own_changes = true,
                Message::OwnTick(OwnTick::OwnChangesEnd) => self.in_own_changes = false,
            }
        }
    }

    /// Run `action`, trying again after a failure. If it fails
    /// [`APPLY_ATTEMPTS`] times, exit: systemd then starts the daemon
    /// again, which applies GSettings from scratch. Carrying on would take
    /// a state of sway that GSettings never made for the one it agrees
    /// with.
    fn retry_or_exit<T>(
        &mut self,
        what: &str,
        mut action: impl FnMut(&mut Self) -> Result<T, Box<dyn Error>>,
    ) -> T {
        let mut attempt = 1;
        loop {
            match action(self) {
                Ok(done) => return done,
                Err(e) if attempt < APPLY_ATTEMPTS => {
                    warn!("Failed to {what} (attempt {attempt} of {APPLY_ATTEMPTS}): {e}");
                    thread::sleep(APPLY_RETRY_DELAY * attempt);
                    attempt += 1;
                }
                Err(e) => {
                    error!("Failed to {what} {APPLY_ATTEMPTS} times: {e}. Exiting, to start again from GSettings");
                    std::process::exit(1);
                }
            }
        }
    }

    fn send_tick(&mut self, tick: OwnTick) {
        let payload = tick.payload();
        self.retry_or_exit("send a tick to sway", |owner| {
            Ok(owner.sway.send_tick(&payload)?)
        });
    }

    /// Make changes in sway with `apply`, as the owner's own: the events
    /// they cause are not mirrored.
    fn own_changes(
        &mut self,
        what: &str,
        mut apply: impl FnMut(&mut Self) -> Result<(), Box<dyn Error>>,
    ) {
        let marked = self.attribution == Attribution::OwnChangeTicks;
        if marked {
            self.send_tick(OwnTick::OwnChangesBegin);
        }
        self.retry_or_exit(what, |owner| apply(owner));
        if marked {
            self.send_tick(OwnTick::OwnChangesEnd);
        }
    }

    /// Apply a change GSettings reports to sway. Mirroring sway's changes
    /// to GSettings is [`Owner::mirror_sway_changes`]; this only applies.
    fn apply_gsettings_change(&mut self, handler_index: usize, key: &str) {
        if self.is_echo(handler_index, key) {
            debug!("{key} has the value mirrored from sway: not applied back");
            return;
        }
        if let Some(batch) = &mut self.batch {
            // A Settings change wins over a change others made in sway that
            // hasn't been mirrored yet, also if sway doesn't take it.
            batch.applied.insert((handler_index, key.to_string()));
        }
        self.own_changes(&format!("apply {key} to sway"), |owner| {
            owner.handlers[handler_index].apply_changes(key)
        });
    }

    /// Whether the change notification for `key` is the owner's own write
    /// coming back: sway has the value already.
    fn is_echo(&mut self, handler_index: usize, key: &str) -> bool {
        let Some(position) = self
            .echoes
            .iter()
            .position(|(index, echoed, _)| *index == handler_index && echoed == key)
        else {
            return false;
        };
        let (_, _, written) = self.echoes.remove(position);
        self.handlers[handler_index].settings().value(key) == written
    }

    fn input_event(&mut self, event: InputEvent) {
        let device = &event.device;
        let mirrored = self
            .mirrored_types
            .contains(utils::str_field(device, "type"));
        match event.change.as_str() {
            "added" => return self.device_added(device, mirrored),
            "removed" => {
                self.latest.remove(device);
                self.known.remove(device);
                return;
            }
            _ if !mirrored => return,
            _ => {}
        }
        let changed = self.latest.update(device);
        let own = event.is_own() || self.in_own_changes;
        let new_device = self
            .batch
            .as_ref()
            .is_some_and(|batch| batch.added.contains(device));
        if own || new_device {
            self.known.set(device, &changed);
        } else if !changed.is_empty() {
            self.open_batch();
        }
    }

    /// A device was plugged in. What it comes with is no change a person
    /// made. Configure it in every handler that configures devices one by
    /// one: hardware that appears gets its per-device settings.
    fn device_added(&mut self, device: &serde_json::Value, mirrored: bool) {
        if mirrored {
            self.latest.update(device);
            self.known.update(device);
            self.open_batch().added.update(device);
        }
        self.own_changes("configure an added device", |owner| {
            for handler in owner.handlers.iter_mut() {
                handler.device_added(device)?;
            }
            owner
                .touchscreens
                .as_ref()
                .map_or(Ok(()), |t| t.device_added(device))
        });
    }

    /// Start a batch of others' changes, if none is going on, by sending
    /// its fence.
    fn open_batch(&mut self) -> &mut Batch {
        if self.batch.is_none() {
            self.fences_sent += 1;
            let fence = self.fences_sent;
            self.send_tick(OwnTick::Fence(fence));
            self.batch = Some(Batch {
                fence,
                reload: false,
                added: SwayState::default(),
                applied: BTreeSet::new(),
            });
        }
        self.batch.as_mut().expect("a batch was just started")
    }

    /// The fence of a batch came back: the owner has every event of it.
    fn fence_returned(&mut self, fence: u64) {
        if self.batch.as_ref().map(|batch| batch.fence) != Some(fence) {
            return warn!("Unexpected fence {fence} from sway");
        }
        let batch = self.batch.take().expect("the batch of the fence");
        if batch.reload {
            // What sway reported since the batch began is the reload's
            // doing: apply GSettings over it.
            self.known = self.latest.clone();
            self.reapply_gsettings();
            self.reapplied_after_reload = true;
        } else {
            self.mirror_sway_changes(&batch.applied);
        }
    }

    /// The Regolith config sends a `reload_done` tick each time sway loads
    /// it. A reload of sway's has had GSettings applied over it already
    /// when its batch ended; a reload still in its batch is marked as one.
    fn reload_done(&mut self) {
        info!("Sway reload done");
        if let Some(batch) = &mut self.batch {
            batch.reload = true;
        } else if !std::mem::take(&mut self.reapplied_after_reload) {
            self.reapply_gsettings();
        }
    }

    fn reapply_gsettings(&mut self) {
        info!("Sway reloaded - Reapplying configurations from gsettings");
        self.own_changes("re-apply GSettings after a reload", |owner| {
            for handler in owner.handlers.iter_mut() {
                handler.apply_all()?;
            }
            owner.touchscreens.as_ref().map_or(Ok(()), |t| t.reload())
        });
    }

    /// Mirror to GSettings what others changed in sway in the batch that
    /// just ended, except for the GSettings keys applied meanwhile.
    fn mirror_sway_changes(&mut self, applied: &BTreeSet<(usize, String)>) {
        for change in self.known.changes(&self.latest) {
            self.mirror(change, applied);
        }
        self.known = self.latest.clone();
    }

    /// Write a setting all of sway's devices of a type changed to GSettings.
    fn mirror(&mut self, change: Change, applied: &BTreeSet<(usize, String)>) {
        let Change {
            input_type,
            setting,
            value,
        } = change;
        let Some(handler_index) = self
            .handlers
            .iter()
            .position(|h| h.sway_input_type() == Some(input_type.as_str()))
        else {
            return;
        };
        let handler = &self.handlers[handler_index];
        let key = handler.mirrored_key(&setting);
        if let Some(key) = key {
            if applied.contains(&(handler_index, key.to_string())) {
                return info!(
                    "Not mirroring sway's {input_type} {setting}: Settings changed {key} since"
                );
            }
        }
        debug!("Sway set {input_type} {setting} to {value}");
        let before = key.map(|key| handler.settings().value(key));
        if let Err(e) = handler.sync_gsettings(&setting, &value) {
            return error!("Failed to mirror {input_type} {setting} to gsettings: {e}");
        }
        if let (Some(key), Some(before)) = (key, before) {
            let after = handler.settings().value(key);
            if after != before {
                self.echoes
                    .retain(|(index, echoed, _)| (*index, echoed.as_str()) != (handler_index, key));
                self.echoes.push((handler_index, key.to_string(), after));
            }
        }
    }
}

// Method Implementations
impl SettingsManager {
    pub fn new() -> SettingsManager {
        utils::retry_action(SwayConnection::new, 5, Duration::from_millis(500));
        let mut handlers: Handlers = vec![
            Box::new(MouseHandler::new()),
            Box::new(KeyboardHandler::new()),
            Box::new(TouchpadHandler::new()),
            Box::new(InputSourcesHandler::new()),
            Box::new(CursorHandler::new()),
            Box::new(TextScalingHandler::new()),
            Box::new(A11yKeyboardHandler::new()),
        ];
        match TrackballHandler::new() {
            Some(trackball) => handlers.push(Box::new(trackball)),
            None => warn!("Trackball schema not found, trackball settings are not mirrored"),
        }
        let touchscreens = TouchscreenHandler::new();
        if touchscreens.is_none() {
            warn!("Touchscreen schema not found, touchscreens are not mapped");
        }
        match ShortcutsHandler::new() {
            Some(shortcuts) => handlers.push(Box::new(shortcuts)),
            None => warn!("Media keys schema not found, keyboard shortcuts are not mirrored"),
        }
        let attribution = match ipc::detect_request_ids() {
            Ok(true) => Attribution::RequestIds,
            Ok(false) => Attribution::OwnChangeTicks,
            Err(e) => {
                warn!("Failed to ask sway for its IPC extensions: {e}");
                Attribution::OwnChangeTicks
            }
        };
        info!("Telling the daemon's own input changes apart by {attribution:?}");
        SettingsManager {
            handlers,
            touchscreens,
            attribution,
        }
    }

    pub fn start_monitoring(&mut self) -> Result<(), Box<dyn Error + '_>> {
        let (sender, messages) = mpsc::channel();
        for (index, handler) in self.handlers.iter_mut().enumerate() {
            handler.apply_all()?;
            handler.monitor_gsettings_change(index, sender.clone());
        }
        if let Some(touchscreens) = &self.touchscreens {
            if let Err(e) = touchscreens.apply_all() {
                error!("Failed to map touchscreens: {e}");
            }
        }
        let (inputs, events) =
            utils::retry_action(utils::subscribe_to_events, 5, Duration::from_millis(500));
        let state = SwayState::from_inputs(inputs);
        let mirrored_types = self
            .handlers
            .iter()
            .filter_map(|h| h.sway_input_type().map(String::from))
            .collect();
        let owner = Owner {
            handlers: std::mem::take(&mut self.handlers),
            touchscreens: self.touchscreens.take(),
            sway: ipc::Connection::new()?,
            attribution: self.attribution,
            mirrored_types,
            latest: state.clone(),
            known: state,
            batch: None,
            fences_sent: 0,
            in_own_changes: false,
            echoes: Vec::new(),
            reapplied_after_reload: false,
        };
        // GSettings runs the change callbacks of a write made on another
        // thread right there, taking the main context over, while the main
        // thread doesn't run it. The main thread can then fail to attach
        // its own sources before its main loop starts. So the owner, which
        // writes GSettings, starts once the main loop runs; until then
        // messages wait in the channel.
        let (main_loop_running, wait_for_main_loop) = mpsc::channel();
        glib::idle_add(move || {
            let _ = main_loop_running.send(());
            glib::Continue(false)
        });
        thread::spawn(move || {
            if wait_for_main_loop.recv().is_ok() {
                owner.run(messages)
            }
        });
        thread::spawn(move || Self::monitor_sway_events(events, sender));
        Ok(())
    }

    /// Pass sway's input and output events, reloads and the owner's own
    /// ticks on to the owner. Without sway's events the daemon can't do its
    /// job, so it exits when it loses them, and systemd starts it again.
    fn monitor_sway_events(
        events: impl Iterator<Item = swayipc::Fallible<SwayEvent>>,
        sender: Sender<Message>,
    ) {
        for event in events {
            let message = match event {
                Ok(SwayEvent::Input(event)) => Message::SwayInput(event),
                Ok(SwayEvent::Output) => Message::OutputsChanged,
                Ok(SwayEvent::WorkspaceReload) => Message::SwayReloaded,
                Ok(SwayEvent::Tick(payload)) => match tick_message(&payload) {
                    Some(message) => message,
                    None => continue,
                },
                Ok(SwayEvent::Other) => continue,
                Err(e) => {
                    error!("Lost sway's events: {e}. Exiting");
                    std::process::exit(1);
                }
            };
            if sender.send(message).is_err() {
                return;
            }
        }
    }
}

/// The message for a tick with `payload`, if the owner cares: its own
/// ticks, and the Regolith config's `reload_done`. A `reload_pending` tick
/// needs nothing: a reload's resets come in the same batch as its
/// workspace "reload" event.
fn tick_message(payload: &str) -> Option<Message> {
    if let Some(tick) = OwnTick::parse(payload) {
        return Some(Message::OwnTick(tick));
    }
    match serde_json::from_str::<SwayReloadTick>(payload) {
        Ok(SwayReloadTick {
            status: SwayReloadStatus::ReloadDone,
        }) => Some(Message::ReloadDone),
        Ok(SwayReloadTick {
            status: SwayReloadStatus::ReloadPending,
        }) => {
            info!("Sway reload pending");
            None
        }
        Err(e) => {
            debug!("Invalid Payload Recieved: {e}");
            None
        }
    }
}

impl Default for SettingsManager {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::{tick_message, Message, OwnTick};

    #[test]
    fn own_ticks_are_read_back() {
        for tick in [
            OwnTick::Fence(1),
            OwnTick::Fence(u64::MAX),
            OwnTick::OwnChangesBegin,
            OwnTick::OwnChangesEnd,
        ] {
            assert_eq!(OwnTick::parse(&tick.payload()), Some(tick));
        }
        // Another daemon's ticks, the source switcher's fences and stray
        // payloads are not the owner's.
        assert_eq!(OwnTick::parse("regolith-inputd:mirror:1:fence:3"), None);
        assert_eq!(OwnTick::parse("regolith-inputd:sources:3"), None);
        let prefix = OwnTick::prefix();
        assert_eq!(OwnTick::parse(&format!("{prefix}fence:x")), None);
        assert_eq!(OwnTick::parse(&format!("{prefix}own:middle")), None);
    }

    #[test]
    fn reload_ticks_are_read() {
        assert!(matches!(
            tick_message(r#"{"status": "reload_done"}"#),
            Some(Message::ReloadDone)
        ));
        assert!(tick_message(r#"{"status": "reload_pending"}"#).is_none());
        assert!(tick_message("anything else").is_none());
    }
}
