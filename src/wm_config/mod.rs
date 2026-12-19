//! Read i3 and sway configuration in the order used for binding discovery.

mod i3;
mod sway;

pub use i3::read_i3;
pub use sway::{read_sway, running_sway, sway_path};

#[cfg(test)]
pub(crate) use i3::{read_reported, reported_statements};

use std::cmp::Reverse;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

/// An expanded configuration command and its source location.
#[derive(Debug, PartialEq, Eq)]
pub struct Statement {
    /// The source file, if the window manager reported its name.
    pub path: Option<PathBuf>,
    /// The first physical line of the command, counted from one.
    pub line: usize,
    /// The enclosing or inline binding mode, if specified.
    pub mode: Option<Mode>,
    /// The command text, with quoting and argument spacing preserved.
    pub text: String,
}

impl Statement {
    /// Argument byte ranges in its text, including the command name.
    /// The ranges let consumers preserve the syntax of a command they replay.
    pub fn arguments(&self) -> Vec<(usize, usize)> {
        words(&self.text)
    }
}

/// A binding mode's scope.
#[derive(Debug, PartialEq, Eq)]
pub struct Mode {
    /// The unquoted name used by the window manager.
    pub name: String,
    /// The mode label contains Pango markup.
    pub pango: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Syntax {
    I3Expanded,
    I3Legacy,
    Sway,
}

fn directory(path: &Path) -> &Path {
    path.parent().unwrap_or(Path::new("/"))
}

fn is_mode(line: &str) -> bool {
    line.split_whitespace().next() == Some("mode")
}

fn mode_command(line: &str) -> (Option<Mode>, &str) {
    if !is_mode(line) {
        return (None, line);
    }
    let args = words(line);
    let mut args = args.iter().skip(1).peekable();
    let mut pango = false;
    while args
        .next_if(|&&(s, e)| &line[s..e] == "--pango_markup")
        .is_some()
    {
        pango = true;
    }
    match (args.next(), args.next()) {
        (Some(&(s, e)), Some(&(start, _))) => (
            Some(Mode {
                name: unquote(&line[s..e]),
                pango,
            }),
            &line[start..],
        ),
        _ => (None, line),
    }
}

struct Reader<'a> {
    syntax: Syntax,
    resource: &'a mut dyn FnMut(&str) -> Option<String>,
    resources: HashMap<String, Option<String>>,
    variables: Vec<(String, String)>,
    skip: Option<PathBuf>,
    seen: Vec<PathBuf>,
    statements: Vec<Statement>,
}

impl<'a> Reader<'a> {
    fn new(
        syntax: Syntax,
        resource: &'a mut dyn FnMut(&str) -> Option<String>,
        skip: Option<&Path>,
    ) -> Self {
        Self {
            syntax,
            resource,
            resources: HashMap::new(),
            variables: Vec::new(),
            skip: skip.map(|path| fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())),
            seen: Vec::new(),
            statements: Vec::new(),
        }
    }

    fn read(mut self, text: &str, path: Option<&Path>, dir: &Path) -> Vec<Statement> {
        if let Some(path) = path {
            self.seen
                .push(fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf()));
        }
        self.read_text(text, path, dir);
        self.statements
    }

    fn read_file(&mut self, path: PathBuf) {
        if self.seen.contains(&path) || self.skip.as_ref() == Some(&path) {
            return;
        }
        self.seen.push(path.clone());
        match fs::read_to_string(&path) {
            Ok(text) => self.read_text(&text, Some(&path), directory(&path)),
            Err(e) => log::debug!("Cannot read included configuration {}: {e}", path.display()),
        }
    }

    fn read_text(&mut self, text: &str, path: Option<&Path>, dir: &Path) {
        let mut blocks = Vec::<String>::new();
        let mut lines = logical_lines(text).peekable();
        while let Some((number, line)) = lines.next() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let line = if self.syntax == Syntax::I3Expanded {
                line.to_string()
            } else {
                let in_mode = self.syntax == Syntax::Sway
                    && blocks.len() == 1
                    && blocks.first().is_some_and(|header| is_mode(header));
                if blocks.is_empty() || in_mode {
                    let command = if self.syntax == Syntax::Sway && !in_mode {
                        mode_command(line).1
                    } else {
                        line
                    };
                    if self.set_variable(command) {
                        continue;
                    }
                }
                self.expand_variables(line)
            };
            if line == "}" {
                blocks.pop();
                continue;
            }
            if let Some(header) = line.strip_suffix('{') {
                blocks.push(header.trim().to_string());
                continue;
            }
            if self.syntax == Syntax::Sway
                && lines.peek().is_some_and(|(_, line)| line.trim() == "{")
            {
                lines.next();
                blocks.push(line);
                continue;
            }
            let line = if blocks.is_empty() {
                line
            } else {
                format!("{} {line}", blocks.join(" "))
            };
            let (mode, command) = mode_command(&line);
            let args = words(command);
            let name = args.first().map(|&(s, e)| &command[s..e]);
            let default_mode = !mode.as_ref().is_some_and(|mode| mode.name != "default");
            if name == Some("include") && default_mode {
                if let Some(&(start, _)) = args.get(1) {
                    let paths = match self.syntax {
                        Syntax::Sway => sway::include_paths(&command[start..], dir),
                        Syntax::I3Legacy => i3::include_paths(&command[start..], dir),
                        Syntax::I3Expanded => Vec::new(),
                    };
                    for path in paths {
                        self.read_file(path);
                    }
                }
                continue;
            }
            self.statements.push(Statement {
                path: path.map(Path::to_path_buf),
                line: number,
                mode,
                text: command.to_string(),
            });
        }
    }

    /// Apply sway's set and set_from_resource before expanding the name
    /// being defined. With neither resource nor fallback it stays unset.
    fn set_variable(&mut self, line: &str) -> bool {
        let args = words(line);
        let [command, name, value, ..] = args.as_slice() else {
            return false;
        };
        let word = |&(start, end): &(usize, usize)| &line[start..end];
        let name = word(name);
        if !name.starts_with('$') {
            return false;
        }
        let value = match word(command) {
            "set" => self.expand_variables(&line[value.0..]),
            "set_from_resource" => {
                let resource = unquote(&self.expand_variables(word(value)));
                let value = self.resources.entry(resource.clone()).or_insert_with(|| {
                    (self.resource)(&resource).filter(|value| !value.is_empty())
                });
                match value {
                    Some(value) => value.clone(),
                    None if args.len() > 3 => {
                        let fallback = args[3..].iter().map(word).collect::<Vec<_>>().join(" ");
                        self.expand_variables(&fallback)
                    }
                    None => return true,
                }
            }
            _ => return false,
        };
        self.variables.retain(|(old, _)| old != name);
        self.variables.push((name.to_string(), value));
        self.variables.sort_by_key(|(name, _)| Reverse(name.len()));
        true
    }

    fn expand_variables(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(i) = rest.find('$') {
            out.push_str(&rest[..i]);
            let tail = &rest[i..];
            let escaped = out.ends_with('\\') && !out.ends_with("\\\\");
            if escaped {
                out.push('$');
                rest = &tail[1..];
            } else if let Some(after) = tail.strip_prefix("$$") {
                out.push('$');
                rest = after;
            } else if let Some((name, value)) = self
                .variables
                .iter()
                .find(|(n, _)| tail.starts_with(n.as_str()))
            {
                out.push_str(value);
                rest = &tail[name.len()..];
            } else {
                out.push('$');
                rest = &tail[1..];
            }
        }
        out.push_str(rest);
        out
    }
}

/// Join continuations and keep the first physical line number.
fn logical_lines(text: &str) -> impl Iterator<Item = (usize, String)> + '_ {
    let mut lines = text.lines().enumerate();
    std::iter::from_fn(move || {
        let (start, first) = lines.next()?;
        let mut line = first.to_string();
        while line.ends_with('\\') {
            line.pop();
            let Some((_, next)) = lines.next() else { break };
            line.push_str(next);
        }
        Some((start + 1, line))
    })
}

/// The words of a line, as byte ranges: separated by white space, with
/// quoted strings and escaped characters kept in their word.
fn words(line: &str) -> Vec<(usize, usize)> {
    let mut words = Vec::new();
    let mut start = None;
    let mut quote = None;
    let mut escaped = false;
    let mut brackets = false;
    for (i, c) in line.char_indices() {
        if start.is_none() {
            if c.is_whitespace() {
                continue;
            }
            start = Some(i);
        }
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' => escaped = true,
            '"' | '\'' if quote == Some(c) => quote = None,
            '"' | '\'' if quote.is_none() && !brackets => quote = Some(c),
            '[' if quote.is_none() && start == Some(i) => brackets = true,
            ']' if quote.is_none() => brackets = false,
            c if c.is_whitespace() && quote.is_none() && !brackets => {
                if let Some(start) = start.take() {
                    words.push((start, i));
                }
            }
            _ => {}
        }
    }
    if let Some(s) = start {
        words.push((s, line.len()));
    }
    words
}

/// A word without its surrounding quotes.
pub(crate) fn unquote(word: &str) -> String {
    for q in ['"', '\''] {
        if word.len() >= 2 && word.starts_with(q) && word.ends_with(q) {
            return word[1..word.len() - 1].replace(&format!("\\{q}"), &q.to_string());
        }
    }
    word.to_string()
}

#[cfg(test)]
pub(crate) fn read_sway_skipping(path: &Path, text: &str, skip: &Path) -> Vec<Statement> {
    Reader::new(Syntax::Sway, &mut |_| None, Some(skip)).read(text, Some(path), directory(path))
}
