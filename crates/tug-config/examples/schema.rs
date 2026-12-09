//! Prints the JSON Schema for `config.toml` to standard output. Run by
//! `cargo xtask schema` to write `schemas/config.schema.json`.

fn main() {
    print!("{}", tug_config::json_schema());
}
