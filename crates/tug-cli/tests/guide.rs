//! Guide verification tests for `docs/guide/`.
//!
//! Keeps command examples and output blocks accurate without starting a server
//! by checking them against the CLI parser, snapshot files, and config schema:
//!
//! - In a fenced block marked `console`, each line starting with `$ tug `
//!   parses with `tug-cli`'s command definitions.
//! - A fenced block marked `text snapshot=<name>` matches the snapshot file of
//!   that name byte for byte.
//! - A fenced block marked `toml` passes `tug-config` validation.

// Helpers here are test code too, so Clippy lets them unwrap like tests.
#![cfg(test)]

use std::fs;
use std::path::{Path, PathBuf};

use clap::Parser;
use clap::error::ErrorKind;
use tug_cli::Cli;
use tug_config::Config;

/// The pages of the guide.
fn guide() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/guide")
}

/// The snapshots the snapshot tests hold.
fn snapshots() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/snapshots")
}

#[test]
fn every_command_in_the_guide_parses_and_every_output_is_a_snapshot() {
    let faults = check(&guide(), &snapshots());
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}

#[test]
fn the_guides_check_fails_a_command_an_output_a_snapshot_name_and_a_config_that_are_wrong() {
    let pages = tempfile::tempdir().unwrap();
    let held = tempfile::tempdir().unwrap();
    fs::write(held.path().join("accounts.txt"), "> work (Claude Max)\n").unwrap();
    let write = |page: &str, text: &str| fs::write(pages.path().join(page), text).unwrap();

    // A page whose every block is right gives no fault: commands that parse,
    // with quotes, a pipe and a comment, and a prompt line that is not
    // `tug`; an output that is its snapshot; a config that passes.
    write(
        "right.md",
        "# Accounts\n\n```console\n$ tug accounts rename \"ada@example.com\" work  # by email\n\
         $ tug status | head -1\n$ eval \"$(tug env)\"\n$ tug --version\nnot a command\n```\n\n\
         ```text snapshot=accounts.txt\n> work (Claude Max)\n```\n\n\
         1. In a list:\n\n   ```toml\n   [pool]\n   switch_threshold = 0.95\n   ```\n",
    );
    assert_eq!(check(pages.path(), held.path()), [""; 0]);

    // Each kind of wrong block is one fault, named by its page and line.
    write(
        "wrong.md",
        "```console\n$ tug accounts rename work\n$ tug swap work\n```\n\n\
         ```text snapshot=accounts.txt\n> work (Claude Max) \n```\n\n\
         ```text snapshot=gone.txt\nanything\n```\n\n\
         ~~~toml\n[pool]\nswitch_limit = 0.95\n~~~\n",
    );
    let faults = check(pages.path(), held.path());
    let expected = [
        "wrong.md:2: `tug accounts rename work` does not parse",
        "wrong.md:3: `tug swap work` does not parse",
        "wrong.md:6: the block differs from the snapshot accounts.txt",
        "wrong.md:10: there is no snapshot gone.txt",
        "wrong.md:14: the block fails the config's check",
    ];
    assert_eq!(faults.len(), expected.len(), "{faults:#?}");
    for (fault, start) in faults.iter().zip(expected) {
        assert!(fault.starts_with(start), "{fault}");
    }

    // A block that is never closed is a fault of its own.
    fs::remove_file(pages.path().join("wrong.md")).unwrap();
    write("open.md", "Text.\n\n```console\n$ tug status\n");
    let faults = check(pages.path(), held.path());
    assert_eq!(faults, ["open.md:3: the block is never closed"]);

    // A folder that is missing has nothing to check.
    assert_eq!(check(&pages.path().join("none"), held.path()), [""; 0]);
}

/// Every fault of the pages under `pages`, against the snapshots in
/// `snapshots`, as `<page>:<line>: <what>`.
fn check(pages: &Path, snapshots: &Path) -> Vec<String> {
    let mut faults = Vec::new();
    for page in files(pages) {
        let name = page.strip_prefix(pages).unwrap().display().to_string();
        let text = fs::read_to_string(&page).unwrap();
        for block in blocks(&text) {
            let found = match block {
                Ok(block) => block.faults(snapshots),
                Err(line) => vec![(line, "the block is never closed".to_owned())],
            };
            for (line, what) in found {
                faults.push(format!("{name}:{line}: {what}"));
            }
        }
    }
    faults
}

/// Every file under `folder`, in order, and none when it is missing.
fn files(folder: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files(&path));
        } else {
            found.push(path);
        }
    }
    found.sort();
    found
}

/// A fenced block of a page.
struct Block {
    /// The line of its opening fence, counted from 1.
    line: usize,
    /// Its info string: the language and what follows it.
    info: String,
    /// Its content, each line with its line break.
    content: String,
}

impl Block {
    /// The block's faults, each with the line it is on.
    fn faults(&self, snapshots: &Path) -> Vec<(usize, String)> {
        let mut info = self.info.split_whitespace();
        let fault = match info.next() {
            Some("console") => return self.command_faults(),
            Some("text") => info
                .find_map(|word| word.strip_prefix("snapshot="))
                .and_then(|name| self.snapshot_fault(snapshots, name)),
            Some("toml") => self
                .content
                .parse::<Config>()
                .err()
                .map(|error| format!("the block fails the config's check: {error}")),
            _ => None,
        };
        fault.map(|fault| (self.line, fault)).into_iter().collect()
    }

    /// Whether the block is the snapshot `name`, byte for byte.
    fn snapshot_fault(&self, snapshots: &Path, name: &str) -> Option<String> {
        match fs::read_to_string(snapshots.join(name)) {
            Err(_) => Some(format!("there is no snapshot {name}")),
            Ok(held) if held == self.content => None,
            Ok(held) => Some(format!(
                "the block differs from the snapshot {name}\n--- snapshot\n{held}--- block\n{}",
                self.content
            )),
        }
    }

    /// Each line that runs `tug` and does not parse.
    fn command_faults(&self) -> Vec<(usize, String)> {
        self.content
            .lines()
            .enumerate()
            .filter_map(|(at, line)| {
                let command = line.strip_prefix("$ ")?;
                let words = words(command);
                if words.first().map(String::as_str) != Some("tug") || words.len() < 2 {
                    return None;
                }
                let error = Cli::try_parse_from(&words).err()?;
                let shown = matches!(
                    error.kind(),
                    ErrorKind::DisplayHelp | ErrorKind::DisplayVersion
                );
                let first = error.to_string().lines().next().unwrap_or("").to_owned();
                (!shown).then(|| {
                    (
                        self.line + 1 + at,
                        format!("`{}` does not parse: {first}", words.join(" ")),
                    )
                })
            })
            .collect()
    }
}

/// The fenced blocks of `text`, as CommonMark reads them: a fence is three
/// or more backticks or tildes, indented by up to three spaces or by a list
/// item's indentation, and that indentation is taken off each line of the
/// content. A block that is never closed is the line it opens on.
fn blocks(text: &str) -> Vec<Result<Block, usize>> {
    let mut found = Vec::new();
    let mut lines = text.lines().enumerate();
    while let Some((at, line)) = lines.next() {
        let Some((indent, fence, info)) = opening(line) else {
            continue;
        };
        let mut content = String::new();
        let mut closed = false;
        for (_, inner) in lines.by_ref() {
            // A closing fence is at least as long as the opening one, of the
            // same mark, with nothing after it.
            let trimmed = inner.trim_start_matches(' ');
            let mark = fence.chars().next().unwrap_or('`');
            if trimmed.starts_with(&fence) && trimmed.trim_start_matches(mark).trim().is_empty() {
                closed = true;
                break;
            }
            let taken = inner.len() - inner.trim_start_matches(' ').len();
            content.push_str(&inner[taken.min(indent)..]);
            content.push('\n');
        }
        found.push(if closed {
            Ok(Block {
                line: at + 1,
                info,
                content,
            })
        } else {
            Err(at + 1)
        });
    }
    found
}

/// The indentation, the fence and the info string of a line that opens a
/// fenced block.
fn opening(line: &str) -> Option<(usize, String, String)> {
    let trimmed = line.trim_start_matches(' ');
    let indent = line.len() - trimmed.len();
    let mark = trimmed
        .chars()
        .next()
        .filter(|mark| ['`', '~'].contains(mark))?;
    let length = trimmed.chars().take_while(|c| *c == mark).count();
    if length < 3 {
        return None;
    }
    let fence = trimmed[..length].to_owned();
    Some((indent, fence, trimmed[length..].trim().to_owned()))
}

/// The words of a shell command line, as a shell splits them: single and
/// double quotes and a backslash keep what they hold together, and an
/// unquoted pipe, list, redirection or comment ends the command.
fn words(line: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                word.extend(chars.by_ref().take_while(|c| *c != '\''));
            }
            '"' => {
                in_word = true;
                while let Some(c) = chars.next() {
                    match c {
                        '"' => break,
                        '\\' => word.extend(chars.next()),
                        c => word.push(c),
                    }
                }
            }
            '\\' => {
                in_word = true;
                word.extend(chars.next());
            }
            '|' | ';' | '&' | '>' | '<' => break,
            '#' if !in_word => break,
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if in_word {
        words.push(word);
    }
    words
}
