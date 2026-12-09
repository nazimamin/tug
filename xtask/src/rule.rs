//! Workspace architecture and dependency rules checked by `cargo xtask ci`.
//!
//! Implemented as data and pure functions over the Cargo dependency graph and
//! source files so unit tests can exercise every rule against synthetic inputs.
//!
//! Enforced rules:
//! 1. Consumer crates never reach the core, proxy, or store crates.
//! 2. The domain crate never reaches an async runtime, network crate, or
//!    database crate.
//! 3. `tug-protocol` never depends on any other workspace crate.
//! 4. Provider hosts, wire headers, and provider-specific string literals stay
//!    inside the allowed provider/test/fixture/doc folders.
//! 5. Every workspace member inherits `[lints] workspace = true`.
//!
//! Named crates that do not exist in a graph are ignored rather than treated
//! as errors.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::Error;
use crate::workspace;

/// Cargo dependency edge kind from `cargo metadata`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Normal `[dependencies]` edge.
    Normal,
    /// Build-script `[build-dependencies]` edge.
    Build,
    /// Development/test `[dev-dependencies]` edge.
    Dev,
}

/// Directed dependency edge inside [`Graph`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    /// Target package ID.
    pub to: String,
    /// Dependency kind for this edge.
    pub kind: Kind,
}

#[derive(Debug)]
struct Node {
    name: String,
    deps: Vec<Edge>,
}

/// Resolved Cargo dependency graph keyed by Cargo package ID.
///
/// Multiple versions of the same crate appear as separate nodes.
#[derive(Debug, Default)]
pub struct Graph {
    nodes: BTreeMap<String, Node>,
}

/// Reachability prohibition checked over [`Graph`].
///
/// No crate in `from` may reach any crate in `to` through dependencies of the
/// kinds in `through`. `Kind::Dev` edges are only followed directly from the
/// starting package in `from`.
#[derive(Debug)]
pub struct NeverReach {
    /// Human-readable statement of the architectural rule.
    pub says: &'static str,
    /// Source crate names constrained by this rule.
    pub from: &'static [&'static str],
    /// Forbidden target crate names.
    pub to: &'static [&'static str],
    /// Dependency kinds traversed when checking reachability.
    pub through: &'static [Kind],
}

/// Dependency reachability rules checked against `cargo metadata`.
pub const NEVER_REACH: [NeverReach; 3] = [
    NeverReach {
        says: "a consumer crate never reaches the core, the proxy or the store",
        from: &["tug-cli", "tug-tui", "tug-client"],
        to: &["tug-core", "tug-proxy", "tug-store"],
        // Normal dependencies only. Dev-dependencies are exempt, because a
        // command-line test starts a real server through the test kit.
        through: &[Kind::Normal],
    },
    NeverReach {
        says: "the domain crate never reaches an async runtime, a network crate or a database crate",
        from: &["tug-domain"],
        to: &[
            "tokio",
            "async-std",
            "hyper",
            "reqwest",
            "rustls",
            "rusqlite",
        ],
        // No exemption: the domain's own tests have no use for these either.
        through: &[Kind::Normal, Kind::Build, Kind::Dev],
    },
    NeverReach {
        says: "the protocol crate depends on no other workspace crate",
        from: &["tug-protocol"],
        to: &[
            "tug",
            "tug-api",
            "tug-cli",
            "tug-client",
            "tug-config",
            "tug-core",
            "tug-domain",
            "tug-providers",
            "tug-proxy",
            "tug-store",
            "tug-testkit",
            "tug-tests",
            "tug-tui",
            "xtask",
        ],
        through: &[Kind::Normal, Kind::Build, Kind::Dev],
    },
];

/// Recorded breach of a [`NeverReach`] rule.
#[derive(Debug, PartialEq, Eq)]
pub struct Violation {
    /// Rule statement that was violated.
    pub says: &'static str,
    /// Crate chain from a forbidden source to a forbidden target.
    pub path: Vec<String>,
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.says, self.path.join(" -> "))
    }
}

impl Graph {
    /// Inserts a package node and its outgoing dependency edges.
    pub fn add(&mut self, id: &str, name: &str, deps: Vec<Edge>) {
        self.nodes.insert(
            id.to_owned(),
            Node {
                name: name.to_owned(),
                deps,
            },
        );
    }

    fn name<'g>(&'g self, id: &'g str) -> &'g str {
        self.nodes.get(id).map_or(id, |node| node.name.as_str())
    }

    fn deps(&self, id: &str) -> &[Edge] {
        self.nodes.get(id).map_or(&[], |node| node.deps.as_slice())
    }

    /// Every package that `start` reaches, each with the package it was first
    /// reached from. `start` itself maps to `None`.
    fn walk<'g>(&'g self, start: &'g str, through: &[Kind]) -> BTreeMap<&'g str, Option<&'g str>> {
        let mut reached_from = BTreeMap::from([(start, None)]);
        let mut queue = VecDeque::from([start]);
        while let Some(id) = queue.pop_front() {
            for edge in self.deps(id) {
                // A package's dev-dependencies are built for its own tests
                // alone, never for a crate that depends on it.
                let counts =
                    through.contains(&edge.kind) && (id == start || edge.kind != Kind::Dev);
                if counts && !reached_from.contains_key(edge.to.as_str()) {
                    reached_from.insert(edge.to.as_str(), Some(id));
                    queue.push_back(edge.to.as_str());
                }
            }
        }
        reached_from
    }

    /// The names from the start of a walk to `end`.
    fn path(&self, reached_from: &BTreeMap<&str, Option<&str>>, end: &str) -> Vec<String> {
        let mut path = vec![self.name(end).to_owned()];
        let mut at = end;
        while let Some(Some(parent)) = reached_from.get(at) {
            path.push(self.name(parent).to_owned());
            at = parent;
        }
        path.reverse();
        path
    }
}

/// Every way the graph breaks the given parts of the rule.
pub fn reach_violations(graph: &Graph, rules: &[NeverReach]) -> Vec<Violation> {
    let mut found = Vec::new();
    for rule in rules {
        let starts = graph
            .nodes
            .iter()
            .filter(|(_, node)| rule.from.contains(&node.name.as_str()));
        for (start, _) in starts {
            found.extend(violations_from(graph, rule, start));
        }
    }
    found
}

fn violations_from(graph: &Graph, rule: &NeverReach, start: &str) -> Vec<Violation> {
    let reached_from = graph.walk(start, rule.through);
    reached_from
        .keys()
        .filter(|id| rule.to.contains(&graph.name(id)))
        .map(|id| Violation {
            says: rule.says,
            path: graph.path(&reached_from, id),
        })
        .collect()
}

/// Reads the dependency graph from the JSON of `cargo metadata`, run without
/// `--no-deps`.
pub fn graph_from_metadata(metadata: &Value) -> Result<Graph, Error> {
    let mut names = BTreeMap::new();
    for package in array(metadata, "/packages")? {
        names.insert(text(package, "/id")?, text(package, "/name")?);
    }
    let mut graph = Graph::default();
    for node in array(metadata, "/resolve/nodes")? {
        let id = text(node, "/id")?;
        let name = names
            .get(id)
            .ok_or_else(|| unreadable(format!("{id} is resolved but not listed")))?;
        graph.add(id, name, edges(node)?);
    }
    Ok(graph)
}

fn edges(node: &Value) -> Result<Vec<Edge>, Error> {
    let mut edges = Vec::new();
    for dep in array(node, "/deps")? {
        let to = text(dep, "/pkg")?;
        for kind in array(dep, "/dep_kinds")? {
            let kind = kind_of(kind.get("kind").unwrap_or(&Value::Null))?;
            edges.push(Edge {
                to: to.to_owned(),
                kind,
            });
        }
    }
    Ok(edges)
}

/// `cargo metadata` writes `null` for a normal dependency.
fn kind_of(kind: &Value) -> Result<Kind, Error> {
    if kind.is_null() {
        return Ok(Kind::Normal);
    }
    match kind.as_str() {
        Some("build") => Ok(Kind::Build),
        Some("dev") => Ok(Kind::Dev),
        Some(_) | None => Err(unreadable(format!("unknown dependency kind {kind}"))),
    }
}

fn array<'v>(value: &'v Value, pointer: &str) -> Result<&'v Vec<Value>, Error> {
    value
        .pointer(pointer)
        .and_then(Value::as_array)
        .ok_or_else(|| unreadable(format!("no list at {pointer}")))
}

fn text<'v>(value: &'v Value, pointer: &str) -> Result<&'v str, Error> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .ok_or_else(|| unreadable(format!("no text at {pointer}")))
}

fn unreadable(what: String) -> Error {
    Error::Failed(format!("cannot read `cargo metadata`: {what}"))
}

/// Part 3: the folders whose files may name a provider's host or header.
/// Paths are relative to the repository root, with `/` between parts.
pub const PROVIDER_FOLDERS: [&str; 5] = [
    "crates/tug-providers/",
    "crates/tug-testkit/",
    "tests/",
    "fixtures/",
    "docs/",
];

/// Part 3: the provider hosts and header names that the search looks for,
/// each kept as two halves and joined at run time. Written whole, they would
/// put this file in breach of the part it checks. Header names are written in
/// lower case, and the search ignores case, as HTTP does.
const PROVIDER_STRING_HALVES: [[&str; 2]; 23] = [
    ["api.anthropic", ".com"],
    ["platform.claude", ".com"],
    // Also matches subdomains such as the Codex analytics host (`ab.` + this).
    ["chatgpt", ".com"],
    ["auth.openai", ".com"],
    ["api.deepseek", ".com"],
    ["api.nano-gpt", ".com"],
    ["api.z", ".ai"],
    ["open.bigmodel", ".cn"],
    ["www.bigmodel", ".cn"],
    ["api.kimi", ".com"],
    ["api.kimi", ".ai"],
    ["api.moonshot", ".ai"],
    ["api.moonshot", ".cn"],
    ["anthropic-rate", "limit"],
    ["x-claude-", "code-"],
    ["x-co", "dex-"],
    ["chatgpt-", "account-id"],
    ["/backend-api", "/codex"],
    ["/api/oauth", "/usage"],
    ["/backend-api/wham", "/usage"],
    ["/reset_", "rate_limits"],
    ["/rate-limit-", "reset-credits"],
    ["/v1/organizations/", "cost_report"],
];

/// Returns the assembled forbidden provider host, header, and endpoint strings.
pub fn provider_strings() -> Vec<String> {
    PROVIDER_STRING_HALVES
        .iter()
        .map(|[head, tail]| format!("{head}{tail}"))
        .collect()
}

/// Part 3, the facts of a provider that the shipped code of another crate takes
/// from the providers crate, written as string literals: the IDs of its models,
/// hosts, provider headers, the folder Claude Code keeps its login in, and a
/// plan's organization types and names. Each is kept as two halves, as the
/// hosts are.
const PROVIDER_FACT_HALVES: [[&str; 2]; 19] = [
    ["\"claude-", "opus-"],
    ["\"claude-", "fable-"],
    ["\"claude-", "sonnet-"],
    ["\".cla", "ude\""],
    ["\".co", "dex\""],
    ["\"claude_", "max\""],
    ["\"claude_", "pro\""],
    ["\"Claude ", "Max\""],
    ["\"Claude ", "Pro\""],
    ["claude", ".ai"],
    ["console.", "anthropic.com"],
    ["mcp-proxy.", "anthropic.com"],
    ["\"x-api-", "key\""],
    ["\"anthropic-", "version\""],
    ["\"anthropic-", "beta\""],
    ["\"claude-", "haiku-"],
    ["\"claude_", "team\""],
    ["\"team_", "tier_"],
    ["\"default_", "claude_max"],
];

/// Returns the assembled provider-specific literal strings forbidden in
/// shipped non-provider crate sources.
pub fn provider_facts() -> Vec<String> {
    PROVIDER_FACT_HALVES
        .iter()
        .map(|[head, tail]| format!("{head}{tail}"))
        .collect()
}

/// The provider facts that the shipped code of the file at `path` holds
/// and must not: a crate's `src/` outside the folders that may name
/// providers, with its test files, its `#[cfg(test)]` items and its comments
/// stripped out, since a test names a model as the value it is.
pub fn provider_facts_in<'s>(path: &str, contents: &str, facts: &'s [String]) -> Vec<&'s str> {
    let shipped = path.starts_with("crates/")
        && path.ends_with(".rs")
        && path.contains("/src/")
        && !may_name_providers(path)
        && !path
            .split('/')
            .any(|part| ["tests", "testing", "tests.rs", "testing.rs"].contains(&part));
    if !shipped {
        return Vec::new();
    }
    let code = strip_cfg_test_and_comments(contents).to_ascii_lowercase();
    facts
        .iter()
        .filter(|fact| code.contains(&fact.to_ascii_lowercase()))
        .map(String::as_str)
        .collect()
}

/// Returns `contents` with line/block comments and every `#[cfg(test)]` item
/// (module, function, impl, const, or semicolon-terminated declaration) removed,
/// preserving all shipped code that appears before or after test items.
fn strip_cfg_test_and_comments(contents: &str) -> String {
    let mut scan = RustScanner::new(contents);
    scan.strip_test_code()
}

struct RustScanner<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> RustScanner<'a> {
    fn new(src: &'a str) -> RustScanner<'a> {
        RustScanner {
            src,
            bytes: src.as_bytes(),
            pos: 0,
        }
    }

    fn strip_test_code(&mut self) -> String {
        let mut out = String::with_capacity(self.bytes.len());
        while let Some(byte) = self.peek() {
            if self.starts_with(b"//") {
                self.skip_line_comment();
                out.push('\n');
            } else if self.starts_with(b"/*") {
                self.skip_block_comment();
                out.push(' ');
            } else if byte == b'#' && self.peek_at(1) == Some(b'[') {
                self.handle_outer_attr(&mut out);
            } else if let Some(end) = self.literal_end() {
                out.push_str(&self.src[self.pos..end]);
                self.pos = end;
            } else {
                let ch = self.next_char();
                out.push(ch);
            }
        }
        out
    }

    fn handle_outer_attr(&mut self, out: &mut String) {
        let start = self.pos;
        self.pos += 1; // skip '#'
        self.skip_balanced(b'[', b']');
        let attr = &self.src[start..self.pos];
        if is_cfg_test_attr(attr) {
            self.skip_attributed_item();
            out.push('\n');
        } else {
            out.push_str(attr);
        }
    }

    fn skip_attributed_item(&mut self) {
        self.skip_ws_and_comments();
        while self.starts_with(b"#[") {
            self.pos += 1;
            self.skip_balanced(b'[', b']');
            self.skip_ws_and_comments();
        }
        let mut paren_depth: usize = 0;
        let mut bracket_depth: usize = 0;
        while let Some(byte) = self.peek() {
            if self.starts_with(b"//") {
                self.skip_line_comment();
            } else if self.starts_with(b"/*") {
                self.skip_block_comment();
            } else if let Some(end) = self.literal_end() {
                self.pos = end;
            } else {
                match byte {
                    b'(' => {
                        paren_depth += 1;
                        self.pos += 1;
                    }
                    b')' => {
                        paren_depth = paren_depth.saturating_sub(1);
                        self.pos += 1;
                    }
                    b'[' => {
                        bracket_depth += 1;
                        self.pos += 1;
                    }
                    b']' => {
                        bracket_depth = bracket_depth.saturating_sub(1);
                        self.pos += 1;
                    }
                    b'{' if paren_depth == 0 && bracket_depth == 0 => {
                        self.skip_balanced(b'{', b'}');
                        return;
                    }
                    b';' if paren_depth == 0 && bracket_depth == 0 => {
                        self.pos += 1;
                        return;
                    }
                    _ => self.pos += 1,
                }
            }
        }
    }

    fn skip_balanced(&mut self, open: u8, close: u8) {
        if self.peek() != Some(open) {
            return;
        }
        self.pos += 1;
        let mut depth: usize = 1;
        while depth > 0 {
            let Some(byte) = self.peek() else {
                return;
            };
            if self.starts_with(b"//") {
                self.skip_line_comment();
            } else if self.starts_with(b"/*") {
                self.skip_block_comment();
            } else if let Some(end) = self.literal_end() {
                self.pos = end;
            } else {
                if byte == open {
                    depth += 1;
                } else if byte == close {
                    depth -= 1;
                }
                self.pos += 1;
            }
        }
    }

    fn skip_ws_and_comments(&mut self) {
        loop {
            while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
                self.pos += 1;
            }
            if self.starts_with(b"//") {
                self.skip_line_comment();
            } else if self.starts_with(b"/*") {
                self.skip_block_comment();
            } else {
                return;
            }
        }
    }

    fn skip_line_comment(&mut self) {
        while let Some(byte) = self.peek() {
            self.pos += 1;
            if byte == b'\n' {
                return;
            }
        }
    }

    fn skip_block_comment(&mut self) {
        self.pos += 2;
        let mut depth: usize = 1;
        while depth > 0 && self.pos < self.bytes.len() {
            if self.starts_with(b"/*") {
                depth += 1;
                self.pos += 2;
            } else if self.starts_with(b"*/") {
                depth -= 1;
                self.pos += 2;
            } else {
                self.pos += 1;
            }
        }
    }

    /// If `self.pos` begins a string, raw string, byte/C string, or char
    /// literal (excluding lifetimes like `'a`), returns the byte offset just
    /// past its closing delimiter.
    fn literal_end(&self) -> Option<usize> {
        let rest = &self.bytes[self.pos..];
        let (prefix_len, raw) = raw_string_prefix(rest)
            .map(|len| (len, true))
            .or_else(|| quoted_string_prefix(rest).map(|len| (len, false)))
            .unzip();
        if let (Some(len), Some(is_raw)) = (prefix_len, raw) {
            return if is_raw {
                Some(self.pos + raw_string_end(rest, len))
            } else {
                Some(self.pos + quoted_end(rest, len))
            };
        }
        char_literal_end(rest).map(|len| self.pos + len)
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn peek_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn starts_with(&self, needle: &[u8]) -> bool {
        self.bytes[self.pos..].starts_with(needle)
    }

    fn next_char(&mut self) -> char {
        let ch = self.src[self.pos..].chars().next().unwrap_or('\0');
        self.pos += ch.len_utf8();
        ch
    }
}

fn is_cfg_test_attr(attr: &str) -> bool {
    let compact: String = attr.chars().filter(|c| !c.is_whitespace()).collect();
    compact == "#[cfg(test)]"
}

fn raw_string_prefix(bytes: &[u8]) -> Option<usize> {
    let after = if bytes.starts_with(b"br") || bytes.starts_with(b"cr") {
        2
    } else if bytes.starts_with(b"r") {
        1
    } else {
        return None;
    };
    let mut i = after;
    while bytes.get(i) == Some(&b'#') {
        i += 1;
    }
    (bytes.get(i) == Some(&b'"')).then_some(i - after)
}

fn raw_string_end(bytes: &[u8], hashes: usize) -> usize {
    let prefix = if bytes.starts_with(b"br") || bytes.starts_with(b"cr") {
        2
    } else {
        1
    };
    let mut i = prefix + hashes + 1;
    while i < bytes.len() {
        if bytes[i] == b'"' {
            let mut matched = 0;
            while matched < hashes && bytes.get(i + 1 + matched) == Some(&b'#') {
                matched += 1;
            }
            if matched == hashes {
                return i + 1 + hashes;
            }
        }
        i += 1;
    }
    bytes.len()
}

fn quoted_string_prefix(bytes: &[u8]) -> Option<usize> {
    if bytes.starts_with(b"\"") {
        Some(1)
    } else if bytes.starts_with(b"b\"") || bytes.starts_with(b"c\"") {
        Some(2)
    } else {
        None
    }
}

fn quoted_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i = (i + 2).min(bytes.len());
            continue;
        }
        if bytes[i] == b'"' {
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn char_literal_end(bytes: &[u8]) -> Option<usize> {
    let start = if bytes.starts_with(b"b'") {
        2
    } else if bytes.starts_with(b"'") {
        1
    } else {
        return None;
    };
    let mut i = start;
    if bytes.get(i) == Some(&b'\\') {
        i += 2;
        while i < bytes.len() && bytes[i] != b'\'' && bytes[i] != b'\n' {
            i += 1;
        }
        return (bytes.get(i) == Some(&b'\'')).then_some(i + 1);
    }
    // A single UTF-8 char literal followed immediately by `'` (distinguishes
    // `'x'` from a lifetime like `'static`).
    let rest = std::str::from_utf8(&bytes[start..]).ok()?;
    let ch = rest.chars().next()?;
    let after = start + ch.len_utf8();
    (bytes.get(after) == Some(&b'\'')).then_some(after + 1)
}

/// Whether a file at `path` may name a provider's host or header.
pub fn may_name_providers(path: &str) -> bool {
    PROVIDER_FOLDERS
        .iter()
        .any(|folder| path.starts_with(folder))
}

/// The provider strings that the file at `path` holds and must not.
pub fn provider_strings_in<'s>(path: &str, contents: &[u8], strings: &'s [String]) -> Vec<&'s str> {
    if may_name_providers(path) {
        return Vec::new();
    }
    let contents = contents.to_ascii_lowercase();
    strings
        .iter()
        // `windows` refuses a length of zero, and an empty string names nothing.
        .filter(|string| {
            !string.is_empty()
                && contents
                    .windows(string.len())
                    .any(|window| window == string.as_bytes())
        })
        .map(String::as_str)
        .collect()
}

/// Whether a member's `Cargo.toml` inherits the workspace lints, with a
/// `[lints]` table that holds `workspace = true` or the same as a dotted or
/// inline key. A member without it escapes every workspace lint, and Cargo
/// only warns about that.
pub fn inherits_workspace_lints(manifest: &str) -> bool {
    let mut table = String::new();
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or(line);
        let line: String = line.chars().filter(|c| !c.is_whitespace()).collect();
        if line.starts_with('[') {
            table = line.trim_matches(['[', ']']).to_owned();
        } else if says_lints_workspace_true(&table, &line) {
            return true;
        }
    }
    false
}

/// `line` is written without spaces, and `table` is the table it sits in.
fn says_lints_workspace_true(table: &str, line: &str) -> bool {
    match table {
        "lints" => line == "workspace=true",
        "" => line == "lints.workspace=true" || line == "lints={workspace=true}",
        _ => false,
    }
}

/// The `cargo metadata` that the rule reads. Every feature is on, so that an
/// optional dependency is followed even when no feature enables it: it is
/// still a way for one crate to reach another.
fn rule_metadata(root: &Path) -> Result<Value, Error> {
    workspace::metadata(root, &["--all-features"])
}

/// Checks the whole rule against the workspace and the repository's files,
/// and prints every way it is broken.
pub fn check(root: &Path) -> Result<(), Error> {
    let metadata = rule_metadata(root)?;
    let mut problems: Vec<String> =
        reach_violations(&graph_from_metadata(&metadata)?, &NEVER_REACH)
            .iter()
            .map(ToString::to_string)
            .collect();
    problems.extend(lint_problems(root, &metadata)?);
    problems.extend(provider_problems(root, &metadata)?);
    if problems.is_empty() {
        return Ok(());
    }
    for problem in &problems {
        eprintln!("  {problem}");
    }
    Err(Error::Failed(format!(
        "the dependency rule is broken; breaks listed above: {}",
        problems.len()
    )))
}

/// Every workspace member whose manifest does not inherit the workspace lints.
fn lint_problems(root: &Path, metadata: &Value) -> Result<Vec<String>, Error> {
    let members: Vec<&str> = array(metadata, "/workspace_members")?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let mut problems = Vec::new();
    for package in array(metadata, "/packages")? {
        if !members.contains(&text(package, "/id")?) {
            continue;
        }
        let manifest = PathBuf::from(text(package, "/manifest_path")?);
        let contents = fs::read_to_string(&manifest).map_err(Error::io(&manifest))?;
        if !inherits_workspace_lints(&contents) {
            problems.push(format!(
                "every workspace member inherits the workspace lints: {} has no `[lints]` \
                 table with `workspace = true`",
                relative(root, &manifest)
            ));
        }
    }
    Ok(problems)
}

/// Part 3, over every file in the repository that may not name providers.
fn provider_problems(root: &Path, metadata: &Value) -> Result<Vec<String>, Error> {
    // Build output is not ours to search, wherever the target folder is.
    let skip = [
        root.join(".git"),
        root.join("target"),
        workspace::target_dir(metadata)?,
    ];
    let mut files = Vec::new();
    collect_files(root, root, &skip, &mut files)?;
    let strings = provider_strings();
    let facts = provider_facts();
    let mut problems = Vec::new();
    for file in &files {
        let contents = fs::read(file).map_err(Error::io(file))?;
        let path = relative(root, file);
        for found in provider_strings_in(&path, &contents, &strings) {
            problems.push(format!(
                "a provider's host or header is named outside the folders that may name it: \
                 {path} holds `{found}`"
            ));
        }
        let text = String::from_utf8_lossy(&contents);
        for found in provider_facts_in(&path, &text, &facts) {
            problems.push(format!(
                "a provider's fact is written outside the providers crate, which gives it: \
                 {path} holds `{found}`"
            ));
        }
    }
    Ok(problems)
}

/// Every file under `dir`, apart from the folders in `skip` and the folders
/// that may name providers. Symbolic links are not followed.
fn collect_files(
    root: &Path,
    dir: &Path,
    skip: &[PathBuf],
    files: &mut Vec<PathBuf>,
) -> Result<(), Error> {
    for entry in fs::read_dir(dir).map_err(Error::io(dir))? {
        let entry = entry.map_err(Error::io(dir))?;
        let path = entry.path();
        let kind = entry.file_type().map_err(Error::io(&path))?;
        let folder_to_search =
            !skip.contains(&path) && !may_name_providers(&format!("{}/", relative(root, &path)));
        if kind.is_dir() && folder_to_search {
            collect_files(root, &path, skip, files)?;
        } else if kind.is_file() {
            files.push(path);
        }
    }
    Ok(())
}

fn relative(root: &Path, path: &Path) -> String {
    let relative = path.strip_prefix(root).unwrap_or(path);
    let parts: Vec<_> = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy())
        .collect();
    parts.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A made-up graph in which each package's ID is its name.
    fn graph(edges: &[(&str, &str, Kind)]) -> Graph {
        let mut graph = Graph::default();
        for &(from, to, _) in edges {
            for name in [from, to] {
                if !graph.nodes.contains_key(name) {
                    graph.add(name, name, Vec::new());
                }
            }
        }
        for &(from, to, kind) in edges {
            if let Some(node) = graph.nodes.get_mut(from) {
                node.deps.push(Edge {
                    to: to.to_owned(),
                    kind,
                });
            }
        }
        graph
    }

    fn paths(violations: &[Violation]) -> Vec<String> {
        violations
            .iter()
            .map(|violation| violation.path.join(" -> "))
            .collect()
    }

    /// Writes a made-up workspace inside the target folder, beside this test
    /// binary, and returns its root.
    fn made_up_workspace(name: &str, files: &[(&str, &str)]) -> PathBuf {
        let binary = std::env::current_exe().unwrap();
        let root = binary.parent().unwrap().join("xtask-made-up").join(name);
        if root.exists() {
            fs::remove_dir_all(&root).unwrap();
        }
        for (path, contents) in files {
            let path = root.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, contents).unwrap();
        }
        root
    }

    fn manifest(name: &str, rest: &str) -> String {
        format!("[package]\nname = \"{name}\"\nversion = \"0.0.0\"\nedition = \"2024\"\n{rest}")
    }

    #[test]
    fn part_1_breaks_when_a_consumer_has_an_optional_dependency_on_the_core_that_no_feature_enables()
     {
        let cli = manifest(
            "tug-cli",
            "\n[dependencies]\ntug-core = { path = \"../tug-core\", optional = true }\n\n\
             [features]\nserver = [\"dep:tug-core\"]\n",
        );
        let core = manifest("tug-core", "");
        let root = made_up_workspace(
            "optional-dependency",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nresolver = \"3\"\nmembers = [\"tug-cli\", \"tug-core\"]\n",
                ),
                ("tug-cli/Cargo.toml", &cli),
                ("tug-cli/src/lib.rs", ""),
                ("tug-core/Cargo.toml", &core),
                ("tug-core/src/lib.rs", ""),
            ],
        );
        let graph = graph_from_metadata(&rule_metadata(&root).unwrap()).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(
            paths(&reach_violations(&graph, &NEVER_REACH)),
            ["tug-cli -> tug-core"]
        );
    }

    #[test]
    fn lints_break_the_rule_when_a_member_manifest_does_not_inherit_the_workspace_lints() {
        let missing = manifest("made-up", "\n[dependencies]\nserde_json.workspace = true\n");
        let off = manifest("made-up", "\n[lints]\nworkspace = false\n");
        let own_table = manifest("made-up", "\n[lints.rust]\nunsafe_code = \"forbid\"\n");
        let under_a_dependency =
            manifest("made-up", "\n[dependencies.serde_json]\nworkspace = true\n");
        for manifest in [missing, off, own_table, under_a_dependency] {
            assert!(!inherits_workspace_lints(&manifest), "{manifest}");
        }
    }

    #[test]
    fn lints_break_the_rule_naming_the_member_manifest_of_a_made_up_workspace() {
        let inherits = manifest("inherits", "\n[lints]\nworkspace = true\n");
        let escapes = manifest("escapes", "");
        let root = made_up_workspace(
            "lints",
            &[
                (
                    "Cargo.toml",
                    "[workspace]\nresolver = \"3\"\nmembers = [\"inherits\", \"escapes\"]\n\n\
                     [workspace.lints.rust]\nunsafe_code = \"forbid\"\n",
                ),
                ("inherits/Cargo.toml", &inherits),
                ("inherits/src/lib.rs", ""),
                ("escapes/Cargo.toml", &escapes),
                ("escapes/src/lib.rs", ""),
            ],
        );
        let problems = lint_problems(&root, &rule_metadata(&root).unwrap()).unwrap();
        fs::remove_dir_all(&root).unwrap();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(problems[0].contains("escapes/Cargo.toml"), "{problems:?}");
    }

    #[test]
    fn lints_are_inherited_through_a_table_a_dotted_key_or_an_inline_table() {
        let table = manifest("made-up", "\n[lints]\nworkspace = true # every lint\n");
        let spaced = manifest("made-up", "\n[ lints ]\n  workspace=true\n");
        let dotted = format!("lints.workspace = true\n{}", manifest("made-up", ""));
        let inline = format!(
            "lints = {{ workspace = true }}\n{}",
            manifest("made-up", "")
        );
        for manifest in [table, spaced, dotted, inline] {
            assert!(inherits_workspace_lints(&manifest), "{manifest}");
        }
    }

    #[test]
    fn part_1_breaks_when_a_consumer_reaches_the_store_through_another_crate() {
        let graph = graph(&[
            ("tug-cli", "tug-client", Kind::Normal),
            ("tug-client", "some-helper", Kind::Normal),
            ("some-helper", "tug-store", Kind::Normal),
        ]);
        let found = reach_violations(&graph, &NEVER_REACH);
        assert_eq!(
            paths(&found),
            [
                "tug-cli -> tug-client -> some-helper -> tug-store",
                "tug-client -> some-helper -> tug-store"
            ]
        );
        assert!(
            found
                .iter()
                .all(|violation| violation.says == NEVER_REACH[0].says)
        );
    }

    #[test]
    fn protocol_breaks_when_depending_on_another_workspace_crate() {
        let graph = graph(&[
            ("tug-protocol", "tug-domain", Kind::Normal),
            ("tug-protocol", "tug-testkit", Kind::Dev),
        ]);
        let found = reach_violations(&graph, &NEVER_REACH);
        assert_eq!(
            paths(&found),
            ["tug-protocol -> tug-domain", "tug-protocol -> tug-testkit"]
        );
        assert!(
            found
                .iter()
                .all(|violation| violation.says == NEVER_REACH[2].says)
        );
    }

    #[test]
    fn part_1_breaks_when_a_consumer_depends_on_the_proxy_directly() {
        let graph = graph(&[("tug-tui", "tug-proxy", Kind::Normal)]);
        assert_eq!(
            paths(&reach_violations(&graph, &NEVER_REACH)),
            ["tug-tui -> tug-proxy"]
        );
    }

    #[test]
    fn part_1_lets_a_consumer_reach_the_core_through_dev_dependencies() {
        let graph = graph(&[
            ("tug-cli", "tug-testkit", Kind::Dev),
            ("tug-testkit", "tug-core", Kind::Normal),
            ("tug-client", "tug-store", Kind::Dev),
        ]);
        assert!(reach_violations(&graph, &NEVER_REACH).is_empty());
    }

    #[test]
    fn part_2_breaks_when_the_domain_reaches_an_async_runtime_through_another_crate() {
        let graph = graph(&[
            ("tug-domain", "some-crate", Kind::Normal),
            ("some-crate", "tokio", Kind::Normal),
        ]);
        let found = reach_violations(&graph, &NEVER_REACH);
        assert_eq!(paths(&found), ["tug-domain -> some-crate -> tokio"]);
        assert_eq!(found[0].says, NEVER_REACH[1].says);
    }

    #[test]
    fn part_2_breaks_when_the_domain_has_a_network_crate_as_a_dev_or_build_dependency() {
        let graph = graph(&[
            ("tug-domain", "reqwest", Kind::Dev),
            ("tug-domain", "rusqlite", Kind::Build),
        ]);
        assert_eq!(
            paths(&reach_violations(&graph, &NEVER_REACH)),
            ["tug-domain -> reqwest", "tug-domain -> rusqlite"]
        );
    }

    #[test]
    fn part_2_ignores_the_dev_dependencies_of_the_domain_s_dependencies() {
        let graph = graph(&[
            ("tug-domain", "some-crate", Kind::Normal),
            ("some-crate", "hyper", Kind::Dev),
        ]);
        assert!(reach_violations(&graph, &NEVER_REACH).is_empty());
    }

    #[test]
    fn crates_that_do_not_exist_yet_are_not_an_error() {
        let graph = graph(&[
            ("xtask", "serde_json", Kind::Normal),
            ("tug-tests", "tug-testkit", Kind::Normal),
        ]);
        assert!(reach_violations(&graph, &NEVER_REACH).is_empty());
    }

    #[test]
    fn part_3_breaks_when_a_provider_host_or_header_is_named_outside_the_allowed_folders() {
        let strings = provider_strings();
        for string in &strings {
            let contents = format!("let host = \"{string}\";");
            assert_eq!(
                provider_strings_in("crates/tug-core/src/lib.rs", contents.as_bytes(), &strings),
                [string.as_str()]
            );
        }
    }

    /// Verifies that a model ID literal in shipped non-provider code is
    /// flagged, while test files, `#[cfg(test)]` modules, comments, and the
    /// providers crate itself are allowed.
    #[test]
    fn part_3_finds_a_providers_fact_in_shipped_code_alone() {
        let facts = provider_facts();
        let model = format!("{}5\"", facts[0]);
        let shipped = format!("const SAMPLE: &str = {model};\n");
        assert_eq!(
            provider_facts_in("crates/tug-core/src/view.rs", &shipped, &facts),
            [facts[0].as_str()]
        );
        let tested =
            format!("fn a() {{}}\n#[cfg(test)]\nmod tests {{\n    const A: &str = {model};\n}}\n");
        let commented = format!("/// As in {model}.\nfn a() {{}}\n");
        let cases = [
            ("crates/tug-core/src/view.rs", tested.as_str()),
            ("crates/tug-core/src/view.rs", commented.as_str()),
            ("crates/tug-core/src/view/tests.rs", shipped.as_str()),
            ("crates/tug-core/tests/net.rs", shipped.as_str()),
            ("crates/tug-providers/src/model.rs", shipped.as_str()),
        ];
        for (path, contents) in cases {
            assert!(
                provider_facts_in(path, contents, &facts).is_empty(),
                "{path}"
            );
        }
    }

    /// Verifies that CLI credential directory names and plan names written as
    /// literals outside the providers crate are flagged.
    #[test]
    fn part_3_finds_claude_codes_folder_and_the_plans_words() {
        let facts = provider_facts();
        let lines = [
            "const CLAUDE_FOLDER: &str = \".claude\";",
            "if organization == Some(\"claude_max\") {",
            "} else if organization == Some(\"claude_pro\") {",
            "    Some(\"Claude Max\")",
            "let plan = word.filter(|plan| [\"Claude Max\", \"Claude Pro\"].contains(plan));",
        ];
        for line in lines {
            let shipped = format!("{line}\n");
            assert!(
                !provider_facts_in("crates/tug-cli/src/import.rs", &shipped, &facts).is_empty(),
                "{line}"
            );
        }
    }

    #[test]
    fn part_3_scans_shipped_code_after_cfg_test_blocks_and_catches_expanded_facts() {
        let facts = provider_facts();
        let after_tests = concat!(
            "fn ok() {}\n",
            "#[cfg(test)]\n",
            "mod custom_tests {\n",
            "    const BRACE: &str = \"} \\\"claude-opus-5\\\"\";\n",
            "    const RAW: &str = r#\"}\"claude-sonnet-5\"\"#;\n",
            "    fn inside() { let _ = '}'; }\n",
            "}\n",
            "fn leaked_after() -> &'static str { \"https://claude.ai/login\" }\n",
        );
        assert_eq!(
            provider_facts_in("crates/tug-core/src/leaked.rs", after_tests, &facts),
            ["claude.ai"]
        );

        let after_decl = "#[cfg(test)]\nmod tests;\nconst H: &str = \"X-API-Key\";\n";
        assert_eq!(
            provider_facts_in("crates/tug-proxy/src/leaked.rs", after_decl, &facts),
            ["\"x-api-key\""]
        );

        // Every expanded provider fact is caught in shipped code.
        for sample in [
            "const A: &str = \"https://claude.ai/x\";",
            "const B: &str = \"https://console.anthropic.com/oauth\";",
            "const C: &str = \"mcp-proxy.anthropic.com\";",
            "const D: &str = \"x-api-key\";",
            "const E: &str = \"anthropic-version\";",
            "const F: &str = \"anthropic-beta\";",
            "const G: &str = \"claude-haiku-4-5\";",
            "const H: &str = \"claude_team\";",
            "const I: &str = \"team_tier_1\";",
            "const J: &str = \"default_claude_max_5x\";",
        ] {
            assert!(
                !provider_facts_in("crates/tug-core/src/sample.rs", sample, &facts).is_empty(),
                "{sample}"
            );
        }

        // Comments (both `//` and `/* ... */`) and `#[cfg(test)]` items do not trip.
        let clean = concat!(
            "/* \"anthropic-beta\" and \"claude-haiku-4\" */\n",
            "// \"console.anthropic.com\"\n",
            "#[ cfg( test ) ]\n",
            "fn helper<'a>() -> &'a str { \"mcp-proxy.anthropic.com\" }\n",
            "pub fn live() {}\n",
        );
        assert!(provider_facts_in("crates/tug-core/src/clean.rs", clean, &facts).is_empty());
    }

    #[test]
    fn part_3_ignores_case_as_http_does() {
        let strings = provider_strings();
        let contents = strings[3].to_ascii_uppercase();
        assert_eq!(
            provider_strings_in("README.md", contents.as_bytes(), &strings),
            [strings[3].as_str()]
        );
    }

    #[test]
    fn part_3_allows_provider_strings_in_the_providers_crate_the_test_kit_and_the_other_folders() {
        let strings = provider_strings();
        let contents = strings.join("\n");
        for folder in PROVIDER_FOLDERS {
            let path = format!("{folder}src/lib.rs");
            assert_eq!(
                provider_strings_in(&path, contents.as_bytes(), &strings),
                Vec::<&str>::new(),
                "{path}"
            );
        }
        assert_eq!(
            provider_strings_in(
                "crates/tug-providers-extra/src/lib.rs",
                contents.as_bytes(),
                &strings
            )
            .len(),
            strings.len()
        );
    }

    #[test]
    fn part_3_does_not_flag_this_file_for_its_own_search_strings() {
        let strings = provider_strings();
        assert_eq!(
            provider_strings_in("xtask/src/rule.rs", include_bytes!("rule.rs"), &strings),
            Vec::<&str>::new()
        );
    }

    #[test]
    fn the_graph_is_read_from_cargo_metadata_with_each_kind_of_dependency() {
        let metadata = serde_json::json!({
            "packages": [
                { "id": "cli 0.0.0", "name": "tug-cli" },
                { "id": "core 0.0.0", "name": "tug-core" },
                { "id": "kit 0.0.0", "name": "tug-testkit" },
                { "id": "cc 1.0.0", "name": "cc" },
            ],
            "resolve": { "nodes": [
                { "id": "cli 0.0.0", "deps": [
                    { "pkg": "kit 0.0.0", "dep_kinds": [{ "kind": "dev", "target": null }] },
                    { "pkg": "cc 1.0.0", "dep_kinds": [{ "kind": "build", "target": null }] },
                ] },
                { "id": "kit 0.0.0", "deps": [
                    { "pkg": "core 0.0.0", "dep_kinds": [{ "kind": null, "target": null }] },
                ] },
                { "id": "core 0.0.0", "deps": [] },
                { "id": "cc 1.0.0", "deps": [] },
            ] },
        });
        let graph = graph_from_metadata(&metadata).unwrap();
        assert_eq!(
            graph.deps("cli 0.0.0"),
            [
                Edge {
                    to: "kit 0.0.0".to_owned(),
                    kind: Kind::Dev
                },
                Edge {
                    to: "cc 1.0.0".to_owned(),
                    kind: Kind::Build
                },
            ]
        );
        assert_eq!(
            graph.deps("kit 0.0.0"),
            [Edge {
                to: "core 0.0.0".to_owned(),
                kind: Kind::Normal
            }]
        );
        // The consumer reaches the core only through its dev-dependency on the test kit.
        assert!(reach_violations(&graph, &NEVER_REACH).is_empty());
    }
}
