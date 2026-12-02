//! The input-source switching shortcuts of GNOME Settings, in sway.
//!
//! `switch-input-source` and `switch-input-source-backward` in
//! `org.gnome.desktop.wm.keybindings` hold GTK accelerators. As in the X11
//! session, the first entry of each list that is a valid accelerator is the
//! shortcut. It is bound in sway to a `nop` command naming it, and sway's
//! binding events tell the switcher it was pressed.
//!
//! The bindings are bound `--to-code`, like the X11 session's key grabs:
//! sway then matches the key with exactly the shortcut's modifiers (a plain
//! key binding would also take Shift+Super+Alt+BackSpace for
//! Super+Alt+BackSpace, as Shift doesn't change BackSpace), and checks them
//! before the key-name bindings of the session's configuration, so the
//! shortcut from Settings wins over Regolith's static `xkb_switch_layout`
//! bindings for the same combination. They are not `--locked`.

use crate::gtk_key_names::keysym_name;
use crate::shortcuts::{parse_accelerator, Binding};
use gio::{prelude::*, Settings, SettingsSchemaSource};
use log::{debug, info, warn};
use swayipc::Connection;

pub(crate) const SCHEMA: &str = "org.gnome.desktop.wm.keybindings";

/// Which of the two shortcuts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Direction {
    Forward,
    Backward,
}

const DIRECTIONS: [Direction; 2] = [Direction::Forward, Direction::Backward];

impl Direction {
    /// The settings key holding the shortcut.
    pub(crate) fn key(self) -> &'static str {
        match self {
            Direction::Forward => "switch-input-source",
            Direction::Backward => "switch-input-source-backward",
        }
    }

    /// The command the shortcut is bound to.
    fn command(self) -> String {
        format!("nop regolith-inputd {}", self.key())
    }

    /// The shortcut a binding event's command belongs to, if any.
    pub(crate) fn from_command(command: &str) -> Option<Direction> {
        DIRECTIONS.into_iter().find(|d| d.command() == command)
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// The XKB modifier mask of a sway combination's modifiers. The real
/// modifiers have the same indices in every XKB keymap.
fn modifier_mask(combo: &str) -> u32 {
    let mut parts: Vec<&str> = combo.split('+').collect();
    parts.pop();
    parts
        .into_iter()
        .map(|m| match m {
            "Shift" => 1 << 0,
            "Control" => 1 << 2,
            "Mod1" => 1 << 3,
            "Mod2" => 1 << 4,
            "Mod3" => 1 << 5,
            "Mod4" => 1 << 6,
            "Mod5" => 1 << 7,
            _ => 0,
        })
        .fold(0, |mask, m| mask | m)
}

/// The order sway's combinations name their modifiers in, once normalized.
const MODIFIERS: [&str; 7] = ["Shift", "Control", "Mod1", "Mod2", "Mod3", "Mod4", "Mod5"];

/// Keysym names that are another name of a keysym, with that name.
const ALIASES: [(&str, &str); 8] = [
    ("quoteright", "apostrophe"),
    ("quoteleft", "grave"),
    ("guillemetleft", "guillemotleft"),
    ("guillemetright", "guillemotright"),
    ("ordmasculine", "masculine"),
    ("ooblique", "oslash"),
    ("prior", "page_up"),
    ("next", "page_down"),
];

/// The name a key is bound by. The key must be a keysym name as GTK 3
/// knows it, in its case: `K` and `BackSpace` are keys, `SPACE` and
/// `backspace` are not, nor is a keysym spelled by its value, as these
/// don't parse in the X11 session. Once valid, the name is in lower case,
/// as sway looks key names up without regard to case and GTK takes an
/// accelerator's key in lower case, and an alias is the name it stands for:
/// `K` and `k` are one key. `None` for a key GTK 3 doesn't take.
fn key_name(key: &str) -> Option<String> {
    let key = keysym_name(key)?.to_ascii_lowercase();
    let name = ALIASES.iter().find(|(alias, _)| *alias == key);
    Some(name.map_or(key, |(_, name)| name.to_string()))
}

/// A switch shortcut's combination, normalized: its modifiers in one order
/// and its key by the name it is bound by. A combination is installed,
/// compared and released in this form, so two spellings of one combination
/// are one binding. `None` when it isn't a valid shortcut, as its key
/// isn't.
fn normalize(binding: &Binding) -> Option<Binding> {
    let mut parts: Vec<&str> = binding.combo.split('+').collect();
    let key = key_name(parts.pop()?)?;
    let mut combo: Vec<String> = MODIFIERS
        .iter()
        .filter(|m| parts.contains(m))
        .map(|m| m.to_string())
        .collect();
    combo.push(key);
    Some(Binding {
        combo: combo.join("+"),
        release: binding.release,
        locked: binding.locked,
    })
}

/// The switch shortcuts' settings and what is bound in sway for them.
pub(crate) struct SwitchKeys {
    settings: Settings,
    bound: [Option<Binding>; 2],
    /// The candidates each direction's binding was chosen from.
    chosen_from: [Vec<Binding>; 2],
}

impl SwitchKeys {
    /// Returns `None` when the window manager keybindings schema is missing.
    pub(crate) fn new() -> Option<SwitchKeys> {
        let source = SettingsSchemaSource::default()?;
        let schema = source.lookup(SCHEMA, true)?;
        if !DIRECTIONS.iter().all(|d| schema.has_key(d.key())) {
            return None;
        }
        Some(SwitchKeys {
            settings: Settings::new(SCHEMA),
            bound: [None, None],
            chosen_from: [Vec::new(), Vec::new()],
        })
    }

    pub(crate) fn settings(&self) -> &Settings {
        &self.settings
    }

    /// The modifiers of a direction's shortcut, as an XKB modifier mask.
    pub(crate) fn modifiers(&self, direction: Direction) -> u32 {
        self.bound[direction.index()]
            .as_ref()
            .map_or(0, |b| modifier_mask(&b.combo))
    }

    /// A direction's accelerators, and the valid ones among them, normalized,
    /// in list order.
    fn candidates(&self, direction: Direction) -> (Vec<String>, Vec<Binding>) {
        let accelerators: Vec<String> = self.settings.get(direction.key());
        let candidates = accelerators
            .iter()
            .filter_map(|a| parse_accelerator(a).as_ref().and_then(normalize))
            .collect();
        (accelerators, candidates)
    }

    /// Bring both shortcuts in sway in line with Settings, together.
    ///
    /// A binding whose list changed is released first, so that its
    /// combination is free before either direction is checked against the
    /// other; then every direction without a binding (also one that was
    /// blocked by the other's combination before) is bound. Combinations are
    /// normalized, so a list naming the bound combination in another
    /// spelling keeps it, a list that doesn't replaces it, and two spellings
    /// of one combination are never both bound. A direction that keeps its
    /// binding is bound again once the other has released its own: sway
    /// would have dropped it with the other's had both named the same keys.
    ///
    /// With `reinstall`, after a sway reload has dropped every binding added
    /// at runtime, both are bound again, the directions that held a binding
    /// first.
    pub(crate) fn apply(&mut self, conn: &mut Connection, reinstall: bool) {
        let wanted = DIRECTIONS.map(|d| self.candidates(d));
        let mut kept = [false; 2];
        let mut released = false;
        for direction in DIRECTIONS {
            let i = direction.index();
            let Some(bound) = self.bound[i].take() else {
                continue;
            };
            if self.chosen_from[i] == wanted[i].1 {
                self.bound[i] = Some(bound);
                kept[i] = true;
            } else if !reinstall {
                run(conn, &format!("unbindsym --to-code {bound}"));
                info!("Unbound {bound} from {}", direction.key());
                released = true;
            }
        }
        if released {
            for direction in DIRECTIONS {
                let i = direction.index();
                let Some(bound) = self.bound[i].take() else {
                    continue;
                };
                let command = direction.command();
                if run(conn, &format!("bindsym --to-code {bound} {command}")) {
                    self.bound[i] = Some(bound);
                }
            }
        }
        let mut order = DIRECTIONS;
        if reinstall {
            order.sort_by_key(|d| !kept[d.index()]);
            self.bound = [None, None];
        }
        for direction in order {
            if self.bound[direction.index()].is_none() {
                let (accelerators, candidates) = &wanted[direction.index()];
                self.bind(conn, direction, accelerators, candidates);
            }
        }
    }

    /// Bind the first of a direction's candidates that sway takes, unless
    /// the first valid one is the other direction's shortcut.
    fn bind(
        &mut self,
        conn: &mut Connection,
        direction: Direction,
        accelerators: &[String],
        candidates: &[Binding],
    ) {
        let i = direction.index();
        self.chosen_from[i] = candidates.to_vec();
        for binding in candidates {
            if self.bound[1 - i].as_ref() == Some(binding) {
                // The first valid entry is the other direction's shortcut:
                // this direction has none, the rest of its list is unused.
                warn!(
                    "{binding} of {} is the shortcut of {} already",
                    direction.key(),
                    DIRECTIONS[1 - i].key()
                );
                return;
            }
            // sway knows the key names: the first entry it binds counts.
            let command = direction.command();
            if run(conn, &format!("bindsym --to-code {binding} {command}")) {
                info!("Bound {binding} to {}", direction.key());
                self.bound[i] = Some(binding.clone());
                return;
            }
        }
        if !accelerators.iter().all(String::is_empty) {
            warn!(
                "No valid accelerator for {}: {accelerators:?}",
                direction.key()
            );
        }
    }
}

/// Run a sway command; whether every part of it succeeded.
fn run(conn: &mut Connection, command: &str) -> bool {
    debug!("{command}");
    match conn.run_command(command) {
        Ok(outcomes) => outcomes.into_iter().all(|o| match o {
            Ok(()) => true,
            Err(e) => {
                debug!("sway rejected `{command}`: {e}");
                false
            }
        }),
        Err(e) => {
            warn!("{e}");
            false
        }
    }
}

/// A gesture of the switch shortcuts in progress: the entry selected in
/// the usage order, from the most recently used one on.
pub(crate) struct Walk<T> {
    selected: T,
    position: usize,
    /// The modifiers of the shortcut that started the walk. It ends when
    /// they are no longer all held.
    pub(crate) modifiers: u32,
    /// The fence after which the release is final, once it was seen.
    pub(crate) released: Option<u64>,
}

impl<T: Clone + PartialEq> Walk<T> {
    /// Start a walk over `order`: the second entry forward, the last one
    /// backward. There is nothing to walk with fewer than two entries.
    pub(crate) fn start(order: &[T], direction: Direction, modifiers: u32) -> Option<Walk<T>> {
        let n = order.len();
        if n < 2 {
            return None;
        }
        let position = match direction {
            Direction::Forward => 1,
            Direction::Backward => n - 1,
        };
        Some(Walk {
            selected: order[position].clone(),
            position,
            modifiers,
            released: None,
        })
    }

    /// One more press of a shortcut, over the order as it is now: the
    /// selection moves one step, wrapping around. A selection that is no
    /// longer listed moves on from where it was.
    pub(crate) fn step(&mut self, order: &[T], direction: Direction) {
        let n = order.len();
        if n < 2 {
            return;
        }
        let from = order
            .iter()
            .position(|s| s == &self.selected)
            .unwrap_or(self.position % n);
        self.position = match direction {
            Direction::Forward => (from + 1) % n,
            Direction::Backward => (from + n - 1) % n,
        };
        self.selected = order[self.position].clone();
    }

    pub(crate) fn selected(&self) -> &T {
        &self.selected
    }

    /// The entry the walk switches to when it ends: the selection, if it is
    /// still listed and isn't the most recent entry already.
    pub(crate) fn target(&self, order: &[T]) -> Option<&T> {
        (order.contains(&self.selected) && order.first() != Some(&self.selected))
            .then_some(&self.selected)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Source = (String, String);

    fn order(ids: &[&str]) -> Vec<Source> {
        ids.iter()
            .map(|i| ("xkb".to_string(), i.to_string()))
            .collect()
    }

    fn walk(ids: &[&str], first: Direction, more: &[Direction]) -> Option<String> {
        let order = order(ids);
        let mut walk = Walk::start(&order, first, 0)?;
        for &d in more {
            walk.step(&order, d);
        }
        walk.target(&order).map(|s| s.1.clone())
    }

    use Direction::{Backward, Forward};

    #[test]
    fn a_tap_goes_to_the_second_or_the_last_source() {
        assert_eq!(
            walk(&["us", "de", "fr"], Forward, &[]).as_deref(),
            Some("de")
        );
        assert_eq!(
            walk(&["us", "de", "fr"], Backward, &[]).as_deref(),
            Some("fr")
        );
        assert_eq!(walk(&["us", "de"], Backward, &[]).as_deref(), Some("de"));
    }

    #[test]
    fn presses_step_through_the_order_and_wrap() {
        let ids = ["us", "de", "fr", "ru"];
        assert_eq!(
            walk(&ids, Forward, &[Forward, Forward]).as_deref(),
            Some("ru")
        );
        assert_eq!(walk(&ids, Forward, &[Forward; 3]), None);
        assert_eq!(walk(&ids, Forward, &[Forward; 4]).as_deref(), Some("de"));
        assert_eq!(walk(&ids, Backward, &[Backward]).as_deref(), Some("fr"));
        assert_eq!(walk(&ids, Backward, &[Backward; 3]), None);
        assert_eq!(walk(&ids, Backward, &[Backward; 4]).as_deref(), Some("ru"));
        assert_eq!(walk(&ids, Forward, &[Backward]), None);
    }

    #[test]
    fn nothing_to_walk_with_fewer_than_two_sources() {
        assert!(Walk::start(&order(&["us"]), Forward, 0).is_none());
        assert!(Walk::start(&order(&[]), Backward, 0).is_none());
    }

    #[test]
    fn a_walk_goes_on_against_a_changed_list() {
        let mut walk = Walk::start(&order(&["us", "de", "fr"]), Forward, 0).unwrap();
        walk.step(&order(&["us", "de", "fr"]), Forward);
        // fr moved, and stays selected.
        assert_eq!(
            walk.target(&order(&["us", "fr"])).map(|s| s.1.as_str()),
            Some("fr")
        );
        // Removed: nothing to switch to, and the next press moves on from
        // where it was.
        let shorter = order(&["us", "de"]);
        assert_eq!(walk.target(&shorter), None);
        walk.step(&shorter, Forward);
        assert_eq!(walk.selected().1, "de");
        // Joined by a new source, which the walk reaches.
        let longer = order(&["us", "de", "ru"]);
        walk.step(&longer, Forward);
        assert_eq!(walk.target(&longer).map(|s| s.1.as_str()), Some("ru"));
        assert!(walk.target(&[]).is_none());
    }

    #[test]
    fn modifier_masks() {
        assert_eq!(modifier_mask("Mod4+Mod1+BackSpace"), 0x48);
        assert_eq!(modifier_mask("Shift+Mod4+Mod1+BackSpace"), 0x49);
        assert_eq!(modifier_mask("Control+space"), 0x04);
        assert_eq!(modifier_mask("F12"), 0);
    }

    #[test]
    fn commands_name_their_shortcut() {
        for d in DIRECTIONS {
            assert_eq!(Direction::from_command(&d.command()), Some(d));
        }
        assert_eq!(Direction::from_command("nop"), None);
    }

    fn shortcut(accelerator: &str) -> Option<String> {
        parse_accelerator(accelerator)
            .as_ref()
            .and_then(normalize)
            .map(|b| b.to_string())
    }

    #[test]
    fn combinations_are_normalized_by_key_and_modifier_set() {
        let same = |a, b| {
            let (a, b) = (shortcut(a), shortcut(b));
            a.is_some() && a == b
        };
        assert!(same("<Super><Alt>space", "<Alt><Super>space"));
        assert!(same("<Primary><Meta>k", "<Alt><Ctrl>k"));
        assert!(same("<Mod1><Mod4>space", "<Super><Alt>space"));
        assert!(!same("<Super><Alt>space", "<Shift><Super><Alt>space"));
        assert!(!same("<Super>space", "<Super>k"));
        assert!(!same("<Super>space", "<Release><Super>space"));
        assert_eq!(
            shortcut("<Super><Shift><Alt>BackSpace").as_deref(),
            Some("Shift+Mod1+Mod4+backspace")
        );
    }

    #[test]
    fn spellings_of_one_key_are_one_combination() {
        for k in ["<Super>K", "<Mod4>k", "<super>K"] {
            assert_eq!(shortcut(k).as_deref(), Some("Mod4+k"), "{k}");
        }
        assert_eq!(shortcut("<Super>Eacute"), shortcut("<Super>eacute"));
        assert_eq!(shortcut("<Super>quoteright"), shortcut("<Super>apostrophe"));
        assert_eq!(shortcut("<Super>Prior"), shortcut("<Super>Page_Up"));
        assert_eq!(
            shortcut("<Super>XF86AudioPlay"),
            shortcut("<Super>AudioPlay")
        );
        assert_ne!(shortcut("<Super>k"), shortcut("<Shift><Super>K"));
        assert_eq!(shortcut("<Super>U").as_deref(), Some("Mod4+u"));
    }

    #[test]
    fn numeric_keys_are_invalid() {
        for k in [
            "<Super>U006b",
            "<Super>U004b",
            "<Super>u006b",
            "<Super>U006B",
            "<Super>0x6b",
            "<Super>0x004b",
            "<Super>0X4B",
            "<Super>U0020",
            "U0416",
        ] {
            assert_eq!(shortcut(k), None, "{k}");
        }
        for k in [
            "<Super>u",
            "<Super>U",
            "<Super>Uacute",
            "<Super>Ubreve",
            "<Super>0",
        ] {
            assert!(shortcut(k).is_some(), "{k}");
        }
    }

    #[test]
    fn keys_are_gtk_3_key_names_in_their_case() {
        for k in [
            "<Super>SPACE",
            "<Super>Space",
            "<Super>backspace",
            "<Super>BACKSPACE",
            "<Alt><Super>backspace",
            "<Super>EACUTE",
            "<Super>f12",
            "<Super>tab",
            "<Super>return",
            "<Super>cyrillic_zhe",
            "<Super>XF86",
            "<Super>bogus",
        ] {
            assert_eq!(shortcut(k), None, "{k}");
        }
        for (k, combo) in [
            ("<Super>space", "Mod4+space"),
            ("<Super>K", "Mod4+k"),
            ("<Super><Alt>BackSpace", "Mod1+Mod4+backspace"),
            ("<Super>Eacute", "Mod4+eacute"),
            ("<Super>F12", "Mod4+f12"),
            ("<Super>Cyrillic_ZHE", "Mod4+cyrillic_zhe"),
            ("<Super>AudioPlay", "Mod4+xf86audioplay"),
            ("<Super>XF86space", "Mod4+space"),
        ] {
            assert_eq!(shortcut(k).as_deref(), Some(combo), "{k}");
        }
    }

    #[test]
    fn only_keys_sway_binds_by_name_are_valid() {
        assert!(shortcut("<Super>space").is_some());
        assert!(shortcut("<Alt><Super>BackSpace").is_some());
        assert!(shortcut("<Super>XF86AudioPlay").is_some());
        assert_eq!(shortcut("<Super>;"), None);
        assert_eq!(shortcut("<Super>a,b"), None);
        assert_eq!(shortcut("<Super>button1"), None);
        assert_eq!(shortcut("<Super>BTN_LEFT"), None);
    }
}
