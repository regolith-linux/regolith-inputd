//! The key of an accelerator, read as GTK 3 reads it.
//!
//! GTK 3 takes the key as the name of a keysym, in its exact case:
//! `<Super>K` and `<Super>BackSpace` are accelerators, `<Super>SPACE` and
//! `<Super>backspace` are not. It drops an `XF86` prefix first, and knows
//! the XF86 keysyms by their names without it. A keysym spelled by its
//! value (`U006b`, `0x6b`) is not taken. The names are looked up in
//! libxkbcommon, which sway reads key names with. It knows every name GTK 3
//! knows, but two XF86 ones that GTK 3 renamed.

use xkbcommon::xkb::{self, Keysym};

/// The XF86 keysyms GTK 3 names differently, with their XKB names.
const RENAMED: [(&str, &str); 2] = [("SelectButton", "XF86Select"), ("WindowClear", "XF86Clear")];

fn lookup(name: &str) -> Option<Keysym> {
    let keysym = xkb::keysym_from_name(name, xkb::KEYSYM_NO_FLAGS);
    (keysym != Keysym::NoSymbol).then_some(keysym)
}

/// Whether libxkbcommon reads a name as a keysym's value.
fn is_numeric(name: &str) -> bool {
    let digits = name.strip_prefix('U').or_else(|| name.strip_prefix("0x"));
    digits.is_some_and(|d| !d.is_empty() && d.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The keysym an accelerator's key names in GTK 3, by its XKB name (the
/// main one: `apostrophe` for `quoteright`). `None` when GTK 3 knows no
/// keysym of that name.
pub(crate) fn keysym_name(key: &str) -> Option<String> {
    let name = key.strip_prefix("XF86").unwrap_or(key);
    if name.is_empty() || is_numeric(name) {
        return None;
    }
    let keysym = match RENAMED.iter().find(|(gtk, _)| *gtk == name) {
        Some((_, renamed)) => lookup(renamed),
        None => lookup(name).or_else(|| lookup(&format!("XF86{name}"))),
    }?;
    Some(xkb::keysym_get_name(keysym))
}

#[cfg(test)]
mod tests {
    use super::keysym_name;

    #[test]
    fn xf86_names_are_read_as_gtk_3_reads_them() {
        assert_eq!(keysym_name("AudioPlay").as_deref(), Some("XF86AudioPlay"));
        assert_eq!(keysym_name("XF86Select").as_deref(), Some("Select"));
        assert_eq!(keysym_name("SelectButton").as_deref(), Some("XF86Select"));
        assert_eq!(keysym_name("XF86WindowClear").as_deref(), Some("XF86Clear"));
        assert_eq!(keysym_name("quoteright").as_deref(), Some("apostrophe"));
    }
}
