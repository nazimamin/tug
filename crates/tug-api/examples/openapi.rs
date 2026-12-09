//! Prints the OpenAPI 3.1 JSON schema for the `/v1/*` control API.
//!
//! Used by `cargo xtask openapi` to regenerate `schemas/openapi.json` and by
//! `cargo xtask ci` to verify that the committed schema matches the code.

fn main() {
    print!("{}", tug_api::openapi());
}
