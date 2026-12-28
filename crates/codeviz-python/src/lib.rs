//! Python producer for codeviz: builds an IR [`Document`] from Python source with
//! tree-sitter.
//!
//! [`analyze`] finds every Python file under a directory, names each as Python imports
//! it, and follows names across files: imports and re-exports, `self`, declared types,
//! what constructors and functions return, fields, inheritance and protocols. With
//! [`Resolver::Checker`], a Python type checker is asked where the names are defined that
//! this leaves open, guesses at or finds several candidates for. A method call on a value
//! whose type nothing reveals is left unresolved: it is far more often `list.append` or
//! `dict.get` than a method of ours with the same name. What a parameter with no
//! annotation is, going by what callers pass, is marked [`Certainty::Inferred`].
//!
//! Control flow is mapped onto IR steps: `if`/`match`/`try` → branch, loops and
//! comprehensions → loop, `return`/`raise` → exit, `asyncio.gather` → steps that run
//! together. A call propagates when an exception raised somewhere in what it calls is
//! caught by no `try` on the way. Functions passed by name and lambdas passed as
//! arguments become handoffs. Routes of the common web frameworks, commands, tasks and
//! each program's `main` become entries.
//!
//! [`Certainty::Inferred`]: codeviz_ir::Certainty::Inferred

// Units, classes and modules refer to each other by index into the tables of the one
// extraction they are in, and every index is made by pushing onto its table.
#![allow(
    clippy::indexing_slicing,
    reason = "indices into the extraction's own tables"
)]

mod body;
mod discover;
mod entries;
mod extract;
mod flow;
mod hash;
mod newer;
mod raises;
mod resolve;
mod routes;
mod server;
mod syntax;
mod types;
mod value;

use std::path::{Path, PathBuf};

use codeviz_ir::{Document, Producer};

pub use server::{Checker, checker_names};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct AnalyzeOptions {
    /// Include test files: those in `tests` directories, `test_*.py`, `*_test.py` and
    /// `conftest.py`.
    pub include_tests: bool,
    pub resolver: Resolver,
}

/// How call sites find what they call.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Resolver {
    /// From the syntax alone: fast, and needs nothing installed.
    #[default]
    Syntax,
    /// From the syntax, and a Python type checker for what that does not settle.
    Checker(Checker),
}

#[derive(Debug)]
pub struct Analysis {
    pub document: Document,
    pub files_parsed: usize,
    /// What was analyzed, and what was skipped or resolved less well than asked, in
    /// lines to show whoever ran it.
    pub notes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no Python files found under {}", .0.display())]
    NoFiles(PathBuf),
    #[error("failed to read {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse manifest {}", path.display())]
    Manifest {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
    #[error("failed to walk {}", root.display())]
    Walk {
        root: PathBuf,
        #[source]
        source: walkdir::Error,
    },
    #[error("tree-sitter could not parse {}", .0.display())]
    Parse(PathBuf),
    #[error("incompatible tree-sitter grammar")]
    Language(#[from] tree_sitter::LanguageError),
    #[error("cannot run {name}")]
    Checker {
        name: &'static str,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot start a thread to analyze on")]
    Thread(#[source] std::io::Error),
    #[error("the analysis panicked")]
    Panicked,
}

/// Room for walking deeply nested source: generated Python nests expressions thousands
/// deep, and each level is a call.
const STACK: usize = 256 * 1024 * 1024;

/// Builds an IR document for the Python files under `root`.
///
/// # Errors
/// Fails if there are none, or one cannot be read or parsed, or a type checker was
/// asked for and cannot be run. What a type checker fails on is resolved from the
/// syntax, and a note says so.
pub fn analyze(root: &Path, options: &AnalyzeOptions) -> Result<Analysis, Error> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .stack_size(STACK)
            .spawn_scoped(scope, || produce(root, options))
            .map_err(Error::Thread)?
            .join()
            .map_err(|_| Error::Panicked)?
    })
}

fn produce(root: &Path, options: &AnalyzeOptions) -> Result<Analysis, Error> {
    let found = discover::discover(root, options.include_tests)?;
    if found.files.is_empty() {
        return Err(Error::NoFiles(root.to_path_buf()));
    }
    let mut notes = vec![summary(&found)];
    notes.extend(part_of_project(root, &found.projects));
    notes.extend(found.notes);

    let mut extractor = extract::Extractor::new()?;
    let mut texts = Vec::with_capacity(found.files.len());
    for file in &found.files {
        let source = std::fs::read(&file.path).map_err(|source| Error::Io {
            path: file.path.clone(),
            source,
        })?;
        extractor.extract(&source, file)?;
        // A file in another encoding has names, but no columns a server would agree on.
        if let Ok(text) = String::from_utf8(source) {
            texts.push(server::Text {
                uri: file.uri.clone(),
                path: file.path.clone(),
                source: text,
            });
        }
    }
    let mut extraction = extractor.finish();
    if !extraction.broken.is_empty() {
        notes.push(broken(&extraction.broken));
    }
    resolve::disambiguate(&mut extraction);
    let answers = match &options.resolver {
        Resolver::Syntax => None,
        Resolver::Checker(checker) => Some(server::ask(
            checker,
            root,
            &found.projects,
            &texts,
            &extraction,
            &resolve::unsettled(&extraction),
            &mut notes,
        )?),
    };

    let mut document = Document::new(Producer {
        name: env!("CARGO_PKG_NAME").to_owned(),
        version: env!("CARGO_PKG_VERSION").to_owned(),
    });
    document.root = Some(format!("file://{}", root.display()));
    resolve::assemble(&extraction, &found.scripts, answers.as_ref(), &mut document);
    document.canonicalize();
    Ok(Analysis {
        document,
        files_parsed: found.files.len(),
        notes,
    })
}

fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// `2 top-level packages, 1 script in 1 project, 41 files`: the first note.
fn summary(found: &discover::Discovery) -> String {
    let mut packages: Vec<&String> = found
        .files
        .iter()
        .filter(|f| f.module.len() > 1 || f.package)
        .filter_map(|f| f.module.first())
        .collect();
    packages.sort_unstable();
    packages.dedup();
    let modules = found
        .files
        .iter()
        .filter(|f| f.module.len() == 1 && !f.package);
    format!(
        "{}, {} in {}, {}",
        count(packages.len(), "top-level package", "top-level packages"),
        count(modules.count(), "top-level module", "top-level modules"),
        count(found.projects.len().max(1), "project", "projects"),
        count(found.files.len(), "file", "files"),
    )
}

/// `analyzing only shop/api of the project around it`, when `root` is inside one.
fn part_of_project(root: &Path, projects: &[PathBuf]) -> Option<String> {
    let inside = root.strip_prefix(projects.first()?).ok()?;
    (!inside.as_os_str().is_empty()).then(|| {
        let inside = inside.display().to_string().replace('\\', "/");
        format!("analyzing only {inside} of the project around it")
    })
}

/// Which files have something in them this does not parse.
fn broken(files: &[String]) -> String {
    const NAMED: usize = 3;
    let named = files
        .iter()
        .take(NAMED)
        .cloned()
        .collect::<Vec<_>>()
        .join(", ");
    let more = files.len().saturating_sub(NAMED);
    let more = if more > 0 {
        format!(" and {more} more")
    } else {
        String::new()
    };
    format!("parts of {named}{more} do not parse as Python 3 and are left out")
}
