//! `tug skill [--install|--uninstall] [--codex|--all|--dir <DIR>] [--force]`:
//! prints, installs, or removes the embedded `/switch` agent skill
//! (`skills/switch/SKILL.md`, plus `skills/switch/agents/openai.yaml` for Codex
//! and custom target directories).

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
const SWITCH_OPENAI_META: &str = include_str!("../../../skills/switch/agents/openai.yaml");
const SKILL_DIR_NAME: &str = "switch";
const SKILL_FILE_NAME: &str = "SKILL.md";
const AGENTS_DIR_NAME: &str = "agents";
const OPENAI_META_FILE_NAME: &str = "openai.yaml";

struct InstallTarget {
    root: PathBuf,
    codex_meta: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ExistingFile {
    Missing,
    Matches,
    ReplaceableSymlink,
    ReplaceableFile,
}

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

/// Returns `(claude_installed, codex_installed)` for the `/switch` skill
/// without modifying any files.
pub(crate) fn installed_status(context: &Context) -> (bool, bool) {
    let has = |base: Option<PathBuf>| {
        base.is_some_and(|dir| {
            dir.join("skills")
                .join(SKILL_DIR_NAME)
                .join(SKILL_FILE_NAME)
                .is_file()
        })
    };
    (
        has(fs_edit::claude_config_dir(context)),
        has(fs_edit::codex_config_dir(context)),
    )
}

/// Runs `tug skill`.
pub(crate) fn run(args: &SkillArgs, context: &mut Context) -> Result<Exit, Error> {
    if !args.install && !args.uninstall {
        context.write_raw(SWITCH_SKILL.as_bytes());
        return Ok(Exit::SUCCESS);
    }
    let targets = target_roots(args, context)?;
    for target in targets {
        if args.install {
            install_one(&target, args.force, context)?;
        } else {
            uninstall_one(&target, args.force, context)?;
        }
    }
    Ok(Exit::SUCCESS)
}

fn target_roots(args: &SkillArgs, context: &Context) -> Result<Vec<InstallTarget>, Error> {
    if let Some(dir) = &args.dir {
        return Ok(vec![InstallTarget {
            root: dir.clone(),
            codex_meta: true,
        }]);
    }
    let mut targets = Vec::with_capacity(2);
    if !args.codex {
        let base = fs_edit::claude_config_dir(context).ok_or(Failure::NoHome)?;
        targets.push(InstallTarget {
            root: base.join("skills"),
            codex_meta: false,
        });
    }
    if args.codex || args.all {
        let base = fs_edit::codex_config_dir(context).ok_or(Failure::NoHome)?;
        targets.push(InstallTarget {
            root: base.join("skills"),
            codex_meta: true,
        });
    }
    Ok(targets)
}

fn install_one(target: &InstallTarget, force: bool, context: &mut Context) -> Result<(), Error> {
    let switch_dir = target.root.join(SKILL_DIR_NAME);
    let skill_file = switch_dir.join(SKILL_FILE_NAME);
    let agents_dir = switch_dir.join(AGENTS_DIR_NAME);
    let openai_file = agents_dir.join(OPENAI_META_FILE_NAME);

    let remove_switch_link = check_dir_symlink(&switch_dir, force)?;
    let (skill_state, remove_agents_link, meta_state) = if remove_switch_link {
        (ExistingFile::Missing, false, ExistingFile::Missing)
    } else {
        let skill_state = check_file(&skill_file, SWITCH_SKILL, force)?;
        let (remove_agents_link, meta_state) =
            plan_codex_meta(target.codex_meta, &agents_dir, &openai_file, force)?;
        (skill_state, remove_agents_link, meta_state)
    };

    let meta_matches =
        !target.codex_meta || (!remove_agents_link && meta_state == ExistingFile::Matches);
    if !remove_switch_link && skill_state == ExistingFile::Matches && meta_matches {
        context.print(
            &Line::of("/switch skill already installed at ").text(&server::shown_path(&skill_file)),
        );
        return Ok(());
    }

    if remove_switch_link {
        fs::remove_file(&switch_dir).map_err(|err| io_err(&switch_dir, err))?;
    }
    if remove_switch_link || skill_state != ExistingFile::Matches {
        write_skill_file(&skill_file, SWITCH_SKILL, skill_state)?;
    }
    if target.codex_meta {
        if remove_agents_link {
            fs::remove_file(&agents_dir).map_err(|err| io_err(&agents_dir, err))?;
        }
        if remove_switch_link || remove_agents_link || meta_state != ExistingFile::Matches {
            write_skill_file(&openai_file, SWITCH_OPENAI_META, meta_state)?;
        }
    }
    context.print(&Line::of("Installed /switch skill at ").text(&server::shown_path(&skill_file)));
    Ok(())
}

fn plan_codex_meta(
    codex_meta: bool,
    agents_dir: &Path,
    openai_file: &Path,
    force: bool,
) -> Result<(bool, ExistingFile), Error> {
    if !codex_meta {
        return Ok((false, ExistingFile::Missing));
    }
    let remove_link = check_dir_symlink(agents_dir, force)?;
    if remove_link {
        return Ok((true, ExistingFile::Missing));
    }
    let meta_state = check_file(openai_file, SWITCH_OPENAI_META, force)?;
    Ok((false, meta_state))
}

fn check_dir_symlink(dir: &Path, force: bool) -> Result<bool, Error> {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return Ok(false);
    };
    if !meta.file_type().is_symlink() {
        return Ok(false);
    }
    if !force {
        return Err(symlink_conflict(dir));
    }
    Ok(true)
}

fn check_file(path: &Path, expected: &str, force: bool) -> Result<ExistingFile, Error> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(ExistingFile::Missing);
    };
    if meta.file_type().is_symlink() {
        if !force {
            return Err(symlink_conflict(path));
        }
        return Ok(ExistingFile::ReplaceableSymlink);
    }
    let existing = fs::read_to_string(path).map_err(|err| io_err(path, err))?;
    if existing == expected {
        return Ok(ExistingFile::Matches);
    }
    if !force {
        return Err(modified_conflict(path));
    }
    Ok(ExistingFile::ReplaceableFile)
}

fn write_skill_file(path: &Path, contents: &str, state: ExistingFile) -> Result<(), Error> {
    if state == ExistingFile::ReplaceableSymlink {
        fs::remove_file(path).map_err(|err| io_err(path, err))?;
    }
    fs_edit::write_file_atomic(path, contents.as_bytes(), "skill").map_err(|err| io_err(path, err))
}

fn uninstall_one(target: &InstallTarget, force: bool, context: &mut Context) -> Result<(), Error> {
    let switch_dir = target.root.join(SKILL_DIR_NAME);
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
    let agents_dir = switch_dir.join(AGENTS_DIR_NAME);
    let openai_file = agents_dir.join(OPENAI_META_FILE_NAME);

    let has_skill = check_uninstall_file(&skill_file, SWITCH_SKILL, force)?;
    let has_meta = check_uninstall_file(&openai_file, SWITCH_OPENAI_META, force)?;
    if !has_skill && !has_meta {
        context
            .print(&Line::of("/switch skill not found at ").text(&server::shown_path(&skill_file)));
        return Ok(());
    }
    if has_meta {
        fs::remove_file(&openai_file).map_err(|err| io_err(&openai_file, err))?;
        let _ = fs::remove_dir(&agents_dir);
    }
    if has_skill {
        fs::remove_file(&skill_file).map_err(|err| io_err(&skill_file, err))?;
    }
    let _ = fs::remove_dir(&switch_dir);
    context.print(&Line::of("Removed /switch skill from ").text(&server::shown_path(&skill_file)));
    Ok(())
}

/// Returns `Ok(true)` when `path` exists and may be deleted during uninstall.
fn check_uninstall_file(path: &Path, expected: &str, force: bool) -> Result<bool, Error> {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return Ok(false);
    };
    if !meta.file_type().is_symlink() && !force {
        let existing = fs::read_to_string(path).map_err(|err| io_err(path, err))?;
        if existing != expected {
            return Err(modified_conflict(path));
        }
    }
    Ok(true)
}

fn symlink_conflict(path: &Path) -> Error {
    Failure::Conflict {
        path: server::shown_path(path),
        why: "target is a symlink",
    }
    .into()
}

fn modified_conflict(path: &Path) -> Error {
    Failure::Conflict {
        path: server::shown_path(path),
        why: "existing file differs from embedded skill",
    }
    .into()
}

fn io_err(path: &Path, err: std::io::Error) -> Error {
    Failure::Io {
        path: server::shown_path(path),
        why: Text::new(&err.to_string()),
    }
    .into()
}
