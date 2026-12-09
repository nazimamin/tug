//! One test's folders, the environment it gives a command, and what the
//! command printed. Every environment here is one the test made: no test
//! reads the real environment, `~/.config/tug` or a real server.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::Parser;
use tempfile::TempDir;
use tug_cli::{Cli, Command, Context, Exit, execute_in};

use crate::fake::{Fake, Replies};
use crate::replies::NOW;

/// The clock of every command here: 2026-11-28T09:30:00.000Z.
pub fn now() -> SystemTime {
    UNIX_EPOCH + Duration::from_millis(NOW.unsigned_abs())
}

/// What a stream received, kept where the test can read it.
#[derive(Clone, Default)]
pub struct Buffer(Arc<Mutex<Vec<u8>>>);

impl Write for Buffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Buffer {
    pub fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

/// What goes to two streams at once: the one it is meant for, and the
/// transcript of both, in the order a terminal shows them.
struct Tee(Buffer, Buffer);

impl Write for Tee {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.write_all(bytes)?;
        self.1.write_all(bytes)?;
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The streams of a command the test can read while it runs: its output,
/// its messages, and both together in the order they were written.
#[derive(Clone, Default)]
pub struct Streams {
    pub out: Buffer,
    pub err: Buffer,
    pub both: Buffer,
}

/// What a person types: each line reaches the command's input when it is
/// typed, and the input ends when this is dropped, as Ctrl-D ends it on a
/// terminal.
pub struct Typist(Sender<Vec<u8>>);

impl Typist {
    pub fn line(&self, text: &str) {
        self.0.send(format!("{text}\n").into_bytes()).unwrap();
    }
}

/// The input a [`Typist`] types into. A read waits for the next line.
pub struct Keyboard {
    lines: Receiver<Vec<u8>>,
    pending: Vec<u8>,
    at: usize,
}

impl Read for Keyboard {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.at == self.pending.len() {
            match self.lines.recv() {
                Ok(line) => (self.pending, self.at) = (line, 0),
                Err(_) => return Ok(0),
            }
        }
        let taken = buffer.len().min(self.pending.len() - self.at);
        buffer[..taken].copy_from_slice(&self.pending[self.at..self.at + taken]);
        self.at += taken;
        Ok(taken)
    }
}

/// A keyboard and the person at it.
pub fn keyboard() -> (Typist, BufReader<Keyboard>) {
    let (typed, lines) = channel();
    let keyboard = Keyboard {
        lines,
        pending: Vec::new(),
        at: 0,
    };
    (Typist(typed), BufReader::new(keyboard))
}

/// How a command ended, and what it wrote: its output whole, its messages
/// line by line, and both together as a terminal shows them.
#[derive(Debug)]
pub struct Ran {
    pub exit: Exit,
    pub out: String,
    pub err: Vec<String>,
    pub both: String,
}

/// A state folder, a home with the config file's path in it, and a working
/// folder, all temporary.
pub struct World {
    _root: TempDir,
    pub state: PathBuf,
    pub home: PathBuf,
    pub config: PathBuf,
    work: PathBuf,
    vars: BTreeMap<String, String>,
}

impl World {
    pub fn new() -> World {
        let root = tempfile::tempdir().unwrap();
        let [state, home, work] = ["state", "home", "work"].map(|name| root.path().join(name));
        for folder in [&state, &home, &work] {
            fs::create_dir(folder).unwrap();
        }
        let config = home.join("config.toml");
        let vars = [
            ("PATH", "/usr/bin:/bin".to_owned()),
            ("HOME", home.to_str().unwrap().to_owned()),
            ("TUG_STATE_DIR", state.to_str().unwrap().to_owned()),
            ("TUG_CONFIG", config.to_str().unwrap().to_owned()),
            // Treat synthetic test worlds as a local desktop session on Linux
            // too; remote-session tests override via `TUG_REMOTE=1` or `SSH_*`.
            ("DISPLAY", ":0".to_owned()),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
        World {
            _root: root,
            state,
            home,
            config,
            work,
            vars,
        }
    }

    pub fn set(&mut self, name: &str, value: &str) {
        self.vars.insert(name.to_owned(), value.to_owned());
    }

    /// The small server on this world's socket, answering `replies`.
    pub fn serve(&self, replies: Replies) -> Fake {
        Fake::start(&self.state, replies)
    }

    /// Runs `tug <args>` with its output in a pipe.
    pub async fn run(&self, args: &[&str]) -> Ran {
        self.run_with(args, false).await
    }

    /// Runs `tug <args>` with its output on a terminal.
    pub async fn run_on_terminal(&self, args: &[&str]) -> Ran {
        self.run_with(args, true).await
    }

    /// `tug <args>`, parsed.
    pub fn parse(&self, args: &[&str]) -> Command {
        Cli::try_parse_from(["tug"].iter().chain(args))
            .unwrap()
            .into_command()
    }

    /// This world's environment and clock, with messages to `messages`.
    pub fn context(&self, messages: Buffer) -> Context {
        Context::new(self.vars.clone(), &self.work, messages).with_clock(now)
    }

    async fn run_with(&self, args: &[&str], terminal: bool) -> Ran {
        let streams = Streams::default();
        self.run_typing(args, io::empty(), false, &streams, terminal)
            .await
    }

    /// Runs `tug <args>` with `input` as its standard input, a terminal when
    /// `typed_on_terminal` says so, and its output in a pipe, a terminal when
    /// `terminal` says so. It writes to `streams`, which the test can read
    /// while the command runs.
    pub async fn run_typing(
        &self,
        args: &[&str],
        input: impl BufRead + Send + 'static,
        typed_on_terminal: bool,
        streams: &Streams,
        terminal: bool,
    ) -> Ran {
        let command = self.parse(args);
        let err = Tee(streams.err.clone(), streams.both.clone());
        let out = Tee(streams.out.clone(), streams.both.clone());
        let context = Context::new(self.vars.clone(), &self.work, err)
            .with_clock(now)
            .with_output(out, terminal)
            .with_input(input, typed_on_terminal);
        let exit = execute_in(command, context).await;
        Ran {
            exit,
            out: streams.out.text(),
            err: streams.err.text().lines().map(str::to_owned).collect(),
            both: streams.both.text(),
        }
    }
}

/// Waits up to 10 seconds of real time for `done`, and says whether it
/// came. It waits for a process the command started and does not wait for,
/// which no paused clock can stand in for.
pub async fn until(done: impl Fn() -> bool) -> bool {
    for _ in 0..400 {
        if done() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    false
}
