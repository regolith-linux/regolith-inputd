//! The key bindings sway's own configuration declares in the default mode,
//! so that GNOME shortcuts can leave those combinations alone.
//!
//! sway's IPC cannot list the bindings it holds: GET_CONFIG returns only the
//! main file, as written, and Regolith's main file binds no key itself; its
//! bindings come from `include`d partials, with keys and modifiers taken from
//! `set_from_resource` variables. The shared configuration reader
//! ([`crate::wm_config`]) follows the includes and expands the variables;
//! this module keeps the default mode's `bindsym` and `unbindsym` commands
//! and compares their combinations the way sway does. Bindings by key code
//! (`bindcode`, `--to-code`), per-device bindings and mouse bindings are not
//! kept: they are never the same binding as a shortcut.

use crate::wm_config::{self, Statement};
use gio::{prelude::*, BusType, Cancellable, DBusCallFlags};
use log::{debug, info};
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use swayipc::Connection as SwayConnection;
use xkbcommon::xkb;

/// The keysym sway binds for a key name: looked up the way sway looks it up,
/// so that aliases (`Prior` and `Page_Up`), letter case and numeric values
/// (`0xff0d`) give the same keysym. `None` for a name sway does not know.
fn keysym(name: &str) -> Option<u32> {
    match xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE).raw() {
        // XKB_KEY_NoSymbol
        0 => None,
        keysym => Some(keysym),
    }
}

/// sway's default mode, the one shortcuts are bound in.
const DEFAULT_MODE: &str = "default";

/// sway's modifier names, matched case-insensitively, with their masks.
const MODIFIERS: [(&str, u32); 11] = [
    ("Shift", 1 << 0),
    ("Lock", 1 << 1),
    ("Control", 1 << 2),
    ("Ctrl", 1 << 2),
    ("Mod1", 1 << 3),
    ("Alt", 1 << 3),
    ("Mod2", 1 << 4),
    ("Mod3", 1 << 5),
    ("Mod4", 1 << 6),
    ("Super", 1 << 6),
    ("Mod5", 1 << 7),
];

/// What makes two key bindings the same binding to sway: the keys, the
/// modifiers, the layout group and the options that sway compares.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct BindingId {
    /// The keysyms, sorted, as sway sorts a binding's keys.
    keys: Vec<u32>,
    modifiers: u32,
    group: u32,
    release: bool,
    locked: bool,
    inhibited: bool,
}

impl BindingId {
    /// The identity of a `+`-separated keysym combination such as
    /// `Mod4+Shift+x`, with the given options. Returns `None` when the
    /// combination is not a keyboard binding sway would accept: no key, a
    /// key name sway does not know, a malformed group, or a mouse button.
    pub fn new(combo: &str, release: bool, locked: bool) -> Option<BindingId> {
        let mut id = BindingId {
            keys: Vec::new(),
            modifiers: 0,
            group: 0,
            release,
            locked,
            inhibited: false,
        };
        for part in combo.split('+').filter(|part| !part.is_empty()) {
            if let Some(group) = part.strip_prefix("Group") {
                id.group = group.parse().ok().filter(|g| (1..=4).contains(g))?;
            } else if let Some(&(_, mask)) = MODIFIERS
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(part))
            {
                id.modifiers |= mask;
            } else if part.starts_with("BTN_") || part.starts_with("button") {
                return None;
            } else {
                id.keys.push(keysym(part)?);
            }
        }
        if id.keys.is_empty() {
            return None;
        }
        id.keys.sort();
        Some(id)
    }

    /// The identity of the binding a `bindsym`/`unbindsym` declares, from its
    /// arguments: options, then the combination. Returns `None` for what is
    /// not a keysym binding for every device.
    fn from_bindsym(args: &[&str], unbind: bool) -> Option<BindingId> {
        let (mut release, mut locked, mut inhibited) = (false, false, false);
        let mut args = args.iter();
        let combo = loop {
            match *args.next()? {
                "--release" => release = true,
                "--locked" => locked = true,
                "--inhibited" => inhibited = true,
                "--no-warn" | "--no-repeat" => (),
                // Mouse bindings, key code bindings and per-device bindings.
                "--whole-window" | "--border" | "--exclude-titlebar" | "--to-code" => return None,
                option if option.starts_with("--input-device=") => return None,
                combo => break combo,
            }
        };
        // A binding needs a command; an unbinding only the combination.
        if !unbind && args.len() == 0 {
            return None;
        }
        let id = BindingId::new(combo, release, locked)?;
        Some(BindingId { inhibited, ..id })
    }
}

/// The default-mode key bindings of the configuration sway has loaded.
pub fn loaded_bindings(sway: &mut SwayConnection) -> Result<BTreeSet<BindingId>, Box<dyn Error>> {
    let path = wm_config::sway_path(sway)?;
    // The main file as sway read it, even if it has been edited since.
    let text = match sway.get_config() {
        Ok(config) => config.config,
        Err(e) => {
            debug!("sway did not send its configuration ({e}), reading {path:?}");
            fs::read_to_string(&path)?
        }
    };
    let bindings = default_mode_bindings(wm_config::read_sway(&path, &text, trawl_resource));
    info!(
        "sway's configuration {path:?} binds {} combinations in the default mode",
        bindings.len()
    );
    Ok(bindings)
}

/// The keysym bindings that `statements`, sway's configuration commands in
/// order, leave in the default mode: each `bindsym` adds its binding and each
/// `unbindsym` removes it. A bare `mode <name>` line is a command sway runs
/// once the configuration is loaded, so it doesn't move later bindings.
fn default_mode_bindings(statements: Vec<Statement>) -> BTreeSet<BindingId> {
    let mut bindings = BTreeSet::new();
    for statement in statements {
        if statement
            .mode
            .as_ref()
            .is_some_and(|mode| mode.name != DEFAULT_MODE)
        {
            continue;
        }
        let args: Vec<&str> = statement
            .arguments()
            .into_iter()
            .map(|(start, end)| &statement.text[start..end])
            .collect();
        let unbind = match args.first() {
            Some(&"bindsym") => false,
            Some(&"unbindsym") => true,
            _ => continue,
        };
        match BindingId::from_bindsym(&args[1..], unbind) {
            Some(id) if unbind => bindings.remove(&id),
            Some(id) => bindings.insert(id),
            None => false,
        };
    }
    bindings
}

/// Asks the session's resource service for `name`, as sway-regolith's
/// `set_from_resource` does. `None` when it does not answer or the resource
/// is unset (it answers an empty value).
fn trawl_resource(name: &str) -> Option<String> {
    let reply = gio::bus_get_sync(BusType::Session, Cancellable::NONE).and_then(|bus| {
        bus.call_sync(
            Some("org.regolith.Trawl"),
            "/org/regolith/Trawl",
            "org.regolith.trawl1",
            "GetResource",
            Some(&(name,).to_variant()),
            None,
            DBusCallFlags::NONE,
            5000,
            Cancellable::NONE,
        )
    });
    match reply {
        Ok(reply) => reply
            .get::<(String,)>()
            .map(|(value,)| value)
            .filter(|value| !value.is_empty()),
        Err(e) => {
            debug!("Cannot read {name} from trawld: {e}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;

    /// Held by every test that expands paths, so that the one setting an
    /// environment variable does not race wordexp(3) reading it.
    static ENV: Mutex<()> = Mutex::new(());

    fn id(combo: &str) -> BindingId {
        BindingId::new(combo, false, false).unwrap()
    }

    /// A scratch directory with `files` in it, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str, files: &[(&str, &str)]) -> Scratch {
            let dir = std::env::temp_dir()
                .join(format!("inputd-sway-config-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            for (path, text) in files {
                let path = dir.join(path);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
            Scratch(fs::canonicalize(&dir).unwrap())
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// The bindings of `dir/config`, with `resources` answering
    /// `set_from_resource`.
    fn bindings(dir: &Path, resources: &[(&str, &str)]) -> BTreeSet<BindingId> {
        let resources: HashMap<String, String> = resources
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let path = dir.join("config");
        let text = fs::read_to_string(&path).unwrap();
        let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        default_mode_bindings(wm_config::read_sway(&path, &text, |name| {
            resources.get(name).cloned()
        }))
    }

    #[test]
    fn identity_ignores_modifier_spelling_order_and_key_case() {
        assert_eq!(id("Mod4+Shift+X"), id("shift+SUPER+x"));
        assert_eq!(id("Control+Mod1+t"), id("Alt+Ctrl+t"));
        assert_ne!(id("Mod4+F5"), id("Mod4+Shift+F5"));
        assert_ne!(id("Mod4+z"), BindingId::new("Mod4+z", true, false).unwrap());
        assert_ne!(id("Mod4+z"), BindingId::new("Mod4+z", false, true).unwrap());
        assert_eq!(BindingId::new("Mod4", false, false), None);
        assert_eq!(BindingId::new("Mod4+button3", false, false), None);
    }

    #[test]
    fn identity_compares_keysyms_as_sway_resolves_them() {
        assert_eq!(id("Mod4+Prior"), id("Mod4+Page_Up"));
        assert_eq!(id("Mod4+Next"), id("Mod4+page_down"));
        assert_eq!(id("Mod4+0xff0d"), id("Mod4+Return"));
        assert_eq!(id("Mod4+RETURN"), id("Mod4+return"));
        assert_ne!(id("Mod4+Prior"), id("Mod4+Next"));
        // sway refuses a key name it does not know.
        assert_eq!(BindingId::new("Mod4+NoSuchKeyName", false, false), None);
    }

    #[test]
    fn bindsym_options_are_part_of_the_identity() {
        let args = |line: &'static str| -> Vec<&'static str> { line.split(' ').collect() };
        assert_eq!(
            BindingId::from_bindsym(&args("--locked --release XF86AudioMute exec x"), false),
            BindingId::new("XF86AudioMute", true, true)
        );
        assert_eq!(
            BindingId::from_bindsym(&args("--no-repeat Mod4+a exec x"), false),
            Some(id("Mod4+a"))
        );
        assert_eq!(
            BindingId::from_bindsym(&args("--to-code Mod4+a exec x"), false),
            None
        );
        assert_eq!(
            BindingId::from_bindsym(&args("--input-device=1:1:kbd Mod4+a exec x"), false),
            None
        );
        assert_ne!(
            BindingId::from_bindsym(&args("--inhibited Mod4+a exec x"), false),
            Some(id("Mod4+a"))
        );
    }

    #[test]
    fn variables_includes_modes_and_unbinds() {
        let dir = Scratch::new(
            "full",
            &[
                (
                    "config",
                    "set $mod Mod4\n\
                     set $keydir cfg.d\n\
                     # bindsym $mod+c exec commented\n\
                     bindsym $mod+Return exec foot\n\
                     bindsym --release $mod+z exec x\n\
                     include $keydir/*.conf\n\
                     include home/home.conf\n\
                     mode \"resize\" {\n\
                         bindsym $mod+F12 exec y\n\
                         unbindsym $mod+Return\n\
                     }\n\
                     mode resize\n\
                     {\n\
                     bindsym $mod+F11 exec z\n\
                     }\n\
                     mode resize bindsym $mod+F6 exec w\n\
                     bindsym $mod+a \\\n\
                       exec continued\n",
                ),
                (
                    "cfg.d/10-keys.conf",
                    "bindsym $mod+F10 exec a\ninclude ../nested.conf\n",
                ),
                // `$mod` is Mod1 from here on, as nested.conf set it.
                ("cfg.d/20-unbind.conf", "unbindsym Mod4+F10\n"),
                ("nested.conf", "set $mod Mod1\nbindsym $mod+F9 exec b\n"),
                // Read once only: the main file is not read again.
                (
                    "home/home.conf",
                    "bindsym ctrl+$mod+F8 exec c\ninclude ../config\n",
                ),
            ],
        );
        let expected = BTreeSet::from([
            id("Mod4+Return"),
            BindingId::new("Mod4+z", true, false).unwrap(),
            id("Mod1+F9"),
            id("Control+Mod1+F8"),
            id("Mod1+a"),
        ]);
        assert_eq!(bindings(&dir.0, &[]), expected);
    }

    #[test]
    fn a_bare_mode_line_does_not_move_later_bindings() {
        // sway defers `mode <name>` alone until the configuration is loaded,
        // so the bindings after it still go to the default mode.
        let dir = Scratch::new(
            "baremode",
            &[(
                "config",
                "mode resize bindsym Escape mode default\n\
                 mode resize\n\
                 bindsym Mod4+F5 exec after\n",
            )],
        );
        assert_eq!(bindings(&dir.0, &[]), BTreeSet::from([id("Mod4+F5")]));
    }

    #[test]
    fn variables_set_in_mode_blocks_are_global() {
        let dir = Scratch::new(
            "modeset",
            &[(
                "config",
                "mode \"resize\" {\n\
                     set $sharedkey Return\n\
                     bindsym Mod4+F9 exec mode\n\
                 }\n\
                 mode resize set $other F7\n\
                 bindsym Mod4+$sharedkey exec session\n\
                 bindsym Mod4+$other exec other\n",
            )],
        );
        assert_eq!(
            bindings(&dir.0, &[]),
            BTreeSet::from([id("Mod4+Return"), id("Mod4+F7")])
        );
    }

    #[test]
    fn resources_answer_or_fall_back() {
        let dir = Scratch::new(
            "resources",
            &[(
                "config",
                "set $rk F1\n\
                 set_from_resource $rk sb.key F10\n\
                 set_from_resource $other sb.absent F11\n\
                 bindsym Mod4+$rk exec a\n\
                 bindsym Mod4+$other exec b\n",
            )],
        );
        assert_eq!(
            bindings(&dir.0, &[("sb.key", "Return")]),
            BTreeSet::from([id("Mod4+Return"), id("Mod4+F11")])
        );
        assert_eq!(
            bindings(&dir.0, &[]),
            BTreeSet::from([id("Mod4+F10"), id("Mod4+F11")])
        );
    }

    #[test]
    fn longest_variable_name_wins() {
        let dir = Scratch::new(
            "longest",
            &[(
                "config",
                "set $m Shift\n\
                 set $mod Mod4\n\
                 bindsym $mod+$m+a exec a\n",
            )],
        );
        assert_eq!(bindings(&dir.0, &[]), BTreeSet::from([id("Mod4+Shift+a")]));
    }

    #[test]
    fn includes_expand_like_wordexp() {
        let dir = Scratch::new(
            "words",
            &[
                (
                    "config",
                    "include $INPUTD_SWAY_CONFIG_TEST/*.conf\n\
                     include sub\\ dir/[c].conf\n\
                     include \"star*\"\n\
                     include $(touch ran)\n",
                ),
                ("env/a.conf", "bindsym Mod4+F1 exec a\n"),
                ("env/b.conf", "bindsym Mod4+F2 exec b\n"),
                ("sub dir/c.conf", "bindsym Mod4+F3 exec c\n"),
                // sway strips the quotes before wordexp(3), which globs.
                ("star-matched", "bindsym Mod4+F4 exec d\n"),
            ],
        );
        let path = dir.0.join("config");
        let text = fs::read_to_string(&path).unwrap();
        let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("INPUTD_SWAY_CONFIG_TEST", dir.0.join("env"));
        let found = default_mode_bindings(wm_config::read_sway(&path, &text, |_| None));
        assert_eq!(
            found,
            BTreeSet::from([id("Mod4+F1"), id("Mod4+F2"), id("Mod4+F3"), id("Mod4+F4")])
        );
        assert!(!dir.0.join("ran").exists(), "a command substitution ran");
    }
}
