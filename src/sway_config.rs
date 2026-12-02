//! Reads the key bindings sway's own configuration declares in the default
//! mode, so that GNOME shortcuts can leave those combinations alone.
//!
//! sway cannot list the bindings it holds, so the configuration is read the
//! way sway reads it: from the main file sway reports as loaded (its text as
//! sway loaded it), following `include` lines, `set` and `set_from_resource`
//! variables, `mode` blocks and `unbindsym` lines. `include` paths are
//! expanded with sway's own environment and the C library's glob(3), as
//! sway's wordexp(3) expands them. Bindings by key code (`bindcode`,
//! `--to-code`), per-device bindings and mouse bindings are not read: they
//! are never the same binding as a shortcut.

use gio::{prelude::*, BusType, Cancellable, DBusCallFlags};
use log::{debug, info};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::error::Error;
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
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

/// The whitespace sway splits commands on.
const WHITESPACE: &[char] = &[' ', '\t', '\n', '\r', '\x0b', '\x0c'];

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
            } else if is_mouse_button(part) {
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

/// Whether sway reads a key name in a `bindsym` as a mouse button.
fn is_mouse_button(name: &str) -> bool {
    name.starts_with("BTN_")
        || name
            .strip_prefix("button")
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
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
    // sway expanded `include` paths with its own environment.
    let environment = sway_environment();
    let env = |name: &str| match &environment {
        Some(environment) => environment.get(name).cloned(),
        None => std::env::var(name).ok(),
    };
    let mut reader = Reader::new(trawl_resource, env);
    reader.read_main(&path, &text);
    info!(
        "sway's configuration {path:?} binds {} combinations in the default mode",
        reader.bindings.len()
    );
    Ok(reader.bindings)
}

/// The environment sway started with, read from `/proc` for the process at
/// the other end of sway's IPC socket. `None` when it cannot be read; the
/// daemon's own environment stands in for it then.
fn sway_environment() -> Option<HashMap<String, String>> {
    let stream: UnixStream = match SwayConnection::new() {
        Ok(connection) => connection.into(),
        Err(e) => {
            debug!("Cannot connect to sway to find its process: {e}");
            return None;
        }
    };
    let mut credentials = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut length = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: `credentials` and `length` are valid for writes of the sizes
    // given, and the descriptor stays open for the call.
    let status = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            (&mut credentials as *mut libc::ucred).cast(),
            &mut length,
        )
    };
    if status != 0 || credentials.pid <= 0 {
        debug!(
            "Cannot find sway's process: {}",
            std::io::Error::last_os_error()
        );
        return None;
    }
    let path = format!("/proc/{}/environ", credentials.pid);
    match fs::read(&path) {
        Ok(environ) => Some(
            environ
                .split(|&b| b == 0)
                .filter_map(|entry| {
                    let entry = std::str::from_utf8(entry).ok()?;
                    let (name, value) = entry.split_once('=')?;
                    Some((name.to_string(), value.to_string()))
                })
                .collect(),
        ),
        Err(e) => {
            debug!("Cannot read sway's environment from {path}: {e}");
            None
        }
    }
}

/// Asks the session's resource service for `name`, as sway's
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

/// Splits a command into arguments as sway does: on whitespace outside
/// quotes and criteria brackets, keeping quotes and escapes.
fn split_args(line: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let (mut in_string, mut in_char, mut in_brackets, mut escaped) = (false, false, false, false);
    for c in line.chars() {
        match c {
            '"' if !in_char && !escaped => in_string = !in_string,
            '\'' if !in_string && !escaped => in_char = !in_char,
            '[' if !in_string && !in_char && !in_brackets && !escaped => in_brackets = true,
            ']' if !in_string && !in_char && in_brackets && !escaped => in_brackets = false,
            '\\' => {
                escaped = !escaped;
                current.push(c);
                continue;
            }
            c if WHITESPACE.contains(&c) && !in_string && !in_char && !in_brackets && !escaped => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
                continue;
            }
            _ => (),
        }
        escaped = false;
        current.push(c);
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// Removes the quote characters that are not escaped, as sway does for most
/// commands' arguments.
fn strip_quotes(arg: &str) -> String {
    let mut stripped = String::with_capacity(arg.len());
    let (mut in_string, mut in_char, mut escaped) = (false, false, false);
    for c in arg.chars() {
        match c {
            '\'' if !in_string && !escaped => in_char = !in_char,
            '"' if !in_char && !escaped => in_string = !in_string,
            '\\' => {
                escaped = !escaped;
                stripped.push(c);
            }
            _ => {
                escaped = false;
                stripped.push(c);
            }
        }
    }
    stripped
}

/// Resolves backslash escapes in an argument as sway's `unescape_string`
/// does. Only the C escapes it knows are replaced; any other backslash stays
/// where it is, so that `include` hands `escaped\ name.conf` to wordexp(3)
/// as one word.
fn unescape(arg: &str) -> String {
    let bytes = arg.as_bytes();
    // `None` for a byte sway blanks out and then drops.
    let mut out: Vec<Option<u8>> = bytes.iter().copied().map(Some).collect();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            i += 1;
            continue;
        }
        i += 1;
        let Some(&next) = bytes.get(i) else { break };
        let replacement = match next {
            // The argument ends at the first byte blanked out so far.
            b'0' => {
                out[i - 1] = None;
                out.truncate(out.iter().position(Option::is_none).unwrap_or(out.len()));
                break;
            }
            b'a' => Some(0x07),
            b'b' => Some(0x08),
            b'f' => Some(0x0c),
            b'n' => Some(b'\n'),
            b'r' => Some(b'\r'),
            b't' => Some(b'\t'),
            b'v' => Some(0x0b),
            b'\\' => Some(b'\\'),
            b'\'' | b'"' | b'?' => Some(next),
            b'x' => {
                // sway reads up to two decimal digits, as hex digits.
                let digit = |at: usize| {
                    bytes
                        .get(at)
                        .filter(|b| b.is_ascii_digit())
                        .map(|b| b - b'0')
                };
                let mut value = 0_u8;
                let mut digits = 0;
                if let Some(high) = digit(i + 1) {
                    value = high;
                    digits = 1;
                    if let Some(low) = digit(i + 2) {
                        value = value * 0x10 + low;
                        digits = 2;
                    }
                }
                out[i - 1] = (value != 0).then_some(value);
                out[i..=i + digits].fill(None);
                if digits > 0 {
                    // sway's loop stops at the digit it blanked out.
                    break;
                }
                i += 1;
                continue;
            }
            // Not an escape sway knows: both bytes stay.
            _ => None,
        };
        if let Some(byte) = replacement {
            out[i - 1] = Some(byte);
            out[i] = None;
        }
        i += 1;
    }
    let bytes: Vec<u8> = out.into_iter().flatten().collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// A configuration being read, with what sway would have set up so far.
struct Reader<R, E> {
    /// `set` variables, names with their `$`, longest name first: sway
    /// replaces the longest variable name that matches.
    variables: Vec<(String, String)>,
    /// Every file read so far: sway reads a file at most once per load.
    chain: Vec<PathBuf>,
    /// The mode top-level bindings go to.
    current_mode: String,
    modes: BTreeSet<String>,
    /// The default mode's keysym bindings.
    bindings: BTreeSet<BindingId>,
    /// Answers `set_from_resource` lookups.
    resource: R,
    /// Answers environment variable lookups for `include` paths.
    env: E,
    /// Resources already looked up during this read.
    resources: BTreeMap<String, Option<String>>,
}

impl<R, E> Reader<R, E>
where
    R: FnMut(&str) -> Option<String>,
    E: Fn(&str) -> Option<String>,
{
    fn new(resource: R, env: E) -> Self {
        Reader {
            variables: Vec::new(),
            chain: Vec::new(),
            current_mode: DEFAULT_MODE.to_string(),
            modes: BTreeSet::from([DEFAULT_MODE.to_string()]),
            bindings: BTreeSet::new(),
            resource,
            env,
            resources: BTreeMap::new(),
        }
    }

    /// Reads the main configuration file, `path`, whose text is `text`.
    fn read_main(&mut self, path: &Path, text: &str) {
        self.chain
            .push(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        self.read(path, text);
    }

    /// Reads a configuration file's lines as sway does: joining lines that
    /// end in a backslash, skipping comments, and prefixing the lines inside
    /// a `{ }` block with the block's opening.
    fn read(&mut self, path: &Path, text: &str) {
        let dir = path.parent().unwrap_or(Path::new("/")).to_path_buf();
        let mut blocks: Vec<String> = Vec::new();
        let mut lines = text.lines();
        while let Some(first) = lines.next() {
            let mut line = first.to_string();
            while line.ends_with('\\') {
                let Some(next) = lines.next() else { break };
                line.pop();
                line.push_str(next);
            }
            let line = line.trim_matches(WHITESPACE);
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            // An opening brace alone on the next line belongs to this one.
            let mut brace = false;
            if !line.ends_with(['{', '}']) {
                let mut ahead = lines.clone();
                if let Some(next) = ahead.find(|l| !l.trim_matches(WHITESPACE).is_empty()) {
                    if next.trim_matches(WHITESPACE) == "{" {
                        lines = ahead;
                        brace = true;
                    }
                }
            }
            let expanded = match blocks.first() {
                Some(block) => format!("{block} {line}"),
                None => line.to_string(),
            } + if brace { " {" } else { "" };
            let args = split_args(&expanded);
            match args.last().map(String::as_str) {
                None => continue,
                Some("{") if args.len() > 1 => {
                    blocks.insert(0, args[..args.len() - 1].join(" "));
                    continue;
                }
                Some("}") => {
                    if !blocks.is_empty() {
                        blocks.remove(0);
                    }
                    continue;
                }
                _ => (),
            }
            self.command(&dir, args);
        }
    }

    /// Runs one configuration command, as far as bindings are concerned.
    fn command(&mut self, dir: &Path, mut args: Vec<String>) {
        let name = args[0].clone();
        let is_set = matches!(name.as_str(), "set" | "set_from_resource");
        if !is_set && !matches!(name.as_str(), "include" | "bindsym" | "unbindsym" | "mode") {
            return;
        }
        // The variable a `set` defines is not replaced: sway escapes it.
        if is_set && args.len() > 1 && args[1].starts_with('$') {
            args[1].insert(0, '$');
        }
        let mut args = split_args(&self.replace_variables(&args.join(" ")));
        // sway keeps the quotes of `set`, `set_from_resource`, `mode` and
        // `bindsym` arguments, and leaves the variable a `set` defines as it
        // is.
        let keep_quotes = is_set || matches!(name.as_str(), "mode" | "bindsym");
        for arg in args.iter_mut().skip(if is_set { 2 } else { 1 }) {
            // Only an argument that starts with a quote loses its quotes.
            if !keep_quotes && arg.starts_with(['"', '\'']) {
                *arg = strip_quotes(arg);
            }
            *arg = unescape(arg);
        }
        let args = &args[1..];
        match name.as_str() {
            "set" if args.len() >= 2 => self.set(&args[0], args[1..].join(" ")),
            "set_from_resource" if args.len() >= 2 => {
                let value = self.lookup(&args[1]);
                self.set(&args[0], value.unwrap_or_else(|| args[2..].join(" ")));
            }
            "include" if !args.is_empty() => self.include(dir, &args.join(" ")),
            "bindsym" | "unbindsym" => {
                let mode = self.current_mode.clone();
                self.bind(&mode, &name, args);
            }
            "mode" => self.mode(args),
            _ => (),
        }
    }

    /// `mode [--pango_markup] <name> [bindsym|unbindsym|set ...]`: a binding
    /// in that mode, a variable (sway's variables are global, wherever they
    /// are set), or, alone, a switch to that mode for the lines that follow.
    fn mode(&mut self, mut args: &[String]) {
        if args.first().map(String::as_str) == Some("--pango_markup") {
            args = &args[1..];
        }
        let Some((name, rest)) = args.split_first() else {
            return;
        };
        let name = strip_quotes(name);
        if rest.is_empty() {
            if self.modes.contains(&name) {
                self.current_mode = name;
            }
            return;
        }
        self.modes.insert(name.clone());
        match rest.split_first().map(|(c, a)| (c.as_str(), a)) {
            Some((command @ ("bindsym" | "unbindsym"), args)) => self.bind(&name, command, args),
            Some(("set", args)) if args.len() >= 2 => self.set(&args[0], args[1..].join(" ")),
            _ => (),
        }
    }

    fn bind(&mut self, mode: &str, command: &str, args: &[String]) {
        if mode != DEFAULT_MODE {
            return;
        }
        let unbind = command == "unbindsym";
        if let Some(id) = BindingId::from_bindsym(args, unbind) {
            if unbind {
                self.bindings.remove(&id);
            } else {
                self.bindings.insert(id);
            }
        }
    }

    fn set(&mut self, name: &str, value: String) {
        let name = if name.starts_with('$') {
            name.to_string()
        } else {
            format!("${name}")
        };
        match self.variables.iter_mut().find(|(n, _)| *n == name) {
            Some((_, old)) => *old = value,
            None => {
                self.variables.push((name, value));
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

    /// Replaces `$name` with the variable's value wherever it appears, as
    /// sway does before running a command. `$$` stands for `$`, and an
    /// escaped `\$` is left alone.
    fn replace_variables(&self, line: &str) -> String {
        let mut replaced = String::with_capacity(line.len());
        let mut rest = line;
        while let Some(at) = rest.find('$') {
            let (before, from) = rest.split_at(at);
            replaced.push_str(before);
            if replaced.ends_with('\\') && !replaced.ends_with("\\\\") {
                replaced.push('$');
                rest = &from[1..];
            } else if let Some(after) = from.strip_prefix("$$") {
                replaced.push('$');
                rest = after;
            } else if let Some((name, value)) = self
                .variables
                .iter()
                .find(|(name, _)| from.starts_with(name.as_str()))
            {
                replaced.push_str(value);
                rest = &from[name.len()..];
            } else {
                replaced.push('$');
                rest = &from[1..];
            }
        }
        replaced.push_str(rest);
        replaced
    }

    /// `include <paths>`: every file the paths expand to, relative to the
    /// including file's directory, in the order sway expands them.
    fn include(&mut self, dir: &Path, paths: &str) {
        let Some(paths) = expand_words(paths, dir, &self.env) else {
            info!("Not following include {paths:?}: sway's expansion of it is not supported");
            return;
        };
        for path in paths {
            let full = dir.join(&path);
            let Ok(real) = fs::canonicalize(&full) else {
                debug!("{full:?} not found");
                continue;
            };
            if self.chain.contains(&real) {
                debug!("{real:?} already included once, not including it again");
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

/// Expands an `include` argument the way sway's `wordexp` does: into words
/// split on blanks outside quotes, with `~` and environment variables
/// expanded, and glob patterns replaced by the paths they match (relative
/// patterns from `dir`), sorted. `None` for what is not supported: command
/// substitution, or characters `wordexp` refuses.
fn expand_words<E>(input: &str, dir: &Path, env: &E) -> Option<Vec<PathBuf>>
where
    E: Fn(&str) -> Option<String>,
{
    // Each word as (text, whether each character is quoted).
    let mut words: Vec<Vec<(char, bool)>> = Vec::new();
    let mut word: Vec<(char, bool)> = Vec::new();
    let mut in_word = false;
    let (mut single, mut double) = (false, false);
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' if !double => {
                single = !single;
                in_word = true;
            }
            '"' if !single => {
                double = !double;
                in_word = true;
            }
            '\\' if !single => {
                let next = chars.next()?;
                word.push((next, true));
                in_word = true;
            }
            '`' if !single => return None,
            '$' if !single => {
                if chars.peek() == Some(&'(') {
                    return None;
                }
                let name: String = if chars.peek() == Some(&'{') {
                    chars.next();
                    let name: String = chars.by_ref().take_while(|&c| c != '}').collect();
                    name
                } else {
                    let mut name = String::new();
                    while let Some(&c) = chars.peek() {
                        if c.is_ascii_alphanumeric() || c == '_' {
                            name.push(c);
                            chars.next();
                        } else {
                            break;
                        }
                    }
                    if name.is_empty() {
                        word.push(('$', double));
                        in_word = true;
                        continue;
                    }
                    name
                };
                let value = env(&name).unwrap_or_default();
                word.extend(value.chars().map(|c| (c, double)));
                in_word = true;
            }
            '~' if !single && !double && word.is_empty() && !in_word => {
                let user: String =
                    std::iter::from_fn(|| chars.next_if(|&c| c != '/' && !WHITESPACE.contains(&c)))
                        .collect();
                if !user.is_empty() {
                    // Another user's home directory: not something a
                    // session configuration relies on.
                    return None;
                }
                let home = env("HOME")?;
                word.extend(home.chars().map(|c| (c, true)));
                in_word = true;
            }
            c if !single && !double && WHITESPACE.contains(&c) => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            '|' | '&' | ';' | '<' | '>' | '(' | ')' | '{' | '}' if !single && !double => {
                return None
            }
            c => {
                word.push((c, single || double));
                in_word = true;
            }
        }
    }
    if single || double {
        return None;
    }
    if in_word {
        words.push(word);
    }
    let mut paths = Vec::new();
    for word in words {
        let is_pattern = word
            .iter()
            .any(|&(c, quoted)| !quoted && matches!(c, '*' | '?' | '['));
        let literal: String = word.iter().map(|&(c, _)| c).collect();
        let matches = if is_pattern {
            glob(&word, dir)
        } else {
            Vec::new()
        };
        if matches.is_empty() {
            // Not a pattern, or one that matches nothing: wordexp keeps the
            // word as it is.
            paths.push(PathBuf::from(literal));
        } else {
            paths.extend(matches);
        }
    }
    Some(paths)
}

/// The paths a glob pattern matches, relative ones from `dir`, as the C
/// library's glob(3) finds and sorts them for sway's wordexp(3). Each
/// character is marked quoted (literal) or not.
fn glob(pattern: &[(char, bool)], dir: &Path) -> Vec<PathBuf> {
    /// Adds `c` to a glob pattern, escaped if it would mean something else.
    fn push_literal(pattern: &mut Vec<u8>, c: &[u8]) {
        if matches!(c, b"*" | b"?" | b"[" | b"]" | b"\\") {
            pattern.push(b'\\');
        }
        pattern.extend_from_slice(c);
    }
    let relative = pattern.first().map(|&(c, _)| c) != Some('/');
    let mut bytes = Vec::new();
    let mut prefix_len = 0;
    if relative {
        // glob(3) resolves relative patterns from the current directory,
        // which sway had changed to the including file's directory; this
        // daemon has threads, so the directory goes into the pattern.
        let dir = dir.as_os_str().as_bytes();
        for b in dir.chunks(1) {
            push_literal(&mut bytes, b);
        }
        if !dir.ends_with(b"/") {
            bytes.push(b'/');
        }
        prefix_len = dir.len() + usize::from(!dir.ends_with(b"/"));
    }
    let mut buffer = [0_u8; 4];
    for &(c, quoted) in pattern {
        let c = c.encode_utf8(&mut buffer).as_bytes();
        if quoted {
            push_literal(&mut bytes, c);
        } else {
            bytes.extend_from_slice(c);
        }
    }
    let Ok(pattern) = CString::new(bytes) else {
        return Vec::new();
    };
    // SAFETY: an all-zero glob_t is the documented initial state.
    let mut found: libc::glob_t = unsafe { std::mem::zeroed() };
    // SAFETY: `pattern` is NUL-terminated and `found` is valid for writes.
    let status = unsafe { libc::glob(pattern.as_ptr(), 0, None, &mut found) };
    let mut paths = Vec::new();
    if status == 0 {
        for i in 0..found.gl_pathc {
            // SAFETY: glob(3) set gl_pathc valid NUL-terminated strings.
            let path = unsafe { CStr::from_ptr(*found.gl_pathv.add(i)) }.to_bytes();
            // The matches as sway saw them: relative to the including file.
            let path = if relative {
                &path[prefix_len.min(path.len())..]
            } else {
                path
            };
            paths.push(PathBuf::from(OsStr::from_bytes(path)));
        }
    }
    // SAFETY: `found` was filled in by glob(3) or is still all zero.
    unsafe { libc::globfree(&mut found) };
    paths
}

#[cfg(test)]
mod tests {
    use super::*;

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
    /// `set_from_resource` and `env` the environment.
    fn bindings(
        dir: &Path,
        resources: &[(&str, &str)],
        env: &[(&str, &str)],
    ) -> BTreeSet<BindingId> {
        let resources: HashMap<String, String> = resources
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let path = dir.join("config");
        let text = fs::read_to_string(&path).unwrap();
        let mut reader = Reader::new(
            |name: &str| resources.get(name).cloned(),
            |name: &str| env.get(name).cloned(),
        );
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
                     include $HOME/home.conf\n\
                     mode \"resize\" {\n\
                         bindsym $mod+F12 exec y\n\
                         unbindsym $mod+Return\n\
                     }\n\
                     mode resize\n\
                     {\n\
                     bindsym $mod+F11 exec z\n\
                     }\n\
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
                (
                    "home/home.conf",
                    "bindsym ctrl+$mod+F8 exec c\ninclude ~/../config\n",
                ),
            ],
        );
        let home = dir.0.join("home");
        let found = bindings(&dir.0, &[], &[("HOME", home.to_str().unwrap())]);
        let expected = BTreeSet::from([
            id("Mod4+Return"),
            BindingId::new("Mod4+z", true, false).unwrap(),
            id("Mod1+F9"),
            id("Control+Mod1+F8"),
            id("Mod1+a"),
        ]);
        assert_eq!(found, expected);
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
            bindings(&dir.0, &[], &[]),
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
            bindings(&dir.0, &[("sb.key", "Return")], &[]),
            BTreeSet::from([id("Mod4+Return"), id("Mod4+F11")])
        );
        assert_eq!(
            bindings(&dir.0, &[], &[]),
            BTreeSet::from([id("Mod4+F10"), id("Mod4+F11")])
        );
    }

    #[test]
    fn resource_arguments_keep_their_quotes_like_set() {
        // sway-regolith passes `set_from_resource` arguments on with their
        // quotes, as it does for `set`: a quoted resource name is looked up
        // with its quotes, and a quoted fallback value keeps them, so sway
        // rejects `Mod4+"F9"`, just as it does after `set $q "F9"`.
        let dir = Scratch::new(
            "resourcequotes",
            &[(
                "config",
                "set_from_resource $named \"sb.key\" F10\n\
                 set_from_resource $quoted sb.absent \"F9\"\n\
                 set $q \"F8\"\n\
                 bindsym Mod4+$named exec a\n\
                 bindsym Mod4+$quoted exec b\n\
                 bindsym Mod4+$q exec c\n",
            )],
        );
        assert_eq!(
            bindings(&dir.0, &[("sb.key", "Return"), ("\"sb.key\"", "F7")], &[]),
            BTreeSet::from([id("Mod4+F7")])
        );
    }

    #[test]
    fn longest_variable_name_wins_and_dollars_escape() {
        let reader = {
            let mut reader = Reader::new(|_: &str| None, |_: &str| None);
            reader.set("$m", "a".into());
            reader.set("$mod", "Mod4".into());
            reader
        };
        assert_eq!(
            reader.replace_variables("$mod+$m $$mod \\$m"),
            "Mod4+a $mod \\$m"
        );
    }

    #[test]
    fn arguments_unescape_like_sway() {
        assert_eq!(unescape("a\\nb\\tc"), "a\nb\tc");
        assert_eq!(unescape("q\\\"q \\\\ \\'"), "q\"q \\ '");
        // Escapes sway does not know keep their backslash.
        assert_eq!(unescape("escaped\\ keys.conf"), "escaped\\ keys.conf");
        assert_eq!(unescape("x\\[1\\].conf"), "x\\[1\\].conf");
        assert_eq!(unescape("cut\\0here"), "cut");
        assert_eq!(unescape("a\\x41rest"), "a\u{41}rest");
        assert_eq!(unescape("trailing\\"), "trailing\\");
    }

    #[test]
    fn include_keeps_escaped_and_inner_quoted_spaces() {
        let dir = Scratch::new(
            "escaped",
            &[
                (
                    "config",
                    "include escaped\\ keys.conf\n\
                     include ./\"quoted dir\"/*.conf\n\
                     set $d escaped\\ var\n\
                     include $d.conf\n\
                     include \"split here.conf\"\n",
                ),
                ("escaped keys.conf", "bindsym Mod4+Return exec a\n"),
                ("quoted dir/one.conf", "bindsym Mod4+F9 exec b\n"),
                ("escaped var.conf", "bindsym Mod4+F8 exec c\n"),
                // sway strips these quotes, so wordexp splits the path.
                ("split here.conf", "bindsym Mod4+F7 exec d\n"),
            ],
        );
        assert_eq!(
            bindings(&dir.0, &[], &[]),
            BTreeSet::from([id("Mod4+Return"), id("Mod4+F9"), id("Mod4+F8")])
        );
    }

    #[test]
    fn include_words_expand_like_wordexp() {
        let dir = Scratch::new(
            "words",
            &[
                ("b.conf", ""),
                ("a.conf", ""),
                (".hidden.conf", ""),
                ("x[1].conf", ""),
            ],
        );
        let env = |name: &str| (name == "HOME").then(|| "/srv/u".to_string());
        assert_eq!(
            expand_words("*.conf ~/x.conf $HOME/y", &dir.0, &env),
            Some(vec![
                PathBuf::from("a.conf"),
                PathBuf::from("b.conf"),
                PathBuf::from("x[1].conf"),
                PathBuf::from("/srv/u/x.conf"),
                PathBuf::from("/srv/u/y"),
            ])
        );
        assert_eq!(
            expand_words("x\\[1\\].conf none*", &dir.0, &env),
            Some(vec![PathBuf::from("x[1].conf"), PathBuf::from("none*")])
        );
        assert_eq!(expand_words("$(echo a)", &dir.0, &env), None);
        assert_eq!(
            expand_words("[ab].conf", &dir.0, &env),
            Some(vec![PathBuf::from("a.conf"), PathBuf::from("b.conf")])
        );
    }

    #[test]
    fn include_globs_follow_the_c_library() {
        let dir = Scratch::new(
            "classes",
            &[
                ("cfg.d/1-keys.conf", ""),
                ("cfg.d/20-more.conf", ""),
                ("cfg.d/a-decoy.conf", ""),
                ("sub dir/[x].conf", ""),
            ],
        );
        let env = |_: &str| None;
        assert_eq!(
            expand_words("cfg.d/[[:digit:]]*.conf", &dir.0, &env),
            Some(vec![
                PathBuf::from("cfg.d/1-keys.conf"),
                PathBuf::from("cfg.d/20-more.conf"),
            ])
        );
        assert_eq!(
            expand_words("cfg.d/[![:digit:]]*", &dir.0, &env),
            Some(vec![PathBuf::from("cfg.d/a-decoy.conf")])
        );
        assert_eq!(
            expand_words("'sub dir'/*.conf", &dir.0, &env),
            Some(vec![PathBuf::from("sub dir/[x].conf")])
        );
        let absolute = format!("{}/cfg.d/2*", dir.0.display());
        assert_eq!(
            expand_words(&absolute, &dir.0, &env),
            Some(vec![dir.0.join("cfg.d/20-more.conf")])
        );
    }
}
