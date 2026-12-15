//! Command execution and injectable process [`Context`].

use std::collections::BTreeMap;
use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io::{self, BufRead, BufReader, IsTerminal, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::ExitCode;
use std::time::SystemTime;

use serde::Serialize;

use crate::cli::{ColorChoice, Command};
use crate::exit::{Error, Exit};
use crate::out::Line;
use crate::{
    accounts, advice, alias, api, callback, completions, config_cmd, dashboard, distribute, doctor,
    drain, env as shell, events, hold_model, hook, import, login, mcp, pin, probe, quota, reload,
    reserve, resets, rules_cmd, run, service, sessions, setup, skill, status, statusline, switch,
    threshold, usage, version, warmup, why,
};

/// Process environment, working directory, stdio streams, and clock passed to
/// a CLI command.
///
/// Use [`Context::from_process`] in production binaries. Tests can construct an
/// isolated context with [`Context::new`] and its builder methods without
/// mutating global process state.
///
/// Primary command output goes to standard output. Prompts, progress updates,
/// warnings, and errors go to standard error.
pub struct Context {
    vars: BTreeMap<OsString, OsString>,
    cwd: PathBuf,
    messages: Box<dyn Write + Send>,
    messages_is_terminal: bool,
    output: Box<dyn Write + Send>,
    output_is_terminal: bool,
    input: Box<dyn BufRead + Send>,
    input_is_terminal: bool,
    /// True only when constructed from real process TTY stdin and stderr.
    live_tty: bool,
    now: fn() -> SystemTime,
    color: bool,
    /// A prompt was written and its line is not ended yet.
    prompt_open: bool,
}

impl Context {
    /// Builds a [`Context`] from the current process environment, working
    /// directory, standard streams, and system clock.
    ///
    /// If the current working directory cannot be read, `cwd` defaults to an
    /// empty path so spawned child processes inherit the parent directory.
    #[must_use]
    pub fn from_process() -> Context {
        let stdin_tty = io::stdin().is_terminal();
        let stderr_tty = io::stderr().is_terminal();
        let mut ctx = Context::new(
            env::vars_os(),
            env::current_dir().unwrap_or_default(),
            io::stderr(),
        )
        .with_messages_terminal(stderr_tty)
        .with_output(io::stdout(), io::stdout().is_terminal())
        .with_input(BufReader::new(io::stdin()), stdin_tty);
        ctx.live_tty = stdin_tty && stderr_tty;
        ctx
    }

    /// Creates an isolated [`Context`] with explicit environment variables,
    /// working directory, and stderr message sink.
    ///
    /// Output defaults to `io::sink()` and input defaults to `io::empty()`,
    /// both treated as non-terminals, until configured with
    /// [`Context::with_output`] and [`Context::with_input`]. The clock defaults
    /// to [`SystemTime::now`] until overridden with [`Context::with_clock`].
    pub fn new<K, V>(
        vars: impl IntoIterator<Item = (K, V)>,
        cwd: impl Into<PathBuf>,
        messages: impl Write + Send + 'static,
    ) -> Context
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        Context {
            vars: vars
                .into_iter()
                .map(|(name, value)| (name.into(), value.into()))
                .collect(),
            cwd: cwd.into(),
            messages: Box::new(messages),
            messages_is_terminal: false,
            output: Box::new(io::sink()),
            output_is_terminal: false,
            input: Box::new(io::empty()),
            input_is_terminal: false,
            live_tty: false,
            now: SystemTime::now,
            color: false,
            prompt_open: false,
        }
    }

    /// Marks whether the messages stream (stderr) is a terminal.
    ///
    /// Controls terminal-only features such as OSC-8 links and OSC-52
    /// clipboard writes during browser sign-in.
    #[must_use]
    pub fn with_messages_terminal(mut self, is_terminal: bool) -> Context {
        self.messages_is_terminal = is_terminal;
        self
    }

    /// Configures the standard output writer and whether it is a terminal.
    ///
    /// Commands emit ANSI color on stdout only when `is_terminal` is `true`,
    /// unless overridden by an explicit `--color` flag.
    #[must_use]
    pub fn with_output(mut self, out: impl Write + Send + 'static, is_terminal: bool) -> Context {
        self.output = Box::new(out);
        self.output_is_terminal = is_terminal;
        self
    }

    /// Configures the standard input reader and whether it is a terminal.
    #[must_use]
    pub fn with_input(
        mut self,
        input: impl BufRead + Send + 'static,
        is_terminal: bool,
    ) -> Context {
        self.input = Box::new(input);
        self.input_is_terminal = is_terminal;
        self
    }

    /// Overrides the clock used by commands in this context.
    #[must_use]
    pub fn with_clock(mut self, now: fn() -> SystemTime) -> Context {
        self.now = now;
        self
    }

    /// The environment.
    pub(crate) fn vars(&self) -> &BTreeMap<OsString, OsString> {
        &self.vars
    }

    /// The variable `name`, when it is set.
    pub(crate) fn var(&self, name: &str) -> Option<&OsStr> {
        self.vars.get(OsStr::new(name)).map(OsString::as_os_str)
    }

    /// The working folder, empty when it could not be read.
    pub(crate) fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// The time now, by the context's clock.
    pub(crate) fn now(&self) -> SystemTime {
        (self.now)()
    }

    /// Where a command reads what a person types, such as a pasted code,
    /// taken whole, so that a thread of its own can wait on it. A read of a
    /// terminal cannot be stopped from outside, so a command that waits for
    /// something else at the same time reads there. What is left in the
    /// context is empty.
    pub(crate) fn take_input(&mut self) -> Box<dyn BufRead + Send> {
        std::mem::replace(&mut self.input, Box::new(io::empty()))
    }

    /// Whether the input is a terminal, where its end means the person
    /// gave up.
    pub(crate) fn input_is_terminal(&self) -> bool {
        self.input_is_terminal
    }

    /// Whether the output is a terminal.
    pub(crate) fn output_is_terminal(&self) -> bool {
        self.output_is_terminal
    }

    /// Whether the messages stream (stderr) is a terminal.
    pub(crate) fn messages_is_terminal(&self) -> bool {
        self.messages_is_terminal
    }

    /// Whether this context is attached to real process TTY stdin and stderr
    /// (always `false` for synthetic test contexts built with [`Context::new`]).
    pub(crate) fn is_live_tty(&self) -> bool {
        self.live_tty
    }

    /// Reads one line from the context's input without consuming the reader,
    /// returning `Ok(None)` at EOF.
    pub(crate) fn read_input_line(&mut self) -> io::Result<Option<String>> {
        let mut line = String::new();
        let read = self.input.read_line(&mut line)?;
        if read == 0 {
            Ok(None)
        } else {
            self.answered();
            Ok(Some(line))
        }
    }

    /// Reads raw bytes up to `\n` without consuming the reader, returning
    /// `Ok(None)` at EOF.
    pub(crate) fn read_input_bytes_line(&mut self) -> io::Result<Option<Vec<u8>>> {
        let mut raw = Vec::new();
        let read = self.input.read_until(b'\n', &mut raw)?;
        if read == 0 {
            Ok(None)
        } else {
            self.answered();
            Ok(Some(raw))
        }
    }

    /// Writes raw escape sequences (such as OSC-52 clipboard writes composed
    /// by Tug) to the messages stream without trailing newline.
    pub(crate) fn write_raw_messages(&mut self, bytes: &[u8]) {
        let written = self
            .messages
            .write_all(bytes)
            .and_then(|()| self.messages.flush());
        drop(written);
    }

    /// The program `name`, found as the shell finds it on the context's
    /// `PATH`: the first folder that holds a file of that name which may be
    /// run. An empty entry, which a shell reads as the working folder, is
    /// skipped.
    pub(crate) fn program(&self, name: &str) -> Option<PathBuf> {
        let path = self.var("PATH")?;
        env::split_paths(path)
            .filter(|folder| !folder.as_os_str().is_empty())
            .map(|folder| folder.join(name))
            .find(|candidate| {
                candidate
                    .metadata()
                    .is_ok_and(|found| found.is_file() && found.permissions().mode() & 0o111 != 0)
            })
    }

    /// Enables or disables ANSI color for subsequent [`Context::print`] calls.
    ///
    /// Follows `choice`: always, never, or auto (enabled when stdout is a
    /// terminal and `NO_COLOR` is unset or empty).
    pub(crate) fn use_color(&mut self, choice: ColorChoice) {
        let no_color = self.var("NO_COLOR").is_some_and(|value| !value.is_empty());
        self.color = match choice {
            ColorChoice::Always => true,
            ColorChoice::Never => false,
            ColorChoice::Auto => self.output_is_terminal && !no_color,
        };
    }

    /// Writes `line` and a line break to the output, and flushes it, so a
    /// command's output is whole before it returns. A reader that left early,
    /// as `tug status | head -1` does, is no error, so a failed write is
    /// dropped.
    pub(crate) fn print(&mut self, line: &Line) {
        self.end_prompt();
        let written =
            writeln!(self.output, "{}", line.render(self.color)).and_then(|()| self.output.flush());
        drop(written);
    }

    /// Writes `line` and a line break to the messages, without color. A
    /// message that cannot be written is dropped: there is nowhere else to
    /// say so.
    pub(crate) fn say(&mut self, line: &Line) {
        self.end_prompt();
        let written =
            writeln!(self.messages, "{}", line.render(false)).and_then(|()| self.messages.flush());
        drop(written);
    }

    /// Writes `line` to the messages with no line break, as a question whose
    /// answer is typed after it.
    pub(crate) fn prompt(&mut self, line: &Line) {
        self.end_prompt();
        let written =
            write!(self.messages, "{}", line.render(false)).and_then(|()| self.messages.flush());
        drop(written);
        self.prompt_open = true;
    }

    /// The person answered the prompt. The terminal showed what they typed
    /// and the Enter that ended it, so the prompt's line is done.
    pub(crate) fn answered(&mut self) {
        self.prompt_open = false;
    }

    /// Ends the line of a prompt nobody answered, so that what is written
    /// next starts a line of its own.
    fn end_prompt(&mut self) {
        if std::mem::take(&mut self.prompt_open) {
            let written = writeln!(self.messages).and_then(|()| self.messages.flush());
            drop(written);
        }
    }

    /// Writes `value`, a reply of the API as it came or several under their
    /// names, to the output as indented JSON. Every string in a reply is a
    /// [`tug_protocol::Text`], cleaned where it was read, so the JSON holds no
    /// character that a terminal acts on.
    pub(crate) fn print_json(&mut self, value: &impl Serialize) -> Result<(), Error> {
        self.end_prompt();
        let json = crate::json::to_string(value).map_err(Error::Json)?;
        let written = writeln!(self.output, "{json}").and_then(|()| self.output.flush());
        drop(written);
        Ok(())
    }

    /// Writes raw static-generated bytes (such as shell completion scripts
    /// produced by `clap_complete`) straight to standard output.
    pub(crate) fn write_raw(&mut self, bytes: &[u8]) {
        self.end_prompt();
        let written = self
            .output
            .write_all(bytes)
            .and_then(|()| self.output.flush());
        drop(written);
    }

    /// Writes a non-JSON upstream API reply body to standard output followed
    /// by a newline. When writing to a terminal, strips control/escape
    /// characters other than `\n`, `\r`, and `\t` so upstream text cannot
    /// inject terminal escape sequences.
    pub(crate) fn print_body_text(&mut self, body: &str) {
        self.end_prompt();
        let written = if self.output_is_terminal {
            let safe: String = body
                .chars()
                .map(|c| {
                    if matches!(c, '\n' | '\r' | '\t') || !tug_protocol::Text::removes(c) {
                        c
                    } else {
                        ' '
                    }
                })
                .collect();
            writeln!(self.output, "{safe}")
        } else {
            writeln!(self.output, "{body}")
        }
        .and_then(|()| self.output.flush());
        drop(written);
    }
}

/// The environment's values can hold secrets, so only its size is shown.
impl fmt::Debug for Context {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Context")
            .field("vars", &format_args!("{} variables", self.vars.len()))
            .field("cwd", &self.cwd)
            .field("output_is_terminal", &self.output_is_terminal)
            .field("input_is_terminal", &self.input_is_terminal)
            .finish_non_exhaustive()
    }
}

/// Executes `command` in the current process context and returns its process
/// [`ExitCode`].
///
/// Requires a Tokio runtime with I/O and time drivers enabled because commands
/// such as `tug claude` and `tug codex` wait on child processes and signals.
pub async fn execute(command: Command) -> ExitCode {
    execute_in(command, Context::from_process()).await.into()
}

/// Executes `command` in `context` and returns its [`Exit`] status.
///
/// Every command except `serve` and `tui` runs here. Those two belong to the
/// top-level `tug` binary and return [`Exit::FAILURE`] if passed to this crate.
pub async fn execute_in(command: Command, mut context: Context) -> Exit {
    let context = &mut context;
    dispatch(command, context).await.unwrap_or_else(|error| {
        for line in error.lines() {
            context.say(&line);
        }
        error.exit()
    })
}

/// The work of one command, borrowing its arguments and its context.
type Work<'a> = Pin<Box<dyn Future<Output = Result<Exit, Error>> + 'a>>;

/// Runs `command`, and gives how it ended or why it failed. Each command's
/// work is chosen first and awaited once.
async fn dispatch(command: Command, context: &mut Context) -> Result<Exit, Error> {
    let work: Work<'_> = match &command {
        Command::Setup(args) => Box::pin(setup::run(args, context)),
        Command::Serve(_) => return Err(Error::Serve),
        Command::Tui(_) => return Err(Error::Tui),
        Command::Dashboard(args) => Box::pin(dashboard::run(args, context)),
        Command::Mcp(args) => Box::pin(mcp::run(args, context)),
        Command::Skill(args) => return skill::run(args, context),
        Command::Version => return Ok(version::run(context)),
        Command::Claude(args) => Box::pin(run::run(args, context)),
        Command::Codex(args) => Box::pin(run::run_codex(args, context)),
        Command::Status(args) => Box::pin(status::run(args, context)),
        Command::Quota(args) => Box::pin(quota::run(args, context)),
        Command::Probe(args) => Box::pin(probe::run(args, context)),
        Command::Warmup(args) => Box::pin(warmup::run(args, context)),
        Command::Resets(args) => Box::pin(resets::run(args, context)),
        Command::Advice(args) => Box::pin(advice::run(args, context)),
        Command::Distribute(args) => Box::pin(distribute::run(args, context)),
        Command::Accounts(args) => Box::pin(accounts::run(args, context)),
        Command::Switch(args) => Box::pin(switch::run(args, context)),
        Command::Threshold(args) => Box::pin(threshold::run(args, context)),
        Command::Sessions(args) => Box::pin(sessions::run(args, context)),
        Command::Pin(args) => Box::pin(pin::pin(args, context)),
        Command::Unpin(args) => Box::pin(pin::unpin(args, context)),
        Command::Reserve(args) => Box::pin(reserve::reserve(args, context)),
        Command::Unreserve(args) => Box::pin(reserve::unreserve(args, context)),
        Command::HoldModel(args) => Box::pin(hold_model::run(args, context)),
        Command::Rules(args) => Box::pin(rules_cmd::run(args, context)),
        Command::Why(args) => Box::pin(why::run(args, context)),
        Command::Usage(args) => Box::pin(usage::run(args, context)),
        Command::Events(args) => Box::pin(events::run(args, context)),
        Command::Statusline => return Ok(statusline::run(context).await),
        Command::Hook(args) => return hook::run(args, context).await,
        Command::Env(args) => Box::pin(shell::run(args, context)),
        Command::Config(args) => Box::pin(config_cmd::run(args, context)),
        Command::Doctor(args) => Box::pin(doctor::run(args, context)),
        Command::Service(args) => Box::pin(service::run(args, context)),
        Command::Alias(args) => return alias::run(args, context),
        Command::Completions(args) => return completions::run(args, context),
        Command::Reload(args) => Box::pin(reload::run(args, context)),
        Command::Drain(args) => Box::pin(drain::drain(args, context)),
        Command::Undrain(args) => Box::pin(drain::undrain(args, context)),
        Command::Login(args) => Box::pin(login::run(args, context)),
        Command::Import(args) => Box::pin(import::run(args, context)),
        Command::Api(args) => Box::pin(api::run(args, context)),
        Command::Callback(args) => Box::pin(callback::run(args, context)),
    };
    work.await
}
