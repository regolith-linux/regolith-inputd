//! Interpret window-manager statements as layout-following keyboard bindings.

use crate::wm_config::Statement;
use xkbcommon::xkb;

/// The core modifier masks, in the order of the X11 core protocol (and of
/// the real modifiers of every XKB keymap).
pub const SHIFT: u32 = 1 << 0;
pub const MOD_NAMES: [&str; 8] = [
    "Shift", "Lock", "Control", "Mod1", "Mod2", "Mod3", "Mod4", "Mod5",
];

/// The window manager whose configuration syntax is read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wm {
    I3,
    Sway,
}

/// What a binding is bound to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    /// `bindsym`: a keysym.
    Sym(u32),
    /// `bindcode`: a key code.
    Code(u32),
}

/// A keyboard binding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Binding {
    /// The binding mode it belongs to; top-level bindings are in "default".
    pub mode: String,
    /// Whether the mode is declared with `--pango_markup`.
    pub pango: bool,
    /// The options before the key combination (`--release` and the like).
    pub flags: Vec<String>,
    /// The modifiers, as a core modifier mask.
    pub mods: u32,
    /// The layout group named with a `GroupN` (or `Mode_switch`) modifier.
    pub group: Option<u32>,
    pub key: Key,
    /// The command, as written (variables expanded).
    pub command: String,
}

impl Binding {
    /// A `bindsym` binding the daemon keeps on the layout in use: one that
    /// names no layout group. `bindcode` bindings and group-specific ones are
    /// left as the user wrote them, and so are sway's `bindsym --to-code`
    /// ones, which sway itself binds to key codes.
    pub fn follows_layout(&self) -> Option<u32> {
        match self.key {
            Key::Sym(sym) if self.group.is_none() && !self.has_flag("--to-code") => Some(sym),
            _ => None,
        }
    }

    fn has_flag(&self, flag: &str) -> bool {
        self.flags.iter().any(|f| f == flag)
    }

    pub fn release(&self) -> bool {
        self.has_flag("--release")
    }
}

pub(super) fn bindings(statements: Vec<Statement>, wm: Wm) -> Vec<Binding> {
    statements
        .into_iter()
        .filter_map(|statement| binding(statement, wm))
        .collect()
}

fn binding(statement: Statement, wm: Wm) -> Option<Binding> {
    let line = &statement.text;
    let args = statement.arguments();
    let word = |i: usize| args.get(i).map(|&(s, e)| &line[s..e]);
    let code = match word(0) {
        Some("bindsym") => false,
        Some("bindcode") => true,
        _ => return None,
    };
    let mut i = 1;
    let mut flags = Vec::new();
    while let Some(flag) = word(i).filter(|flag| flag.starts_with("--")) {
        flags.push(flag.to_string());
        i += 1;
    }
    let (Some(keys), Some(&(command, _))) = (word(i), args.get(i + 1)) else {
        return None;
    };
    let (mods, group, key) = combo(keys, code, wm)?;
    let (mode, pango) = statement.mode.map_or_else(
        || ("default".to_string(), false),
        |mode| (mode.name, mode.pango),
    );
    Some(Binding {
        mode,
        pango,
        flags,
        mods,
        group,
        key,
        command: line[command..].trim().to_string(),
    })
}

/// The modifiers, group and key of a key combination such as
/// `Mod4+Shift+z`. Pointer buttons and combinations of several keys are
/// not keyboard bindings the daemon handles.
fn combo(combo: &str, code: bool, wm: Wm) -> Option<(u32, Option<u32>, Key)> {
    let parts: Vec<&str> = combo.split('+').collect();
    let (key, modifiers) = parts.split_last()?;
    let mut mods = 0;
    let mut group = None;
    for m in modifiers {
        match modifier(m, wm)? {
            Modifier::Mask(mask) => mods |= mask,
            Modifier::Group(g) => group = Some(g),
        }
    }
    let lower = key.to_ascii_lowercase();
    if let Some(n) = lower.strip_prefix("button") {
        if n.parse::<u32>().is_ok() {
            return None;
        }
    }
    if code {
        return key.parse().ok().map(|c| (mods, group, Key::Code(c)));
    }
    let flags = match wm {
        Wm::I3 => xkb::KEYSYM_NO_FLAGS,
        Wm::Sway => xkb::KEYSYM_CASE_INSENSITIVE,
    };
    match xkb::keysym_from_name(key, flags).raw() {
        0 => None,
        sym => Some((mods, group, Key::Sym(sym))),
    }
}

enum Modifier {
    Mask(u32),
    Group(u32),
}

fn modifier(name: &str, wm: Wm) -> Option<Modifier> {
    let lower = name.to_ascii_lowercase();
    let index = match lower.as_str() {
        "shift" => 0,
        "lock" | "caps" => 1,
        "control" | "ctrl" => 2,
        "mod1" | "alt" => 3,
        "mod2" => 4,
        "mod3" => 5,
        "mod4" | "super" | "logo" => 6,
        "mod5" => 7,
        "mode_switch" if wm == Wm::I3 => return Some(Modifier::Group(1)),
        _ => {
            let n = lower.strip_prefix("group")?.parse::<u32>().ok()?;
            return (1..=4).contains(&n).then(|| Modifier::Group(n - 1));
        }
    };
    Some(Modifier::Mask(1 << index))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wm_config::{self, read_sway};
    use std::{collections::HashMap, env, fs, path::Path};

    fn read(wm: Wm, text: &str) -> Vec<Binding> {
        let path = Path::new("/nonexistent/config");
        let statements = match wm {
            Wm::I3 => wm_config::read_reported(text, Some(path)),
            Wm::Sway => read_sway(path, text, |_| None),
        };
        bindings(statements, wm)
    }

    fn sym(name: &str) -> Key {
        Key::Sym(xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS).raw())
    }

    #[test]
    fn keysym_bindings_are_read_with_their_mode_flags_and_command() {
        let config = "set $mod Mod4\n\
            # bindsym $mod+q kill\n\
            bindsym $mod+Shift+z workspace \"layout room\"\n\
            bindsym --release $mod+y exec \\\n  notify-send y\n\
            mode --pango_markup \"edit mode\" {\n  bindsym $mod+Control+a nop; mode default\n}\n\
            bar {\n  bindsym button1 nop\n}\n";
        let bindings = read(Wm::Sway, config);
        assert_eq!(bindings.len(), 3);
        assert_eq!(bindings[0].mode, "default");
        assert_eq!(bindings[0].mods, (1 << 6) | SHIFT);
        assert_eq!(bindings[0].key, sym("z"));
        assert_eq!(bindings[0].command, "workspace \"layout room\"");
        assert_eq!(bindings[1].flags, vec!["--release"]);
        assert!(bindings[1].release());
        assert_eq!(bindings[1].command, "exec   notify-send y");
        assert_eq!(bindings[2].mode, "edit mode");
        assert!(bindings[2].pango);
        assert_eq!(bindings[2].mods, (1 << 6) | (1 << 2));
        assert_eq!(bindings[2].command, "nop; mode default");
    }

    #[test]
    fn group_bindings_bindcodes_and_buttons_are_told_apart() {
        let config = "bindsym Mod4+Group2+z nop\n\
            bindsym Mod4+Mode_switch+z nop\n\
            bindcode Mod4+38 nop\n\
            bindsym Mod4+button1 nop\n\
            bindsym Mod4+a+b nop\n";
        let bindings = read(Wm::I3, config);
        assert_eq!(bindings.len(), 3);
        let to_code = read(Wm::Sway, "bindsym --to-code Mod4+z nop\n");
        assert_eq!(to_code[0].follows_layout(), None);
        assert_eq!(bindings[0].group, Some(1));
        assert_eq!(bindings[0].follows_layout(), None);
        assert_eq!(bindings[1].group, Some(1));
        assert_eq!(bindings[2].key, Key::Code(38));
        assert_eq!(bindings[2].follows_layout(), None);
    }

    #[test]
    fn sway_variables_expand_longest_name_first() {
        let config = "set $m Mod1\nset $mod Mod4\nset $ws $mod-ws\n\
            bindsym $mod+a workspace $ws $$HOME\n";
        let bindings = read(Wm::Sway, config);
        assert_eq!(bindings[0].mods, 1 << 6);
        assert_eq!(bindings[0].command, "workspace Mod4-ws $HOME");
    }

    #[test]
    fn resources_set_variables_or_leave_their_defaults() {
        let config = "set_from_resource $mod wm.mod Mod4\n\
            set_from_resource $wm.binding.focus_child wm.binding.focus_child a\n\
            set_from_resource $ws1 wm.workspace.01.name \"1\"\n\
            set_from_resource $empty wm.empty\n\
            bindsym $mod+$wm.binding.focus_child workspace $ws1\n\
            bindsym $mod+$empty nop\n";
        let resources = HashMap::from([
            ("wm.binding.focus_child".to_string(), "c".to_string()),
            ("wm.workspace.01.name".to_string(), String::new()),
        ]);
        let bindings = bindings(
            read_sway(Path::new("/nonexistent/config"), config, |name| {
                resources.get(name).cloned()
            }),
            Wm::Sway,
        );
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[0].mods, 1 << 6);
        assert_eq!(bindings[0].key, sym("c"));
        assert_eq!(bindings[0].command, "workspace \"1\"");
    }

    #[test]
    fn includes_are_read_in_place_except_skipped_files() {
        let dir = env::temp_dir().join(format!("inputd-config-{}", std::process::id()));
        fs::create_dir_all(dir.join("config.d")).unwrap();
        fs::write(dir.join("config.d/10-a"), "bindsym Mod4+a nop a\n").unwrap();
        fs::write(dir.join("config.d/20-b"), "bindsym Mod4+b nop b\n").unwrap();
        fs::write(dir.join("generated"), "bindsym Mod4+g nop g\n").unwrap();
        let config = "include generated\nbindsym Mod4+z nop z\ninclude config.d/*\n";
        let bindings = bindings(
            wm_config::read_sway_skipping(&dir.join("config"), config, &dir.join("generated")),
            Wm::Sway,
        );
        let commands: Vec<&str> = bindings.iter().map(|b| b.command.as_str()).collect();
        assert_eq!(commands, ["nop z", "nop a", "nop b"]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
