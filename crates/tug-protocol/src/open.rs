//! Helper macro for open wire enums.
//!
//! Every enum returned in a response or event is open so an older reader can
//! decode values added by a newer server as `Unknown` instead of failing the
//! whole payload. Request-only enums stay closed so the server rejects
//! unrecognized operations.
//!
//! `open_enum!` defines each variant's wire string in one place and uses it for
//! serde serialization, [`as_str`](crate::Family::as_str), and (when the
//! `openapi` feature is enabled) an `anyOf` OpenAPI schema combining the known
//! enum strings with an open string branch.

/// Declares an open string-backed enum with a trailing `Unknown` catch-all
/// variant that serializes as `"unknown"`.
macro_rules! open_enum {
    (
        $(#[doc = $doc:expr])*
        pub enum $name:ident {
            $( $(#[doc = $case_doc:expr])* $case:ident = $word:literal, )+
        }
        $(#[doc = $unknown_doc:expr])*
        Unknown
    ) => {
        $(#[doc = $doc])*
        #[derive(
            Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize,
            serde::Deserialize,
        )]
        #[non_exhaustive]
        pub enum $name {
            $( $(#[doc = $case_doc])* #[serde(rename = $word)] $case, )+
            $(#[doc = $unknown_doc])*
            #[serde(other, rename = "unknown")]
            Unknown,
        }

        impl $name {
            /// All variants known to this version of the protocol, excluding
            /// `Unknown`.
            pub const KNOWN: &'static [$name] = &[$($name::$case),+];

            /// Returns the canonical wire string for this variant, or
            /// `"unknown"` for `Unknown`.
            #[must_use]
            pub fn as_str(self) -> &'static str {
                match self {
                    $($name::$case => $word,)+
                    $name::Unknown => "unknown",
                }
            }
        }

        #[cfg(feature = "openapi")]
        impl utoipa::PartialSchema for $name {
            fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
                $crate::open::schema(concat!($($doc, "\n"),*), &[$($word),+])
            }
        }

        #[cfg(feature = "openapi")]
        impl utoipa::ToSchema for $name {
            fn name() -> std::borrow::Cow<'static, str> {
                std::borrow::Cow::Borrowed(stringify!($name))
            }
        }
    };
}

pub(crate) use open_enum;

/// Builds an OpenAPI `anyOf` schema for an open enum from its known wire
/// values and doc description.
#[cfg(feature = "openapi")]
pub(crate) fn schema(
    doc: &str,
    known: &[&str],
) -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
    use utoipa::openapi::schema::{AnyOfBuilder, ObjectBuilder, Type};

    // Strip the single leading space that rustc leaves on each `///` line.
    let description = doc
        .lines()
        .map(|line| line.strip_prefix(' ').unwrap_or(line))
        .collect::<Vec<_>>()
        .join("\n");
    let closed = ObjectBuilder::new()
        .schema_type(Type::String)
        .enum_values(Some(known.iter().copied()));
    let other = ObjectBuilder::new()
        .schema_type(Type::String)
        .description(Some("Any unrecognized value added by a newer server."));
    AnyOfBuilder::new()
        .item(closed)
        .item(other)
        .description(Some(description.trim_end()))
        .into()
}
