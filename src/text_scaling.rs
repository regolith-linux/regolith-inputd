//! Large Text for the fonts sway draws itself.
//!
//! In the X11 session, Settings' Large Text
//! (`org.gnome.desktop.interface text-scaling-factor`) makes i3's window
//! titles and bar larger, because i3 follows `Xft.dpi`. sway draws those
//! fonts itself and ignores the setting, so in the Wayland session the
//! daemon keeps them at their configured sizes times the factor:
//!
//! - the title font starts from the last top-level `font` directive of the
//!   configuration sway loaded, read with [`wm_config`], since no IPC call
//!   reports it;
//! - each bar's font starts from the one `get_bar_config` reports for it
//!   once the configuration is loaded, so a bar with a font of its own is
//!   scaled from that font.
//!
//! Only the size of a description changes: families, styles, a `pango:`
//! prefix and `px` stay. The size is the configured one times the factor,
//! rounded to two decimals, without trailing zeros, with a full stop in any
//! locale. pango draws a description without a size at 12 points, so the
//! scaled size is appended to it. sway refuses a title font without a size,
//! so such a title font is left alone.
//!
//! The fonts are sent at start, after each reload (which puts the configured
//! fonts back) and when the setting changes. At factor 1.0 nothing is sent
//! on start or reload; when the factor returns to 1.0, the configured
//! descriptions are sent back as they are. A font set by hand stays until
//! the next change or reload. The daemon never reloads sway.
//!
//! The factor is read through GSettings. GSettings reports the default for
//! a value out of the key's range or of the wrong type, which a raw
//! `dconf write` can store, so for those the stored value is read with
//! `dconf read`: a number out of range is clamped to 0.5–3.0, and anything
//! else is ignored with a warning, the previous factor staying. Without the
//! `dconf` tool, such values count as GSettings' default.
//!
//! GSettings announces changes, so the setting is not polled.
//!
//! systemd restarts the daemon when it fails, and sway may then show scaled
//! fonts already. The daemon remembers in `$XDG_RUNTIME_DIR` the fonts it
//! gave the bars of the running sway, so that after a restart it scales
//! each bar from its configured font, not from the font it had set itself,
//! and sends the fonts even at 1.0, in case Large Text was turned off in
//! between. It forgets them whenever sway shows its configured fonts.

use crate::wm_config::{self, Statement};
use crate::{quoting, utils};
use gio::prelude::*;
use gio::{Settings, SettingsSchemaSource};
use log::{debug, info, warn};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cell::RefCell;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::rc::Rc;
use std::thread;
use std::time::Duration;
use swayipc::{CommandType, Connection, Fallible};

const SCHEMA: &str = "org.gnome.desktop.interface";
const KEY: &str = "text-scaling-factor";
/// The range of the key in GNOME's schema.
const LOWEST: f64 = 0.5;
const HIGHEST: f64 = 3.0;
/// The size pango draws a description without a size at.
const PANGO_DEFAULT_SIZE: Decimal = Decimal {
    digits: 12,
    scale: 0,
};
/// The title font sway uses when its configuration sets none.
const SWAY_DEFAULT_FONT: &str = "monospace 10";
/// sway's workspace event type, without the event bit.
const WORKSPACE_EVENT: u32 = 0;

/// An exact decimal number: `digits` × 10^-`scale`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Decimal {
    digits: u128,
    scale: u32,
}

impl Decimal {
    /// A number of ASCII digits with at most one full stop and at least one
    /// digit, such as `12`, `10.5`, `12.` or `.5`; None for anything else,
    /// or one too long to compute with.
    fn parse(text: &str) -> Option<Decimal> {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        if whole.is_empty() && fraction.is_empty() {
            return None;
        }
        let mut digits: u128 = 0;
        for byte in whole.bytes().chain(fraction.bytes()) {
            if !byte.is_ascii_digit() {
                return None;
            }
            digits = digits
                .checked_mul(10)?
                .checked_add(u128::from(byte - b'0'))?;
        }
        Some(Decimal {
            digits,
            scale: u32::try_from(fraction.len()).ok()?,
        })
    }

    /// The factor as Rust writes it: the shortest text that reads back as
    /// the same double, which is what a user typed in Settings or gsettings.
    fn from_factor(factor: f64) -> Option<Decimal> {
        Decimal::parse(&factor.to_string())
    }

    fn times(self, other: Decimal) -> Option<Decimal> {
        Some(Decimal {
            digits: self.digits.checked_mul(other.digits)?,
            scale: self.scale.checked_add(other.scale)?,
        })
    }

    /// Rounded half up to two decimals, without trailing zeros or a final
    /// full stop. Formatting is the daemon's own, whatever the locale.
    fn format(self) -> Option<String> {
        let hundredths = match self.scale.checked_sub(2) {
            None => self.digits.checked_mul(10_u128.pow(2 - self.scale))?,
            Some(extra) => {
                let unit = 10_u128.checked_pow(extra)?;
                let (quotient, rest) = (self.digits / unit, self.digits % unit);
                quotient + u128::from(rest >= unit - rest)
            }
        };
        let (whole, cents) = (hundredths / 100, hundredths % 100);
        Some(match cents {
            0 => whole.to_string(),
            c if c % 10 == 0 => format!("{whole}.{}", c / 10),
            c => format!("{whole}.{c:02}"),
        })
    }
}

/// A description split around the size it ends in: the text before the
/// size, the size as written, and its unit (`px` or none). None when it
/// ends in no size, as pango reads it: a number after a blank or a comma,
/// or making up the whole description.
fn split_size(description: &str) -> Option<(&str, &str, &str)> {
    let (rest, unit) = match description.strip_suffix("px") {
        Some(rest) => (rest, "px"),
        None => (description, ""),
    };
    let head = rest.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');
    let number = &rest[head.len()..];
    let separated = head.is_empty() || head.ends_with(|c: char| c.is_whitespace() || c == ',');
    let one_number = number.bytes().any(|b| b.is_ascii_digit())
        && number.bytes().filter(|&b| b == b'.').count() <= 1;
    (separated && one_number).then_some((head, number, unit))
}

/// `description` with its size multiplied by `factor`, or with the scaled
/// default size appended when it has none. None for a size too long to
/// compute with.
fn scale(description: &str, factor: Decimal) -> Option<String> {
    match split_size(description) {
        Some((head, number, unit)) => {
            let size = Decimal::parse(number)?.times(factor)?.format()?;
            Some(format!("{head}{size}{unit}"))
        }
        None => {
            let size = PANGO_DEFAULT_SIZE.times(factor)?.format()?;
            Some(format!("{description} {size}"))
        }
    }
}

/// A font description without the `pango:` prefix sway strips itself.
fn without_pango(font: &str) -> &str {
    font.strip_prefix("pango:").unwrap_or(font)
}

/// The title font the configuration sets: that of the last top-level
/// `font` directive, without its `pango:` prefix, or sway's default.
fn title_font(statements: &[Statement]) -> String {
    let font = statements
        .iter()
        .filter(|statement| statement.mode.is_none())
        .filter_map(|statement| {
            let text = &statement.text;
            let args = statement.arguments();
            let (&(start, end), rest) = args.split_first()?;
            if &text[start..end] != "font" || rest.is_empty() {
                return None;
            }
            // sway joins the arguments of `font`, each without its quotes.
            let words: Vec<String> = rest
                .iter()
                .map(|&(start, end)| wm_config::unquote(&text[start..end]))
                .collect();
            Some(words.join(" "))
        })
        .next_back()
        .unwrap_or_else(|| SWAY_DEFAULT_FONT.to_string());
    without_pango(&font).to_string()
}

/// A font description as the last argument of a sway command.
fn font_argument(description: &str) -> Option<String> {
    let font = format!("pango:{description}");
    match quoting::sway_argument(&font, '"', true) {
        Ok(argument) => Some(argument),
        Err(e) => {
            warn!("Cannot give sway the font {font:?}: {e}");
            None
        }
    }
}

/// The command that sets the title font to `description`.
fn title_command(description: &str) -> Option<String> {
    Some(format!("font {}", font_argument(description)?))
}

/// The command that sets bar `id`'s font to `description`.
fn bar_command(id: &str, description: &str) -> Option<String> {
    let id = match quoting::sway_argument(id, '"', false) {
        Ok(id) => id,
        Err(e) => {
            warn!("Cannot name the bar {id:?} to sway: {e}");
            return None;
        }
    };
    Some(format!("bar {id} font {}", font_argument(description)?))
}

/// One `get_bar_config` request on `stream`.
fn bar_config<T: DeserializeOwned>(stream: &mut UnixStream, payload: &str) -> Fallible<T> {
    stream.write_all(&CommandType::GetBarConfig.encode_with(payload))?;
    CommandType::GetBarConfig.decode(utils::receive_message(stream)?)
}

/// Each bar's id and font, as sway reports them, without `pango:`. The
/// replies are read untyped: swayipc's `BarConfig` requires fields older
/// and newer sways name differently.
fn bar_fonts() -> Fallible<Vec<(String, String)>> {
    let mut stream: UnixStream = Connection::new()?.into();
    let ids: Vec<String> = bar_config(&mut stream, "")?;
    let mut fonts = Vec::new();
    for id in ids {
        let config: Value = bar_config(&mut stream, &id)?;
        let font = without_pango(utils::str_field(&config, "font"));
        if !font.is_empty() {
            fonts.push((id, font.to_string()));
        }
    }
    Ok(fonts)
}

/// What dconf stores for the key.
#[derive(Debug, PartialEq)]
enum Stored {
    /// Nothing, or dconf could not be asked.
    Nothing,
    Number(f64),
    /// A value that is not a double.
    Other,
}

/// What `dconf read` prints for `key_path`.
fn stored(key_path: &str) -> Stored {
    let Ok(output) = Command::new("dconf")
        .args(["read", key_path])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
    else {
        return Stored::Nothing;
    };
    let text = String::from_utf8_lossy(&output.stdout);
    let text = text.trim();
    if !output.status.success() || text.is_empty() {
        return Stored::Nothing;
    }
    match glib::Variant::parse(None, text) {
        Ok(value) => value.get::<f64>().map_or(Stored::Other, Stored::Number),
        Err(_) => Stored::Other,
    }
}

/// The fonts the daemon gave the bars of one sway, kept across its
/// restarts.
#[derive(Default, Serialize, Deserialize)]
struct Memory {
    /// The socket of the sway the fonts were given in.
    swaysock: String,
    bars: Vec<RememberedBar>,
}

#[derive(Serialize, Deserialize)]
struct RememberedBar {
    id: String,
    /// The font the configuration gave the bar.
    configured: String,
    /// The font the daemon gave it.
    given: String,
}

/// Where the memory is kept, and the socket of the sway it is for.
struct MemoryFile {
    path: PathBuf,
    swaysock: String,
}

impl MemoryFile {
    fn new() -> Option<MemoryFile> {
        let dir = env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty())?;
        let swaysock = env::var("SWAYSOCK").ok().filter(|sock| !sock.is_empty())?;
        Some(MemoryFile {
            path: PathBuf::from(dir).join("regolith-inputd/text-scaling.json"),
            swaysock,
        })
    }

    /// The memory for this sway, if any.
    fn read(&self) -> Option<Memory> {
        let text = fs::read(&self.path).ok()?;
        let memory: Memory = serde_json::from_slice(&text).ok()?;
        (memory.swaysock == self.swaysock).then_some(memory)
    }

    fn write(&self, bars: Vec<RememberedBar>) {
        let memory = Memory {
            swaysock: self.swaysock.clone(),
            bars,
        };
        let written = (|| -> std::io::Result<()> {
            fs::create_dir_all(self.path.parent().unwrap_or(&self.path))?;
            let temporary = self.path.with_extension("json.new");
            fs::write(&temporary, serde_json::to_vec(&memory)?)?;
            fs::rename(&temporary, &self.path)
        })();
        if let Err(e) = written {
            debug!(
                "Cannot remember the bar fonts in {}: {e}",
                self.path.display()
            );
        }
    }

    fn forget(&self) {
        let _ = fs::remove_file(&self.path);
    }
}

enum Msg {
    /// sway loaded its configuration again.
    Reload,
    /// The setting changed.
    Changed,
}

struct Owner {
    settings: Settings,
    /// The key's dconf path, for the values GSettings doesn't report.
    key_path: String,
    factor: f64,
    /// The configured title font; None when the configuration could not be
    /// read.
    title: Option<String>,
    /// Each bar's id and configured font.
    bars: Vec<(String, String)>,
    memory: Option<MemoryFile>,
}

impl Owner {
    fn new() -> Option<Owner> {
        let schema = SettingsSchemaSource::default()?.lookup(SCHEMA, true)?;
        if !schema.has_key(KEY) {
            return None;
        }
        Some(Owner {
            settings: Settings::new(SCHEMA),
            key_path: format!("{}{KEY}", schema.path().as_deref().unwrap_or("")),
            factor: 1.0,
            title: None,
            bars: Vec::new(),
            memory: MemoryFile::new(),
        })
    }

    /// The factor, clamped to the key's range; None for a stored value that
    /// is not a number.
    fn read_factor(&self) -> Option<f64> {
        let factor = match self.settings.user_value(KEY) {
            Some(value) => value.get::<f64>(),
            None => match stored(&self.key_path) {
                Stored::Number(factor) => Some(factor),
                Stored::Other => None,
                Stored::Nothing => Some(self.settings.double(KEY)),
            },
        };
        match factor.filter(|factor| factor.is_finite()) {
            Some(factor) => Some(factor.clamp(LOWEST, HIGHEST)),
            None => {
                warn!("Ignoring {SCHEMA} {KEY}: the stored value is not a number");
                None
            }
        }
    }

    /// Read the configured fonts, which a (re)load has just put in force.
    /// After a restart, a bar showing the font the daemon gave it is taken
    /// back to its configured font. Returns whether the daemon had given
    /// this sway scaled fonts before it restarted.
    fn load_fonts(&mut self, restarted: bool) -> bool {
        self.title = match Connection::new().and_then(|mut conn| wm_config::running_sway(&mut conn))
        {
            Ok(statements) => Some(title_font(&statements)),
            Err(e) => {
                warn!("Cannot read the title font from sway's configuration: {e}");
                None
            }
        };
        self.bars = bar_fonts().unwrap_or_else(|e| {
            warn!("Cannot read the bar fonts from sway: {e}");
            Vec::new()
        });
        let memory = match &self.memory {
            Some(file) if restarted => file.read(),
            _ => None,
        };
        for (id, font) in &mut self.bars {
            let remembered = memory
                .iter()
                .flat_map(|memory| &memory.bars)
                .find(|bar| &bar.id == id && &bar.given == font);
            if let Some(bar) = remembered {
                font.clone_from(&bar.configured);
            }
        }
        memory.is_some()
    }

    /// `description` at the current factor; None when it can't be scaled.
    fn scaled(&self, description: &str) -> Option<String> {
        if self.factor == 1.0 {
            return Some(description.to_string());
        }
        let scaled = Decimal::from_factor(self.factor).and_then(|f| scale(description, f));
        if scaled.is_none() {
            warn!("Cannot scale the font {description:?} by {}", self.factor);
        }
        scaled
    }

    /// Send every font at the current factor.
    fn apply(&self) {
        let mut commands = Vec::new();
        // sway refuses a title font without a size; it keeps its own then.
        if let Some(title) = self.title.as_deref().filter(|t| split_size(t).is_some()) {
            commands.extend(self.scaled(title).and_then(|font| title_command(&font)));
        }
        for (id, font) in &self.bars {
            commands.extend(self.scaled(font).and_then(|font| bar_command(id, &font)));
        }
        info!("Fonts for text scaling factor {}", self.factor);
        if let Err(e) = utils::run_commands(&commands) {
            warn!("Cannot set the fonts for text scaling: {e}");
        }
    }

    /// Keep the fonts the bars show for a restart; at factor 1.0 they show
    /// their configured fonts, and there is nothing to keep.
    fn remember(&self) {
        let Some(file) = &self.memory else {
            return;
        };
        if self.factor == 1.0 {
            file.forget();
            return;
        }
        let bars = self
            .bars
            .iter()
            .map(|(id, font)| RememberedBar {
                id: id.clone(),
                configured: font.clone(),
                given: self.scaled(font).unwrap_or_else(|| font.clone()),
            })
            .collect();
        file.write(bars);
    }

    fn startup(&mut self) {
        if let Some(factor) = self.read_factor() {
            self.factor = factor;
        }
        // Fonts a failed daemon scaled are put right even at 1.0.
        let scaled_before = self.load_fonts(true);
        if self.factor != 1.0 || scaled_before {
            self.apply();
        }
        self.remember();
    }

    fn on_reload(&mut self) {
        if let Some(factor) = self.read_factor() {
            self.factor = factor;
        }
        self.load_fonts(false);
        if self.factor != 1.0 {
            self.apply();
        }
        self.remember();
    }

    fn on_change(&mut self) {
        let factor = self.read_factor();
        debug!("{SCHEMA} {KEY} changed: {factor:?}, was {}", self.factor);
        match factor {
            Some(factor) if factor != self.factor => {
                self.factor = factor;
                self.apply();
                self.remember();
            }
            _ => {}
        }
    }
}

/// Subscribe to the workspace events, which announce reloads.
fn subscribe() -> Fallible<UnixStream> {
    let mut stream: UnixStream = Connection::new()?.into();
    stream.write_all(&CommandType::Subscribe.encode_with(r#"["workspace"]"#))?;
    utils::receive_message(&mut stream)?;
    Ok(stream)
}

fn is_reload(kind: u32, payload: &[u8]) -> bool {
    kind & 0x7fff_ffff == WORKSPACE_EVENT
        && serde_json::from_slice::<Value>(payload).is_ok_and(|v| v["change"] == "reload")
}

/// Start keeping sway's fonts at the text scaling factor. Must run on the
/// thread that runs the default GLib main loop.
pub fn start() {
    let Some(owner) = Owner::new() else {
        warn!("The {SCHEMA} {KEY} setting is not installed: sway's fonts are not scaled");
        return;
    };
    let owner = Rc::new(RefCell::new(owner));
    let (tx, rx) = glib::MainContext::channel::<Msg>(glib::PRIORITY_DEFAULT);

    let sway_tx = tx.clone();
    let first = subscribe();
    thread::spawn(move || {
        let mut stream = first;
        let mut reconnected = false;
        loop {
            if let Ok(events) = stream.as_mut() {
                // A sway that restarted loaded its configuration anew.
                if reconnected && sway_tx.send(Msg::Reload).is_err() {
                    return;
                }
                while let Ok((kind, payload)) = utils::receive_message(events) {
                    if is_reload(kind, &payload) && sway_tx.send(Msg::Reload).is_err() {
                        return;
                    }
                }
            }
            thread::sleep(Duration::from_millis(500));
            stream = subscribe();
            reconnected = true;
        }
    });

    owner
        .borrow()
        .settings
        .connect_changed(Some(KEY), move |_, _| {
            let _ = tx.send(Msg::Changed);
        });

    let o = owner.clone();
    rx.attach(None, move |msg| {
        let mut o = o.borrow_mut();
        match msg {
            Msg::Reload => o.on_reload(),
            Msg::Changed => o.on_change(),
        }
        glib::Continue(true)
    });
    owner.borrow_mut().startup();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::{CStr, CString};
    use std::path::Path;

    fn factor(text: &str) -> Decimal {
        Decimal::parse(text).unwrap()
    }

    fn scaled(description: &str, by: &str) -> String {
        scale(description, factor(by)).unwrap()
    }

    #[test]
    fn sizes_are_parsed_as_pango_writes_them() {
        assert_eq!(
            Decimal::parse("12"),
            Some(Decimal {
                digits: 12,
                scale: 0
            })
        );
        assert_eq!(
            Decimal::parse("10.50"),
            Some(Decimal {
                digits: 1050,
                scale: 2
            })
        );
        assert_eq!(
            Decimal::parse("12.").map(Decimal::format),
            Some(Some("12".into()))
        );
        assert_eq!(
            Decimal::parse(".5").map(Decimal::format),
            Some(Some("0.5".into()))
        );
        for text in ["", ".", "1.2.3", "1,5", "-1", "1e3", "١٢"] {
            assert_eq!(Decimal::parse(text), None, "{text:?}");
        }
        // Too long to compute with.
        assert_eq!(Decimal::parse(&"9".repeat(40)), None);

        assert_eq!(
            split_size("DejaVu Sans 11"),
            Some(("DejaVu Sans ", "11", ""))
        );
        assert_eq!(split_size("Sans 10.5px"), Some(("Sans ", "10.5", "px")));
        assert_eq!(split_size("Sans,12"), Some(("Sans,", "12", "")));
        assert_eq!(split_size("12"), Some(("", "12", "")));
        for description in ["monospace", "Sans 1.2.3", "Sans12", "Sans 12 px", "px", ""] {
            assert_eq!(split_size(description), None, "{description:?}");
        }
    }

    #[test]
    fn sizes_are_rounded_half_up_to_two_decimals_without_trailing_zeros() {
        let format = |text: &str| factor(text).format().unwrap();
        assert_eq!(format("15.00"), "15");
        assert_eq!(format("12.50"), "12.5");
        assert_eq!(format("14.95"), "14.95");
        assert_eq!(format("1.005"), "1.01");
        assert_eq!(format("1.00499"), "1");
        assert_eq!(format("0.125"), "0.13");
        assert_eq!(format("7"), "7");
        // As exact decimals: 11 × 1.1 is 12.1, not 12.100000000000001.
        assert_eq!(scaled("Sans 11", "1.1"), "Sans 12.1");
        assert_eq!(scaled("Sans 13", "1.15"), "Sans 14.95");
        assert_eq!(scaled("Sans 10.25", "1.1"), "Sans 11.28");
        // The factor as Settings and gsettings store it.
        assert_eq!(Decimal::from_factor(1.25), Some(factor("1.25")));
        assert_eq!(Decimal::from_factor(1.1), Some(factor("1.1")));
        assert_eq!(Decimal::from_factor(1.0), Some(factor("1")));
        assert_eq!(Decimal::from_factor(3.0), Some(factor("3")));
    }

    #[test]
    fn sizes_keep_a_full_stop_in_a_comma_locale() {
        // A locale whose decimal separator is a comma, if one is installed.
        let comma = ["de_DE.UTF-8", "fr_FR.UTF-8", "es_ES.UTF-8", "pt_BR.UTF-8"]
            .iter()
            .any(|name| {
                let name = CString::new(*name).unwrap();
                // SAFETY: setlocale with a valid name only changes the
                // numeric locale; localeconv's result is read right away.
                unsafe {
                    !libc::setlocale(libc::LC_NUMERIC, name.as_ptr()).is_null()
                        && CStr::from_ptr((*libc::localeconv()).decimal_point).to_bytes() == b","
                }
            });
        if !comma {
            eprintln!("no locale with a decimal comma is installed; checking the C locale");
        }
        let result = (
            scaled("DejaVu Sans 11", "1.1"),
            Decimal::from_factor(1.25).and_then(|f| f.format()),
        );
        let c = CString::new("C").unwrap();
        // SAFETY: as above.
        unsafe { libc::setlocale(libc::LC_NUMERIC, c.as_ptr()) };
        assert_eq!(
            result,
            ("DejaVu Sans 12.1".to_string(), Some("1.25".to_string()))
        );
    }

    #[test]
    fn only_the_size_of_a_description_changes() {
        assert_eq!(scaled("DejaVu Sans Mono 12", "1.25"), "DejaVu Sans Mono 15");
        assert_eq!(scaled("pango:Sans 10", "1.25"), "pango:Sans 12.5");
        assert_eq!(scaled("Sans Bold Italic 9", "1.5"), "Sans Bold Italic 13.5");
        assert_eq!(scaled("Sans 10px", "1.5"), "Sans 15px");
        assert_eq!(scaled("Sans 10.5px", "1.1"), "Sans 11.55px");
        assert_eq!(
            scaled("DejaVu Sans Mono, Font Awesome 6 Free 10.5", "1.2"),
            "DejaVu Sans Mono, Font Awesome 6 Free 12.6"
        );
        assert_eq!(scaled("Noto Sans,Symbols 9", "2"), "Noto Sans,Symbols 18");
        // Without a size pango uses 12 points: the scaled size is appended.
        assert_eq!(scaled("monospace", "1.5"), "monospace 18");
        assert_eq!(
            scaled("Noto Sans, Font Awesome Free", "1.25"),
            "Noto Sans, Font Awesome Free 15"
        );
        assert_eq!(scaled("Sans 12", "0.5"), "Sans 6");
        assert_eq!(
            scale("Sans 1", Decimal::parse(&"9".repeat(38)).unwrap()),
            None
        );
    }

    #[test]
    fn fonts_are_quoted_as_one_argument() {
        assert_eq!(title_command("Sans 13").unwrap(), r#"font "pango:Sans 13""#);
        assert_eq!(
            bar_command("bar-0", "DejaVu Sans Mono, Font Awesome 6 Free 15").unwrap(),
            r#"bar "bar-0" font "pango:DejaVu Sans Mono, Font Awesome 6 Free 15""#
        );
        assert_eq!(
            bar_command("my bar", "Sans 12; exit").unwrap(),
            r#"bar "my bar" font "pango:Sans 12; exit""#
        );
    }

    fn read(config: &str) -> Vec<Statement> {
        wm_config::read_sway(Path::new("/nonexistent/sway/config"), config, |name| {
            (name == "gtk.font_name").then(|| "Cantarell 11".to_string())
        })
    }

    #[test]
    fn the_title_font_is_the_last_top_level_font_directive() {
        let config = "\
set_from_resource $wm.font gtk.font_name Sans 13
font pango:$wm.font
bar {
    font pango:DejaVu Sans Mono 12
}
mode \"resize\" {
    bindsym Escape mode default
}
";
        assert_eq!(title_font(&read(config)), "Cantarell 11");
        let quoted = format!("{config}font \"pango:DejaVu Sans, Symbols 10.5\"\n");
        assert_eq!(title_font(&read(&quoted)), "DejaVu Sans, Symbols 10.5");
        assert_eq!(title_font(&read("font Sans 10px\nfont\n")), "Sans 10px");
        assert_eq!(
            title_font(&read("bar {\n font Sans 20\n}\n")),
            "monospace 10"
        );
    }

    #[test]
    fn reloads_are_workspace_events_with_change_reload() {
        assert!(is_reload(0x8000_0000, br#"{"change": "reload"}"#));
        assert!(!is_reload(0x8000_0000, br#"{"change": "focus"}"#));
        assert!(!is_reload(0x8000_0002, br#"{"change": "reload"}"#));
        assert!(!is_reload(0x8000_0000, b"not json"));
    }
}
