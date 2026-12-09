//! The text cleaner exists twice: `tug_protocol::Text`, which a consumer reads
//! a reply's strings into, and `tug_domain::Text`, which the server makes text
//! from outside safe with where it enters. The protocol may depend on no crate
//! of ours, so the copy is the price of that rule. This crate sees both, and
//! holds them equal on one list of hostile strings, with every type of the
//! domain that takes text from outside.

use tug_domain::{AccountName, Link, ModelId, SessionId};

/// Strings a terminal would act on, or that a screen would show other than
/// they are, each short enough that no cut applies.
const HOSTILE: [&str; 26] = [
    "plain",
    "  two\n\nlines \t",
    "red\u{1b}[31mtext\u{1b}[0m",
    "\u{1b}]0;title\u{7}bell",
    "\u{1b}",
    "\u{1b}[",
    "c1\u{9b}31mcsi",
    "nel\u{85}line",
    "del\u{7f}ete",
    "bidi\u{202e}reversed\u{2066}isolate\u{2069}",
    "mark\u{200e}\u{200f}\u{61c}",
    "zero\u{200b}width\u{2060}joiner\u{feff}",
    "soft\u{ad}hyphen",
    "private\u{e000}use\u{f8ff}",
    "plane\u{f0000}fifteen",
    "non\u{fffe}character\u{fdd0}",
    "tag\u{e0001}\u{e0041}",
    "music\u{1d173}",
    "line\u{2028}paragraph\u{2029}",
    "nbsp\u{a0}space",
    "emoji \u{1f600} and na\u{ef}ve and e\u{301}",
    "\u{3000}ideographic\u{3000}",
    "",
    " ",
    "rtl\u{202e}evil",
    "ada@example.com",
];

/// `raw` as the domain cleans it, `""` when nothing is left.
fn domain(raw: &str) -> String {
    tug_domain::Text::new(raw).map_or_else(String::new, |text| text.as_str().to_owned())
}

/// `raw` as the protocol cleans it.
fn protocol(raw: &str) -> String {
    tug_protocol::Text::new(raw).as_str().to_owned()
}

#[test]
fn the_protocols_cleaner_and_the_domains_clean_alike() {
    for raw in HOSTILE {
        assert_eq!(protocol(raw), domain(raw), "{raw:?}");
        // A model's ID is cleaned as text is.
        let model = ModelId::new(raw).map_or_else(String::new, |id| id.as_str().to_owned());
        assert_eq!(model, domain(raw), "{raw:?}");
    }
    // Each character the protocol says a text never holds is one the
    // domain's cleaner takes out, and each other one it keeps.
    for raw in HOSTILE {
        for c in raw.chars().filter(|c| !c.is_whitespace() && *c != '\u{1b}') {
            let alone = format!("a{c}b");
            let kept = domain(&alone) == alone;
            assert_eq!(!kept, tug_protocol::Text::removes(c), "{c:?}");
        }
    }
}

/// What a type that refuses text, rather than cleaning it, accepts is text
/// that prints as it is: the cleaner leaves it unchanged.
#[test]
fn a_link_and_a_session_id_take_only_what_prints_as_it_is() {
    for raw in HOSTILE {
        let link = format!("https://example.com/{raw}");
        if let Ok(link) = Link::new(&link) {
            assert_eq!(protocol(link.as_str()), link.as_str(), "{raw:?}");
        }
        if let Ok(session) = SessionId::try_from(raw) {
            assert_eq!(protocol(session.as_str()), session.as_str(), "{raw:?}");
        }
    }
}

/// An account's name may hold nothing that the cleaner would change, or the
/// screen shows a name no command takes, and two names can look the same.
#[test]
fn an_accounts_name_takes_only_what_prints_as_it_is() {
    for raw in HOSTILE {
        if let Ok(name) = AccountName::new(raw) {
            assert_eq!(protocol(name.as_str()), name.as_str(), "{raw:?}");
        }
    }
}
