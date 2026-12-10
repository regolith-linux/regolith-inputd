//! Reads the key bindings sway's own configuration declares in the default
//! mode, so that GNOME shortcuts can leave those combinations alone.
//!
//! sway's IPC cannot list the bindings it holds: GET_CONFIG returns only the
//! main file, as written, and Regolith's main file binds no key itself; its
//! bindings come from `include`d partials, with keys and modifiers taken from
//! `set_from_resource` variables. So only the commands that decide which
//! keys the default mode binds are read: `include` (expanded by wordexp(3),
//! as sway expands it), `set`, `set_from_resource`, `mode` and
//! `bindsym`/`unbindsym`. Everything else is skipped. Bindings by key code
//! (`bindcode`, `--to-code`), per-device bindings and mouse bindings are not
//! read: they are never the same binding as a shortcut.

use gio::{prelude::*, BusType, Cancellable, DBusCallFlags};
use log::{debug, info};
use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::ffi::{CStr, CString};
use std::fs;
use std::path::{Path, PathBuf};
use swayipc::Connection as SwayConnection;

#[link(name = "xkbcommon")]
extern "C" {
    fn xkb_keysym_from_name(name: *const libc::c_char, flags: libc::c_int) -> u32;
}

/// `XKB_KEYSYM_CASE_INSENSITIVE`, the flag sway looks keysyms up with.
const XKB_KEYSYM_CASE_INSENSITIVE: libc::c_int = 1 << 0;

/// The keysym sway binds for a key name: looked up the way sway looks it up,
/// so that aliases (`Prior` and `Page_Up`), letter case and numeric values
/// (`0xff0d`) give the same keysym. `None` for a name sway does not know.
fn keysym(name: &str) -> Option<u32> {
    let name = CString::new(name).ok()?;
    // SAFETY: `name` is a valid NUL-terminated string for the whole call.
    let keysym = unsafe { xkb_keysym_from_name(name.as_ptr(), XKB_KEYSYM_CASE_INSENSITIVE) };
    // XKB_KEY_NoSymbol
    (keysym != 0).then_some(keysym)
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
    fn from_bindsym(args: &[String], unbind: bool) -> Option<BindingId> {
        let (mut release, mut locked, mut inhibited) = (false, false, false);
        let mut args = args.iter();
        let combo = loop {
            match args.next()?.as_str() {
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
    let path = PathBuf::from(sway.get_version()?.loaded_config_file_name);
    // The main file as sway read it, even if it has been edited since.
    let text = match sway.get_config() {
        Ok(config) => config.config,
        Err(e) => {
            debug!("sway did not send its configuration ({e}), reading {path:?}");
            fs::read_to_string(&path)?
        }
    };
    let mut reader = Reader::new(trawl_resource);
    reader.read_main(&path, &text);
    info!(
        "sway's configuration {path:?} binds {} combinations in the default mode",
        reader.bindings.len()
    );
    Ok(reader.bindings)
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

/// Splits a line into arguments on whitespace outside quotes and criteria
/// brackets, keeping the quotes, as sway does.
fn split_args(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote = None;
    let mut brackets = false;
    let mut escaped = false;
    for c in line.chars() {
        match (c, quote) {
            _ if escaped => escaped = false,
            ('\\', _) => escaped = true,
            ('"' | '\'', None) if !brackets => quote = Some(c),
            (c, Some(q)) if c == q => quote = None,
            ('[', None) => brackets = true,
            (']', None) => brackets = false,
            (c, None) if c.is_whitespace() && !brackets => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
                continue;
            }
            _ => (),
        }
        current.push(c);
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// An argument without the quotes around it.
fn unquote(arg: &str) -> &str {
    for q in ['"', '\''] {
        if let Some(inner) = arg.strip_prefix(q).and_then(|a| a.strip_suffix(q)) {
            return inner;
        }
    }
    arg
}

/// A configuration being read, as far as its default-mode bindings go.
struct Reader<R> {
    /// `set` variables, names with their `$`, longest name first: sway
    /// replaces the longest variable name that matches.
    variables: Vec<(String, String)>,
    /// Every file read so far: sway reads a file at most once per load.
    chain: Vec<PathBuf>,
    /// The default mode's keysym bindings.
    bindings: BTreeSet<BindingId>,
    /// Answers `set_from_resource` lookups, each resource once per read.
    resource: R,
    resources: BTreeMap<String, Option<String>>,
}

impl<R: FnMut(&str) -> Option<String>> Reader<R> {
    fn new(resource: R) -> Self {
        Reader {
            variables: Vec::new(),
            chain: Vec::new(),
            bindings: BTreeSet::new(),
            resource,
            resources: BTreeMap::new(),
        }
    }

    /// Reads the main configuration file, `path`, whose text is `text`.
    fn read_main(&mut self, path: &Path, text: &str) {
        self.chain
            .push(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        self.read(path, text);
    }

    /// Reads a file's lines as sway does: joining lines that end in a
    /// backslash, skipping comments, and prefixing the lines inside a
    /// `{ }` block (`mode "resize" {`) with the block's opening.
    fn read(&mut self, path: &Path, text: &str) {
        let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        let mut blocks: Vec<String> = Vec::new();
        let mut lines = text.lines().peekable();
        while let Some(first) = lines.next() {
            let mut line = first.to_string();
            while line.ends_with('\\') {
                let Some(next) = lines.next() else { break };
                line.pop();
                line.push_str(next);
            }
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // An opening brace alone on the next line belongs to this one.
            let brace =
                !line.ends_with(['{', '}']) && lines.peek().is_some_and(|next| next.trim() == "{");
            if brace {
                lines.next();
            }
            let mut args = split_args(line);
            if brace {
                args.push("{".into());
            }
            match args.last().map(String::as_str) {
                Some("{") => {
                    args.pop();
                    blocks.push(args.join(" "));
                    continue;
                }
                Some("}") => {
                    blocks.pop();
                    continue;
                }
                _ => (),
            }
            let mut full = split_args(&blocks.join(" "));
            full.extend(args);
            self.command(&dir, full);
        }
    }

    /// Runs one configuration command, as far as bindings are concerned.
    fn command(&mut self, dir: &Path, args: Vec<String>) {
        // In a mode block, or a one-line `mode <name> <command>`: variables
        // are global, bindings belong to that mode.
        let (mode, args) = match args.first().map(String::as_str) {
            Some("mode") => {
                let rest = args.iter().skip(1).skip_while(|a| *a == "--pango_markup");
                let mut rest: Vec<String> = rest.cloned().collect();
                if rest.len() < 2 {
                    // `mode <name>` alone: sway runs it after loading.
                    return;
                }
                (unquote(&rest.remove(0)).to_string(), rest)
            }
            _ => (DEFAULT_MODE.to_string(), args),
        };
        let Some((name, rest)) = args.split_first() else {
            return;
        };
        match name.as_str() {
            // The variable a `set` defines is not replaced.
            "set" | "set_from_resource" if rest.len() >= 2 => {
                let value = self.replace_variables(&rest[1..].join(" "));
                let mut value_args = split_args(&value);
                if name == "set_from_resource" && !value_args.is_empty() {
                    let resource = value_args.remove(0);
                    if let Some(found) = self.lookup(&resource) {
                        value_args = vec![found];
                    }
                }
                self.set(&rest[0], value_args.join(" "));
            }
            "include" if mode == DEFAULT_MODE && !rest.is_empty() => {
                let paths = split_args(&self.replace_variables(&rest.join(" ")));
                let paths: Vec<&str> = paths.iter().map(|p| unquote(p)).collect();
                self.include(dir, &paths.join(" "));
            }
            "bindsym" | "unbindsym" if mode == DEFAULT_MODE => {
                let args = split_args(&self.replace_variables(&rest.join(" ")));
                let unbind = name == "unbindsym";
                match BindingId::from_bindsym(&args, unbind) {
                    Some(id) if unbind => self.bindings.remove(&id),
                    Some(id) => self.bindings.insert(id),
                    None => false,
                };
            }
            _ => (),
        }
    }

    fn set(&mut self, name: &str, value: String) {
        if !name.starts_with('$') {
            return;
        }
        match self.variables.iter_mut().find(|(n, _)| n == name) {
            Some((_, old)) => *old = value,
            None => {
                self.variables.push((name.to_string(), value));
                self.variables
                    .sort_by_key(|(name, _)| std::cmp::Reverse(name.len()));
            }
        }
    }

    fn lookup(&mut self, resource: &str) -> Option<String> {
        if let Some(value) = self.resources.get(resource) {
            return value.clone();
        }
        let value = (self.resource)(resource);
        self.resources.insert(resource.to_string(), value.clone());
        value
    }

    /// Replaces `$name` with the variable's value, longest name first, as
    /// sway does before running a command.
    fn replace_variables(&self, line: &str) -> String {
        let mut replaced = String::with_capacity(line.len());
        let mut rest = line;
        while let Some(at) = rest.find('$') {
            replaced.push_str(&rest[..at]);
            let from = &rest[at..];
            match self
                .variables
                .iter()
                .find(|(n, _)| from.starts_with(n.as_str()))
            {
                Some((name, value)) => {
                    replaced.push_str(value);
                    rest = &from[name.len()..];
                }
                None => {
                    replaced.push('$');
                    rest = &from[1..];
                }
            }
        }
        replaced + rest
    }

    /// `include <paths>`: every file the paths expand to, in the order sway
    /// reads them, each file once.
    fn include(&mut self, dir: &Path, paths: &str) {
        for path in wordexp(paths, dir) {
            let Ok(real) = fs::canonicalize(&path) else {
                debug!("{path:?} not found");
                continue;
            };
            if self.chain.contains(&real) {
                continue;
            }
            match fs::read_to_string(&real) {
                Ok(text) => {
                    self.chain.push(real.clone());
                    self.read(&real, &text);
                }
                Err(e) => debug!("Cannot read {real:?}: {e}"),
            }
        }
    }
}

/// The C library's wordexp(3), which the libc crate this daemon builds with
/// does not declare.
mod c {
    #[repr(C)]
    pub struct WordexpT {
        pub we_wordc: libc::size_t,
        pub we_wordv: *mut *mut libc::c_char,
        pub we_offs: libc::size_t,
    }

    extern "C" {
        pub fn wordexp(
            words: *const libc::c_char,
            result: *mut WordexpT,
            flags: libc::c_int,
        ) -> libc::c_int;
        pub fn wordfree(result: *mut WordexpT);
    }

    /// `WRDE_NOCMD`: the daemon never runs a command substitution.
    pub const WRDE_NOCMD: libc::c_int = 1 << 2;
}

/// Expands an `include` argument with wordexp(3), as sway does. sway expands
/// it from the including file's directory; this daemon has threads, so a
/// relative path gets that directory in front instead, escaped.
fn wordexp(paths: &str, dir: &Path) -> Vec<PathBuf> {
    let mut words = String::new();
    if !paths.starts_with(['/', '~', '$']) {
        for c in dir.to_string_lossy().chars() {
            if !(c.is_alphanumeric() || "/._-".contains(c)) {
                words.push('\\');
            }
            words.push(c);
        }
        words.push('/');
    }
    words.push_str(paths);
    let Ok(words) = CString::new(words) else {
        return Vec::new();
    };
    let mut result = c::WordexpT {
        we_wordc: 0,
        we_wordv: std::ptr::null_mut(),
        we_offs: 0,
    };
    // SAFETY: `words` is NUL-terminated and `result` is valid for writes.
    if unsafe { c::wordexp(words.as_ptr(), &mut result, c::WRDE_NOCMD) } != 0 {
        info!("Not following include {paths:?}: wordexp(3) refuses it");
        return Vec::new();
    }
    let found = (0..result.we_wordc)
        // SAFETY: wordexp(3) set `we_wordc` valid NUL-terminated strings.
        .map(|i| unsafe { CStr::from_ptr(*result.we_wordv.add(i)) })
        .map(|word| dir.join(word.to_string_lossy().as_ref()))
        .collect();
    // SAFETY: `result` was filled in by a successful wordexp(3).
    unsafe { c::wordfree(&mut result) };
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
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
        let mut reader = Reader::new(|name: &str| resources.get(name).cloned());
        reader.read_main(&path, &text);
        reader.bindings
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
        let args = |line: &str| -> Vec<String> { line.split(' ').map(String::from).collect() };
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
        let mut reader = Reader::new(|_: &str| None);
        reader.set("$m", "a".into());
        reader.set("$mod", "Mod4".into());
        assert_eq!(reader.replace_variables("$mod+$m $x"), "Mod4+a $x");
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
        let _env = ENV.lock().unwrap_or_else(|e| e.into_inner());
        std::env::set_var("INPUTD_SWAY_CONFIG_TEST", dir.0.join("env"));
        let path = dir.0.join("config");
        let mut reader = Reader::new(|_: &str| None);
        reader.read_main(&path, &fs::read_to_string(&path).unwrap());
        assert_eq!(
            reader.bindings,
            BTreeSet::from([id("Mod4+F1"), id("Mod4+F2"), id("Mod4+F3"), id("Mod4+F4")])
        );
        assert!(!dir.0.join("ran").exists(), "a command substitution ran");
    }
}
