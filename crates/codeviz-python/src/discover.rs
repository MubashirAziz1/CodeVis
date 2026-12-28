//! Finds the Python files under a directory and the module each one is imported as.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet},
    path::{Path, PathBuf},
};

use serde::Deserialize;
use walkdir::{DirEntry, WalkDir};

use crate::Error;

#[derive(Debug)]
pub(crate) struct SourceFile {
    pub(crate) path: PathBuf,
    /// The path relative to the analyzed root, `/` between its parts.
    pub(crate) uri: String,
    /// Dotted module path, as segments: `["shop", "services", "orders"]`.
    pub(crate) module: Vec<String>,
    /// Another path it may be imported by: its place under the project's directory,
    /// where that differs (a package inside a directory that is no package itself).
    pub(crate) alias: Option<Vec<String>>,
    /// Whether it is a package's `__init__.py`.
    pub(crate) package: bool,
}

/// A command a project installs: `shop = "shop.cli:main"`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Script {
    pub(crate) name: String,
    pub(crate) module: Vec<String>,
    pub(crate) function: String,
}

/// What was found under the analyzed directory.
#[derive(Debug, Default)]
pub(crate) struct Discovery {
    pub(crate) files: Vec<SourceFile>,
    pub(crate) projects: Vec<PathBuf>,
    pub(crate) scripts: Vec<Script>,
    /// What was skipped, for the person who ran the analysis.
    pub(crate) notes: Vec<String>,
}

/// Files that say a directory is where a project's imports start.
const MARKERS: [&str; 5] = [
    "pyproject.toml",
    "setup.py",
    "setup.cfg",
    "manage.py",
    "requirements.txt",
];

/// Directories that never hold a project's own source.
const NEVER: [&str; 5] = [
    "node_modules",
    "__pycache__",
    "site-packages",
    "__pypackages__",
    "target",
];

pub(crate) fn discover(root: &Path, include_tests: bool) -> Result<Discovery, Error> {
    let mut found = Discovery::default();
    let mut paths = Vec::new();
    let mut projects = BTreeSet::new();
    let mut tests = 0;
    let walk = WalkDir::new(root)
        .sort_by_file_name()
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || !skipped(entry));
    for entry in walk {
        let entry = entry.map_err(|source| Error::Walk {
            root: root.to_path_buf(),
            source,
        })?;
        if !entry.file_type().is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy();
        if MARKERS.contains(&name.as_ref())
            && let Some(dir) = entry.path().parent()
        {
            projects.insert(dir.to_path_buf());
        }
        if entry.path().extension().is_none_or(|e| e != "py") {
            continue;
        }
        if !include_tests && is_test(entry.path().strip_prefix(root).unwrap_or(entry.path())) {
            tests += 1;
            continue;
        }
        paths.push(entry.into_path());
    }
    if projects.is_empty()
        && let Some(around) = enclosing_project(root)
    {
        projects.insert(around);
    }
    if tests > 0 {
        found.notes.push(format!(
            "skipped {tests} test {} (--include-tests analyzes them)",
            if tests == 1 { "file" } else { "files" }
        ));
    }
    for project in &projects {
        let manifest = project.join("pyproject.toml");
        if manifest.is_file() {
            match scripts(&manifest) {
                Ok(scripts) => found.scripts.extend(scripts),
                Err(error) => found
                    .notes
                    .push(format!("no commands read from pyproject.toml: {error}")),
            }
        }
    }
    found.files = name_modules(root, paths, &projects);
    found.projects = projects.into_iter().collect();
    Ok(found)
}

fn skipped(entry: &DirEntry) -> bool {
    if !entry.file_type().is_dir() {
        return false;
    }
    let name = entry.file_name().to_string_lossy();
    let has = |file: &str| entry.path().join(file).is_file();
    name.starts_with('.')
        || NEVER.contains(&name.as_ref())
        || name.ends_with(".egg-info")
        || has("pyvenv.cfg")
        // What a build leaves behind, unless it is a package of that name.
        || (matches!(name.as_ref(), "build" | "dist" | "venv" | "env") && !has("__init__.py"))
}

fn is_test(relative: &Path) -> bool {
    let name = relative
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let in_tests = relative
        .parent()
        .into_iter()
        .flat_map(Path::iter)
        .any(|part| part == "tests" || part == "test");
    in_tests || name.starts_with("test_") || name.ends_with("_test.py") || name == "conftest.py"
}

/// The project a directory with no marker of its own is part of.
fn enclosing_project(root: &Path) -> Option<PathBuf> {
    root.ancestors()
        .take_while(|dir| *dir == root || !dir.join(".git").exists() || has_marker(dir))
        .find(|dir| has_marker(dir))
        .map(Path::to_path_buf)
}

fn has_marker(dir: &Path) -> bool {
    MARKERS.iter().any(|m| dir.join(m).is_file())
}

/// Names each file's module as Python would import it: from the directory above the
/// outermost package it is in, or, outside any package, from its project's directory
/// (or the `src` in it).
fn name_modules(root: &Path, paths: Vec<PathBuf>, projects: &BTreeSet<PathBuf>) -> Vec<SourceFile> {
    let mut packages: HashMap<PathBuf, bool> = HashMap::new();
    let mut is_package = |dir: &Path| {
        *packages
            .entry(dir.to_path_buf())
            .or_insert_with(|| dir.join("__init__.py").is_file())
    };
    let mut taken: HashSet<Vec<String>> = HashSet::new();
    let mut files = Vec::new();
    for path in paths {
        let Some(dir) = path.parent() else { continue };
        let project = dir
            .ancestors()
            .find(|a| projects.contains(*a))
            .unwrap_or(root);
        let src = project.join("src");
        let under_src = path.starts_with(&src) && !is_package(&src);
        let base = if under_src { src.as_path() } else { project };

        let mut top = dir;
        while is_package(top)
            && let Some(above) = top.parent()
        {
            top = above;
        }
        let inside = is_package(dir);
        let from_base = segments(&path, base);
        let mut module = if inside && !under_src {
            segments(&path, top)
        } else {
            from_base.clone()
        };
        if module.is_empty() {
            // The `__init__.py` of a directory imports start from.
            module = dir
                .file_name()
                .map(|n| vec![segment(&n.to_string_lossy())])
                .unwrap_or_default();
        }
        if taken.contains(&module) {
            // Two projects in one repository each with an `app`, say.
            let whole = segments(&path, root);
            module = if whole.is_empty() || taken.contains(&whole) {
                let last = module.pop().unwrap_or_default();
                let n = (1..=taken.len()).find(|n| {
                    let mut candidate = module.clone();
                    candidate.push(format!("{last}{{variant#{n}}}"));
                    !taken.contains(&candidate)
                });
                module.push(format!("{last}{{variant#{}}}", n.unwrap_or(1)));
                module
            } else {
                whole
            };
        }
        taken.insert(module.clone());
        files.push(SourceFile {
            uri: path
                .strip_prefix(root)
                .unwrap_or(&path)
                .iter()
                .map(|s| s.to_string_lossy())
                .collect::<Vec<_>>()
                .join("/"),
            alias: (from_base != module && !from_base.is_empty()).then_some(from_base),
            package: path.file_name().is_some_and(|n| n == "__init__.py"),
            module,
            path,
        });
    }
    files
}

/// `base/shop/cli.py` → `["shop", "cli"]`; `base/shop/__init__.py` → `["shop"]`.
fn segments(path: &Path, base: &Path) -> Vec<String> {
    let relative = path.strip_prefix(base).unwrap_or(path).with_extension("");
    let mut names: Vec<String> = relative
        .iter()
        .map(|s| segment(&s.to_string_lossy()))
        .collect();
    if names.last().is_some_and(|last| last == "__init__") {
        names.pop();
    }
    names
}

/// A file or directory name made safe for an id, which holds no whitespace and
/// separates names with dots.
fn segment(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_whitespace() || c == '.' {
                '_'
            } else {
                c
            }
        })
        .collect()
}

#[derive(Deserialize, Default)]
struct Manifest {
    #[serde(default)]
    project: Project,
    #[serde(default)]
    tool: Tool,
}

#[derive(Deserialize, Default)]
struct Project {
    #[serde(default)]
    scripts: BTreeMap<String, String>,
    #[serde(default, rename = "gui-scripts")]
    gui_scripts: BTreeMap<String, String>,
}

#[derive(Deserialize, Default)]
struct Tool {
    #[serde(default)]
    poetry: Poetry,
}

#[derive(Deserialize, Default)]
struct Poetry {
    #[serde(default)]
    scripts: BTreeMap<String, toml::Value>,
}

/// The commands a manifest installs, as `name = "module:function"`.
fn scripts(manifest: &Path) -> Result<Vec<Script>, Error> {
    let text = std::fs::read_to_string(manifest).map_err(|source| Error::Io {
        path: manifest.to_path_buf(),
        source,
    })?;
    let manifest: Manifest = toml::from_str(&text).map_err(|source| Error::Manifest {
        path: manifest.to_path_buf(),
        source,
    })?;
    let poetry = manifest
        .tool
        .poetry
        .scripts
        .into_iter()
        .filter_map(|(name, value)| Some((name, value.as_str()?.to_owned())));
    Ok(manifest
        .project
        .scripts
        .into_iter()
        .chain(manifest.project.gui_scripts)
        .chain(poetry)
        .filter_map(|(name, target)| {
            let target = target.split('[').next()?.trim();
            let (module, function) = target.split_once(':')?;
            Some(Script {
                name,
                module: module.split('.').map(str::to_owned).collect(),
                function: function.to_owned(),
            })
        })
        .collect())
}
