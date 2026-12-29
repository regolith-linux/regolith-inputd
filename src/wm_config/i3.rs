use super::{directory, unquote, words, Reader, Statement, Syntax};
use crate::utils;
use serde_json::Value;
use std::env;
use std::fs;
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Component, Path, PathBuf};
use swayipc::{CommandType, Connection};

/// Read i3's running configuration through GET_CONFIG.
/// An optional generated include can be excluded from the stream.
pub fn read_i3(conn: Connection, skip: Option<&Path>) -> swayipc::Fallible<Vec<Statement>> {
    let mut stream: UnixStream = conn.into();
    stream.write_all(&CommandType::GetConfig.encode())?;
    let reply: Value = serde_json::from_slice(&utils::receive_message(&mut stream)?.1)?;
    Ok(reported_statements(&reply, skip))
}

/// The statements of a `GET_CONFIG` reply. i3 lists every file it read in
/// `included_configs`, the main one first and each where i3 came to its
/// `include`, with the variables expanded. i3 has resolved the includes
/// itself, command substitutions such as Regolith's
/// `include $(/usr/bin/regolith-wm-partials i3)` included, so each file is
/// read on its own, in i3's order, and its `include` lines are left alone.
/// A binding written after an `include` line counts as coming before the
/// included file's bindings, which only matters for keys bound twice.
pub(crate) fn reported_statements(reply: &Value, skip: Option<&Path>) -> Vec<Statement> {
    let skip = skip.map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
    let files: Vec<(PathBuf, &str)> = reply["included_configs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|file| {
            Some((
                PathBuf::from(file["path"].as_str()?),
                file["variable_replaced_contents"].as_str()?,
            ))
        })
        .collect();
    if files.is_empty() {
        // An i3 that reports the main file only.
        let text = reply["config"].as_str().unwrap_or_default();
        return Reader::new(Syntax::I3Legacy, &mut |_| None, skip.as_deref()).read(
            text,
            None,
            Path::new("/"),
        );
    }
    files
        .into_iter()
        .filter(|(path, _)| match &skip {
            Some(skip) => path != skip && fs::canonicalize(path).ok().as_ref() != Some(skip),
            None => true,
        })
        .flat_map(|(path, text)| read_reported(text, Some(&path)))
        .collect()
}

pub(crate) fn read_reported(text: &str, path: Option<&Path>) -> Vec<Statement> {
    Reader::new(Syntax::I3Expanded, &mut |_| None, None).read(
        text,
        path,
        path.map_or(Path::new("/"), directory),
    )
}

/// The files an `include` names, in order: words are expanded as by the
/// shell (`~`, environment variables, wildcards), relative to `dir`.
pub(super) fn include_paths(arguments: &str, dir: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for (s, e) in words(arguments) {
        let word = expand_environment(&unquote(&arguments[s..e]));
        let path = match word.strip_prefix("~/") {
            Some(rest) => PathBuf::from(env::var("HOME").unwrap_or_default()).join(rest),
            None => dir.join(&word),
        };
        for path in glob(&path) {
            if let Ok(real) = fs::canonicalize(&path) {
                if real.is_file() && !paths.contains(&real) {
                    paths.push(real);
                }
            }
        }
    }
    paths
}

fn expand_environment(word: &str) -> String {
    let mut out = String::new();
    let mut rest = word;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let tail = &rest[i + 1..];
        let (name, after) = match tail.strip_prefix('{') {
            Some(braced) => match braced.find('}') {
                Some(end) => (&braced[..end], &braced[end + 1..]),
                None => ("", tail),
            },
            None => {
                let end = tail
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                    .unwrap_or(tail.len());
                (&tail[..end], &tail[end..])
            }
        };
        if name.is_empty() {
            out.push('$');
        } else {
            out.push_str(&env::var(name).unwrap_or_default());
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// The existing paths that match `pattern`, whose components may hold the
/// wildcards `*`, `?` and `[...]`; sorted, as the shell sorts them.
fn glob(pattern: &Path) -> Vec<PathBuf> {
    let mut paths = vec![PathBuf::new()];
    for component in pattern.components() {
        let part = component.as_os_str().to_string_lossy();
        let wild = matches!(component, Component::Normal(_)) && part.contains(['*', '?', '[']);
        if !wild {
            paths.iter_mut().for_each(|p| p.push(component));
            continue;
        }
        let mut matched = Vec::new();
        for dir in &paths {
            let Ok(entries) = fs::read_dir(if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            }) else {
                continue;
            };
            let mut names: Vec<String> = entries
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| (!n.starts_with('.') || part.starts_with('.')) && wildcard(&part, n))
                .collect();
            names.sort();
            matched.extend(names.into_iter().map(|n| dir.join(n)));
        }
        paths = matched;
    }
    paths.into_iter().filter(|p| p.exists()).collect()
}

/// Shell wildcard matching of one path component.
fn wildcard(pattern: &str, name: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let n: Vec<char> = name.chars().collect();
    fn class(p: &[char], c: char) -> Option<(bool, usize)> {
        // p starts after '['; returns whether c matches and the length used.
        let mut i = 0;
        let negate = matches!(p.first(), Some('!' | '^'));
        if negate {
            i += 1;
        }
        let mut found = false;
        let mut first = true;
        while i < p.len() && (first || p[i] != ']') {
            first = false;
            if i + 2 < p.len() && p[i + 1] == '-' && p[i + 2] != ']' {
                found |= p[i] <= c && c <= p[i + 2];
                i += 3;
            } else {
                found |= p[i] == c;
                i += 1;
            }
        }
        (i < p.len()).then(|| (found != negate, i + 1))
    }
    fn matches(p: &[char], n: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|k| matches(&p[1..], &n[k..])),
            Some('?') => !n.is_empty() && matches(&p[1..], &n[1..]),
            Some('[') if !n.is_empty() => match class(&p[1..], n[0]) {
                Some((true, used)) => matches(&p[1 + used..], &n[1..]),
                Some((false, _)) => false,
                None => n[0] == '[' && matches(&p[1..], &n[1..]),
            },
            Some(c) => n.first() == Some(c) && matches(&p[1..], &n[1..]),
        }
    }
    matches(&p, &n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn ipc_keeps_reported_order_and_source_lines() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let response = serde_json::json!({
            "included_configs": [
                {"path": "/etc/i3/config", "variable_replaced_contents":
                    "include do-not-open\n\nbindsym Mod4+a exec \\\nfirst\n"},
                {"path": "/etc/i3/keys", "variable_replaced_contents":
                    "mode resize {\n  bindcode --release Mod4+42 nop\n}\n"},
            ],
        })
        .to_string();
        server
            .write_all(&CommandType::GetConfig.encode_with(&response))
            .unwrap();
        let statements = read_i3(client.into(), None).unwrap();
        let request = CommandType::GetConfig.encode();
        let mut actual = vec![0; request.len()];
        server.read_exact(&mut actual).unwrap();
        assert_eq!(actual, request);
        assert_eq!(statements.len(), 2);
        assert_eq!(
            statements[0].path.as_deref(),
            Some(Path::new("/etc/i3/config"))
        );
        assert_eq!(statements[0].line, 3);
        assert_eq!(statements[0].text, "bindsym Mod4+a exec first");
        assert_eq!(
            statements[1].path.as_deref(),
            Some(Path::new("/etc/i3/keys"))
        );
        assert_eq!(statements[1].line, 2);
        assert_eq!(statements[1].mode.as_ref().unwrap().name, "resize");
    }

    #[test]
    fn legacy_i3_excludes_generated_includes_and_expands_variables() {
        let dir = env::temp_dir().join(format!("inputd-i3-reader-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let skip = dir.join("10-generated");
        let included = dir.join("20-user");
        fs::write(&skip, "bindcode 42 nop\n").unwrap();
        fs::write(&included, "bindsym $mod+a nop\n").unwrap();
        let statements = reported_statements(
            &serde_json::json!({"config": format!("set $mod Mod4\ninclude {}/*\n", dir.display())}),
            Some(&skip),
        );
        assert_eq!(statements.len(), 1);
        assert_eq!(statements[0].path.as_ref(), Some(&included));
        assert_eq!(statements[0].text, "bindsym Mod4+a nop");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn wildcards_match_like_the_shell() {
        assert!(wildcard("*.conf", "a.conf"));
        assert!(!wildcard("*.conf", "a.confx"));
        assert!(wildcard("[0-9]?-*", "10-keys"));
        assert!(!wildcard("[!0-9]*", "10-keys"));
        assert!(wildcard("a[]]b", "a]b"));
    }
}
