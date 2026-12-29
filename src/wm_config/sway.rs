use super::{directory, words, Reader, Statement, Syntax};
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use swayipc::Connection;

/// The path of sway's loaded main configuration file.
pub fn sway_path(conn: &mut Connection) -> swayipc::Fallible<PathBuf> {
    Ok(PathBuf::from(conn.get_version()?.loaded_config_file_name))
}

/// Read sway's main config snapshot and expand its includes in place.
/// The resource lookup is cached for the duration of the read.
pub fn read_sway(
    path: &Path,
    text: &str,
    mut resource: impl FnMut(&str) -> Option<String>,
) -> Vec<Statement> {
    Reader::new(Syntax::Sway, &mut resource, None).read(text, Some(path), directory(path))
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

    pub const WRDE_NOSPACE: libc::c_int = 1;
    /// The daemon never runs a command substitution.
    pub const WRDE_NOCMD: libc::c_int = 1 << 2;
}

/// Expand each include argument relative to the including file. Prefixing a
/// pattern keeps the process working directory unchanged.
pub(super) fn include_paths(arguments: &str, dir: &Path) -> Vec<PathBuf> {
    words(arguments)
        .into_iter()
        .flat_map(|(start, end)| expand_path(&arguments[start..end], dir))
        .filter_map(|path| fs::canonicalize(path).ok())
        .filter(|path| path.is_file())
        .collect()
}

fn expand_path(argument: &str, dir: &Path) -> Vec<PathBuf> {
    // Sway unquotes include arguments before expanding glob patterns.
    let unquoted = super::unquote(argument);
    let argument = if unquoted == argument {
        unquoted
    } else {
        // Keep whitespace and quotes within this single argument.
        unquoted.chars().fold(String::new(), |mut escaped, ch| {
            if ch.is_whitespace() || matches!(ch, '\'' | '"') {
                escaped.push('\\');
            }
            escaped.push(ch);
            escaped
        })
    };
    if argument.starts_with(['/', '~']) {
        return wordexp(argument.as_bytes());
    }
    if argument.starts_with('$') {
        let absolute: Vec<_> = wordexp(argument.as_bytes())
            .into_iter()
            .filter(|path| path.is_absolute())
            .collect();
        if !absolute.is_empty() {
            return absolute;
        }
    }
    let mut pattern = Vec::new();
    if !dir.as_os_str().is_empty() {
        for &byte in dir.as_os_str().as_bytes() {
            if !(byte.is_ascii_alphanumeric() || b"/._-".contains(&byte)) {
                pattern.push(b'\\');
            }
            pattern.push(byte);
        }
        pattern.push(b'/');
    }
    pattern.extend_from_slice(argument.as_bytes());
    wordexp(&pattern)
}

fn wordexp(pattern: &[u8]) -> Vec<PathBuf> {
    let Ok(input) = CString::new(pattern) else {
        return Vec::new();
    };
    let mut result = c::WordexpT {
        we_wordc: 0,
        we_wordv: std::ptr::null_mut(),
        we_offs: 0,
    };
    // SAFETY: pattern is NUL-terminated and result is valid for writes.
    let status = unsafe { c::wordexp(input.as_ptr(), &mut result, c::WRDE_NOCMD) };
    // glibc's WRDE_NOSPACE can leave a partially allocated result.
    if status == 0 || status == c::WRDE_NOSPACE {
        let paths = if status == 0 {
            (0..result.we_wordc)
                .map(|index| {
                    // SAFETY: successful wordexp filled in we_wordc C strings.
                    let path = unsafe { CStr::from_ptr(*result.we_wordv.add(index)) };
                    PathBuf::from(OsStr::from_bytes(path.to_bytes()))
                })
                .collect()
        } else {
            Vec::new()
        };
        // SAFETY: wordexp initialized result on success or WRDE_NOSPACE.
        unsafe { c::wordfree(&mut result) };
        paths
    } else {
        log::debug!("Cannot expand sway include {input:?} (wordexp status {status})");
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn includes_share_variables_and_keep_locations() {
        let dir = std::env::temp_dir().join(format!("inputd-sway-reader-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let path = dir.join("config");
        let first = dir.join("10 keys.conf");
        let second = dir.join("20-keys.conf");
        fs::write(&path, "").unwrap();
        fs::write(
            &first,
            "include config\nmode resize\n{\nset $key F1\nbindcode 42 nop\n}\n",
        )
        .unwrap();
        fs::write(&second, "bindsym --locked --release $key nop\n").unwrap();
        let marker = dir.join("marker");
        let config = format!(
            "set_from_resource $mod wm.mod Mod4\n\
             include \"10 *.conf\" 20-*.conf\n\
             include \"$(touch {})\"\n\
             set_from_resource $again wm.mod Mod1\n\
             bindsym $again+F2 [class=\"a b\"] nop",
            marker.display(),
        );
        let mut lookups = Vec::new();
        let statements = read_sway(&path, &config, |key| {
            lookups.push(key.to_string());
            Some("Mod5".to_string())
        });
        assert_eq!(lookups, ["wm.mod"]);
        assert!(!marker.exists());
        assert_eq!(statements.len(), 3);
        assert_eq!(statements[0].path.as_ref(), Some(&first));
        assert_eq!(statements[0].line, 5);
        assert_eq!(statements[0].mode.as_ref().unwrap().name, "resize");
        assert_eq!(statements[1].path.as_ref(), Some(&second));
        assert_eq!(statements[1].text, "bindsym --locked --release F1 nop");
        assert_eq!(statements[2].path.as_ref(), Some(&path));
        assert_eq!(statements[2].line, 5);
        let parts: Vec<_> = statements[2]
            .arguments()
            .into_iter()
            .map(|(start, end)| &statements[2].text[start..end])
            .collect();
        assert_eq!(parts, ["bindsym", "Mod5+F2", "[class=\"a b\"]", "nop"]);
        fs::remove_dir_all(dir).unwrap();
    }
}
