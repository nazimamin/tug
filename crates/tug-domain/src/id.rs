//! Validated identifiers and sanitized external text types.
//!
//! External strings are validated or sanitized at construction so downstream
//! domain logic can rely on their invariants without re-checking.
//!
//! Length limits are measured in UTF-16 code units so bounds match browser and
//! JSON clients. For ASCII identifiers, that equals the character count.

use std::fmt;
use std::str::Chars;
use std::sync::Arc;

use crate::error::Error;

/// Longest account name, in UTF-16 code units, once trimmed.
const NAME_MAX: usize = 128;
/// Longest session ID.
const SESSION_ID_MAX: usize = 128;
/// The characters of a conversation digest.
const DIGEST_LEN: usize = 22;
/// Longest message ID.
const MESSAGE_ID_MAX: usize = 128;
/// Longest model ID once cleaned.
const MODEL_ID_MAX: usize = 128;
/// Longest provider message once cleaned.
const TEXT_MAX: usize = 200;
/// Longest link.
const LINK_MAX: usize = 2048;
/// Longest rule ID, rule name, profile name, or model pattern.
const RULE_TEXT_MAX: usize = 128;

/// The escape character that starts a terminal's control sequence.
const ESC: char = '\u{1b}';

/// Inclusive code point ranges for Unicode categories `Cf` (format) and `Co`
/// (private use) from Unicode 16.0.
///
/// Combined with [`char::is_control`] (`Cc`) and Unicode noncharacters, these
/// cover the printable-safety checks without pulling in full unassigned (`Cn`)
/// character tables.
const FORMAT_AND_PRIVATE_USE: [(u32, u32); 24] = [
    (0x00AD, 0x00AD),
    (0x0600, 0x0605),
    (0x061C, 0x061C),
    (0x06DD, 0x06DD),
    (0x070F, 0x070F),
    (0x0890, 0x0891),
    (0x08E2, 0x08E2),
    (0x180E, 0x180E),
    (0x200B, 0x200F),
    (0x202A, 0x202E),
    (0x2060, 0x2064),
    (0x2066, 0x206F),
    (0xFEFF, 0xFEFF),
    (0xFFF9, 0xFFFB),
    (0x110BD, 0x110BD),
    (0x110CD, 0x110CD),
    (0x13430, 0x1343F),
    (0x1BCA0, 0x1BCA3),
    (0x1D173, 0x1D17A),
    (0xE0001, 0xE0001),
    (0xE0020, 0xE007F),
    (0xE000, 0xF8FF),
    (0xF0000, 0xFFFFD),
    (0x100000, 0x10FFFD),
];

/// An account's identity in the pool. The core mints it and never reuses one,
/// so it stays the same when other accounts are added or removed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AccountId(u64);

impl From<u64> for AccountId {
    fn from(id: u64) -> AccountId {
        AccountId(id)
    }
}

impl From<AccountId> for u64 {
    fn from(id: AccountId) -> u64 {
        id.0
    }
}

impl fmt::Display for AccountId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A launch's identity. The core mints it and never reuses one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct LaunchId(u64);

impl From<u64> for LaunchId {
    fn from(id: u64) -> LaunchId {
        LaunchId(id)
    }
}

impl From<LaunchId> for u64 {
    fn from(id: LaunchId) -> u64 {
        id.0
    }
}

impl fmt::Display for LaunchId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// A rule's stable identity across memory, SQLite, and the control API:
/// 1 to 128 ASCII letters, digits, dots, underscores, hyphens, or colons.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleId(Box<str>);

impl RuleId {
    /// The ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for RuleId {
    type Error = Error;

    fn try_from(raw: &str) -> Result<RuleId, Error> {
        let shaped = raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'));
        if !shaped || raw.is_empty() || raw.len() > RULE_TEXT_MAX {
            return Err(Error::InvalidRuleId);
        }
        Ok(RuleId(raw.into()))
    }
}

impl fmt::Display for RuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A standing rule's display name: 1 to 128 characters once trimmed, with no
/// character the text cleaner would change.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RuleName(Box<str>);

impl RuleName {
    /// The rule name `raw`, trimmed.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidRuleName`] when `raw` is empty, longer than 128
    /// characters once trimmed, or holds a control, format, private-use, or
    /// bidi character or a run of white space.
    pub fn new(raw: &str) -> Result<RuleName, Error> {
        if raw.chars().any(char::is_control) {
            return Err(Error::InvalidRuleName);
        }
        let trimmed = raw.trim();
        if trimmed.is_empty() || utf16_len(trimmed) > RULE_TEXT_MAX || clean(trimmed) != trimmed {
            return Err(Error::InvalidRuleName);
        }
        Ok(RuleName(trimmed.into()))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RuleName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A named profile from `[profiles.<name>]` in `config.toml`: 1 to 128 ASCII
/// letters, digits, dots, underscores, or hyphens.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProfileName(Box<str>);

impl ProfileName {
    /// The profile name `raw`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidProfileName`] when `raw` is empty, longer than 128
    /// characters, or holds a character outside ASCII letters, digits, dots,
    /// underscores, and hyphens.
    pub fn new(raw: &str) -> Result<ProfileName, Error> {
        let shaped = raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !shaped || raw.is_empty() || raw.len() > RULE_TEXT_MAX {
            return Err(Error::InvalidProfileName);
        }
        Ok(ProfileName(raw.into()))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<&str> for ProfileName {
    type Error = Error;

    fn try_from(raw: &str) -> Result<ProfileName, Error> {
        ProfileName::new(raw)
    }
}

impl fmt::Display for ProfileName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated display name for an account.
///
/// An account name is 1 to 128 UTF-16 code units once trimmed, contains no
/// characters that text sanitization would alter, and is not made of ASCII
/// digits alone.
///
/// Because an unnamed OAuth account may default to its email address, [`fmt::Debug`]
/// prints `[redacted]` and debug output on container types identifies accounts
/// by [`AccountId`] only. [`fmt::Display`] prints the name verbatim.
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct AccountName(Box<str>);

impl fmt::Debug for AccountName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccountName([redacted])")
    }
}

impl AccountName {
    /// Validates and trims a new account name.
    ///
    /// Rejects control, format, private-use, and bidi characters, collapsed
    /// whitespace runs, empty or overly long names, and all-digit names (which
    /// would be ambiguous with numeric [`AccountId`] values).
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidName`] when `raw` violates any of the rules above.
    pub fn new(raw: &str) -> Result<AccountName, Error> {
        let name = AccountName::on_file(raw)?;
        let digits = name.0.bytes().all(|byte| byte.is_ascii_digit());
        if digits || clean(&name.0) != *name.0 {
            return Err(Error::InvalidName);
        }
        Ok(name)
    }

    /// Validates an existing account name loaded from config or persistence.
    ///
    /// Applies the relaxed compatibility rules (no control characters and 1 to
    /// 128 UTF-16 code units once trimmed) so previously saved names continue
    /// to load.
    ///
    /// # Errors
    ///
    /// Returns [`Error::InvalidName`] when `raw` holds a control character, or
    /// is empty or longer than 128 UTF-16 code units once trimmed.
    pub fn on_file(raw: &str) -> Result<AccountName, Error> {
        if raw.chars().any(char::is_control) {
            return Err(Error::InvalidName);
        }
        let name = raw.trim();
        if name.is_empty() || utf16_len(name) > NAME_MAX {
            return Err(Error::InvalidName);
        }
        Ok(AccountName(name.into()))
    }

    /// The name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for AccountName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A client's session ID, as Claude Code and the Codex CLI send it with
/// each request. The providers crate reads it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionId(Box<str>);

impl SessionId {
    /// The ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Accepts 1 to 128 ASCII letters, digits, dots, underscores, or hyphens.
///
/// This allows non-UUID client identifiers while keeping session keys safe to
/// store, index, and print.
impl TryFrom<&str> for SessionId {
    type Error = Error;

    fn try_from(raw: &str) -> Result<SessionId, Error> {
        let shaped = raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
        if !shaped || raw.is_empty() || raw.len() > SESSION_ID_MAX {
            return Err(Error::InvalidSessionId);
        }
        Ok(SessionId(raw.into()))
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The 22 base64url characters that name a conversation within a session: the
/// start of the SHA-256 of its first message. The providers crate computes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConversationDigest([u8; DIGEST_LEN]);

impl ConversationDigest {
    /// The digest's characters, as ASCII bytes.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8; DIGEST_LEN] {
        &self.0
    }
}

/// Accepts exactly 22 characters of the base64url alphabet.
impl TryFrom<&str> for ConversationDigest {
    type Error = Error;

    fn try_from(raw: &str) -> Result<ConversationDigest, Error> {
        let bytes: [u8; DIGEST_LEN] = raw
            .as_bytes()
            .try_into()
            .map_err(|_| Error::InvalidDigest)?;
        if !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(Error::InvalidDigest);
        }
        Ok(ConversationDigest(bytes))
    }
}

impl fmt::Display for ConversationDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0
            .iter()
            .try_for_each(|&b| fmt::Write::write_char(f, char::from(b)))
    }
}

/// The key a conversation is filed under: the session, narrowed by the digest
/// of its first message when the request had one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConversationKey {
    session: SessionId,
    digest: Option<ConversationDigest>,
}

impl ConversationKey {
    /// The key of the conversation `digest` names in `session`, or of the
    /// session alone with no digest.
    #[must_use]
    pub fn new(session: SessionId, digest: Option<ConversationDigest>) -> ConversationKey {
        ConversationKey { session, digest }
    }

    /// The session.
    #[must_use]
    pub fn session(&self) -> &SessionId {
        &self.session
    }

    /// The digest of the conversation's first message, when it had one.
    #[must_use]
    pub fn digest(&self) -> Option<ConversationDigest> {
        self.digest
    }
}

impl fmt::Display for ConversationKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.digest {
            Some(digest) => write!(f, "{}:{digest}", self.session),
            None => f.write_str(self.session.as_str()),
        }
    }
}

/// The ID of a message a reply produced, which a message-thread `continue`
/// names later.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MessageId(Box<str>);

impl MessageId {
    /// The ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Accepts 1 to 128 UTF-16 code units, matching the bounded length of upstream
/// message identifiers.
impl TryFrom<&str> for MessageId {
    type Error = Error;

    fn try_from(raw: &str) -> Result<MessageId, Error> {
        if raw.is_empty() || utf16_len(raw) > MESSAGE_ID_MAX {
            return Err(Error::InvalidMessageId);
        }
        Ok(MessageId(raw.into()))
    }
}

impl fmt::Display for MessageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A model's ID as a request named it, cleaned and cut to 128 characters.
/// The domain never looks inside it: the providers crate maps it to a
/// [`Family`](crate::Family), and two IDs are only ever compared whole. Its
/// text is shared, so a copy kept in an event or a record allocates nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ModelId(Arc<str>);

impl ModelId {
    /// The ID `raw` names, cleaned as [`Text::new`] cleans text and cut to
    /// 128 characters, or `None` when nothing is left of it.
    #[must_use]
    pub fn new(raw: &str) -> Option<ModelId> {
        let id = cut(clean(raw), MODEL_ID_MAX);
        (!id.is_empty()).then(|| ModelId(id.into()))
    }

    /// The ID.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Sanitized provider message text (such as a refusal detail), safe to log and
/// truncated to 200 UTF-16 code units.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Text(Box<str>);

impl Text {
    /// Sanitizes `raw` for safe terminal and log output, returning `None` if
    /// nothing remains after cleaning.
    ///
    /// Strips ANSI CSI escape sequences, replaces control, format, private-use,
    /// and noncharacter code points with spaces, collapses whitespace runs to a
    /// single space, trims leading and trailing spaces, and truncates to 200
    /// UTF-16 code units.
    #[must_use]
    pub fn new(raw: &str) -> Option<Text> {
        let text = cut(clean(raw), TEXT_MAX);
        (!text.is_empty()).then(|| Text(text.into()))
    }

    /// The text.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A sentence of the crate's own, which is safe to print as written and
    /// shorter than the cut.
    pub(crate) fn ours(text: &'static str) -> Text {
        Text(text.into())
    }
}

impl fmt::Display for Text {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An `https` address a provider gave, such as where to verify an account. The
/// providers crate checks that it is on the provider's own host. The domain
/// checks that it is safe to print.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Link(Box<str>);

impl Link {
    /// The link `raw`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidLink`] when `raw` does not start with `https://` and
    /// a host, is longer than 2,048 characters, or holds white space or a
    /// control or format character.
    pub fn new(raw: &str) -> Result<Link, Error> {
        let printable = !raw.chars().any(|c| c.is_whitespace() || is_other(c));
        let has_host = raw
            .strip_prefix("https://")
            .is_some_and(|rest| !rest.is_empty());
        if !printable || !has_host || utf16_len(raw) > LINK_MAX {
            return Err(Error::InvalidLink);
        }
        Ok(Link(raw.into()))
    }

    /// The address.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strips CSI escape sequences and unsafe Unicode characters, collapses
/// whitespace runs to single spaces, and trims leading and trailing spaces.
pub(crate) fn clean(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut gap = false;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        let blank = if c == ESC {
            skip_csi(&mut chars);
            true
        } else {
            c.is_whitespace() || is_other(c)
        };
        if blank {
            gap = true;
            continue;
        }
        if gap && !out.is_empty() {
            out.push(' ');
        }
        gap = false;
        out.push(c);
    }
    out
}

/// Consumes, after an ESC, the rest of a CSI sequence `\x1b\[[0-?]*[ -/]*[@-~]`
/// when the characters that follow form one. When they do not it consumes
/// nothing, and the ESC alone was the control character.
fn skip_csi(chars: &mut Chars<'_>) {
    let mut ahead = chars.clone();
    if ahead.next() != Some('[') {
        return;
    }
    let mut next = ahead.next();
    while next.is_some_and(|c| ('\u{30}'..='\u{3f}').contains(&c)) {
        next = ahead.next();
    }
    while next.is_some_and(|c| ('\u{20}'..='\u{2f}').contains(&c)) {
        next = ahead.next();
    }
    if next.is_some_and(|c| ('\u{40}'..='\u{7e}').contains(&c)) {
        *chars = ahead;
    }
}

/// Whether `c` is in Unicode's "other" class as far as this crate knows it:
/// a control, format or private-use character, or a noncharacter.
pub(crate) fn is_other(c: char) -> bool {
    let code = u32::from(c);
    let noncharacter = (0xFDD0..=0xFDEF).contains(&code) || code & 0xFFFE == 0xFFFE;
    c.is_control()
        || noncharacter
        || FORMAT_AND_PRIVATE_USE
            .iter()
            .any(|&(low, high)| (low..=high).contains(&code))
}

/// Truncates `text` to at most `max` UTF-16 code units without splitting a
/// Unicode scalar value.
fn cut(mut text: String, max: usize) -> String {
    let mut units = 0;
    let end = text.char_indices().find_map(|(index, c)| {
        units += c.len_utf16();
        (units > max).then_some(index)
    });
    if let Some(end) = end {
        text.truncate(end);
        let trimmed = text.trim_end().len();
        text.truncate(trimmed);
    }
    text
}

/// Returns the length of `text` in UTF-16 code units.
pub(crate) fn utf16_len(text: &str) -> usize {
    text.chars().map(char::len_utf16).sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Lcg(u64);

    impl Lcg {
        fn next(&mut self) -> u64 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            self.0
        }

        fn below(&mut self, bound: usize) -> usize {
            usize::try_from(self.next() % u64::try_from(bound).unwrap()).unwrap()
        }
    }

    fn adversarial_string(rng: &mut Lcg, max_tokens: usize) -> String {
        const PIECES: &[&str] = &[
            "a",
            "word",
            " ",
            "  ",
            "\t",
            "\n",
            "\r\n",
            "\u{3000}",
            "\u{0}",
            "\u{7}",
            "\u{1b}",
            "\u{1b}[31m",
            "\u{1b}[?25l",
            "\u{1b}[broken",
            "\u{85}",
            "\u{200b}",
            "\u{202e}",
            "\u{2066}",
            "\u{feff}",
            "\u{e000}",
            "\u{fdd0}",
            "\u{fffe}",
            "東京",
            "\u{1f600}",
        ];
        let count = rng.below(max_tokens);
        let mut out = String::new();
        for _ in 0..count {
            out.push_str(PIECES[rng.below(PIECES.len())]);
        }
        out
    }

    fn assert_domain_text_invariants(raw: &str, clean: &Text) {
        let s = clean.as_str();
        assert!(!s.is_empty(), "empty Text from {raw:?}");
        assert!(utf16_len(s) <= TEXT_MAX, "UTF-16 bound broken for {raw:?}");
        assert!(!s.chars().any(is_other), "disallowed char in {s:?}");
        assert!(!s.contains(ESC), "ESC survived in {s:?}");
        assert!(s.trim() == s && !s.contains("  "), "unnormalized {s:?}");
        assert!(s.chars().all(|c| !c.is_whitespace() || c == ' '));
        assert_eq!(Text::new(s).as_ref(), Some(clean));
    }

    #[test]
    fn domain_text_sanitizer_invariants_and_idempotence_hold_under_fuzzing() {
        let mut rng = Lcg(0xd1b5_4a32_d192_ed03);
        let mut saw_some = 0_usize;
        let mut saw_none = 0_usize;
        for i in 0..3_000 {
            let max_tokens = if i % 20 == 0 { 260 } else { 32 };
            let raw = adversarial_string(&mut rng, max_tokens);
            match Text::new(&raw) {
                None => saw_none += 1,
                Some(clean) => {
                    saw_some += 1;
                    assert_domain_text_invariants(&raw, &clean);
                }
            }
        }
        assert!(saw_some > 2_000 && saw_none > 20);
    }
}
