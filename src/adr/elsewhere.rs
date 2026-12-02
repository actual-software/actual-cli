//! ADR files kept where other ADR tools put them, for `actual adr discover`
//! and `actual adr normalize --move`.
//!
//! [`find`] reads these folders, each with what names it:
//!
//! * adr-tools: the folder `.adr-dir` names, else `doc/adr/`.
//! * MADR: `docs/decisions/`.
//! * log4brains: each `adrFolder` in `.log4brains.yml`, its packages'
//!   included.
//! * Backstage: the `backstage.io/adr-location` annotation in the root
//!   `catalog-info.yaml`, a path from the repository root.
//! * Common folders: `docs/adrs/`, `docs/architecture/decisions/`,
//!   `architecture/decisions/`, `adr/` and `decisions/`.
//!
//! A markdown file there is an ADR when its name is numbered
//! (`0007-use-postgres.md`, or log4brains' `20210101-use-postgres.md`), or
//! when it has Actual's header, MADR's front matter or sections, or the
//! Status, Context and Decision sections of Michael Nygard's template, which
//! adr-tools writes. An index, a README, a template or a file marked
//! `<!-- actual:ignore -->` never is. Discovery reads `docs/adr/` already, so
//! a folder at or under it is left out.
//!
//! [`plan`] says where each ADR goes: into `docs/adr/` under its own name,
//! unless a name its folder needs is taken there, when the whole folder goes
//! into `docs/adr/<folder>/` (`doc/adr` becomes `doc-adr`). A log4brains
//! package's folder always does, so the packages stay apart. A file is never
//! moved onto another. [`apply`] moves each one, with `git mv` when git
//! tracks it, and points the tool's setting at the new folder once every ADR
//! in the old one has moved. Indexes and templates stay where they are.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde::{Deserialize, Serialize};

use crate::adr::discovery::{is_furniture, relative, IGNORE_MARKER};
use crate::adr::files::{
    collect_markdown, decision_file_from_text, split_header, DECISION_DIR, MAX_DEPTH, MAX_FILE_SIZE,
};
use crate::adr::normalize::title_without_number;
use crate::error::sanitize_server_text;

/// adr-tools' setting: the first line names its folder.
const ADR_DIR_FILE: &str = ".adr-dir";
/// adr-tools' folder when there is no `.adr-dir`.
const ADR_TOOLS_DIR: &str = "doc/adr";
/// MADR's folder.
const MADR_DIR: &str = "docs/decisions";
/// log4brains' setting.
const LOG4BRAINS_FILE: &str = ".log4brains.yml";
/// The Backstage catalog file, read at the repository root only.
const CATALOG_FILE: &str = "catalog-info.yaml";
/// The Backstage annotation naming a component's ADR folder.
const ADR_LOCATION: &str = "backstage.io/adr-location";
/// Folders many repositories use for ADRs without a tool naming them.
const COMMON_DIRS: &[&str] = &[
    "docs/adrs",
    "docs/architecture/decisions",
    "architecture/decisions",
    "adr",
    "decisions",
];
/// Section headings only MADR uses, lowercased.
const MADR_SECTIONS: &[&str] = &[
    "context and problem statement",
    "considered options",
    "decision outcome",
];

/// The tool whose folder holds an ADR.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Tool {
    AdrTools,
    Madr,
    Log4brains,
    Backstage,
    /// A folder no tool names, which many repositories use for ADRs.
    Common,
}

impl Tool {
    /// The tool's name for a person; `None` for a common folder.
    pub fn label(self) -> Option<&'static str> {
        match self {
            Self::AdrTools => Some("adr-tools"),
            Self::Madr => Some("MADR"),
            Self::Log4brains => Some("log4brains"),
            Self::Backstage => Some("Backstage"),
            Self::Common => None,
        }
    }
}

/// A tool's configuration naming a folder, which a move points at the new
/// one.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Setting {
    /// `.adr-dir`. With none, adr-tools uses `doc/adr`, and a move writes one.
    AdrDir,
    /// An `adrFolder` in `.log4brains.yml`, as written there.
    Log4brains(String),
    /// The annotation in `catalog-info.yaml`, as written there.
    Backstage(String),
}

impl Setting {
    fn file(&self) -> &'static str {
        match self {
            Self::AdrDir => ADR_DIR_FILE,
            Self::Log4brains(_) => LOG4BRAINS_FILE,
            Self::Backstage(_) => CATALOG_FILE,
        }
    }
}

/// A folder holding ADRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// From the repository root, `/`-separated.
    pub path: String,
    /// The first tool that names it, in the order the module docs list them.
    pub tool: Tool,
    settings: Vec<Setting>,
    /// A log4brains package's folder, which moves into a folder of its own.
    apart: bool,
}

/// An ADR file in another tool's folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ElsewhereFile {
    /// From the repository root, `/`-separated.
    pub path: String,
    pub tool: Tool,
    /// The folder it was found in, as [`Folder::path`] names it.
    pub folder: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Where `actual adr normalize --move` would put it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moves_to: Option<String>,
    /// Why it wouldn't be moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What [`find`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Elsewhere {
    /// The folders holding ADRs, in the order the module docs list them.
    pub folders: Vec<Folder>,
    /// Their ADR files, by folder, then by path.
    pub files: Vec<ElsewhereFile>,
    /// Configuration that couldn't be used, and folders and files that
    /// weren't read.
    pub notes: Vec<String>,
}

/// One folder's ADRs, counted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderCount {
    pub path: String,
    pub tool: Tool,
    pub files: usize,
}

impl Elsewhere {
    /// Each folder holding ADRs, with how many.
    pub fn counts(&self) -> Vec<FolderCount> {
        self.folders
            .iter()
            .map(|folder| FolderCount {
                path: folder.path.clone(),
                tool: folder.tool,
                files: self
                    .files
                    .iter()
                    .filter(|file| file.folder == folder.path)
                    .count(),
            })
            .collect()
    }

    /// How many files a move would bring into `docs/adr/`.
    pub fn movable(&self) -> usize {
        self.files
            .iter()
            .filter(|file| file.moves_to.is_some())
            .count()
    }
}

/// The folders to read, in order, each with what names it.
#[derive(Default)]
struct Wanted(Vec<Folder>);

impl Wanted {
    fn add(&mut self, path: &str, tool: Tool, setting: Option<Setting>, apart: bool) {
        let folder = match self.0.iter_mut().find(|known| known.path == path) {
            Some(known) => known,
            None => {
                self.0.push(Folder {
                    path: path.to_string(),
                    tool,
                    settings: Vec::new(),
                    apart: false,
                });
                self.0.last_mut().expect("just pushed")
            }
        };
        folder.settings.extend(setting);
        folder.apart |= apart;
    }

    /// The folder `raw` names in configuration file `file`, or a note saying
    /// why it isn't read.
    fn add_named(
        &mut self,
        notes: &mut Vec<String>,
        file: &str,
        raw: &str,
        tool: Tool,
        setting: Setting,
        apart: bool,
    ) {
        match inside(raw) {
            Some(path) => self.add(&path, tool, Some(setting), apart),
            None => notes.push(format!(
                "{file} names \"{}\", which isn't a folder inside the repository, so it wasn't \
                 read.",
                sanitize_server_text(raw)
            )),
        }
    }
}

/// The ADR files in other tools' folders under `root`, each with where
/// [`plan`] would move it.
pub fn find(root: &Path) -> Elsewhere {
    #[cfg(test)]
    tests::FINDS.with(|finds| finds.set(finds.get() + 1));
    let mut found = Elsewhere::default();
    let mut wanted = Wanted::default();
    match config(root, ADR_DIR_FILE, &mut found.notes, |text| {
        Ok(text.lines().next().unwrap_or_default().trim().to_string())
    }) {
        Config::Read(dir) => wanted.add_named(
            &mut found.notes,
            ADR_DIR_FILE,
            &dir,
            Tool::AdrTools,
            Setting::AdrDir,
            false,
        ),
        Config::Missing => wanted.add(ADR_TOOLS_DIR, Tool::AdrTools, Some(Setting::AdrDir), false),
        Config::Unreadable => {}
    }
    wanted.add(MADR_DIR, Tool::Madr, None, false);
    if let Config::Read(log4brains) = config(root, LOG4BRAINS_FILE, &mut found.notes, |text| {
        crate::yaml::from_repo_str::<Log4brains>(text).map_err(|e| e.to_string())
    }) {
        let project = log4brains.project;
        let packages = project
            .packages
            .iter()
            .filter_map(|package| package.adr_folder.as_ref())
            .map(|dir| (dir, true));
        for (dir, apart) in project
            .adr_folder
            .iter()
            .map(|dir| (dir, false))
            .chain(packages)
        {
            wanted.add_named(
                &mut found.notes,
                LOG4BRAINS_FILE,
                dir,
                Tool::Log4brains,
                Setting::Log4brains(dir.clone()),
                apart,
            );
        }
    }
    if let Config::Read(entities) = config(root, CATALOG_FILE, &mut found.notes, |text| {
        crate::yaml::from_repo_multiple::<CatalogEntity>(text).map_err(|e| e.to_string())
    }) {
        for location in entities
            .iter()
            .filter_map(|entity| entity.metadata.annotations.get(ADR_LOCATION))
        {
            if location.contains("://") || location.starts_with("url:") {
                found.notes.push(format!(
                    "{CATALOG_FILE} names {}, a URL, which isn't read.",
                    sanitize_server_text(location)
                ));
            } else {
                wanted.add_named(
                    &mut found.notes,
                    CATALOG_FILE,
                    location,
                    Tool::Backstage,
                    Setting::Backstage(location.clone()),
                    false,
                );
            }
        }
    }
    for dir in COMMON_DIRS {
        wanted.add(dir, Tool::Common, None, false);
    }

    let Ok(real_root) = root.canonicalize() else {
        return found;
    };
    let real_decisions = real_root.join(DECISION_DIR);
    let mut seen = HashSet::new();
    for folder in wanted.0 {
        if folder.path == DECISION_DIR || folder.path.starts_with(&format!("{DECISION_DIR}/")) {
            continue;
        }
        let dir = root.join(&folder.path);
        let Some(real) = dir.canonicalize().ok().filter(|real| real.is_dir()) else {
            continue;
        };
        if !real.starts_with(&real_root) {
            found.notes.push(format!(
                "{}/ leads outside the repository, so it wasn't read.",
                folder.path
            ));
            continue;
        }
        if real.starts_with(&real_decisions) {
            continue;
        }
        let mut paths = Vec::new();
        collect_markdown(&dir, MAX_DEPTH, &mut paths);
        paths.sort();
        let mut any = false;
        for path in paths {
            // A folder inside another, or a second name for one, lists each
            // file once; one under docs/adr/ is discovery's already.
            let real = path.canonicalize().unwrap_or_else(|_| path.clone());
            if real.starts_with(&real_decisions) || !seen.insert(real) {
                continue;
            }
            let shown = relative(root, &path);
            match read_adr(&path) {
                Ok(Some(title)) => {
                    any = true;
                    found.files.push(ElsewhereFile {
                        path: shown,
                        tool: folder.tool,
                        folder: folder.path.clone(),
                        title,
                        moves_to: None,
                        reason: None,
                    });
                }
                Ok(None) => {}
                Err(reason) => found
                    .notes
                    .push(format!("{shown} couldn't be read: {reason}")),
            }
        }
        if any {
            found.folders.push(folder);
        }
    }
    let planned = plan(root, &found, None);
    for file in &mut found.files {
        if let Some(planned) = planned.moves.iter().find(|m| m.from == file.path) {
            file.moves_to = planned.to.clone();
            file.reason = planned.reason.clone();
        }
    }
    found
}

/// What happened to one file a move named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum MoveOutcome {
    Moved,
    /// A dry run's: it would be moved.
    WouldMove,
    Skipped,
}

/// One ADR file's move into `docs/adr/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Move {
    /// From the repository root.
    pub from: String,
    /// Where it goes, from the repository root; `None` when it can't go
    /// anywhere.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    pub tool: Tool,
    pub folder: String,
    pub outcome: MoveOutcome,
    /// Why it wasn't moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// What happened to a tool's setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SettingOutcome {
    Repointed,
    /// A dry run's: it would be pointed at the new folder.
    WouldRepoint,
    NotRepointed,
}

/// A tool's setting pointed at the folder its ADRs moved to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SettingChange {
    /// The configuration file, from the repository root.
    pub file: String,
    /// The folder it named, as written there.
    pub from: String,
    /// What it names afterwards.
    pub to: String,
    /// Whether the move writes the file, as for adr-tools' default folder.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub creates: bool,
    pub outcome: SettingOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip)]
    setting: Setting,
    /// The folder whose ADRs move, as [`Folder::path`] names it.
    #[serde(skip)]
    folder: String,
}

/// The moves [`apply`] carries out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    pub moves: Vec<Move>,
    pub settings: Vec<SettingChange>,
}

/// Where each file `found` lists goes in `docs/adr/`, as the module docs
/// say, or only those `only` names by path from the root. A tool's setting
/// is planned to change only when every ADR in its folder moves.
pub fn plan(root: &Path, found: &Elsewhere, only: Option<&HashSet<String>>) -> Plan {
    let mut plan = Plan::default();
    // Lowercased, as a case-insensitive file system compares names.
    let mut taken: HashSet<String> = HashSet::new();
    let free = |taken: &HashSet<String>, to: &str| {
        !taken.contains(&to.to_lowercase()) && root.join(to).symlink_metadata().is_err()
    };
    for folder in &found.folders {
        let all: Vec<&ElsewhereFile> = found
            .files
            .iter()
            .filter(|file| file.folder == folder.path)
            .collect();
        let files: Vec<&ElsewhereFile> = all
            .iter()
            .copied()
            .filter(|file| only.is_none_or(|only| only.contains(&file.path)))
            .collect();
        if files.is_empty() {
            continue;
        }
        let within = |file: &ElsewhereFile| {
            file.path
                .strip_prefix(&format!("{}/", folder.path))
                .unwrap_or(&file.path)
                .to_string()
        };
        let flat = !folder.apart
            && files
                .iter()
                .all(|file| free(&taken, &format!("{DECISION_DIR}/{}", within(file))));
        let base = if flat {
            DECISION_DIR.to_string()
        } else {
            format!("{DECISION_DIR}/{}", folder.path.replace('/', "-"))
        };
        let mut moving = 0;
        for file in files.iter().copied() {
            let to = format!("{base}/{}", within(file));
            let depth = to.split('/').count() - DECISION_DIR.split('/').count();
            let mut planned = Move {
                from: file.path.clone(),
                to: None,
                tool: file.tool,
                folder: folder.path.clone(),
                outcome: MoveOutcome::Skipped,
                reason: None,
            };
            if !free(&taken, &to) {
                planned.reason = Some(format!("{to} already exists, so it isn't moved onto it."));
            } else if depth > MAX_DEPTH {
                planned.reason = Some(format!(
                    "{to} would sit deeper under {DECISION_DIR}/ than discover reads."
                ));
            } else {
                taken.insert(to.to_lowercase());
                planned.to = Some(to);
                planned.outcome = MoveOutcome::WouldMove;
                moving += 1;
            }
            plan.moves.push(planned);
        }
        if moving < all.len() {
            continue;
        }
        for setting in &folder.settings {
            let (from, to, creates) = match setting {
                Setting::AdrDir => (
                    folder.path.clone(),
                    base.clone(),
                    root.join(ADR_DIR_FILE).symlink_metadata().is_err(),
                ),
                Setting::Log4brains(raw) | Setting::Backstage(raw) => {
                    (raw.clone(), styled(raw, &base), false)
                }
            };
            plan.settings.push(SettingChange {
                file: setting.file().to_string(),
                from,
                to,
                creates,
                outcome: SettingOutcome::WouldRepoint,
                reason: None,
                setting: setting.clone(),
                folder: folder.path.clone(),
            });
        }
    }
    plan
}

/// `path` written as `raw` writes its folder: with its leading `./` and its
/// trailing `/`.
fn styled(raw: &str, path: &str) -> String {
    let raw = raw.trim();
    let lead = if raw.starts_with("./") { "./" } else { "" };
    let trail = if raw.len() > 1 && raw.ends_with('/') {
        "/"
    } else {
        ""
    };
    format!("{lead}{path}{trail}")
}

/// Carry out `plan` under `root`: move each file that would move, then point
/// each setting whose folder's ADRs all moved at their new folder. A file
/// that can't be moved, or a setting that can't be changed, is left as it
/// was, with the reason.
pub fn apply(root: &Path, plan: &mut Plan) {
    let git = in_git(root);
    for planned in plan
        .moves
        .iter_mut()
        .filter(|planned| planned.outcome == MoveOutcome::WouldMove)
    {
        let Some(to) = planned.to.clone() else {
            continue;
        };
        match move_file(root, &planned.from, &to, git) {
            Ok(()) => planned.outcome = MoveOutcome::Moved,
            Err(reason) => {
                planned.outcome = MoveOutcome::Skipped;
                planned.reason = Some(reason);
            }
        }
    }
    let moves = &plan.moves;
    for change in &mut plan.settings {
        let moved = moves
            .iter()
            .filter(|planned| planned.folder == change.folder)
            .all(|planned| planned.outcome == MoveOutcome::Moved);
        let result = if moved {
            repoint(root, change)
        } else {
            Err(format!("Not every ADR in {}/ moved.", change.folder))
        };
        match result {
            Ok(()) => change.outcome = SettingOutcome::Repointed,
            Err(reason) => {
                change.outcome = SettingOutcome::NotRepointed;
                change.reason = Some(reason);
            }
        }
    }
}

/// Whether `root` is inside a git work tree.
fn in_git(root: &Path) -> bool {
    git(root, &["rev-parse", "--is-inside-work-tree"])
        .is_ok_and(|out| String::from_utf8_lossy(&out).trim() == "true")
}

/// Run git in `root`; its standard output, or why it failed.
fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .map_err(|e| format!("git couldn't run: {e}"))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_string())
    }
}

/// Move `from` to `to`, both from `root`, making `to`'s folder: with `git
/// mv` when git tracks `from`, so the history follows it, else by renaming.
/// An existing `to` is left as it is.
fn move_file(root: &Path, from: &str, to: &str, git_tree: bool) -> Result<(), String> {
    let target = root.join(to);
    if target.symlink_metadata().is_ok() {
        return Err(format!("{to} already exists, so it isn't moved onto it."));
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", relative(root, parent)))?;
    }
    if git_tree && git(root, &["ls-files", "--error-unmatch", "--", from]).is_ok() {
        git(root, &["mv", "--", from, to]).map(drop)
    } else {
        std::fs::rename(root.join(from), &target).map_err(|e| e.to_string())
    }
}

/// Point `change`'s setting at its new folder.
fn repoint(root: &Path, change: &SettingChange) -> Result<(), String> {
    let path = root.join(&change.file);
    match &change.setting {
        Setting::AdrDir => {
            // adr-tools reads the whole file as the folder; anything after
            // the first line is kept as it was.
            let rest = match std::fs::read_to_string(&path) {
                Ok(text) => text
                    .split_once('\n')
                    .map(|(_, rest)| rest.to_string())
                    .unwrap_or_default(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(e.to_string()),
            };
            std::fs::write(&path, format!("{}\n{rest}", change.to)).map_err(|e| e.to_string())
        }
        Setting::Log4brains(raw) => replace_value(&path, "adrFolder", raw, &change.to),
        Setting::Backstage(raw) => replace_value(&path, ADR_LOCATION, raw, &change.to),
    }
}

/// Rewrite each `key: raw` line of the YAML file at `path` to name `to`,
/// keeping its quotes, comment and layout.
fn replace_value(path: &Path, key: &str, raw: &str, to: &str) -> Result<(), String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let mut changed = false;
    let lines: Vec<String> = text
        .split_inclusive('\n')
        .map(|line| match with_value(line, key, raw, to) {
            Some(line) => {
                changed = true;
                line
            }
            None => line.to_string(),
        })
        .collect();
    if !changed {
        return Err(format!(
            "No `{key}: {}` line to change; point it at {to} by hand.",
            sanitize_server_text(raw)
        ));
    }
    std::fs::write(path, lines.concat()).map_err(|e| e.to_string())
}

/// `line` with its value replaced by `to` when it is a `key: raw` line, bare
/// or quoted, in a mapping or a list item.
fn with_value(line: &str, key: &str, raw: &str, to: &str) -> Option<String> {
    let content = line.trim_end_matches(['\n', '\r']);
    let ending = &line[content.len()..];
    let body = content.trim_start();
    let indent = &content[..content.len() - body.len()];
    let (dash, body) = match body.strip_prefix("- ") {
        Some(rest) => ("- ", rest.trim_start()),
        None => ("", body),
    };
    let (key_text, rest) = [format!("\"{key}\""), format!("'{key}'"), key.to_string()]
        .into_iter()
        .find_map(|spelled| {
            let rest = body.strip_prefix(&spelled)?.strip_prefix(':')?;
            Some((spelled, rest.to_string()))
        })?;
    let value = rest.trim_start();
    let space = &rest[..rest.len() - value.len()];
    let (quote, found, after) = match value.chars().next() {
        Some(quote @ ('"' | '\'')) => {
            let inner = &value[1..];
            let end = inner.find(quote)?;
            (quote.to_string(), &inner[..end], &inner[end + 1..])
        }
        _ => {
            let end = value.find(" #").unwrap_or(value.len());
            let found = value[..end].trim_end();
            (String::new(), found, &value[found.len()..])
        }
    };
    (found == raw.trim())
        .then(|| format!("{indent}{dash}{key_text}:{space}{quote}{to}{quote}{after}{ending}"))
}

/// A configuration file's reading.
enum Config<T> {
    Missing,
    Read(T),
    /// It couldn't be read, which a note says.
    Unreadable,
}

/// Configuration file `file` at the root, read with `parse`.
fn config<T>(
    root: &Path,
    file: &str,
    notes: &mut Vec<String>,
    parse: impl FnOnce(&str) -> Result<T, String>,
) -> Config<T> {
    let path = root.join(file);
    if !path.is_file() {
        return Config::Missing;
    }
    match read_text(&path).and_then(|text| parse(&text)) {
        Ok(value) => Config::Read(value),
        Err(reason) => {
            notes.push(format!("{file} couldn't be read: {reason}"));
            Config::Unreadable
        }
    }
}

/// `raw` as a folder inside the repository: relative, with `.` and `..`
/// resolved and `/` between its parts. `None` when it is absolute, names the
/// root itself or climbs out of it.
fn inside(raw: &str) -> Option<String> {
    let mut parts = Vec::new();
    for component in Path::new(raw.trim()).components() {
        match component {
            Component::Normal(part) => parts.push(part.to_str()?),
            Component::CurDir => {}
            Component::ParentDir => {
                parts.pop()?;
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// A file's text without a leading byte-order mark, refused over
/// [`MAX_FILE_SIZE`].
fn read_text(path: &Path) -> Result<String, String> {
    let size = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if size > MAX_FILE_SIZE {
        return Err(format!(
            "it is {size} bytes, over the {MAX_FILE_SIZE}-byte limit"
        ));
    }
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    Ok(match text.strip_prefix('\u{feff}') {
        Some(rest) => rest.to_string(),
        None => text,
    })
}

/// `.log4brains.yml`: `project.adrFolder`, and each package's.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Log4brains {
    project: Log4brainsProject,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Log4brainsProject {
    adr_folder: Option<String>,
    packages: Vec<Log4brainsPackage>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Log4brainsPackage {
    adr_folder: Option<String>,
}

/// One entity of a Backstage `catalog-info.yaml`.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CatalogEntity {
    metadata: CatalogMetadata,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CatalogMetadata {
    annotations: BTreeMap<String, String>,
}

/// The front matter fields that mark MADR's metadata.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct FrontMatter {
    title: Option<String>,
    status: Option<serde::de::IgnoredAny>,
    date: Option<serde::de::IgnoredAny>,
    deciders: Option<serde::de::IgnoredAny>,
    #[serde(rename = "decision-makers")]
    decision_makers: Option<serde::de::IgnoredAny>,
    consulted: Option<serde::de::IgnoredAny>,
    informed: Option<serde::de::IgnoredAny>,
}

impl FrontMatter {
    /// The YAML between a header's `---` lines; empty when it can't be read.
    fn of(header: &str) -> Self {
        let yaml: Vec<&str> = header
            .lines()
            .skip(1)
            .take_while(|line| line.trim_end() != "---")
            .collect();
        crate::yaml::from_repo_str(&yaml.join("\n")).unwrap_or_default()
    }

    fn is_madr(&self) -> bool {
        self.status.is_some()
            || self.date.is_some()
            || self.deciders.is_some()
            || self.decision_makers.is_some()
            || self.consulted.is_some()
            || self.informed.is_some()
    }
}

/// A body's title and section headings, outside code fences.
#[derive(Debug, Default)]
struct Body {
    /// The first `# ` heading.
    title: Option<String>,
    /// Every `## ` heading, lowercased.
    sections: Vec<String>,
}

impl Body {
    fn of(text: &str) -> Self {
        let mut body = Self::default();
        let mut fenced = false;
        for line in text.lines().map(str::trim) {
            if line.starts_with("```") || line.starts_with("~~~") {
                fenced = !fenced;
            } else if fenced {
            } else if let Some(title) = line.strip_prefix("# ") {
                body.title = body.title.take().or_else(|| clean(title));
            } else if let Some(section) = line.strip_prefix("## ") {
                body.sections
                    .push(clean(section).unwrap_or_default().to_lowercase());
            }
        }
        body
    }

    fn has(&self, section: &str) -> bool {
        self.sections.iter().any(|s| s == section)
    }
}

/// Heading text without an HTML comment, a closing `#` run or surrounding
/// space; `None` when nothing is left.
fn clean(text: &str) -> Option<String> {
    let text = text.split("<!--").next().unwrap_or_default();
    let text = text.trim().trim_end_matches('#').trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// A file's name without its extension, lowercased.
fn stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().to_lowercase())
        .unwrap_or_default()
}

/// A numbered file name: `0007-use-postgres`, `20200101_title`, `adr-12-x`.
fn numbered(name: &str) -> bool {
    let rest = name
        .strip_prefix("adr")
        .map_or(name, |rest| rest.trim_start_matches(['-', '_']));
    let digits = rest.len() - rest.trim_start_matches(|c: char| c.is_ascii_digit()).len();
    digits > 0 && rest[digits..].starts_with(['-', '_', '.'])
}

/// One markdown file read as an ADR: `Ok(Some(title))` for one, `Ok(None)`
/// for any other file.
fn read_adr(path: &Path) -> Result<Option<Option<String>>, String> {
    let text = read_text(path)?;
    if is_furniture(path) || stem(path).ends_with("template") || text.contains(IGNORE_MARKER) {
        return Ok(None);
    }
    let (front, body) = match split_header(&text) {
        Some((header, body)) => (FrontMatter::of(header), Body::of(body)),
        None => (FrontMatter::default(), Body::of(&text)),
    };
    let actual = decision_file_from_text(path, &text).adr_id().is_some();
    let nygard = body.has("context")
        && body.has("decision")
        && (body.has("status") || body.has("consequences"));
    let madr = front.is_madr() || MADR_SECTIONS.iter().any(|section| body.has(section));
    if !(numbered(&stem(path)) || actual || nygard || madr) {
        return Ok(None);
    }
    let title = body
        .title
        .or_else(|| front.title.as_deref().and_then(clean))
        .map(|title| title_without_number(&title));
    Ok(Some(title))
}

/// The paths of a list of files, for a lookup.
pub fn paths(files: &[ElsewhereFile]) -> HashSet<PathBuf> {
    files.iter().map(|file| PathBuf::from(&file.path)).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::cell::Cell;

    use super::*;
    use tempfile::tempdir;

    thread_local! {
        /// How many times this thread has looked through other tools' folders.
        pub(crate) static FINDS: Cell<usize> = const { Cell::new(0) };
    }

    /// The looks through other tools' folders on this thread since the last
    /// call.
    pub(crate) fn finds() -> usize {
        FINDS.with(|finds| finds.replace(0))
    }

    fn write(root: &Path, path: &str, text: &str) {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(root: &Path, path: &str) -> String {
        std::fs::read_to_string(root.join(path)).unwrap()
    }

    const NYGARD: &str = "# 1. Record architecture decisions\n\nDate: 2026-01-02\n\n## Status\n\n\
        Accepted\n\n## Context\n\nWe need to record decisions.\n\n## Decision\n\nWe will use ADRs.\n\n\
        ## Consequences\n\nSee Nygard.\n";

    const MADR: &str = "---\nstatus: accepted\ndate: 2026-01-03\n---\n\n# Use Markdown\n\n\
        ## Context and Problem Statement\n\nHow do we write docs?\n\n## Decision Outcome\n\n\
        Chosen option: Markdown.\n";

    /// Each file `found` lists, as `path (tool) -> moves_to`.
    fn listed(found: &Elsewhere) -> Vec<String> {
        found
            .files
            .iter()
            .map(|file| {
                format!(
                    "{} ({}) -> {}",
                    file.path,
                    file.tool.label().unwrap_or("common"),
                    file.moves_to.as_deref().unwrap_or("-")
                )
            })
            .collect()
    }

    #[test]
    fn an_empty_repository_has_none() {
        let dir = tempdir().unwrap();
        let found = find(dir.path());
        assert_eq!(found, Elsewhere::default());
        assert_eq!(found.movable(), 0);
        assert!(found.counts().is_empty());
    }

    #[test]
    fn adr_tools_reads_doc_adr_or_the_folder_adr_dir_names() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "doc/adr/0001-record-architecture-decisions.md",
            NYGARD,
        );
        write(
            root,
            "doc/adr/0002-use-postgres.md",
            "# 2. Use Postgres\n\nWe do.\n",
        );
        write(root, "doc/adr/README.md", "# Decisions\n");
        write(root, "doc/adr/templates/template.md", "# Title\n");
        let found = find(root);
        assert_eq!(
            listed(&found),
            [
                "doc/adr/0001-record-architecture-decisions.md (adr-tools) -> \
                 docs/adr/0001-record-architecture-decisions.md",
                "doc/adr/0002-use-postgres.md (adr-tools) -> docs/adr/0002-use-postgres.md",
            ]
        );
        assert_eq!(
            found.files[0].title.as_deref(),
            Some("Record architecture decisions")
        );
        assert_eq!(found.files[1].title.as_deref(), Some("Use Postgres"));
        assert_eq!(
            found.counts(),
            [FolderCount {
                path: "doc/adr".to_string(),
                tool: Tool::AdrTools,
                files: 2
            }]
        );

        // `.adr-dir` names another folder, so doc/adr/ is no tool's.
        write(root, ".adr-dir", "./docs/architecture/adr\n");
        write(
            root,
            "docs/architecture/adr/0001-use-kafka.md",
            "# 1. Use Kafka\n",
        );
        let found = find(root);
        assert_eq!(
            listed(&found),
            ["docs/architecture/adr/0001-use-kafka.md (adr-tools) -> docs/adr/0001-use-kafka.md"]
        );
        assert_eq!(found.folders[0].path, "docs/architecture/adr");
    }

    #[test]
    fn madr_reads_docs_decisions_by_name_front_matter_or_sections() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(root, "docs/decisions/use-markdown.md", MADR);
        write(
            root,
            "docs/decisions/pick-a-queue.md",
            "# Pick a queue\n\n## Considered Options\n\n* Kafka\n",
        );
        write(root, "docs/decisions/0003-logging.md", "Logs are JSON.\n");
        write(root, "docs/decisions/adr-template.md", MADR);
        write(root, "docs/decisions/index.md", "# Index\n");
        write(
            root,
            "docs/decisions/notes.md",
            "# Notes\n\nNothing decided.\n",
        );
        write(
            root,
            "docs/decisions/skip.md",
            &format!("{MADR}\n{IGNORE_MARKER}\n"),
        );
        let found = find(root);
        assert_eq!(
            listed(&found),
            [
                "docs/decisions/0003-logging.md (MADR) -> docs/adr/0003-logging.md",
                "docs/decisions/pick-a-queue.md (MADR) -> docs/adr/pick-a-queue.md",
                "docs/decisions/use-markdown.md (MADR) -> docs/adr/use-markdown.md",
            ]
        );
        assert_eq!(found.files[0].title, None);
        assert_eq!(found.files[2].title.as_deref(), Some("Use Markdown"));
    }

    #[test]
    fn log4brains_reads_its_folder_and_each_package_folder_apart() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            LOG4BRAINS_FILE,
            "---\nproject:\n  name: shop\n  tz: Europe/Paris\n  adrFolder: ./docs/architecture/decisions\n  \
             packages:\n    - name: auth\n      path: ./packages/auth\n      adrFolder: ./packages/auth/adr\n",
        );
        write(
            root,
            "docs/architecture/decisions/20210101-use-log4brains.md",
            "# Use Log4brains\n\n- Status: accepted\n",
        );
        write(root, "docs/architecture/decisions/index.md", "# Home\n");
        write(root, "docs/architecture/decisions/template.md", "# Title\n");
        write(root, "packages/auth/adr/20210102-use-jwt.md", "# Use JWT\n");
        let found = find(root);
        assert_eq!(
            listed(&found),
            [
                "docs/architecture/decisions/20210101-use-log4brains.md (log4brains) -> \
                 docs/adr/20210101-use-log4brains.md",
                "packages/auth/adr/20210102-use-jwt.md (log4brains) -> \
                 docs/adr/packages-auth-adr/20210102-use-jwt.md",
            ]
        );
    }

    #[test]
    fn backstage_reads_the_root_catalog_annotation_and_notes_a_url() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            CATALOG_FILE,
            "apiVersion: backstage.io/v1alpha1\nkind: Component\nmetadata:\n  name: shop\n  \
             annotations:\n    backstage.io/adr-location: architecture/adrs\n---\n\
             apiVersion: backstage.io/v1alpha1\nkind: Component\nmetadata:\n  name: web\n  \
             annotations:\n    \"backstage.io/adr-location\": https://example.com/adrs\n",
        );
        write(
            root,
            "architecture/adrs/0001-use-backstage.md",
            "# Use Backstage\n",
        );
        let found = find(root);
        assert_eq!(
            listed(&found),
            ["architecture/adrs/0001-use-backstage.md (Backstage) -> docs/adr/0001-use-backstage.md"]
        );
        assert_eq!(
            found.notes,
            ["catalog-info.yaml names https://example.com/adrs, a URL, which isn't read."]
        );
    }

    #[test]
    fn common_folders_hold_numbered_or_recognized_adrs_only() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        for (i, folder) in COMMON_DIRS.iter().enumerate() {
            write(
                root,
                &format!("{folder}/000{}-decision.md", i + 1),
                "# A decision\n",
            );
        }
        write(root, "decisions/notes.md", "# Meeting notes\n");
        // `0000-` names a template, as under docs/adr/.
        write(root, "decisions/0000-template-like.md", "# Title\n");
        write(root, "adr/unnumbered.md", NYGARD);
        let found = find(root);
        assert_eq!(found.files.len(), COMMON_DIRS.len() + 1, "{found:#?}");
        assert!(found.files.iter().all(|file| file.tool == Tool::Common));
        assert!(found
            .files
            .iter()
            .any(|file| file.path == "adr/unnumbered.md"));
        assert!(!found
            .files
            .iter()
            .any(|file| file.path == "decisions/notes.md"));
        assert_eq!(found.folders.len(), COMMON_DIRS.len());
        assert_eq!(found.movable(), found.files.len());
    }

    #[test]
    fn docs_adr_and_folders_outside_the_repository_are_left_out() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(root, "docs/adr/0001-mine.md", "# Mine\n");
        write(root, ".adr-dir", "docs/adr\n");
        assert_eq!(find(root), Elsewhere::default());

        // A folder holding docs/adr/ lists its own files and not discovery's.
        write(root, ".adr-dir", "docs\n");
        write(root, "docs/0002-theirs.md", "# Theirs\n");
        assert_eq!(
            listed(&find(root)),
            ["docs/0002-theirs.md (adr-tools) -> docs/adr/0002-theirs.md"]
        );

        write(root, ".adr-dir", "../elsewhere\n");
        write(root, LOG4BRAINS_FILE, "project:\n  adrFolder: /etc/adr\n");
        let found = find(root);
        assert!(found.files.is_empty());
        assert_eq!(
            found.notes,
            [
                ".adr-dir names \"../elsewhere\", which isn't a folder inside the repository, so \
                 it wasn't read.",
                ".log4brains.yml names \"/etc/adr\", which isn't a folder inside the repository, \
                 so it wasn't read.",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_link_out_of_the_repository_is_not_read() {
        let outside = tempdir().unwrap();
        write(outside.path(), "0001-secret.md", "# Secret\n");
        let dir = tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("doc")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("doc/adr")).unwrap();
        let found = find(root);
        assert!(found.files.is_empty());
        assert_eq!(
            found.notes,
            ["doc/adr/ leads outside the repository, so it wasn't read."]
        );
    }

    #[test]
    fn unreadable_configuration_and_files_are_noted() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(root, LOG4BRAINS_FILE, "project: [\n");
        write(root, CATALOG_FILE, "metadata: {\n");
        write(
            root,
            "decisions/0001-big.md",
            &"x".repeat(MAX_FILE_SIZE as usize + 1),
        );
        let found = find(root);
        assert!(found.files.is_empty());
        assert_eq!(found.notes.len(), 3, "{:#?}", found.notes);
        assert!(found.notes[0].starts_with(".log4brains.yml couldn't be read: "));
        assert!(found.notes[1].starts_with("catalog-info.yaml couldn't be read: "));
        assert!(found.notes[2].starts_with("decisions/0001-big.md couldn't be read: it is "));
    }

    #[test]
    fn a_folder_two_tools_name_is_listed_once_under_the_first() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            LOG4BRAINS_FILE,
            "project:\n  adrFolder: docs/decisions\n",
        );
        write(root, "docs/decisions/0001-x.md", "# X\n");
        let found = find(root);
        assert_eq!(
            listed(&found),
            ["docs/decisions/0001-x.md (MADR) -> docs/adr/0001-x.md"]
        );
        assert_eq!(
            found.folders[0].settings,
            [Setting::Log4brains("docs/decisions".to_string())]
        );
        // log4brains' setting is pointed at docs/adr/ when the folder moves.
        let planned = plan(root, &found, None);
        assert_eq!(planned.settings.len(), 1);
        assert_eq!(planned.settings[0].file, LOG4BRAINS_FILE);
        assert_eq!(planned.settings[0].to, "docs/adr");
    }

    #[test]
    fn a_taken_name_sends_the_whole_folder_into_a_folder_of_its_own() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            "docs/adr/0001-record-architecture-decisions.md",
            "# Mine\n",
        );
        write(
            root,
            "doc/adr/0001-record-architecture-decisions.md",
            NYGARD,
        );
        write(root, "doc/adr/0002-use-postgres.md", "# Use Postgres\n");
        // MADR's first file shares adr-tools' second's name; adr-tools went
        // first, so MADR's folder goes apart too.
        write(
            root,
            "docs/decisions/sub/0002-use-postgres.md",
            "# Postgres\n",
        );
        write(root, "docs/decisions/0003-cache.md", "# Cache\n");
        let found = find(root);
        assert_eq!(
            listed(&found),
            [
                "doc/adr/0001-record-architecture-decisions.md (adr-tools) -> \
                 docs/adr/doc-adr/0001-record-architecture-decisions.md",
                "doc/adr/0002-use-postgres.md (adr-tools) -> docs/adr/doc-adr/0002-use-postgres.md",
                "docs/decisions/0003-cache.md (MADR) -> docs/adr/0003-cache.md",
                "docs/decisions/sub/0002-use-postgres.md (MADR) -> docs/adr/sub/0002-use-postgres.md",
            ]
        );
        let planned = plan(root, &found, None);
        assert_eq!(planned.settings.len(), 1);
        assert_eq!(planned.settings[0].to, "docs/adr/doc-adr");
        assert!(planned.settings[0].creates);

        // A name taken in the folder of its own too isn't moved onto, and the
        // setting stays, since not every ADR would move.
        write(
            root,
            "docs/adr/doc-adr/0002-use-postgres.md",
            "# Already here\n",
        );
        let found = find(root);
        let skipped = &found.files[1];
        assert_eq!(skipped.moves_to, None);
        assert_eq!(
            skipped.reason.as_deref(),
            Some(
                "docs/adr/doc-adr/0002-use-postgres.md already exists, so it isn't moved onto it."
            )
        );
        assert_eq!(found.movable(), 3);
        assert!(plan(root, &found, None).settings.is_empty());
    }

    #[test]
    fn a_file_that_would_sit_too_deep_is_not_moved() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(root, "docs/adr/0001-x.md", "# Mine\n");
        write(root, "adr/0001-x.md", "# Theirs\n");
        write(root, "adr/a/b/0002-y.md", "# Deep\n");
        let found = find(root);
        let deep = found
            .files
            .iter()
            .find(|file| file.path == "adr/a/b/0002-y.md")
            .unwrap();
        assert_eq!(deep.moves_to, None);
        assert_eq!(
            deep.reason.as_deref(),
            Some(
                "docs/adr/adr/a/b/0002-y.md would sit deeper under docs/adr/ than discover reads."
            )
        );
    }

    #[test]
    fn a_plan_for_some_files_leaves_the_setting_alone() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(root, ".adr-dir", "doc/arch\n");
        write(root, "doc/arch/0001-a.md", "# A\n");
        write(root, "doc/arch/0002-b.md", "# B\n");
        let found = find(root);
        let only: HashSet<String> = ["doc/arch/0001-a.md".to_string()].into();
        let planned = plan(root, &found, Some(&only));
        assert_eq!(planned.moves.len(), 1);
        assert_eq!(planned.moves[0].to.as_deref(), Some("docs/adr/0001-a.md"));
        assert!(planned.settings.is_empty());
        let all = plan(root, &found, None);
        assert_eq!(all.settings.len(), 1);
        assert!(!all.settings[0].creates);
        assert_eq!(all.settings[0].from, "doc/arch");
    }

    #[test]
    fn apply_moves_each_file_and_repoints_each_setting() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(root, "doc/adr/0001-record.md", NYGARD);
        write(root, "doc/adr/README.md", "# Decisions\n");
        write(
            root,
            LOG4BRAINS_FILE,
            "project:\n  adrFolder: \"./docs/architecture/decisions/\" # the main one\n",
        );
        write(root, "docs/architecture/decisions/20210101-x.md", "# X\n");
        write(
            root,
            CATALOG_FILE,
            "metadata:\n  annotations:\n    'backstage.io/adr-location': architecture/adrs\n",
        );
        write(root, "architecture/adrs/0005-y.md", "# Y\n");
        let mut planned = plan(root, &find(root), None);
        assert!(planned
            .moves
            .iter()
            .all(|m| m.outcome == MoveOutcome::WouldMove));
        apply(root, &mut planned);
        assert!(
            planned
                .moves
                .iter()
                .all(|m| m.outcome == MoveOutcome::Moved),
            "{planned:#?}"
        );
        assert_eq!(read(root, "docs/adr/0001-record.md"), NYGARD);
        assert_eq!(read(root, "docs/adr/20210101-x.md"), "# X\n");
        assert_eq!(read(root, "docs/adr/0005-y.md"), "# Y\n");
        assert!(!root.join("doc/adr/0001-record.md").exists());
        // The README stays where it was.
        assert!(root.join("doc/adr/README.md").exists());
        assert!(planned
            .settings
            .iter()
            .all(|s| s.outcome == SettingOutcome::Repointed));
        assert_eq!(read(root, ADR_DIR_FILE), "docs/adr\n");
        assert_eq!(
            read(root, LOG4BRAINS_FILE),
            "project:\n  adrFolder: \"./docs/adr/\" # the main one\n"
        );
        assert_eq!(
            read(root, CATALOG_FILE),
            "metadata:\n  annotations:\n    'backstage.io/adr-location': docs/adr\n"
        );
    }

    #[test]
    fn apply_never_moves_onto_a_file_and_then_leaves_the_setting() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(root, ".adr-dir", "doc/arch\nkept\n");
        write(root, "doc/arch/0001-a.md", "# A\n");
        write(root, "doc/arch/0002-b.md", "# B\n");
        let mut planned = plan(root, &find(root), None);
        // Someone writes one destination between the plan and the move.
        write(root, "docs/adr/0002-b.md", "# Not theirs\n");
        apply(root, &mut planned);
        assert_eq!(planned.moves[0].outcome, MoveOutcome::Moved);
        assert_eq!(planned.moves[1].outcome, MoveOutcome::Skipped);
        assert_eq!(
            planned.moves[1].reason.as_deref(),
            Some("docs/adr/0002-b.md already exists, so it isn't moved onto it.")
        );
        assert_eq!(read(root, "docs/adr/0002-b.md"), "# Not theirs\n");
        assert_eq!(read(root, "doc/arch/0002-b.md"), "# B\n");
        assert_eq!(planned.settings[0].outcome, SettingOutcome::NotRepointed);
        assert_eq!(
            planned.settings[0].reason.as_deref(),
            Some("Not every ADR in doc/arch/ moved.")
        );
        assert_eq!(read(root, ADR_DIR_FILE), "doc/arch\nkept\n");

        // With every one moved, the first line changes and the rest stays.
        std::fs::remove_file(root.join("docs/adr/0002-b.md")).unwrap();
        let mut planned = plan(root, &find(root), None);
        apply(root, &mut planned);
        assert_eq!(read(root, ADR_DIR_FILE), "docs/adr\nkept\n");
    }

    #[test]
    fn a_setting_line_that_cant_be_found_is_left_with_a_reason() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        write(
            root,
            LOG4BRAINS_FILE,
            "project: {adrFolder: docs/architecture/decisions}\n",
        );
        write(root, "docs/architecture/decisions/0001-x.md", "# X\n");
        let mut planned = plan(root, &find(root), None);
        apply(root, &mut planned);
        assert_eq!(planned.moves[0].outcome, MoveOutcome::Moved);
        assert_eq!(planned.settings[0].outcome, SettingOutcome::NotRepointed);
        assert_eq!(
            planned.settings[0].reason.as_deref(),
            Some(
                "No `adrFolder: docs/architecture/decisions` line to change; point it at \
                 docs/adr by hand."
            )
        );
    }

    #[test]
    fn apply_uses_git_mv_for_a_tracked_file() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let output = Command::new("git")
                .args(["-c", "user.email=a@b.c", "-c", "user.name=a"])
                .args(args)
                .current_dir(root)
                .output()
                .unwrap();
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        git(&["init", "-q"]);
        write(root, "doc/adr/0001-tracked.md", NYGARD);
        git(&["add", "doc/adr/0001-tracked.md"]);
        git(&["commit", "-q", "-m", "adr"]);
        write(root, "doc/adr/0002-new.md", "# New\n");
        let mut planned = plan(root, &find(root), None);
        apply(root, &mut planned);
        assert!(planned
            .moves
            .iter()
            .all(|m| m.outcome == MoveOutcome::Moved));
        let status = git(&["status", "--porcelain"]);
        assert!(
            status.contains("R  doc/adr/0001-tracked.md -> docs/adr/0001-tracked.md"),
            "{status}"
        );
        assert!(status.contains("?? docs/adr/0002-new.md"), "{status}");
        assert!(status.contains("?? .adr-dir"), "{status}");
    }

    #[test]
    fn with_value_replaces_only_the_named_value() {
        let to = "docs/adr";
        let cases = [
            ("  adrFolder: ./x\n", Some("  adrFolder: docs/adr\n")),
            (
                "  adrFolder:   \"./x\"   # main\r\n",
                Some("  adrFolder:   \"docs/adr\"   # main\r\n"),
            ),
            (
                "    - adrFolder: './x'",
                Some("    - adrFolder: 'docs/adr'"),
            ),
            ("  adrFolder: ./y\n", None),
            ("  # adrFolder: ./x\n", None),
            ("  otherFolder: ./x\n", None),
            ("  adrFolder: \"./x\n", None),
        ];
        for (line, want) in cases {
            assert_eq!(
                with_value(line, "adrFolder", "./x", to).as_deref(),
                want,
                "{line:?}"
            );
        }
        assert_eq!(
            styled("./docs/architecture/decisions/", "docs/adr"),
            "./docs/adr/"
        );
        assert_eq!(styled("architecture", "docs/adr/x"), "docs/adr/x");
    }

    #[test]
    fn numbered_names_and_paths() {
        for name in ["0007-use-postgres", "20210101_title", "adr-12-x", "1.x"] {
            assert!(numbered(name), "{name}");
        }
        for name in ["use-postgres", "adr", "v2-plan", "2023"] {
            assert!(!numbered(name), "{name}");
        }
        assert_eq!(inside("./a/../b/c/"), Some("b/c".to_string()));
        assert_eq!(inside("."), None);
        assert_eq!(
            paths(&find(tempdir().unwrap().path()).files),
            HashSet::new()
        );
    }
}
