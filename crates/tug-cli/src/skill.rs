//! `tug skill [--install|--uninstall] [--codex|--all|--dir <DIR>] [--force]`:
//! prints, installs, or removes the embedded `/switch` agent skill
//! (`skills/switch/SKILL.md`).

use std::fs;
use std::path::{Path, PathBuf};

use tug_protocol::Text;

use crate::cli::SkillArgs;
use crate::execute::Context;
use crate::exit::{Error, Exit};
use crate::fs_edit;
use crate::out::Line;
use crate::server;

const SWITCH_SKILL: &str = include_str!("../../../skills/switch/SKILL.md");
const SKILL_DIR_NAME: &str = "switch";
const SKILL_FILE_NAME: &str = "SKILL.md";

/// Failures specific to `tug skill --install` / `--uninstall`.
#[derive(Debug)]
pub(crate) enum Failure {
    /// Neither the client config variable nor `HOME` is set.
    NoHome,
    /// Target path is a symlink or has modified content and `--force` was not passed.
    Conflict { path: Text, why: &'static str },
    /// Reading, writing, or removing the skill file failed.
    Io { path: Text, why: Text },
}

impl From<Failure> for Error {
    fn from(failure: Failure) -> Error {
        Error::Skill(failure)
    }
}

impl Failure {
    pub(crate) fn exit(&self) -> Exit {
        match self {
            Failure::Conflict { .. } => Exit::CONFLICT,
            Failure::NoHome | Failure::Io { .. } => Exit::FAILURE,
        }
    }

    pub(crate) fn lines(&self) -> Vec<Line> {
        match self {
            Failure::NoHome => vec![Line::of("tug: HOME is not set")],
            Failure::Conflict { path, why } => vec![
                Line::of("tug: refusing to modify \"")
                    .text(path)
                    .word("\": ")
                    .word(why)
                    .word(" (pass --force to replace)"),
            ],
            Failure::Io { path, why } => vec![
                Line::of("tug: cannot update \"")
                    .text(path)
                    .word("\": ")
                    .text(why),
            ],
        }
    }
}

/// Runs `tug skill`.
pub(crate) fn run(args: &SkillArgs, context: &mut Context) -> Result<Exit, Error> {
    if !args.install && !args.uninstall {
        context.write_raw(SWITCH_SKILL.as_bytes());
        return Ok(Exit::SUCCESS);
    }
    let targets = target_roots(args, context)?;
    for root in targets {
        if args.install {
            install_one(&root, args.force, context)?;
        } else {
            uninstall_one(&root, args.force, context)?;
        }
    }
    Ok(Exit::SUCCESS)
}

fn target_roots(args: &SkillArgs, context: &Context) -> Result<Vec<PathBuf>, Error> {
    if let Some(dir) = &args.dir {
        return Ok(vec![dir.clone()]);
    }
    let mut roots = Vec::with_capacity(2);
    if !args.codex {
        let base = fs_edit::claude_config_dir(context).ok_or(Failure::NoHome)?;
        roots.push(base.join("skills"));
    }
    if args.codex || args.all {
        let base = fs_edit::codex_config_dir(context).ok_or(Failure::NoHome)?;
        roots.push(base.join("skills"));
    }
    Ok(roots)
}

fn install_one(skills_root: &Path, force: bool, context: &mut Context) -> Result<(), Error> {
    let switch_dir = skills_root.join(SKILL_DIR_NAME);
    let skill_file = switch_dir.join(SKILL_FILE_NAME);
    handle_existing_dir_symlink(&switch_dir, force)?;
    if handle_existing_file(&skill_file, force, context)? {
        return Ok(());
    }
    fs_edit::write_file_atomic(&skill_file, SWITCH_SKILL.as_bytes(), "skill")
        .map_err(|err| io_err(&skill_file, err))?;
    context.print(&Line::of("Installed /switch skill at ").text(&server::shown_path(&skill_file)));
    Ok(())
}

fn handle_existing_dir_symlink(switch_dir: &Path, force: bool) -> Result<(), Error> {
    let Ok(meta) = fs::symlink_metadata(switch_dir) else {
        return Ok(());
    };
    if !meta.file_type().is_symlink() {
        return Ok(());
    }
    if !force {
        return Err(Failure::Conflict {
            path: server::shown_path(switch_dir),
            why: "target is a symlink",
        }
        .into());
    }
    fs::remove_file(switch_dir).map_err(|err| io_err(switch_dir, err))
}

/// Returns `Ok(true)` when `skill_file` already holds identical embedded bytes.
fn handle_existing_file(
    skill_file: &Path,
    force: bool,
    context: &mut Context,
) -> Result<bool, Error> {
    let Ok(meta) = fs::symlink_metadata(skill_file) else {
        return Ok(false);
    };
    if meta.file_type().is_symlink() {
        if !force {
            return Err(Failure::Conflict {
                path: server::shown_path(skill_file),
                why: "target is a symlink",
            }
            .into());
        }
        fs::remove_file(skill_file).map_err(|err| io_err(skill_file, err))?;
        return Ok(false);
    }
    let existing = fs::read_to_string(skill_file).map_err(|err| io_err(skill_file, err))?;
    if existing == SWITCH_SKILL {
        context.print(
            &Line::of("/switch skill already installed at ").text(&server::shown_path(skill_file)),
        );
        return Ok(true);
    }
    if !force {
        return Err(Failure::Conflict {
            path: server::shown_path(skill_file),
            why: "existing file differs from embedded skill",
        }
        .into());
    }
    Ok(false)
}

fn uninstall_one(skills_root: &Path, force: bool, context: &mut Context) -> Result<(), Error> {
    let switch_dir = skills_root.join(SKILL_DIR_NAME);
    let Ok(dir_meta) = fs::symlink_metadata(&switch_dir) else {
        context
            .print(&Line::of("/switch skill not found at ").text(&server::shown_path(&switch_dir)));
        return Ok(());
    };
    if dir_meta.file_type().is_symlink() {
        fs::remove_file(&switch_dir).map_err(|err| io_err(&switch_dir, err))?;
        context.print(
            &Line::of("Removed /switch skill symlink ").text(&server::shown_path(&switch_dir)),
        );
        return Ok(());
    }
    let skill_file = switch_dir.join(SKILL_FILE_NAME);
    let Ok(file_meta) = fs::symlink_metadata(&skill_file) else {
        context
            .print(&Line::of("/switch skill not found at ").text(&server::shown_path(&skill_file)));
        return Ok(());
    };
    if !file_meta.file_type().is_symlink() && !force {
        let existing = fs::read_to_string(&skill_file).map_err(|err| io_err(&skill_file, err))?;
        if existing != SWITCH_SKILL {
            return Err(Failure::Conflict {
                path: server::shown_path(&skill_file),
                why: "existing file differs from embedded skill",
            }
            .into());
        }
    }
    fs::remove_file(&skill_file).map_err(|err| io_err(&skill_file, err))?;
    let _ = fs::remove_dir(&switch_dir);
    context.print(&Line::of("Removed /switch skill from ").text(&server::shown_path(&skill_file)));
    Ok(())
}

fn io_err(path: &Path, err: std::io::Error) -> Error {
    Failure::Io {
        path: server::shown_path(path),
        why: Text::new(&err.to_string()),
    }
    .into()
}
