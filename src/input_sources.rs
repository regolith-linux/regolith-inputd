use crate::ibus_engines;
pub use crate::ibus_engines::EngineLabel;
pub(crate) use crate::ibus_engines::DEFAULT_LAYOUT;
use crate::input_method::InputMethod;
use crate::ipc::Connection as SwayConnection;
use crate::quoting::{sway_argument, Unquotable};
use crate::xkb_rules::XkbRules;
use crate::{InputHandler, Message};
use gio::prelude::{SettingsExt, SettingsExtManual};
use gio::Settings;
use log::{info, warn};
use std::cell::Cell;
use std::collections::HashMap;
use std::env;
use std::error::Error;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::Sender;
use std::sync::OnceLock;

/// The XKB protocol allows no more than four layouts in one keymap. GNOME
/// splits the usable sources into groups that fit, and keeps the locale's
/// layout in every keymap, so a group it isn't in holds at most three.
pub const MAX_LAYOUTS_PER_GROUP: usize = 4;

/// A source of the effective source list: its identity in the `sources`
/// setting and its position there, the XKB layout and variant it applies,
/// for an IBus source its engine and the engine's label data, and the
/// keymap group it is in with its index there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveSource {
    pub source: (String, String),
    pub position: u32,
    pub layout: String,
    pub variant: String,
    pub engine: Option<String>,
    pub label: Option<EngineLabel>,
    pub group: usize,
    pub group_index: usize,
}

/// Where iso-codes installs its ISO 639 tables.
const ISO_CODES_DIR: &str = "/usr/share/iso-codes/json";

/// The layout for the session's language (its messages locale: `LC_ALL`,
/// else `LC_MESSAGES`, else `LANG`). Every keymap keeps it, so toolkits can
/// handle mnemonics like Alt+Ф whatever source is in use.
pub fn locale_layout(rules: &XkbRules) -> (String, String) {
    let locale = ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .filter_map(|name| env::var(name).ok())
        .find(|value| !value.is_empty())
        .unwrap_or_default();
    layout_for_locale(&locale, rules, &language_codes)
}

/// The layout for a locale (`language[_COUNTRY][.codeset][@modifier]`),
/// as GNOME finds it in the XKB rules: the layout or variant listing the
/// locale's language, preferring one for its country (ja_JP gets jp, de_DE
/// de, pt_BR br). English, the C and POSIX locales, an unset locale and a
/// language no layout lists get GNOME's default (`us`), as does any
/// locale when no rules description can be read. `codes` gives the ISO
/// 639 codes a language code may be listed under.
fn layout_for_locale(
    locale: &str,
    rules: &XkbRules,
    codes: &dyn Fn(&str) -> Vec<String>,
) -> (String, String) {
    let default = (String::from(DEFAULT_LAYOUT), String::new());
    let name = locale.split(['.', '@']).next().unwrap_or_default();
    let (language, country) = name.split_once('_').unwrap_or((name, ""));
    let language = language.to_ascii_lowercase();
    if language.is_empty() || language == "c" || language == "posix" || language == "en" {
        return default;
    }
    rules
        .layout_for_language(&codes(&language), country)
        .unwrap_or(default)
}

/// The ISO 639 codes a language code may be listed under in the XKB rules:
/// itself and, from iso-codes' ISO 639-2 table (which has every language
/// with a two-letter code), the language's other codes (ja is listed as
/// jpn, de as deu). A three-letter code of a language without a two-letter
/// one is listed as itself.
fn language_codes(code: &str) -> Vec<String> {
    let mut codes = vec![code.to_string()];
    let path = PathBuf::from(ISO_CODES_DIR).join("iso_639-2.json");
    let json = fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok());
    let entries = json
        .as_ref()
        .and_then(|json| json.get("639-2"))
        .and_then(|v| v.as_array());
    for entry in entries.into_iter().flatten() {
        let field = |name: &str| entry.get(name).and_then(|v| v.as_str()).unwrap_or("");
        let all = [field("alpha_2"), field("alpha_3"), field("bibliographic")];
        if all.contains(&code) {
            for other in all {
                if !other.is_empty() && !codes.iter().any(|c| c == other) {
                    codes.push(other.to_string());
                }
            }
        }
    }
    codes
}

/// The English name of a language as IBus gives it (GNOME labels an IBus
/// source with it): the code's part before any `_` (`zh_CN` is `zh`) is
/// looked up in iso-codes' ISO 639-3 table. A language unknown there is
/// "Other".
pub(crate) fn language_name(code: &str) -> String {
    static NAMES: OnceLock<HashMap<String, String>> = OnceLock::new();
    let names = NAMES.get_or_init(|| {
        let path = PathBuf::from(ISO_CODES_DIR).join("iso_639-3.json");
        fs::read_to_string(path)
            .map(|json| language_names(&json))
            .unwrap_or_default()
    });
    let code = code.split('_').next().unwrap_or_default();
    names
        .get(code)
        .cloned()
        .unwrap_or_else(|| String::from("Other"))
}

/// The language names of an ISO 639-3 table, by each of a language's
/// codes (two-letter, three-letter and bibliographic), as IBus reads them:
/// the common name, else the inverted name ("Greek, Modern (1453-)"), else
/// the name, with its first letter upper case.
fn language_names(json: &str) -> HashMap<String, String> {
    let json: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    let mut names = HashMap::new();
    let entries = json.get("639-3").and_then(|v| v.as_array());
    for entry in entries.into_iter().flatten() {
        let field = |name: &str| entry.get(name).and_then(|v| v.as_str());
        let Some(name) = field("common_name")
            .or_else(|| field("inverted_name"))
            .or_else(|| field("name"))
        else {
            continue;
        };
        let mut chars = name.chars();
        let name: String = chars
            .next()
            .into_iter()
            .flat_map(char::to_uppercase)
            .chain(chars)
            .collect();
        for code in ["alpha_3", "alpha_2", "bibliographic"]
            .into_iter()
            .filter_map(field)
        {
            names
                .entry(code.to_string())
                .or_insert_with(|| name.clone());
        }
    }
    names
}

/// The sources in effect, in list order, as in GNOME Shell: an xkb source
/// applies its own layout (`layout+variant`), an IBus engine the layout and
/// variant of its description (see [`ibus_engines::installed`]). Sources
/// the XKB rules don't describe (a typo'd layout, a variant a newer
/// xkeyboard-config removed) are left out, with a warning, and the rest
/// still apply; without any rules description to check against, every xkb
/// source is kept. IBus engines with no description are left out with a
/// warning too, as are sources whose layout or variant sway can't receive
/// intact, and sources of any other type are ignored.
///
/// The sources left are split into keymap groups of at most
/// `MAX_LAYOUTS_PER_GROUP`, with one slot short of that kept free in every
/// group the locale's layout isn't in (it is appended to the keymap
/// itself).
pub fn effective_sources(sources: Vec<(String, String)>, rules: &XkbRules) -> Vec<EffectiveSource> {
    let mut engines = None;
    let mut effective = Vec::new();
    for (position, (kind, id)) in (0..).zip(sources) {
        let ((layout, variant), engine, label) = match kind.as_str() {
            "xkb" => {
                let (layout, variant) = match id.split_once('+') {
                    Some((layout, variant)) => (layout.to_string(), variant.to_string()),
                    None => (id.clone(), String::new()),
                };
                if !rules.is_empty() && rules.describe(&layout, &variant).is_none() {
                    warn!("Input source ({kind}, {id}): unknown layout or variant, skipping");
                    continue;
                }
                ((layout, variant), None, None)
            }
            "ibus" => match engines.get_or_insert_with(ibus_engines::installed).get(&id) {
                Some(desc) => (
                    (desc.layout.clone(), desc.variant.clone()),
                    Some(id.clone()),
                    Some(desc.label.clone()),
                ),
                None => {
                    warn!("Input source ({kind}, {id}): IBus engine not installed, skipping");
                    continue;
                }
            },
            _ => continue,
        };
        let unsendable = [("layout", &layout), ("variant", &variant)]
            .into_iter()
            .find_map(|(what, value)| Some((what, value, sway_layout_argument(value).err()?)));
        if let Some((what, value, e)) = unsendable {
            warn!("Input source ({kind}, {id:?}) left out: sway can't receive its {what} {value:?}, {e}");
            continue;
        }
        effective.push(EffectiveSource {
            source: (kind, id),
            position,
            layout,
            variant,
            engine,
            label,
            group: 0,
            group_index: 0,
        });
    }
    assign_groups(&mut effective, &locale_layout(rules));
    effective
}

/// Split the sources into keymap groups, as GNOME Shell does: no group
/// holds more than `MAX_LAYOUTS_PER_GROUP` sources, and one slot short of
/// that is kept free in a group the locale's layout isn't in.
fn assign_groups(sources: &mut [EffectiveSource], locale: &(String, String)) {
    let mut group = 0;
    let mut len = 0;
    let mut has_locale = false;
    for source in sources.iter_mut() {
        let is_locale = source.layout == locale.0 && source.variant == locale.1;
        if len == MAX_LAYOUTS_PER_GROUP
            || (len == MAX_LAYOUTS_PER_GROUP - 1 && !has_locale && !is_locale)
        {
            group += 1;
            len = 0;
            has_locale = false;
        }
        source.group = group;
        source.group_index = len;
        len += 1;
        has_locale |= is_locale;
    }
}

/// The groups in order, each as the indexes of its sources.
pub fn groups(sources: &[EffectiveSource]) -> Vec<Vec<usize>> {
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for (index, source) in sources.iter().enumerate() {
        while groups.len() <= source.group {
            groups.push(Vec::new());
        }
        groups[source.group].push(index);
    }
    groups
}

/// The layouts and variants of a group's keymap, in order: the group's
/// sources', with the locale's layout appended when no source of the group
/// is exactly that layout.
fn group_layouts<'a>(
    sources: &'a [EffectiveSource],
    group: usize,
    locale: &'a (String, String),
) -> Vec<(&'a str, &'a str)> {
    let mut layouts: Vec<(&str, &str)> = sources
        .iter()
        .filter(|s| s.group == group)
        .map(|s| (s.layout.as_str(), s.variant.as_str()))
        .collect();
    if !layouts.contains(&(locale.0.as_str(), locale.1.as_str())) {
        layouts.push((&locale.0, &locale.1));
    }
    layouts
}

/// The `xkb_layout` and `xkb_variant` values of a group's keymap.
pub fn group_keymap(
    sources: &[EffectiveSource],
    group: usize,
    locale: &(String, String),
) -> (String, String) {
    let (layouts, variants): (Vec<&str>, Vec<&str>) =
        group_layouts(sources, group, locale).into_iter().unzip();
    (layouts.join(","), variants.join(","))
}

/// The names sway reports for the layouts of a group's keymap: the rules'
/// descriptions of its layouts and variants (libxkbcommon names a layout
/// after its symbols file, whose names the descriptions repeat).
pub fn group_layout_names(
    sources: &[EffectiveSource],
    group: usize,
    locale: &(String, String),
    rules: &XkbRules,
) -> Vec<String> {
    group_layouts(sources, group, locale)
        .into_iter()
        .map(|(layout, variant)| {
            rules
                .describe(layout, variant)
                .map_or_else(|| layout.to_string(), |d| d.name)
        })
        .collect()
}

// The XKB rules description (see `crate::xkb_rules`) is read with these.

/// `xml` without its comments.
pub(crate) fn strip_comments(xml: &str) -> String {
    let mut text = String::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<!--") {
        text.push_str(&rest[..start]);
        rest = rest[start..]
            .find("-->")
            .map_or("", |end| &rest[start + end + 3..]);
    }
    text.push_str(rest);
    text
}

/// The text of the first `<tag>` element in `xml`, unescaped.
pub(crate) fn element(xml: &str, tag: &str) -> Option<String> {
    // The start tag may carry attributes (`<longname translatable="no">`),
    // or close the element itself (`<layout_variant/>`).
    let open = format!("<{tag}");
    let mut from = 0;
    let start = loop {
        let at = from + xml[from..].find(&open)? + open.len();
        match xml[at..].chars().next()? {
            '>' => break at + 1,
            c if c.is_whitespace() || c == '/' => {
                let end = at + xml[at..].find('>')?;
                if xml[..end].ends_with('/') {
                    return Some(String::new());
                }
                break end + 1;
            }
            _ => from = at,
        }
    };
    let close = format!("</{tag}>");
    let end = start + xml[start..].find(&close)?;
    Some(unescape(xml[start..end].trim()))
}

/// The text of XML character data: the predefined entities and character
/// references (`&#x3042;`, `&#12354;`) replaced by their characters.
fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        let decoded = rest.find(';').and_then(|semi| {
            let c = match &rest[1..semi] {
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "amp" => Some('&'),
                name => {
                    let number = name.strip_prefix('#')?;
                    let code = match number.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => number.parse().ok()?,
                    };
                    char::from_u32(code)
                }
            }?;
            Some((c, semi + 1))
        });
        match decoded {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

pub struct InputSourcesHandler {
    settings: Settings,
    sway_connection: SwayConnection,
    input_method: InputMethod,
    /// The `sources` value last applied, and what it gave.
    applied: (Vec<(String, String)>, Vec<EffectiveSource>),
    /// New engine lists from IBus, until the owner of the handlers is told
    /// about them.
    engine_lists: Cell<Option<glib::Receiver<()>>>,
}
impl InputSourcesHandler {
    pub fn new() -> InputSourcesHandler {
        let settings = Settings::new("org.gnome.desktop.input-sources");
        let sway_connection = SwayConnection::new().unwrap();
        // Watch before the first list is applied: an engine list IBus
        // reports from now on is followed.
        let engine_lists = Cell::new(Some(ibus_engines::watch()));
        InputSourcesHandler {
            settings,
            sway_connection,
            input_method: InputMethod::start(),
            applied: Default::default(),
            engine_lists,
        }
    }

    /// Have the input method follow the sources in effect. The keymap
    /// itself is the switcher's work: it loads the group of the source a
    /// list change makes current, and only it knows which one that is.
    fn apply_input_sources(&mut self) -> Result<(), Box<dyn Error>> {
        let sources: Vec<(String, String)> = self.settings().get("sources");
        if sources.is_empty() {
            info!("No input sources set in GNOME, keeping sway's keyboard layout");
            self.applied = Default::default();
            self.input_method.set_sources(Vec::new());
            return Ok(());
        }
        let effective = effective_sources(sources.clone(), &XkbRules::load());
        self.applied = (sources, effective.clone());
        self.input_method.set_sources(effective);
        Ok(())
    }

    /// IBus reported a new engine list: have the input method follow the
    /// sources again if it changes which of the applied ones count or what
    /// they apply. (The switcher follows it on its own, and a change of the
    /// setting itself is applied when its own notification arrives.)
    fn follow_engine_list(&mut self) -> Result<(), Box<dyn Error>> {
        let (sources, effective) = &self.applied;
        if effective_sources(sources.clone(), &XkbRules::load()) == *effective {
            return Ok(());
        }
        info!("IBus's engines change the input sources, applying them again");
        self.apply_input_sources()
    }

    /// Apply GNOME's XKB options (compose key, alternate characters key and
    /// the like). An empty list is only sent when the user changes the key:
    /// at startup and after a sway reload it means GNOME has no options, and
    /// any set in the user's sway config are kept.
    fn apply_xkb_options(&mut self, changed: bool) -> Result<(), Box<dyn Error>> {
        let options: Vec<String> = self.settings().get("xkb-options");
        if options.is_empty() && !changed {
            return Ok(());
        }
        let cmd = xkb_options_command(&options)?;
        info!("{cmd}");
        self.sway_connection().run_command(cmd)?;
        Ok(())
    }
}

/// Layouts, variants and options, alone or comma-joined, as the last
/// argument of their command. They are quoted because sway splits an
/// unquoted command at commas and would run every value after the first as
/// a command.
pub(crate) fn sway_layout_argument(value: &str) -> Result<String, Unquotable> {
    sway_argument(value, '\'', true)
}

/// The command for GNOME's XKB options. An option sway can't receive intact
/// is left out; if none is left, the options are cleared.
fn xkb_options_command(options: &[String]) -> Result<String, Unquotable> {
    let options: Vec<&str> = options
        .iter()
        .map(String::as_str)
        .filter(|option| match sway_layout_argument(option) {
            Ok(_) => true,
            Err(e) => {
                warn!("XKB option {option:?} left out: sway can't receive it, {e}");
                false
            }
        })
        .collect();
    let options = sway_layout_argument(&options.join(","))?;
    Ok(format!("input type:keyboard xkb_options {options}"))
}

impl InputHandler for InputSourcesHandler {
    fn apply_changes(&mut self, key: &str) -> Result<(), Box<dyn Error>> {
        info!("org.gnome.desktop.input-sources -> Key: {key} chaged");
        match key {
            "sources" => self.apply_input_sources()?,
            "xkb-options" => self.apply_xkb_options(true)?,
            _ => (),
        };
        Ok(())
    }
    fn apply_all(&mut self) -> Result<(), Box<dyn Error>> {
        self.apply_input_sources()?;
        self.apply_xkb_options(false)
    }
    fn settings(&self) -> &Settings {
        &self.settings
    }
    fn sway_connection(&mut self) -> &mut SwayConnection {
        &mut self.sway_connection
    }
    fn engine_list_changed(&mut self) -> Result<(), Box<dyn Error>> {
        self.follow_engine_list()
    }
    fn monitor_gsettings_change(&self, index: usize, sender: Sender<Message>) {
        let settings_sender = sender.clone();
        self.settings().connect_changed(None, move |_, key| {
            // The owner is gone only when the daemon is stopping.
            let _ = settings_sender.send(Message::GSettingsChanged {
                handler_index: index,
                key: key.to_string(),
            });
        });
        if let Some(engine_lists) = self.engine_lists.take() {
            engine_lists.attach(None, move |()| {
                glib::Continue(
                    sender
                        .send(Message::EngineListChanged {
                            handler_index: index,
                        })
                        .is_ok(),
                )
            });
        }
    }
}
unsafe impl Send for InputSourcesHandler {}

#[cfg(test)]
mod tests {
    use super::{
        effective_sources, element, language_names, layout_for_locale, xkb_options_command,
    };
    use crate::xkb_rules::XkbRules;

    /// Layouts listing their languages and countries, as evdev.xml does.
    const LANGUAGE_RULES: &str = "<xkbConfigRegistry version=\"1.1\"><layoutList>\
        <layout><configItem><name>us</name><description>English (US)</description>\
        <countryList><iso3166Id>US</iso3166Id></countryList>\
        <languageList><iso639Id>eng</iso639Id></languageList></configItem></layout>\
        <layout><configItem><name>gb</name><description>English (UK)</description>\
        <countryList><iso3166Id>GB</iso3166Id></countryList>\
        <languageList><iso639Id>eng</iso639Id></languageList></configItem></layout>\
        <layout><configItem><name>de</name><description>German</description>\
        <countryList><iso3166Id>DE</iso3166Id></countryList>\
        <languageList><iso639Id>deu</iso639Id></languageList></configItem></layout>\
        <layout><configItem><name>ch</name><description>German (Switzerland)</description>\
        <countryList><iso3166Id>CH</iso3166Id></countryList>\
        <languageList><iso639Id>deu</iso639Id><iso639Id>gsw</iso639Id></languageList>\
        </configItem></layout>\
        <layout><configItem><name>es</name><description>Spanish</description>\
        <countryList><iso3166Id>ES</iso3166Id></countryList>\
        <languageList><iso639Id>spa</iso639Id></languageList></configItem><variantList>\
        <variant><configItem><name>cat</name><description>Catalan</description>\
        <languageList><iso639Id>cat</iso639Id></languageList></configItem></variant>\
        </variantList></layout>\
        <layout><configItem><name>jp</name><description>Japanese</description>\
        <countryList><iso3166Id>JP</iso3166Id></countryList>\
        <languageList><iso639Id>jpn</iso639Id></languageList></configItem></layout>\
        </layoutList></xkbConfigRegistry>";

    /// The codes iso-codes gives the test's languages.
    fn codes(code: &str) -> Vec<String> {
        let table = [("de", "deu"), ("ja", "jpn"), ("es", "spa"), ("ca", "cat")];
        let mut codes = vec![code.to_string()];
        codes.extend(
            table
                .iter()
                .filter(|(two, _)| *two == code)
                .map(|(_, three)| three.to_string()),
        );
        codes
    }

    #[test]
    fn the_locale_layout_is_the_one_listing_the_language() {
        let rules = XkbRules::from_xml(LANGUAGE_RULES);
        let layout = |locale: &str| layout_for_locale(locale, &rules, &codes);
        let pair = |layout: &str, variant: &str| (layout.to_string(), variant.to_string());
        // The language's code differs from the layout's.
        assert_eq!(layout("ja_JP.UTF-8"), pair("jp", ""));
        assert_eq!(layout("ja"), pair("jp", ""));
        // The country's layout first, else the layout named like the language.
        assert_eq!(layout("de_DE.UTF-8"), pair("de", ""));
        assert_eq!(layout("de_CH.UTF-8"), pair("ch", ""));
        assert_eq!(layout("de_AT.UTF-8@euro"), pair("de", ""));
        // A language listed only by a variant.
        assert_eq!(layout("ca_ES.UTF-8"), pair("es", "cat"));
        // English, C, unset and unlisted languages get the default.
        for locale in ["en_GB.UTF-8", "en_US", "C.UTF-8", "C", "POSIX", "", "xx_YY"] {
            assert_eq!(layout(locale), pair("us", ""), "{locale}");
        }
        // Without rules descriptions, every locale gets the default.
        assert_eq!(
            layout_for_locale("ja_JP.UTF-8", &XkbRules::default(), &codes),
            pair("us", "")
        );
    }

    #[test]
    fn engine_elements_with_attributes_and_character_references_are_read() {
        // As ibus-engine-anthy --xml and ibus-hangul's component describe
        // their engines.
        let xml = "<engine><name>anthy</name><layout>default</layout>\
            <layout_variant></layout_variant><layout_option/>\
            <longname translatable=\"no\">Anthy</longname>\
            <symbol>&#x3042;</symbol><description>A &amp;#38; B &#12354; &bogus; &</description>\
            </engine>";
        assert_eq!(element(xml, "layout").as_deref(), Some("default"));
        assert_eq!(element(xml, "layout_variant").as_deref(), Some(""));
        assert_eq!(element(xml, "layout_option").as_deref(), Some(""));
        assert_eq!(element(xml, "longname").as_deref(), Some("Anthy"));
        assert_eq!(element(xml, "symbol").as_deref(), Some("\u{3042}"));
        assert_eq!(
            element(xml, "description").as_deref(),
            Some("A &#38; B \u{3042} &bogus; &")
        );
        assert_eq!(element(xml, "rank"), None);
    }

    #[test]
    fn language_names_are_read_as_ibus_reads_them() {
        let names = language_names(
            r#"{"639-3": [
              {"alpha_2": "ja", "alpha_3": "jpn", "name": "Japanese"},
              {"alpha_2": "el", "alpha_3": "ell", "bibliographic": "gre",
               "inverted_name": "Greek, Modern (1453-)", "name": "Modern Greek (1453-)"},
              {"alpha_2": "bn", "alpha_3": "ben", "common_name": "Bangla", "name": "Bengali"},
              {"alpha_3": "gel", "name": "ut-Ma'in"},
              {"alpha_3": "zzz"}
            ]}"#,
        );
        let name = |code: &str| names.get(code).map(String::as_str);
        assert_eq!(name("ja"), Some("Japanese"));
        assert_eq!(name("jpn"), Some("Japanese"));
        // The inverted name, under every code, and the common name first.
        assert_eq!(name("gre"), Some("Greek, Modern (1453-)"));
        assert_eq!(name("el"), Some("Greek, Modern (1453-)"));
        assert_eq!(name("bn"), Some("Bangla"));
        // The first letter upper case; an entry without a name is skipped.
        assert_eq!(name("gel"), Some("Ut-Ma'in"));
        assert_eq!(name("zzz"), None);
        assert!(language_names("not json").is_empty());
    }

    const RULES: &str = "<xkbConfigRegistry version=\"1.1\"><layoutList>\
        <layout><configItem><name>us</name><shortDescription>en</shortDescription>\
        <description>English (US)</description></configItem></layout>\
        <layout><configItem><name>de</name><shortDescription>de</shortDescription>\
        <description>German</description></configItem><variantList>\
        <variant><configItem><name>nodeadkeys</name>\
        <description>German (no dead keys)</description></configItem></variant>\
        </variantList></layout>\
        <layout><configItem><name>fr</name><shortDescription>fr</shortDescription>\
        <description>French</description></configItem></layout>\
        </layoutList></xkbConfigRegistry>";

    fn rules() -> XkbRules {
        let mut rules = XkbRules::default();
        rules.add(RULES);
        rules
    }

    fn ids(sources: &[(&str, &str)]) -> Vec<(String, String)> {
        sources
            .iter()
            .map(|(k, i)| (k.to_string(), i.to_string()))
            .collect()
    }

    #[test]
    fn xkb_sources_are_split_into_layout_and_variant() {
        let effective: Vec<(u32, String, String)> = effective_sources(
            ids(&[("xkb", "us"), ("other", "de"), ("xkb", "de+nodeadkeys")]),
            &rules(),
        )
        .into_iter()
        .map(|e| (e.position, e.layout, e.variant))
        .collect();
        // Each keeps its position in the list.
        assert_eq!(
            effective,
            vec![
                (0, "us".into(), "".into()),
                (2, "de".into(), "nodeadkeys".into())
            ]
        );
    }

    #[test]
    fn sources_sway_cant_receive_are_left_out() {
        let sources = vec![
            ("xkb".into(), "us\nbad".into()),
            ("xkb".into(), "de+bad\nvariant".into()),
            ("xkb".into(), "fr+o'dd\\".into()),
            ("xkb".into(), "jp".into()),
        ];
        // Without any rules description, nothing else checks them.
        let effective: Vec<(String, String)> = effective_sources(sources, &XkbRules::default())
            .into_iter()
            .map(|e| (e.layout, e.variant))
            .collect();
        assert_eq!(
            effective,
            vec![("fr".into(), "o'dd\\".into()), ("jp".into(), "".into())]
        );
    }

    #[test]
    fn layouts_and_variants_the_rules_dont_know_are_left_out() {
        let sources = ids(&[
            ("xkb", "us"),
            ("xkb", "zz"),
            ("xkb", "de+nosuchvariant"),
            ("xkb", "fr"),
        ]);
        let effective = effective_sources(sources, &rules());
        let kept: Vec<(u32, String)> = effective
            .iter()
            .map(|e| (e.position, e.layout.clone()))
            .collect();
        assert_eq!(kept, vec![(0, "us".into()), (3, "fr".into())]);
        // Without any rules to check against, every source is kept.
        let kept = effective_sources(ids(&[("xkb", "zz")]), &XkbRules::default());
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn sources_are_grouped_with_the_locale_layout_kept() {
        let sources = ids(&[
            ("xkb", "de"),
            ("xkb", "fr"),
            ("xkb", "de+nodeadkeys"),
            ("xkb", "us"),
            ("xkb", "fr"),
        ]);
        let mut effective = effective_sources(sources, &rules());
        super::assign_groups(&mut effective, &("us".to_string(), String::new()));
        let groups: Vec<(usize, usize)> =
            effective.iter().map(|e| (e.group, e.group_index)).collect();
        // A group without the locale layout (us) holds at most three
        // sources; the us source fills the slot the group kept free for it,
        // and the fifth source starts the next group.
        assert_eq!(groups, vec![(0, 0), (0, 1), (0, 2), (0, 3), (1, 0)]);
    }

    #[test]
    fn xkb_options_are_joined_and_quoted() {
        let options = ["compose:ralt".to_string(), "lv3:menu_switch".to_string()];
        assert_eq!(
            xkb_options_command(&options).unwrap(),
            "input type:keyboard xkb_options 'compose:ralt,lv3:menu_switch'"
        );
        assert_eq!(
            xkb_options_command(&[]).unwrap(),
            "input type:keyboard xkb_options ''"
        );
    }

    #[test]
    fn xkb_options_are_sent_intact() {
        let options = [
            "bad\noption".to_string(),
            "it's;$x".to_string(),
            "end\\".to_string(),
        ];
        assert_eq!(
            xkb_options_command(&options).unwrap(),
            "input type:keyboard xkb_options \"it's;$$x,end\"\\"
        );
        assert_eq!(
            xkb_options_command(&options[..1]).unwrap(),
            "input type:keyboard xkb_options ''"
        );
    }
}
