//! Committed generated-file writers and freshness checks (`cargo xtask openapi`
//! and `cargo xtask schema`).
//!
//! Each target runs a workspace crate example so `xtask` does not link API or
//! config crates directly, writes the output under `schemas/`, and verifies in
//! `cargo xtask ci` that the committed file matches byte for byte.

use std::fs;
use std::path::Path;

use crate::cmd;
use crate::error::Error;

/// One committed generated file produced by a workspace crate example.
#[derive(Debug, Clone, Copy)]
pub struct Target {
    name: &'static str,
    file: &'static str,
    package: &'static str,
    example: &'static str,
}

/// OpenAPI schema (`schemas/openapi.json`, written by `cargo xtask openapi`).
pub const OPENAPI: Target = Target {
    name: "openapi",
    file: "schemas/openapi.json",
    package: "tug-api",
    example: "openapi",
};

/// Config JSON Schema (`schemas/config.schema.json`, written by `cargo xtask schema`).
pub const SCHEMA: Target = Target {
    name: "schema",
    file: "schemas/config.schema.json",
    package: "tug-config",
    example: "schema",
};

impl Target {
    /// Regenerates this target's committed file under `root`.
    pub fn write(self, root: &Path) -> Result<(), Error> {
        let generated = self.generate(root)?;
        let path = root.join(self.file);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder).map_err(Error::io(folder))?;
        }
        fs::write(&path, &generated).map_err(Error::io(&path))?;
        println!(
            "{}: wrote {}, {} bytes",
            self.name,
            self.file,
            generated.len()
        );
        Ok(())
    }

    /// Checks that the committed file under `root` matches generated output
    /// byte for byte.
    pub fn check(self, root: &Path) -> Result<(), Error> {
        let generated = self.generate(root)?;
        let committed = fs::read(root.join(self.file)).ok();
        self.verify_matches(committed.as_deref(), &generated)
    }

    fn generate(self, root: &Path) -> Result<Vec<u8>, Error> {
        cmd::stdout(cmd::cargo(root).args([
            "run",
            "--quiet",
            "--package",
            self.package,
            "--example",
            self.example,
        ]))
    }

    fn verify_matches(self, committed: Option<&[u8]>, generated: &[u8]) -> Result<(), Error> {
        if committed == Some(generated) {
            return Ok(());
        }
        Err(Error::Failed(format!(
            "{} is not what the code describes; run `cargo xtask {}` and commit the file",
            self.file, self.name
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_target_passes_only_when_committed_matches_byte_for_byte() {
        let cases: [(Target, &[u8], &[u8], &str); 2] = [
            (
                OPENAPI,
                b"{\n  \"openapi\": \"3.1.0\"\n}\n",
                b"{\n  \"openapi\": \"3.0.0\"\n}\n",
                "`cargo xtask openapi`",
            ),
            (
                SCHEMA,
                b"{\n  \"title\": \"Tug Configuration\"\n}\n",
                b"{\n  \"title\": \"Other\"\n}\n",
                "`cargo xtask schema`",
            ),
        ];
        for (target, described, different, expected_cmd) in cases {
            assert!(target.verify_matches(Some(described), described).is_ok());
            let trimmed = &described[..described.len() - 1];
            for committed in [None, Some(&b""[..]), Some(trimmed), Some(different)] {
                let error = target
                    .verify_matches(committed, described)
                    .unwrap_err()
                    .to_string();
                assert!(!error.contains('\n'), "{error}");
                assert!(error.contains(target.file), "{error}");
                assert!(error.contains(expected_cmd), "{error}");
            }
        }
    }
}
