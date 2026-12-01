mod tree;

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};

use tree::{Tree, clear, git, output, real_parent};
use typst_redline::{
    Anchor, Change, ChangeKind, Commit, History, Moves, OLD_DIR, Options, PREAMBLE, PREAMBLE_PATH, Placed, PlacedKind,
    Redline, Side, Version, composite, preamble_takes_moves, project_files, redline,
};

const USAGE: &str = "\
typst-redline: mark changes between two versions of a Typst document

Usage:
  typst-redline <file.typ> [--since <rev>] [--to <rev>] [options] [-- <typst args>]
  typst-redline <old> <new> [options] [-- <typst args>]

With one file, the old version is the file at git revision --since (default
HEAD) and the new version is the working copy, or the file at --to. --since
A..B is --since A --to B; --since A...B compares the merge base of A and B
with B. With two files, each is a path or REV:PATH (:PATH for the index).
Without a file, in a terminal, it asks for the file and the old version.

--mark-reviewed records HEAD as reviewed for the file, in a local git ref
under refs/typst-redline/reviewed/, and makes no PDF. --since reviewed then
compares with that commit, unless git already resolves `reviewed` as a branch,
tag or other revision, which then takes its place. --show-reviewed prints the
hash of the commit that --since reviewed compares with, or nothing if there is
none; outside a git repository it is an error.

Versions:
  --since <rev>, --to <rev>
                        The old and the new version of one file (see above)
  -r <rev>              As in latexdiff-vc: -r A is --since A, and
                        -r A -r B is --since A --to B
  -L, --label <text>    Name the old version in the PDF; given twice, the old
                        and then the new version
  --root <dir>          Project root (default: TYPST_ROOT, else the directory
                        of each file)

What to mark:
  --no-moves            Show moved text as deleted at its old place and
                        inserted at its new place
  --each-commit         Colour each change by the commit that made it, for at
                        most 6 commits between the two versions (one file
                        only)
  --steps <revs|n>      Colour each change by the step that made it: the steps
                        end at the given revisions, separated by commas, and
                        at the new version. With a number n from 2 to 6, the
                        tool splits the commits, and then the uncommitted
                        changes, into n steps that change about the same
                        amount of the document (one file only)
  --math-markup <mode>  fine (default): mark the changed parts of a formula,
                        or the formula whole where most of it changed; whole:
                        mark every changed formula whole

How marks look:
  -t, --type <name>     Start from a latexdiff markup type: UNDERLINE, COLOR,
                        CULINECHBAR, CCHANGEBAR or CHANGEBAR
  --style <key=value|file.typ>
                        Change one setting, such as --style del=green or
                        --style strike=none, or several from a file holding a
                        dictionary such as (del: green, bars: none).
                        Repeatable; later values win. The keys are in
                        docs/styling.md and at the top of --show-preamble.
                        .typst-redline.typ in the document's folder or above
                        and typst-redline/style.typ in the user's settings
                        apply first
  --graphics-markup <both|new-only|none>
                        A changed formula, figure, table, code block or
                        drawing, as in latexdiff: both (default) shows the
                        old one and the new one framed, new-only only the new
                        one, none only the new one without frame or colour
  -p, --preamble <file> Replace the built-in styling whole
  --show-preamble       Print the built-in preamble, to start one of your own

Output:
  -o, --output <pdf>    Output PDF (default: <name>.redline.pdf next to the new file)
  --layout <layout>     inline (default): the new version with changes marked;
                        side-by-side: changed pages of the old and the new
                        version next to each other (needs Typst 0.14 or later,
                        and an old version that compiles)
  --only-changes        Keep only the pages with marks and the summary, with
                        the page numbers of the full document (needs Typst
                        0.12 or later; side-by-side shows only those pages
                        anyway)
  --keep-typ            Keep the generated project and print its path on stderr;
                        the marked source is at the new file's path inside it
  --typst <path>        typst executable (default: typst)

Without a PDF:
  --mark-reviewed       Record HEAD as reviewed for the file (see above)
  --show-reviewed       Print the commit --since reviewed uses (see above)
  --list-files          Print the files the document is made of, one path per
                        line
  -V, --version         Print the version
  -h, --help            Print this help

Arguments after -- are passed to `typst compile`.
";

struct Args {
    files: Vec<String>,
    since: Option<String>,
    to: Option<String>,
    output: Option<PathBuf>,
    root: Option<PathBuf>,
    /// The root comes from `TYPST_ROOT`.
    root_env: bool,
    preamble: Option<PathBuf>,
    /// The values of --style, in order.
    styles: Vec<String>,
    style_type: Option<String>,
    graphics_markup: Option<String>,
    typst: String,
    keep: bool,
    side_by_side: bool,
    only_changes: bool,
    steps: Option<StepArg>,
    mark_reviewed: bool,
    show_reviewed: bool,
    list_files: bool,
    no_moves: bool,
    /// Labels of the old and the new version given with `-L`.
    labels: Vec<String>,
    /// Mark the changed parts of a formula rather than the formula whole.
    fine_math: bool,
    typst_args: Vec<String>,
}

/// How changes are grouped into steps, each marked in its own colour.
enum StepArg {
    EachCommit,
    /// This many steps that change about the same amount.
    Count(usize),
    /// The revisions where steps end, but the last.
    Revs(Vec<String>),
}

impl StepArg {
    fn parse(v: &str) -> Result<StepArg, String> {
        // Git abbreviates hashes to at least four digits.
        if v.len() < 4 && v.chars().all(|c| c.is_ascii_digit()) {
            return match v.parse() {
                Ok(n @ 2..=MAX_STEPS) => Ok(StepArg::Count(n)),
                _ => Err(format!(
                    "--steps takes a number of steps from 2 to {MAX_STEPS}, or revisions separated by commas"
                )),
            };
        }
        let revs: Vec<String> = v.split(',').map(|r| r.trim().to_string()).collect();
        if revs.iter().any(String::is_empty) {
            return Err(format!("--steps {v}: an empty revision"));
        }
        Ok(StepArg::Revs(revs))
    }

    fn option(&self) -> &'static str {
        match self {
            StepArg::EachCommit => "--each-commit",
            _ => "--steps",
        }
    }
}

/// The most steps the preamble has colours for.
const MAX_STEPS: usize = 6;

enum Parsed {
    Run(Box<Args>),
    Print(String),
    /// No file is given and the user is to choose one; `file_only` if the
    /// options already fix the old version.
    Pick {
        file_only: bool,
        root: Option<PathBuf>,
    },
}

/// `interactive`: a missing file is chosen by the user rather than an error.
fn parse_args(argv: &[String], interactive: bool) -> Result<Parsed, String> {
    let mut a = Args {
        files: vec![],
        since: None,
        to: None,
        output: None,
        root: None,
        root_env: false,
        preamble: None,
        styles: vec![],
        style_type: None,
        graphics_markup: None,
        typst: "typst".into(),
        keep: false,
        side_by_side: false,
        only_changes: false,
        steps: None,
        mark_reviewed: false,
        show_reviewed: false,
        list_files: false,
        no_moves: false,
        labels: vec![],
        fine_math: true,
        typst_args: vec![],
    };
    let mut revs = vec![];
    let mut it = argv.iter().cloned();
    while let Some(arg) = it.next() {
        let mut val = || it.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Print(USAGE.into())),
            "-V" | "--version" => {
                let version = format!("typst-redline {}\n", env!("CARGO_PKG_VERSION"));
                return Ok(Parsed::Print(version));
            }
            "--since" => a.since = Some(val()?),
            "--to" => a.to = Some(val()?),
            "-r" => revs.push(val()?),
            "-L" | "--label" => a.labels.push(val()?),
            "-o" | "--output" => a.output = Some(val()?.into()),
            "--root" => a.root = Some(val()?.into()),
            "-p" | "--preamble" => a.preamble = Some(val()?.into()),
            "--style" => a.styles.push(val()?),
            "-t" | "--type" => a.style_type = Some(val()?),
            "--show-preamble" => return Ok(Parsed::Print(PREAMBLE.into())),
            "--typst" => a.typst = val()?,
            "--keep-typ" => a.keep = true,
            "--each-commit" | "--steps" => {
                if a.steps.is_some() {
                    return Err("give one of --each-commit and --steps".into());
                }
                a.steps = Some(match arg.as_str() {
                    "--steps" => StepArg::parse(&val()?)?,
                    _ => StepArg::EachCommit,
                });
            }
            "--mark-reviewed" => a.mark_reviewed = true,
            "--show-reviewed" => a.show_reviewed = true,
            "--list-files" => a.list_files = true,
            "--no-moves" => a.no_moves = true,
            "--graphics-markup" => a.graphics_markup = Some(val()?),
            "--only-changes" => a.only_changes = true,
            "--math-markup" => {
                a.fine_math = match val()?.as_str() {
                    "fine" => true,
                    "whole" => false,
                    m => return Err(format!("unknown math markup {m}; give fine or whole")),
                }
            }
            "--layout" => {
                a.side_by_side = match val()?.as_str() {
                    "inline" => false,
                    "side-by-side" => true,
                    l => return Err(format!("unknown layout {l}; give inline or side-by-side")),
                }
            }
            "--" => a.typst_args.extend(it.by_ref()),
            s if s.starts_with('-') => return Err(unknown_option(s)),
            _ => a.files.push(arg),
        }
    }
    if !revs.is_empty() {
        if revs.len() > 2 || a.since.is_some() || a.to.is_some() {
            return Err("give -r once or twice, and not with --since or --to".into());
        }
        a.to = revs.get(1).cloned();
        a.since = revs.into_iter().next();
    }
    // The side-by-side layout shows only pages with changes anyway.
    a.only_changes &= !a.side_by_side;
    if a.labels.len() > 2 {
        return Err("give -L once for the old version, or twice for the old and the new".into());
    }
    if a.root.is_none() {
        a.root = std::env::var_os("TYPST_ROOT")
            .filter(|r| !r.is_empty())
            .map(PathBuf::from);
        a.root_env = a.root.is_some();
    }
    if interactive && a.files.is_empty() {
        return Ok(Parsed::Pick {
            file_only: a.since.is_some() || a.to.is_some() || a.mark_reviewed || a.show_reviewed || a.list_files,
            root: a.root,
        });
    }
    if let Some(o) = &a.output
        && o.extension().is_some_and(|e| !e.eq_ignore_ascii_case("pdf"))
    {
        return Err(format!(
            "the output {} is not a .pdf file; typst-redline writes a PDF",
            o.display()
        ));
    }
    if a.files.len() > 2 {
        return Err(format!(
            "{} files given ({}); give one or two, and quote a path that contains spaces",
            a.files.len(),
            a.files.join(", ")
        ));
    }
    if a.to.is_some() && a.since.as_deref().is_some_and(|s| s.contains("..")) {
        return Err("--to (or a second -r) cannot be combined with a range in --since (or -r)".into());
    }
    if [a.mark_reviewed, a.show_reviewed, a.list_files]
        .iter()
        .filter(|s| **s)
        .count()
        > 1
    {
        return Err("give one of --mark-reviewed, --show-reviewed and --list-files".into());
    }
    for (set, opt) in [
        (a.mark_reviewed, "--mark-reviewed"),
        (a.show_reviewed, "--show-reviewed"),
        (a.list_files, "--list-files"),
    ] {
        if set && (a.files.len() != 1 || a.since.is_some() || a.to.is_some()) {
            return Err(format!("{opt} takes one file and no --since/--to (or -r)"));
        }
        if let Some(s) = &a.steps
            && set
        {
            return Err(format!("{opt} makes no PDF, so it takes no {}", s.option()));
        }
    }
    if let Some(s) = &a.steps
        && a.files.len() != 1
    {
        return Err(format!("{} works with one file, not with two", s.option()));
    }
    match (a.files.len(), &a.since, &a.to) {
        (1, _, _) | (2, None, None) => Ok(Parsed::Run(Box::new(a))),
        _ => Err("give one file, or two files without --since/--to (or -r)".into()),
    }
}

/// The usage error for an unknown option, which for an option of latexdiff
/// says what takes its place.
fn unknown_option(s: &str) -> String {
    let hint = match s {
        "--pdf" | "--ps" | "--postscript" => "typst-redline always writes a PDF",
        "--flatten" => "included files are always compared",
        "--git" => "revisions are read with git; give them with --since and --to, or -r",
        "--force" => "an existing output file is overwritten",
        _ => return format!("unknown option {s}"),
    };
    format!("unknown option {s}: {hint}")
}

/// One side of the comparison: `entry` in `tree`, whose working-tree
/// location is `file`.
struct Spec {
    tree: Tree,
    root: PathBuf,
    entry: String,
    file: PathBuf,
    label: String,
}

/// `file` in the working tree (`rev` = `None`), the index (`Some("")`) or a
/// git revision, in a tree rooted at `root` or the file's directory.
fn spec(file: &Path, rev: Option<&str>, root: Option<&Path>, label: String) -> Result<Spec, String> {
    let file = std::path::absolute(file).map_err(|e| e.to_string())?;
    if rev.is_none() && !file.exists() {
        return Err(format!("{} does not exist", file.display()));
    }
    let root = std::path::absolute(root.unwrap_or(file.parent().unwrap())).map_err(|e| e.to_string())?;
    if !root.is_dir() {
        return Err(format!("the root {} is not a directory", root.display()));
    }
    if rev.is_none() && file.is_dir() {
        return Err(format!(
            "{} is a directory; give the document's main .typ file in it",
            file.display()
        ));
    }
    // Through a symbolic link, such as /var to /private/var on macOS, the
    // root can be written differently from the file's path.
    let canonical = || {
        let dir = std::fs::canonicalize(file.parent()?).ok()?;
        let path = dir.join(file.file_name()?);
        Some(
            path.strip_prefix(std::fs::canonicalize(&root).ok()?)
                .ok()?
                .to_path_buf(),
        )
    };
    let entry = file
        .strip_prefix(&root)
        .map(Path::to_path_buf)
        .ok()
        .or_else(canonical)
        .ok_or_else(|| format!("{} is not inside the root {}", file.display(), root.display()))?
        .iter()
        .map(|c| c.to_string_lossy())
        .collect::<Vec<_>>()
        .join("/");
    let tree = match rev {
        None => Tree::Dir(root.clone()),
        Some(rev) => {
            // Files of the root outside the repository have no old version.
            let here = file.parent().filter(|d| d.is_dir()).unwrap_or(&root);
            let top = PathBuf::from(git_text(here, &["rev-parse", "--show-toplevel"])?);
            let canonical = |p: &Path| std::fs::canonicalize(p).ok();
            if canonical(&root)
                .zip(canonical(&top))
                .is_some_and(|(r, t)| !r.starts_with(t))
            {
                return Err(format!(
                    "the root {} is outside the git repository {} that holds {}; give a root inside the repository with --root, or compare two files",
                    root.display(),
                    top.display(),
                    file.display()
                ));
            }
            let out = output(git(&root).args(["rev-parse", "--show-toplevel", "--show-prefix"]))?;
            if !rev.is_empty() {
                output(git(&root).args(["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")]))
                    .map_err(|_| {
                        format!("git: no commit {rev}; give a commit hash, tag or branch, as listed by git log --oneline --decorate")
                    })?;
            }
            let out = String::from_utf8_lossy(&out);
            let mut lines = out.lines();
            Tree::Git {
                repo: lines.next().unwrap_or_default().into(),
                prefix: lines.next().unwrap_or_default().into(),
                rev: (!rev.is_empty()).then(|| rev.to_string()),
            }
        }
    };
    Ok(Spec {
        tree,
        root,
        entry,
        file,
        label,
    })
}

fn git_text(dir: &Path, args: &[&str]) -> Result<String, String> {
    Ok(String::from_utf8_lossy(&output(git(dir).args(args))?)
        .trim()
        .to_string())
}

/// A path, or `REV:PATH` with PATH relative to the repository root unless it
/// starts with `./` or `../`.
fn spec_arg(arg: &str, root: Option<&Path>) -> Result<Spec, String> {
    let Some((rev, path)) = arg.split_once(':').filter(|_| !Path::new(arg).exists()) else {
        return spec(Path::new(arg), None, root, arg.into());
    };
    let base = if path.starts_with("./") || path.starts_with("../") {
        PathBuf::from(".")
    } else {
        git_text(Path::new("."), &["rev-parse", "--show-toplevel"])?.into()
    };
    let label = if rev.is_empty() { "index" } else { rev };
    spec(&base.join(path), Some(rev), root, label.into())
}

fn specs(a: &Args, reviewed: Option<&str>) -> Result<(Spec, Spec), String> {
    let root = a.root.as_deref();
    if a.files.len() == 2 {
        let (mut old, mut new) = (spec_arg(&a.files[0], root)?, spec_arg(&a.files[1], root)?);
        if a.files.iter().all(|f| f == &old.label || f == &new.label) {
            (old.label, new.label) = short_labels(&old.label, &new.label);
        }
        return Ok((old, new));
    }
    let file = std::path::absolute(&a.files[0]).map_err(|e| e.to_string())?;
    let file = file.as_path();
    let since = reviewed.or(a.since.as_deref()).unwrap_or("HEAD");
    // As in git, an omitted end of a range is HEAD.
    fn head(r: &str) -> &str {
        if r.is_empty() { "HEAD" } else { r }
    }
    let (old, to) = match (since.split_once("..."), since.split_once("..")) {
        (Some((x, y)), _) => {
            let base = git_text(file.parent().unwrap(), &["merge-base", head(x), head(y)])?;
            (base, Some(head(y)))
        }
        (None, Some((x, y))) => (head(x).to_string(), Some(head(y))),
        _ => (since.to_string(), a.to.as_deref()),
    };
    let new = match to {
        Some(to) => spec(file, Some(to), root, to.into())?,
        None => spec(file, None, root, "working tree".into())?,
    };
    let label = if reviewed.is_some() { "reviewed" } else { &old };
    let mut old = spec(file, Some(&old), root, label.into())?;
    if old.tree.read(&old.entry).is_none()
        && let Some(path) = renamed(&old, to)
    {
        old.entry = path;
    }
    Ok((old, new))
}

/// The ref that records the commit marked as reviewed for the file at
/// `path` from the repository's top level. Every character but ASCII letters,
/// digits, `-`, `_` and `/` is percent-encoded, which keeps the names
/// distinct and valid for git.
fn reviewed_ref(path: &str) -> String {
    let mut name = String::from("refs/typst-redline/reviewed/");
    for c in path.chars() {
        if c.is_ascii_alphanumeric() || "-_/".contains(c) {
            name.push(c);
        } else {
            name.extend(c.to_string().bytes().map(|b| format!("%{b:02X}")));
        }
    }
    name
}

/// The file's path from the repository's top level as git records it, which
/// on a case-insensitive filesystem can differ in case from `file`; `None` if
/// git does not track it.
fn git_path(file: &Path) -> Result<Option<String>, String> {
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    let spec = format!(":(icase,literal){name}");
    let out = output(git(file.parent().unwrap()).args(["ls-files", "--full-name", "-z", "--", &spec]))?;
    let out = String::from_utf8_lossy(&out);
    let paths: Vec<&str> = out.split('\0').filter(|p| !p.is_empty()).collect();
    let exact = paths.iter().find(|p| p.rsplit('/').next() == Some(&*name));
    Ok(exact.or(paths.first()).map(|p| p.to_string()))
}

/// The commit marked as reviewed for `file`, and the commit of the revision
/// named `reviewed` if git resolves one.
fn reviewed_commits(file: &str) -> Result<(Option<String>, Option<String>), String> {
    let file = std::path::absolute(file).map_err(|e| e.to_string())?;
    let dir = file.parent().unwrap();
    let marked = git_path(&file)?.and_then(|p| {
        let commit = format!("{}^{{commit}}", reviewed_ref(&p));
        git_text(dir, &["rev-parse", "--verify", "--quiet", &commit]).ok()
    });
    let named = git_text(dir, &["rev-parse", "--verify", "--quiet", "reviewed^{commit}"]).ok();
    Ok((marked, named))
}

/// The commit `--since reviewed` compares with, or nothing if there is none.
fn show_reviewed(a: &Args) -> Result<String, String> {
    let (marked, named) = reviewed_commits(&a.files[0])?;
    Ok(named.or(marked).unwrap_or_default())
}

/// The commit marked as reviewed for the file, if `--since reviewed` refers
/// to it: when git resolves no revision named `reviewed`.
fn since_reviewed(a: &Args) -> Result<Option<String>, String> {
    if a.files.len() != 1 || a.since.as_deref() != Some("reviewed") {
        return Ok(None);
    }
    let (marked, named) = reviewed_commits(&a.files[0])?;
    let dir = std::path::absolute(&a.files[0]).map_err(|e| e.to_string())?;
    let dir = dir.parent().unwrap();
    if named.is_some() {
        if marked.is_some() {
            let name = git_text(dir, &["rev-parse", "--symbolic-full-name", "reviewed"]).unwrap_or_default();
            let name = if name.is_empty() {
                "the revision reviewed"
            } else {
                &name
            };
            eprintln!("note: --since reviewed uses {name}; the commit marked with --mark-reviewed is ignored");
        }
        return Ok(None);
    }
    marked.map(Some).ok_or_else(|| {
        format!(
            "no commit is marked as reviewed for {0}; mark the last commit with: typst-redline {0} --mark-reviewed",
            a.files[0]
        )
    })
}

/// The paths of the files the document in the working tree is made of.
fn list_files(a: &Args) -> Result<String, String> {
    let paths: Vec<String> = document_files(Path::new(&a.files[0]), a.root.as_deref())?
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    Ok(paths.join("\n"))
}

/// The absolute paths of the files the document `file` in the working tree
/// is made of, in a project rooted at `root` or the file's folder.
fn document_files(file: &Path, root: Option<&Path>) -> Result<Vec<PathBuf>, String> {
    let spec = spec(file, None, root, String::new())?;
    let read = |p: &str| spec.tree.read(p);
    let version = Version {
        label: String::new(),
        entry: spec.entry.clone(),
        read: &read,
    };
    Ok(project_files(&version, None)
        .iter()
        .map(|f| f.split('/').fold(spec.root.clone(), |p, c| p.join(c)))
        .collect())
}

/// Record HEAD as reviewed for the file and say so.
fn mark_reviewed(a: &Args) -> Result<String, String> {
    let file = &a.files[0];
    let path = std::path::absolute(file).map_err(|e| e.to_string())?;
    let dir = path.parent().unwrap();
    let head = git_text(dir, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let name = git_path(&path)?
        .filter(|p| {
            git(dir)
                .args(["cat-file", "-e", &format!("{head}:{p}")])
                .output()
                .is_ok_and(|o| o.status.success())
        })
        .ok_or_else(|| format!("{file} is not in the last commit, so there is nothing to mark as reviewed"))?;
    let refname = reviewed_ref(&name);
    output(git(dir).args(["update-ref", "-m", "typst-redline --mark-reviewed", &refname, &head]))?;
    // The document's files at HEAD, and the file itself in case git records
    // it in a different case than given.
    let spec = spec(&path, Some(&head), a.root.as_deref(), String::new())?;
    let read = |p: &str| spec.tree.read(p);
    let version = Version {
        label: String::new(),
        entry: spec.entry.clone(),
        read: &read,
    };
    let Tree::Git { repo, prefix, .. } = &spec.tree else {
        unreachable!()
    };
    let files = project_files(&version, None)
        .into_iter()
        .map(|f| format!("{prefix}{f}"));
    let status = ["status", "--porcelain", "--untracked-files=no", "--"];
    if !output(git(repo).args(status).arg(&name).args(files))?.is_empty() {
        eprintln!("note: the document has uncommitted changes, which the mark does not cover");
    }
    let short = git_text(dir, &["rev-parse", "--short", &head])?;
    Ok(format!("marked {short} as reviewed for {file} in {refname}"))
}

/// Two paths labelled by as many of their last parts as tell them apart.
fn short_labels(a: &str, b: &str) -> (String, String) {
    fn parts(l: &str) -> Vec<&str> {
        l.split(['/', '\\']).filter(|p| !p.is_empty()).rev().collect()
    }
    let (a, b) = (parts(a), parts(b));
    let k = (1..a.len().max(b.len())).find(|&k| a[..k.min(a.len())] != b[..k.min(b.len())]);
    let short = |p: &[&str]| {
        p[..k.unwrap_or(p.len()).min(p.len())]
            .iter()
            .rev()
            .cloned()
            .collect::<Vec<_>>()
            .join("/")
    };
    (short(&a), short(&b))
}

/// The path of the old version's entry if git sees it renamed in the new one.
fn renamed(old: &Spec, to: Option<&str>) -> Option<String> {
    let Tree::Git { repo, prefix, rev } = &old.tree else {
        return None;
    };
    let mut cmd = git(repo);
    cmd.args(["diff", "-M", "--name-status", "-z", rev.as_deref()?]);
    cmd.args(to);
    let out = String::from_utf8(output(&mut cmd).ok()?).ok()?;
    let fields: Vec<&str> = out.split('\0').collect();
    let target = format!("{prefix}{}", old.entry);
    fields
        .windows(3)
        .find(|w| w[0].starts_with('R') && w[2] == target)
        .and_then(|w| w[1].strip_prefix(prefix.as_str()))
        .map(str::to_string)
}

/// The fallbacks applied, tried in turn until one compiles: a frame cannot
/// hold content that sets the page, marks inside code can break functions
/// that inspect their body, and deleted code can fail (the old version it is
/// evaluated in fails on its own). The preamble reads them from the input
/// `redline-fallback`, and the summary says what each changes.
const LADDER: [&[&str]; 6] = [
    &[],
    &["states"],
    &["frames"],
    &["frames", "names"],
    &["frames", "whole"],
    &["frames", "names", "whole"],
];

fn fallback_options(fallbacks: &[&str], fine_math: bool) -> Options {
    Options {
        eval_deleted: !fallbacks.contains(&"names"),
        content_blocks: !fallbacks.contains(&"whole"),
        fine_math: fine_math && !fallbacks.contains(&"whole"),
    }
}

/// The note on stderr for the fallbacks applied.
fn fallback_note(fallbacks: &[&str]) -> String {
    let parts: Vec<&str> = fallbacks
        .iter()
        .map(|f| match *f {
            "states" => "state and counter updates in deleted content are kept",
            "frames" => "changed content computed at layout is not framed",
            "names" => "deleted code is shown by name",
            _ => "changed code and formulas are marked whole",
        })
        .collect();
    match parts.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => parts.join(""),
    }
}

/// Make the PDF; `reviewed` is the commit `--since reviewed` stands for, and
/// `reads` the files the new document is known to read. Typst 0.14 and later
/// tell which files a compile read; if the proof read a file that the
/// comparison did not check, it is made again with those files.
fn run(a: Args, reviewed: Option<&str>, reads: Option<Vec<String>>) -> Result<PathBuf, String> {
    let Setup {
        old,
        new,
        inputs,
        deps,
        preamble,
        pdf,
    } = setup(&a, reviewed)?;
    let reads = reads.or_else(|| deps.then(Vec::new));
    let (read_old, read_new) = (|p: &str| old.tree.read(p), |p: &str| new.tree.read(p));
    // -L changes only the names the PDF shows; diagnostics name the revisions.
    let version = |spec: &Spec, read, i: usize| Version {
        label: a.labels.get(i).unwrap_or(&spec.label).clone(),
        entry: spec.entry.clone(),
        read,
    };
    let (old_v, new_v) = (version(&old, &read_old, 0), version(&new, &read_new, 1));
    let files = [
        project_files(&old_v, reads.as_deref()),
        project_files(&new_v, reads.as_deref()),
    ]
    .concat();
    let log = log(&old, &new, &files)?;
    let (ends, step_commits) = step_ends(&a, log.as_ref(), &old, &new)?;
    let step_reads: Vec<_> = ends.iter().map(|(t, ..)| move |p: &str| t.read(p)).collect();
    let history = History {
        steps: a.steps.is_some().then(|| {
            ends.iter()
                .zip(&step_reads)
                .map(|((_, entry, label), read)| Version {
                    label: label.clone(),
                    entry: entry.clone(),
                    read,
                })
                .collect()
        }),
        step_commits,
        ..log.map(|l| l.history).unwrap_or_default()
    };

    let moves = if a.no_moves { Moves::Off } else { Moves::Find };
    let mut result = redline(
        &old_v,
        &new_v,
        fallback_options(LADDER[0], a.fine_math),
        &history,
        moves,
        reads.as_deref(),
    );
    if let Some(p) = &a.preamble
        && !result.moves.is_empty()
        && !preamble_takes_moves(&preamble)
    {
        return Err(format!(
            "the preamble {} does not take the move argument of redline-ins and redline-del, which moved text needs",
            p.display()
        ));
    }
    let mut staging = Staging::new(a.keep)?;
    let dir = &staging.dir;
    let staged = stage(dir, &old, &new, &result)?;
    write(dir, &[(PREAMBLE_PATH.into(), preamble.clone())])?;
    // typst writes next to the staging directory, so that an output that
    // cannot be written is reported as such and is never left half written.
    let tmp = dir.with_extension("pdf");
    let mut first_error = String::new();
    let mut stderr = String::new();
    // The old side of the side-by-side layout is the old version marked
    // against the new one, staged with the old version at the root, so that
    // it is laid out and numbered as the old document is.
    let old_root = dir.join(OLD_SIDE);
    let sides = [
        (old_root.as_path(), &old.entry, "old", OLD_PDF),
        (dir.as_path(), &new.entry, "new", NEW_PDF),
    ];
    let mut a = a;
    let typst_args = a.typst_args.clone();
    let mut back = None;
    let mut broken = None;
    for (i, fallbacks) in LADDER.into_iter().enumerate() {
        // The side-by-side layout shows no deleted content.
        if fallbacks.contains(&"states") && a.side_by_side {
            continue;
        }
        let opts = fallback_options(fallbacks, a.fine_math);
        if i > 0 {
            result = redline(&old_v, &new_v, opts, &history, moves, reads.as_deref());
        }
        let fallback = format!("redline-fallback={}", fallbacks.join(","));
        a.typst_args = [&typst_args[..], &["--input".into(), fallback], &inputs].concat();
        write(dir, &result.files)?;
        let out = if !a.side_by_side {
            compile(&a, dir, &[], &new.entry, &tmp, deps)?
        } else {
            let back_history = History {
                steps: history.steps.clone(),
                step_commits: history.step_commits.clone(),
                swapped: true,
                ..History::default()
            };
            let back = back.insert(redline(
                &new_v,
                &old_v,
                opts,
                &back_history,
                Moves::Reverse(&result.moves),
                reads.as_deref(),
            ));
            if i == 0 {
                stage(&old_root, &new, &old, back)?;
                write(&old_root, &[(PREAMBLE_PATH.into(), preamble.clone())])?;
            }
            write(&old_root, &back.files)?;
            let side = |(root, entry, side, pdf): (&Path, &String, &str, &str)| {
                let input = format!("redline-side={side}");
                compile(&a, root, &["--input", &input], entry, &dir.join(pdf), deps)
            };
            let (old_side, new_side) = both(|| side(sides[0]), || side(sides[1]));
            let new_side = new_side?;
            if new_side.status.success() { old_side? } else { new_side }
        };
        stderr = String::from_utf8_lossy(&out.stderr).to_string();
        if out.status.success() {
            if reads.is_some()
                && let Some(read) = read_deps(dir)
                && read.iter().any(|p| !result.checked.contains(p) && !staged.contains(p))
            {
                staging.keep = false;
                drop(staging);
                a.typst_args = typst_args;
                return run(a, reviewed, Some(read));
            }
            echo(&result, &stderr);
            if !fallbacks.is_empty() {
                let note = fallback_note(fallbacks);
                eprintln!(
                    "note: {note}, because the document did not compile with every change marked in full ({first_error})"
                );
            }
            let b = &result.bib;
            if result.changes.is_empty()
                && [&b.added, &b.removed, &b.changed, &b.files]
                    .iter()
                    .all(|l| l.is_empty())
            {
                eprintln!("note: no changes found between {} and {}", old.label, new.label);
            }
            match &back {
                Some(back) => compose(
                    &a,
                    dir,
                    sides,
                    (&old_v.label, &new_v.label),
                    [back, &result],
                    &history,
                    &tmp,
                )?,
                None => check_bars(&a, dir, &new.entry, &result, &pdf)?,
            }
            return deliver(&a, dir, &new.entry, &tmp, pdf);
        }
        if let Some(e) = style_message(&stderr) {
            return Err(e.to_string());
        }
        if first_error.is_empty() {
            // A Typst that panics, as 0.11 does on some marks, prints no error line.
            first_error = stderr
                .lines()
                .find(|l| l.starts_with("error:"))
                .or_else(|| stderr.lines().find(|l| !l.trim().is_empty()))
                .unwrap_or_default()
                .into();
        }
        if i == 0
            && let Some((name, errors)) = broken_version(&a, dir, &old, &new)
        {
            stderr = errors;
            broken = Some(name);
            break;
        }
    }
    echo(&result, &stderr);
    Err(failure(&a, &new, &stderr, broken))
}

/// The two versions and what the run needs besides, checked before
/// anything is compared.
struct Setup {
    old: Spec,
    new: Spec,
    /// The `--input` arguments of every compile but the fallback.
    inputs: Vec<String>,
    /// Typst can write the files a compile reads.
    deps: bool,
    preamble: String,
    pdf: PathBuf,
}

fn setup(a: &Args, reviewed: Option<&str>) -> Result<Setup, String> {
    let (old, new) = specs(a, reviewed).map_err(|e| {
        if a.root_env && e.contains("the root") {
            format!("{e} (set by TYPST_ROOT)")
        } else if a.files.len() == 1 && e.contains("not a git repository") {
            format!("{e}\nhint: with one file, the old version comes from git; to compare two files, give both: typst-redline old.typ new.typ")
        } else {
            e
        }
    })?;
    let mut inputs = style_inputs(a, &style_files(a, &new))?;
    let version = typst_version(&a.typst);
    let preamble = match &a.preamble {
        Some(p) => {
            let text = std::fs::read_to_string(p).map_err(|e| format!("{}: {e}", p.display()))?;
            let needs = [
                (a.side_by_side, "redline-side-by-side", "the side-by-side layout"),
                (a.only_changes, "redline-marked", "--only-changes"),
                (
                    a.steps.is_some(),
                    "redline-step-style",
                    a.steps.as_ref().map_or("", StepArg::option),
                ),
                (
                    !inputs.is_empty(),
                    "\"redline-style\"",
                    "a style file, --style, --type or --graphics-markup",
                ),
            ];
            if let Some((_, name, what)) = needs.iter().find(|(on, name, _)| *on && !text.contains(name)) {
                return Err(format!(
                    "the preamble {} does not use {name}, which {what} needs",
                    p.display()
                ));
            }
            text
        }
        None => PREAMBLE.to_string(),
    };
    let needs = [
        (a.side_by_side, (0, 14), "the side-by-side layout"),
        (a.only_changes, (0, 12), "--only-changes"),
    ];
    if let Some(v) = &version
        && let Some((_, at, what)) = needs.iter().find(|(on, at, _)| *on && minor(v) < *at)
    {
        return Err(format!(
            "{what} needs Typst {}.{} or later, but {} is Typst {v}",
            at.0, at.1, a.typst
        ));
    }
    if new.tree.read(&new.entry).is_none() {
        return Err(match new.tree {
            Tree::Dir(_) => format!("{} does not exist", new.file.display()),
            Tree::Git { .. } => format!("{} does not exist in {}", new.entry, new.label),
        });
    }
    let pdf = output_path(a, &old, &new)?;
    if a.only_changes {
        inputs.extend(["--input".into(), "redline-only-changes=true".into()]);
    }
    Ok(Setup {
        old,
        new,
        inputs,
        deps: version.as_deref().is_some_and(|v| minor(v) >= (0, 14)),
        preamble,
        pdf,
    })
}

/// The versions the steps of `--steps` or `--each-commit` end at, as (tree,
/// entry, label), and the number of commits in each step.
type StepEnds = (Vec<(Tree, String, String)>, Vec<usize>);

fn step_ends(a: &Args, log: Option<&Log>, old: &Spec, new: &Spec) -> Result<StepEnds, String> {
    let plan = match (&a.steps, log) {
        (None, _) => Plan::default(),
        (Some(s), Some(log)) => plan_steps(s, log, old, new)?,
        (Some(s), None) => {
            return Err(format!(
                "{} needs two git revisions, or a revision and the working tree",
                s.option()
            ));
        }
    };
    let Tree::Git { repo, prefix, .. } = &old.tree else {
        return Ok((vec![], plan.commits));
    };
    let ends = plan
        .ends
        .into_iter()
        .map(|(hash, label)| {
            let tree = Tree::Git {
                repo: repo.clone(),
                prefix: prefix.clone(),
                rev: Some(hash),
            };
            // A step before the entry was renamed has it under its old name.
            let entry = match tree.read(&new.entry) {
                Some(_) => new.entry.clone(),
                None => old.entry.clone(),
            };
            (tree, entry, label)
        })
        .collect();
    Ok((ends, plan.commits))
}

/// Compile `entry` of the project in `root` to `pdf`, writing the files it
/// reads if `deps`.
fn compile(a: &Args, root: &Path, inputs: &[&str], entry: &str, pdf: &Path, deps: bool) -> Result<Output, String> {
    let (entry, deps) = (root.join(entry), deps_args(deps, root));
    for out in [pdf, &root.join(DEPS)] {
        clear(out).map_err(|e| format!("{}: {e}", out.display()))?;
    }
    let mut args: Vec<&dyn AsRef<OsStr>> = inputs.iter().map(|i| i as &dyn AsRef<OsStr>).collect();
    args.extend([&entry as &dyn AsRef<OsStr>, &pdf]);
    args.extend(deps.iter().map(|d| d as &dyn AsRef<OsStr>));
    typst(a, root, "compile", &args)
}

fn echo(result: &Redline, stderr: &str) {
    for w in &result.warnings {
        eprintln!("warning: {w}");
    }
    eprint!("{stderr}");
}

/// Warn of the pages of the marked document in `dir` whose changes have no
/// bars.
fn check_bars(a: &Args, dir: &Path, entry: &str, result: &Redline, pdf: &Path) -> Result<(), String> {
    // Bars are lost only where the document sets both, and asking where
    // costs another compile. The summary page lists such pages in any case.
    if ["foreground", "background"]
        .iter()
        .all(|w| result.files.iter().any(|(_, s)| s.contains(w)))
    {
        let out = query_key(a, dir, &[], &dir.join(entry), "<redline-unbarred>")?;
        warn_unbarred(&ints(&out.stdout).unwrap_or_default(), &pdf.display().to_string());
    }
    Ok(())
}

/// Put the compiled `tmp` at `pdf`, with only the pages with changes if
/// `--only-changes` asks for that.
fn deliver(a: &Args, dir: &Path, entry: &str, tmp: &Path, pdf: PathBuf) -> Result<PathBuf, String> {
    if a.only_changes
        && let Err(e) = keep_marked_pages(a, dir, entry, tmp)
    {
        eprintln!("warning: the PDF has all pages, because --only-changes could not leave out the others: {e}");
    }
    // A new file renamed over the output replaces a link there instead of
    // writing where it points.
    let name = pdf.file_name().unwrap().to_string_lossy();
    let written = create_new(pdf.parent().unwrap(), &format!(".{name}."), |p| {
        std::fs::File::create_new(p)
    })
    .and_then(|(part, mut file)| {
        let copied = std::fs::File::open(tmp).and_then(|mut from| std::io::copy(&mut from, &mut file));
        drop(file);
        let renamed = copied.and_then(|_| std::fs::rename(&part, &pdf));
        if renamed.is_err() {
            let _ = std::fs::remove_file(&part);
        }
        renamed
    });
    let _ = std::fs::remove_file(tmp);
    written.map_err(|e| {
        // A PDF viewer on Windows that holds the file open makes replacing
        // it fail with ERROR_ACCESS_DENIED or ERROR_SHARING_VIOLATION.
        let open = match e.raw_os_error() {
            Some(5 | 32) if cfg!(windows) => "; if a program has it open, close it there",
            _ => "",
        };
        format!("cannot write {}: {e}{open}", pdf.display())
    })?;
    Ok(pdf)
}

/// The preamble's message about the style in the errors of a compile; it
/// starts with where the style came from.
fn style_message(stderr: &str) -> Option<&str> {
    stderr
        .lines()
        .filter_map(|l| l.strip_prefix("error: "))
        .map(|e| e.strip_prefix("assertion failed: ").unwrap_or(e))
        .find(|e| style_error(e))
}

/// The version that does not compile on its own, by name, with its errors.
/// An error of the document itself is reported as the user wrote it, not in
/// the marked copy. The old version matters where it is laid out whole.
fn broken_version(a: &Args, dir: &Path, old: &Spec, new: &Spec) -> Option<(String, String)> {
    let versions = if a.side_by_side { vec![new, old] } else { vec![new] };
    let (s, errors) = versions.into_iter().find_map(|s| Some((s, alone(a, dir, s)?)))?;
    let name = match &s.tree {
        Tree::Dir(_) => s.file.display().to_string(),
        Tree::Git { .. } => format!("{} at {}", s.entry, s.label),
    };
    Some((name, errors))
}

/// Print hints for the errors of a failed compile and return the error.
fn failure(a: &Args, new: &Spec, stderr: &str, broken: Option<String>) -> String {
    if let Some(hint) = version_hint(&a.typst) {
        eprintln!("{hint}");
    }
    let not_found = a.root.is_none() && stderr.contains("file not found");
    if not_found {
        eprintln!(
            "hint: paths starting with / resolve against the directory of the file; set another root with --root"
        );
    }
    if not_found || stderr.contains("project root") {
        match repository(new).filter(|top| !same_dir(top, &new.root)) {
            Some(top) => eprintln!("hint: to use the repository as the root, add --root {}", top.display()),
            None if a.root.is_none() && !not_found => {
                eprintln!("hint: give the folder that holds all the files of the document with --root")
            }
            None => {}
        }
    }
    if let Some(name) = broken {
        return format!("{name} does not compile on its own, without marks");
    }
    let hint = if a.keep {
        ""
    } else {
        " (rerun with --keep-typ to inspect the generated source)"
    };
    format!("typst compile failed{hint}")
}

/// The style file of a project, in the folder of the document or above.
const PROJECT_STYLE: &str = ".typst-redline.typ";

/// The style file of the user, `typst-redline/style.typ` in the folder for
/// settings: `%APPDATA%` on Windows, else `$XDG_CONFIG_HOME` or `~/.config`.
fn user_style(var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let var = |v: &str| var(v).filter(|d| !d.is_empty()).map(PathBuf::from);
    let dir = if cfg!(windows) {
        var("APPDATA")
    } else {
        var("XDG_CONFIG_HOME").or_else(|| Some(var("HOME")?.join(".config")))
    };
    Some(dir?.join("typst-redline").join("style.typ"))
}

/// The style files that apply to `new`, in the order they apply: the user's,
/// then the nearest project file from the document's folder up to the root
/// or the repository. Each with the name the summary gives it: the project
/// file's path from the document's folder, the user's file's path from the
/// home folder or else its file name.
fn style_files(a: &Args, new: &Spec) -> Vec<(PathBuf, String)> {
    let top = a.root.clone().or_else(|| repository(new));
    let top = top.and_then(|t| std::path::absolute(t).ok());
    let start = std::path::absolute(&new.file).ok();
    let project = start
        .iter()
        .flat_map(|f| f.ancestors().skip(1))
        .enumerate()
        .find_map(|(up, d)| {
            let f = d.join(PROJECT_STYLE);
            // Without a root or repository, only the document's folder.
            let last = top.as_deref().is_none_or(|t| !d.starts_with(t) || d == t);
            (f.is_file() || last).then(|| (f, format!("{}{PROJECT_STYLE}", "../".repeat(up))))
        });
    // The user's file by its path from the home folder, so that a shared PDF
    // does not show the account name.
    let user = user_style(|v| std::env::var_os(v)).map(|f| {
        let home = std::env::home_dir().and_then(|h| Some(f.strip_prefix(h).ok()?.to_owned()));
        let name = match home {
            Some(below) => format!(
                "~/{}",
                below.iter().map(|c| c.to_string_lossy()).collect::<Vec<_>>().join("/")
            ),
            None => f.file_name().unwrap_or_default().to_string_lossy().into_owned(),
        };
        (f, name)
    });
    [user, project]
        .into_iter()
        .flatten()
        .filter(|(f, _)| f.is_file())
        .collect()
}

/// Where the parts of the style come from, in the order they apply: style
/// files, --type, --graphics-markup and --style. Each part has a label that
/// starts with one of these, and so does each message about it.
const STYLE_LABELS: [&str; 4] = ["style file", "--type", "--graphics-markup", "--style"];

/// Whether an error is about a value of the style.
fn style_error(e: &str) -> bool {
    STYLE_LABELS.iter().any(|p| e.starts_with(p))
}

/// The `--input` arguments that pass the style `files`, the name of --type
/// and the values of --style to the preamble, in the order they apply, each
/// with a label that names where it came from, and the names of the files
/// among them for the summary.
fn style_inputs(a: &Args, files: &[(PathBuf, String)]) -> Result<Vec<String>, String> {
    let read = |f: &Path, label: String| {
        std::fs::read_to_string(f)
            .map(|code| (label, code))
            .map_err(|e| e.to_string())
    };
    let [file, type_, graphics, style] = STYLE_LABELS;
    let mut parts = vec![];
    let mut names: Vec<&str> = vec![];
    for (f, name) in files {
        let label = format!("{file} {}", f.display());
        parts.push(read(f, label.clone()).map_err(|e| format!("{label}: {e}"))?);
        names.push(name);
    }
    for (option, key, value) in [
        (type_, "type", &a.style_type),
        (graphics, "graphics-markup", &a.graphics_markup),
    ] {
        parts.extend(
            value
                .iter()
                .map(|v| (format!("{option} {v}"), format!("({key}: {v:?})"))),
        );
    }
    for s in &a.styles {
        let label = format!("{style} {s}");
        parts.push(match s.split_once('=') {
            Some((key, value)) if !key.is_empty() && key.chars().all(|c| c.is_ascii_lowercase() || c == '-') => {
                (label, format!("({key}: {value})"))
            }
            _ => {
                names.push(s);
                read(Path::new(s), label).map_err(|e| {
                    format!("{style} {s}: {e}; give key=value, such as del=green, or a file that holds a dictionary")
                })?
            }
        });
    }
    for (label, code) in &parts {
        if let Some(e) = typst_syntax::parse_code(code).errors_and_warnings().0.first() {
            return Err(format!("{label}: {}", e.message));
        }
    }
    if parts.is_empty() {
        return Ok(vec![]);
    }
    // A file can end in a line comment.
    let parts: String = parts
        .iter()
        .map(|(label, code)| format!("({label:?}, {code}\n),"))
        .collect();
    let names: String = names.iter().map(|n| format!("{n:?},")).collect();
    Ok(vec![
        "--input".into(),
        format!("redline-style=({parts})"),
        "--input".into(),
        format!("redline-style-files=({names})"),
    ])
}

/// The errors of compiling a version as it is, if it fails: in place for a
/// directory, else from a copy whose folder the errors name by the version's
/// label.
fn alone(a: &Args, staging: &Path, spec: &Spec) -> Option<String> {
    let pdf = staging.with_extension("alone.pdf");
    let copy = staging.with_extension("alone");
    let root = match &spec.tree {
        Tree::Dir(root) => root.clone(),
        tree => {
            let _ = std::fs::remove_dir_all(&copy);
            let files = tree.list().ok()?;
            let (worktree, untracked) = tree.untracked().ok()?;
            let untracked: Vec<&str> = untracked
                .iter()
                .filter(|p| !files.contains(p))
                .map(String::as_str)
                .collect();
            tree.copy(&files.iter().map(String::as_str).collect::<Vec<_>>(), &copy, "")
                .ok()?;
            worktree.copy(&untracked, &copy, "").ok()?;
            copy.clone()
        }
    };
    let out = typst(a, &root, "compile", &[&root.join(&spec.entry), &pdf]);
    let _ = std::fs::remove_file(&pdf);
    let _ = std::fs::remove_dir_all(&copy);
    let out = out.ok().filter(|o| !o.status.success())?;
    let errors = String::from_utf8_lossy(&out.stderr).replace(r"\\?\", "");
    Some(match &spec.tree {
        Tree::Dir(_) => errors,
        Tree::Git { .. } => errors.replace(
            &format!("{}{}", copy.display(), std::path::MAIN_SEPARATOR),
            &format!("{}:", spec.label),
        ),
    })
}

/// The top level of the git repository that holds a version, if any.
fn repository(spec: &Spec) -> Option<PathBuf> {
    match &spec.tree {
        Tree::Git { repo, .. } => Some(repo.clone()),
        Tree::Dir(root) => git_text(root, &["rev-parse", "--show-toplevel"])
            .ok()
            .map(PathBuf::from),
    }
}

/// The commits from the old version to the new one that touch the project
/// `files`, oldest first, with their full hashes; `None` unless the old
/// version is a git revision and the new one a later revision, the index or
/// the working tree of the same project. Merged branches count as their
/// merge commit.
struct Log {
    /// The new version's revision; HEAD for the index or the working tree.
    to: String,
    hashes: Vec<String>,
    /// The lines each commit, and then the uncommitted changes if any, add
    /// and remove in the project files.
    weights: Vec<u64>,
    history: History<'static>,
}

fn log(old: &Spec, new: &Spec, files: &[String]) -> Result<Option<Log>, String> {
    let Tree::Git {
        repo,
        prefix,
        rev: Some(from),
    } = &old.tree
    else {
        return Ok(None);
    };
    let paths: Vec<String> = files.iter().map(|f| format!("{prefix}{f}")).collect();
    let numstat = |args: &[&str]| -> Result<String, String> {
        let out = output(git(repo).args(args).arg("--").args(&paths))?;
        Ok(String::from_utf8_lossy(&out).into_owned())
    };
    let (to, uncommitted) = match &new.tree {
        Tree::Git {
            repo: r,
            prefix: p,
            rev,
        } if r == repo && p == prefix => match rev {
            Some(to) => (to.as_str(), None),
            None => ("HEAD", Some(numstat(&["diff", "--cached", "--numstat", "HEAD"])?)),
        },
        Tree::Dir(root) if same_dir(root, &repo.join(prefix)) => {
            ("HEAD", Some(numstat(&["diff", "--numstat", "HEAD"])?))
        }
        _ => return Ok(None),
    };
    let uncommitted = uncommitted.filter(|s| !s.is_empty());
    let out = output(
        git(repo)
            .args([
                "log",
                "--first-parent",
                "--reverse",
                "--date=short",
                "--numstat",
                "--format=%x1e%H%x1f%h%x1f%ad%x1f%s",
                &format!("{from}..{to}"),
                "--",
            ])
            .args(&paths),
    )?;
    let (mut hashes, mut weights, mut commits) = (vec![], vec![], vec![]);
    for record in String::from_utf8_lossy(&out).split('\x1e').skip(1) {
        let (head, stat) = record.split_once('\n').unwrap_or((record, ""));
        let f: Vec<&str> = head.splitn(4, '\x1f').collect();
        if let [full, hash, date, subject] = f[..] {
            hashes.push(full.to_string());
            weights.push(numstat_weight(stat));
            commits.push(Commit {
                hash: hash.into(),
                date: date.into(),
                subject: subject.into(),
            });
        }
    }
    weights.extend(uncommitted.as_deref().map(numstat_weight));
    Ok(Some(Log {
        to: to.into(),
        hashes,
        weights,
        history: History {
            commits,
            uncommitted: uncommitted.is_some(),
            ..History::default()
        },
    }))
}

/// The lines that `git diff --numstat` output adds and removes; a binary
/// file, which has "-" for both, counts as one.
fn numstat_weight(stat: &str) -> u64 {
    stat.lines()
        .filter_map(|l| {
            let mut f = l.split('\t');
            Some((f.next()?, f.next()?))
        })
        .map(|(add, del)| match (add.parse::<u64>(), del.parse::<u64>()) {
            (Ok(a), Ok(d)) => a + d,
            _ => 1,
        })
        .sum()
}

/// The steps changes are coloured by: the revision each step but the last
/// ends at, as (full hash, label), and the number of commits of the log in
/// each step if steps group commits (empty if each commit is a step).
#[derive(Default)]
struct Plan {
    ends: Vec<(String, String)>,
    commits: Vec<usize>,
}

fn plan_steps(arg: &StepArg, log: &Log, old: &Spec, new: &Spec) -> Result<Plan, String> {
    let opt = arg.option();
    let Tree::Git {
        repo, rev: Some(from), ..
    } = &old.tree
    else {
        unreachable!()
    };
    let ancestor = git(repo)
        .args(["merge-base", "--is-ancestor", from, &log.to])
        .status()
        .is_ok_and(|s| s.success());
    if !ancestor {
        return Err(format!(
            "{opt} needs {} to be an ancestor of {}; to start where they diverge, give --since {}...{}",
            old.label, new.label, old.label, log.to
        ));
    }
    let h = &log.history;
    let n = h.commits.len();
    if n + usize::from(h.uncommitted) == 0 {
        return Err(format!(
            "no commits from {} to {} change the document, so {opt} has nothing to colour",
            old.label, new.label
        ));
    }
    let at = |cuts: &[usize]| {
        cuts.iter()
            .map(|&i| (log.hashes[i].clone(), h.commits[i].hash.clone()))
            .collect()
    };
    match arg {
        StepArg::EachCommit => {
            let steps = n + usize::from(h.uncommitted);
            if steps > MAX_STEPS {
                return Err(format!(
                    "--each-commit colours at most {MAX_STEPS} steps, but {steps} commits from {} to {} change the document{}; give a narrower range, such as --since {}, or fewer steps with --steps",
                    old.label,
                    new.label,
                    if h.uncommitted {
                        " (counting the uncommitted changes)"
                    } else {
                        ""
                    },
                    h.commits[steps - MAX_STEPS - 1].hash
                ));
            }
            Ok(Plan {
                ends: at(&(0..steps - 1).collect::<Vec<_>>()),
                commits: vec![],
            })
        }
        StepArg::Count(k) => {
            // The uncommitted changes, if any, are the last of the units
            // that steps group.
            if log.weights.len() < *k {
                let s = if n == 1 { "" } else { "s" };
                let what = match (n, h.uncommitted) {
                    (0, _) => "the uncommitted changes".to_string(),
                    (_, false) => format!("{n} commit{s}"),
                    (_, true) => format!("{n} commit{s} and the uncommitted changes"),
                };
                let so = if log.weights.len() == 1 {
                    "there is one step"
                } else {
                    "each is a step"
                };
                eprintln!(
                    "note: from {} to {} the document is changed only by {what}, so {so}",
                    old.label, new.label
                );
            }
            let cuts = balanced_cuts(&log.weights, *k);
            let bounds: Vec<usize> = [0].into_iter().chain(cuts.iter().map(|c| c + 1)).chain([n]).collect();
            Ok(Plan {
                ends: at(&cuts),
                commits: bounds.windows(2).map(|w| w[1] - w[0]).collect(),
            })
        }
        StepArg::Revs(revs) => rev_steps(revs, log, old, new),
    }
}

/// The steps of `--steps` given as the revisions where they end.
fn rev_steps(revs: &[String], log: &Log, old: &Spec, new: &Spec) -> Result<Plan, String> {
    let Tree::Git {
        repo, rev: Some(from), ..
    } = &old.tree
    else {
        unreachable!()
    };
    if revs.len() >= MAX_STEPS {
        return Err(format!(
            "--steps makes at most {MAX_STEPS} steps, so it takes at most {} revisions",
            MAX_STEPS - 1
        ));
    }
    let path = git_text(
        repo,
        &[
            "rev-list",
            "--first-parent",
            "--reverse",
            &format!("{from}..{}", log.to),
        ],
    )?;
    let path: Vec<&str> = path.lines().collect();
    // With the working tree or the index as the new version, its last
    // commit is a step boundary before it.
    let new_is_rev = matches!(new.tree, Tree::Git { rev: Some(_), .. });
    let inside = path.len().saturating_sub(usize::from(new_is_rev));
    let mut ends: Vec<(usize, &String)> = vec![];
    for rev in revs {
        let hash = git_text(
            repo,
            &["rev-parse", "--verify", "--quiet", &format!("{rev}^{{commit}}")],
        )
        .map_err(|_| format!("--steps: git: no commit {rev}"))?;
        if new_is_rev && path.last() == Some(&hash.as_str()) {
            return Err(format!(
                "--steps: {rev} is the new version {}, where the last step already ends; give only the revisions before it",
                new.label
            ));
        }
        let p = path[..inside].iter().position(|c| *c == hash).ok_or_else(|| {
            format!(
                "--steps: {rev} is not a commit between {} and {} on the first-parent path",
                old.label, new.label
            )
        })?;
        if let Some(&(q, prev)) = ends.last() {
            if p == q && rev == prev {
                return Err(format!("--steps: {rev} is given twice"));
            }
            if p == q {
                return Err(format!("--steps: {rev} and {prev} are the same commit"));
            }
            if p < q {
                return Err(format!(
                    "--steps: {rev} comes before {prev}; give the revisions oldest first"
                ));
            }
        }
        ends.push((p, rev));
    }
    let mut commits = vec![0; ends.len() + 1];
    for hash in &log.hashes {
        let p = path.iter().position(|c| c == hash).unwrap_or(path.len());
        commits[ends.iter().filter(|(q, _)| *q < p).count()] += 1;
    }
    Ok(Plan {
        ends: ends
            .iter()
            .map(|(p, rev)| (path[*p].to_string(), rev.to_string()))
            .collect(),
        commits,
    })
}

/// Where to cut commits of the given weights into `n` steps: the index of
/// the last commit of each step but the last. The cuts make the heaviest step
/// as light as possible, then the steps as even as possible (least sum of
/// squares), then come as early as possible. Fewer commits than `n` are a
/// step each.
fn balanced_cuts(weights: &[u64], n: usize) -> Vec<usize> {
    let m = weights.len();
    if m <= n {
        return (0..m.saturating_sub(1)).collect();
    }
    let mut sum = vec![0u64; m + 1];
    for (i, w) in weights.iter().enumerate() {
        sum[i + 1] = sum[i] + w;
    }
    // For commits i.. in k steps no heavier than `limit`: the least sum of
    // squares and the end of the first step, the earliest among equals.
    let best = |limit: u64| {
        let mut t = vec![vec![None::<(u64, usize)>; n + 1]; m + 1];
        for i in (0..m).rev() {
            let w = sum[m] - sum[i];
            t[i][1] = (w <= limit).then_some((w * w, m));
            for k in 2..=n.min(m - i) {
                for j in i + 1..=m - (k - 1) {
                    let w = sum[j] - sum[i];
                    if w > limit {
                        break;
                    }
                    if let Some((rest, _)) = t[j][k - 1]
                        && t[i][k].is_none_or(|(c, _)| w * w + rest < c)
                    {
                        t[i][k] = Some((w * w + rest, j));
                    }
                }
            }
        }
        t
    };
    // Filling steps greedily up to `limit` takes the fewest steps; with more
    // commits than steps, any split into fewer can be cut further.
    let fits = |limit: u64| {
        let (mut steps, mut w) = (1, 0);
        for &x in weights {
            if w + x > limit {
                steps += 1;
                w = 0;
            }
            w += x;
        }
        steps <= n
    };
    // The heaviest step is as light as possible at the least limit that
    // admits a split.
    let (mut lo, mut hi) = (weights.iter().copied().max().unwrap_or(0), sum[m]);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if fits(mid) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    let t = best(lo);
    let (mut cuts, mut i) = (vec![], 0);
    for k in (2..=n).rev() {
        let j = t[i][k].unwrap().1;
        cuts.push(j - 1);
        i = j;
    }
    cuts
}

fn same_dir(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a)
        .ok()
        .is_some_and(|a| std::fs::canonicalize(b).ok() == Some(a))
}

/// The output PDF: `-o`, or `<name>.redline.pdf` next to the new file. It
/// must be in an existing directory and must not be an input.
fn output_path(a: &Args, old: &Spec, new: &Spec) -> Result<PathBuf, String> {
    let pdf = match &a.output {
        Some(o) => o.clone(),
        None => {
            let stem = new
                .file
                .file_stem()
                .ok_or(format!("{} has no file name", new.file.display()))?;
            new.file
                .with_file_name(format!("{}.redline.pdf", stem.to_string_lossy()))
        }
    };
    let pdf = std::path::absolute(&pdf).map_err(|e| e.to_string())?;
    if pdf.is_dir() {
        return Err(format!(
            "the output {} is a directory; give a file name, such as {}",
            pdf.display(),
            pdf.join("changes.pdf").display()
        ));
    }
    if !pdf.parent().is_some_and(Path::is_dir) {
        return Err(format!("the directory of the output {} does not exist", pdf.display()));
    }
    let canonical = |p: &Path| std::fs::canonicalize(p).ok();
    if canonical(&pdf).is_some_and(|p| [&old.file, &new.file].iter().any(|f| canonical(f) == Some(p.clone()))) {
        return Err(format!("the output {} is an input", pdf.display()));
    }
    Ok(pdf)
}

/// The staging directory `dir`, in a new directory of its own that holds
/// the other files of the run beside it; removed on drop unless it is to be
/// kept.
struct Staging {
    dir: PathBuf,
    keep: bool,
}

impl Staging {
    fn new(keep: bool) -> Result<Self, String> {
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        let (run, ()) = create_new(&std::env::temp_dir(), "typst-redline-", |p| builder.create(p))
            .map_err(|e| format!("cannot create a directory in {}: {e}", std::env::temp_dir().display()))?;
        let dir = run.join("project");
        std::fs::create_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Staging { dir, keep })
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if self.keep {
            eprintln!("kept {}", self.dir.display());
        } else {
            let _ = std::fs::remove_dir_all(self.dir.parent().unwrap());
        }
    }
}

/// Create a new entry `<prefix><random>` in `dir` with `create`, which fails
/// if the entry exists, so that it is never one made by someone else.
fn create_new<T>(
    dir: &Path,
    prefix: &str,
    mut create: impl FnMut(&Path) -> std::io::Result<T>,
) -> std::io::Result<(PathBuf, T)> {
    use std::hash::{BuildHasher, Hasher};
    loop {
        let n = std::collections::hash_map::RandomState::new().build_hasher().finish();
        let path = dir.join(format!("{prefix}{n:016x}"));
        match create(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            r => return r.map(|t| (path, t)),
        }
    }
}

/// Put in `dir` the new version's files, then old-only files so that deleted
/// figures resolve, then files git does not track, which belong to every
/// version; and the same with the old version first under [`OLD_DIR`], if
/// the result uses it. Deleted content is laid out in the new file, so a
/// relative path in it resolves from the new file's folder: where that differs
/// from the old file's, the old files are also put where such paths lead from
/// there. Files the output writes are left out. Returns the paths staged only
/// for that.
fn stage(dir: &Path, old: &Spec, new: &Spec, result: &Redline) -> Result<Vec<String>, String> {
    let mut have: HashSet<String> = result.files.iter().map(|(p, _)| p.clone()).collect();
    have.insert(PREAMBLE_PATH.into());
    let (worktree, untracked) = new.tree.untracked()?;
    let (new_files, old_files) = (new.tree.list()?, old.tree.list()?);
    let mut layers = vec![
        (&new.tree, &new_files, ""),
        (&old.tree, &old_files, ""),
        (&worktree, &untracked, ""),
    ];
    if result.files.iter().any(|(p, _)| p.starts_with(OLD_DIR)) {
        layers.extend([
            (&old.tree, &old_files, OLD_DIR),
            (&worktree, &untracked, OLD_DIR),
            (&new.tree, &new_files, OLD_DIR),
        ]);
    }
    let mut moved: Vec<(String, String)> = result.pairs.iter().filter_map(|(o, n)| moved_folder(o, n)).collect();
    moved.sort();
    moved.dedup();
    let moved: Vec<(Tree, Vec<String>, String)> = moved
        .into_iter()
        .map(|(from, to)| {
            let files = old_files
                .iter()
                .filter_map(|p| match from.as_str() {
                    "" => Some(p.clone()),
                    f => p.strip_prefix(&format!("{f}/")).map(str::to_string),
                })
                .collect();
            (old.tree.sub(&from), files, to)
        })
        .collect();
    let (mut extra, plain) = (vec![], layers.len());
    for (i, (tree, files, sub)) in layers
        .into_iter()
        .chain(moved.iter().map(|(t, f, s)| (t, f, s.as_str())))
        .enumerate()
    {
        let mut fresh: Vec<&str> = vec![];
        for p in files {
            let to = if sub.is_empty() {
                p.clone()
            } else {
                format!("{sub}/{p}")
            };
            if have.insert(to.clone()) {
                fresh.push(p);
                if i >= plain {
                    extra.push(to);
                }
            }
        }
        tree.copy(&fresh, dir, sub)?;
    }
    Ok(extra)
}

/// The folders of the old and the new file without the trailing folders they
/// share, if they differ: where a relative path from the old file leads, and
/// where it leads from the new one.
fn moved_folder(old: &str, new: &str) -> Option<(String, String)> {
    fn folders(p: &str) -> Vec<&str> {
        let mut parts: Vec<&str> = p.split('/').collect();
        parts.pop();
        parts
    }
    let (mut o, mut n) = (folders(old), folders(new));
    while o.last().is_some() && o.last() == n.last() {
        o.pop();
        n.pop();
    }
    (o != n).then(|| (o.join("/"), n.join("/")))
}

fn write(dir: &Path, files: &[(String, String)]) -> Result<(), String> {
    for (path, content) in files {
        let to = dir.join(path);
        real_parent(dir, path)
            .and_then(|_| clear(&to))
            .and_then(|_| std::fs::write(&to, content))
            .map_err(|e| format!("{}: {e}", to.display()))?;
    }
    Ok(())
}

const NEW_PDF: &str = ".redline-new.pdf";
const OLD_PDF: &str = ".redline-old.pdf";
const COMPOSITE: &str = ".redline-side-by-side.typ";
const OLD_SIDE: &str = ".redline-old-side";
const DEPS: &str = ".redline-deps";

/// The arguments that make typst write the files a compile in `root` reads
/// to [`DEPS`], if it can.
fn deps_args(deps: bool, root: &Path) -> Vec<OsString> {
    match deps {
        true => vec![
            "--deps".into(),
            root.join(DEPS).into(),
            "--deps-format".into(),
            "zero".into(),
        ],
        false => vec![],
    }
}

/// The files of the project in `dir` that the last compile there read, other
/// than the files of the tool. Typst writes the paths relative to the
/// working directory where it can, so the folder of each that is `dir` is
/// found canonicalized; the rest is kept as written, as it may go through a
/// staged link.
fn read_deps(dir: &Path) -> Option<Vec<String>> {
    let list = std::fs::read(dir.join(DEPS)).ok()?;
    let root = std::fs::canonicalize(dir).ok()?;
    let cwd = std::env::current_dir().ok()?;
    let relative = |p: &[u8]| {
        let path = cwd.join(std::str::from_utf8(p).ok()?);
        let at_root = path
            .ancestors()
            .find(|a| std::fs::canonicalize(a).is_ok_and(|a| a == root))?;
        let parts: Option<Vec<&str>> = path
            .strip_prefix(at_root)
            .ok()?
            .components()
            .map(|c| c.as_os_str().to_str())
            .collect();
        Some(parts?.join("/")).filter(|p| !p.starts_with(".redline"))
    };
    Some(list.split(|&b| b == 0).filter_map(relative).collect())
}

/// Run `typst <cmd>` on the project in `dir` with the user's arguments for
/// typst, then `args`. A query gets them without those of the export.
fn typst(a: &Args, dir: &Path, cmd: &str, args: &[&dyn AsRef<OsStr>]) -> Result<Output, String> {
    Command::new(&a.typst)
        .args([cmd, "--root"])
        .arg(dir)
        .args(if cmd == "query" {
            without_export_args(&a.typst_args)
        } else {
            a.typst_args.clone()
        })
        .args(args.iter().map(|a| a.as_ref()))
        .output()
        .map_err(|e| {
            format!(
                "cannot run {}: {e}; install Typst or give its path with --typst",
                a.typst
            )
        })
}

/// `args` for `typst compile` without those that only `compile` takes, which
/// `typst query` rejects or reads otherwise. Any other goes through, because
/// a query without an argument that sets up the document could silently read
/// another document than the compile.
fn without_export_args(args: &[String]) -> Vec<String> {
    const WITH_VALUE: [&str; 7] = [
        "-f",
        "--format",
        "--pages",
        "--pdf-standard",
        "--ppi",
        "--deps",
        "--deps-format",
    ];
    const OPTIONAL_VALUE: [&str; 2] = ["--open", "--timings"];
    const FLAGS: [&str; 2] = ["--no-pdf-tags", "--pretty"];
    let mut kept = vec![];
    let mut it = args.iter().peekable();
    while let Some(arg) = it.next() {
        let (name, inline) = arg.split_once('=').map_or((arg.as_str(), false), |(n, _)| (n, true));
        if WITH_VALUE.contains(&name) {
            if !inline {
                it.next();
            }
        } else if OPTIONAL_VALUE.contains(&name) {
            if !inline {
                it.next_if(|v| !v.starts_with('-'));
            }
        } else if !FLAGS.contains(&name) {
            kept.push(arg.clone());
        }
    }
    kept
}

/// Pair the pages of the two compiled sides, each given as (root, entry,
/// side, pdf) with the redline it was made from, and compile the composite
/// that shows them to `to`.
fn compose(
    a: &Args,
    dir: &Path,
    sides: [(&Path, &String, &str, &str); 2],
    labels: (&str, &str),
    results: [&Redline; 2],
    history: &History,
    to: &Path,
) -> Result<(), String> {
    type Layout = (usize, usize, Vec<usize>, Vec<usize>, Vec<Placed>, Vec<Anchor>);
    let query = |(root, entry, side, _): (&Path, &String, &str, &str)| {
        let input = format!("redline-side={side}");
        query_key(a, root, &["--input", &input], &root.join(entry), "<redline-layout>")
    };
    let layout = |out: Output, label: &str| -> Result<Layout, String> {
        let nums = ints(&out.stdout);
        let Some([pages, summary, n, rest @ ..]) = nums.as_deref() else {
            return Err(format!(
                "cannot find the pages of the changes; the side-by-side layout needs the change bars that the preamble draws\n{}",
                String::from_utf8_lossy(&out.stderr)
            ));
        };
        let (unbarred, rest) = rest.split_at((*n).min(rest.len()));
        warn_unbarred(unbarred, label);
        // A count, then that many integers.
        fn counted(rest: &[usize]) -> (&[usize], &[usize]) {
            match rest {
                [n, rest @ ..] => rest.split_at((*n).min(rest.len())),
                [] => (rest, rest),
            }
        }
        let (lost, rest) = counted(rest);
        let (placed, _) = counted(rest);
        let (mut changes, mut headings) = (vec![], vec![]);
        for &[kind, id, mark, page, last] in placed.as_chunks::<5>().0 {
            let kind = match kind {
                0 => PlacedKind::Del,
                1 => PlacedKind::Ins,
                3 => PlacedKind::Move,
                _ => {
                    headings.push((id as u64, page));
                    continue;
                }
            };
            changes.push(Placed {
                kind,
                id: id as u64,
                mark,
                page,
                last,
            });
        }
        Ok((*pages, *summary, unbarred.to_vec(), lost.to_vec(), changes, headings))
    };
    // In a document whose layout does not settle, the pages that the
    // document finds for its changes can be past its last page as compiled.
    let fit = |mut l: Layout, pdf: &str, label: &str| {
        let Some(count) = pdf_pages(&dir.join(pdf)) else {
            return l;
        };
        if l.0 + l.1 > count {
            eprintln!(
                "warning: the layout of {label} did not settle; the pages shown can differ from those of the changes"
            );
            l.1 = l.1.min(count);
            l.0 = count - l.1;
            let last = l.0.max(1);
            let pages = l.4.iter_mut().flat_map(|c| [&mut c.page, &mut c.last]);
            pages
                .chain(l.5.iter_mut().map(|h| &mut h.1))
                .for_each(|p| *p = (*p).min(last));
        }
        l
    };
    let (
        (old_pages, _, old_unbarred, old_lost, old, old_headings),
        (new_pages, summary, new_unbarred, new_lost, new, new_headings),
    ) = {
        let (old, new) = both(|| query(sides[0]), || query(sides[1]));
        (
            fit(layout(old?, labels.0)?, sides[0].3, labels.0),
            fit(layout(new?, labels.1)?, sides[1].3, labels.1),
        )
    };
    // A mark that a side did not lay out is listed as not marked, once: by
    // the new side's summary, or on the first page for the old side.
    let mut changes = results[1].changes.clone();
    let mut from_old = 0;
    for (r, lost) in [(results[1], new_lost), (results[0], old_lost)] {
        from_old = changes.len();
        for c in lost.iter().filter_map(|&i| r.changes.get(i)) {
            let c = c.unmarked();
            let listed = |d: &Change| {
                d.kind == ChangeKind::Unmarked
                    && (d.old == c.text && d.text == c.old || d.old == c.old && d.text == c.text)
            };
            if !changes.iter().any(listed) {
                changes.push(c);
            }
        }
    }
    // A change that is only listed has no mark to find its pages by, so the
    // pages are compared as drawn, each by a hash of its SVG.
    let b = &results[1].bib;
    let listed = changes.iter().any(|c| c.kind == ChangeKind::Unmarked)
        || [&b.added, &b.removed, &b.changed, &b.files]
            .iter()
            .any(|l| !l.is_empty());
    let looks = |(root, entry, side, _): (&Path, &String, &str, &str), pages: usize| -> Vec<u64> {
        let (input, entry) = (format!("redline-side={side}"), root.join(entry));
        let svg = |p: &str| dir.with_file_name(format!("{side}-{p}.svg"));
        let drawn = typst(a, root, "compile", &[&"--input", &input, &entry, &svg("{p}")]);
        if !drawn.is_ok_and(|o| o.status.success()) {
            return vec![];
        }
        (1..)
            .map_while(|p| std::fs::read(svg(&p.to_string())).ok())
            .take(pages)
            .map(|s| {
                let mut h = std::hash::DefaultHasher::new();
                std::hash::Hash::hash(&s, &mut h);
                std::hash::Hasher::finish(&h)
            })
            .collect()
    };
    let (old_looks, new_looks) = if listed {
        both(|| looks(sides[0], old_pages), || looks(sides[1], new_pages))
    } else {
        (vec![], vec![])
    };
    let (old_pdf, new_pdf) = (format!("/{OLD_PDF}"), format!("/{NEW_PDF}"));
    let source = composite(
        &Side {
            label: labels.0,
            pdf: &old_pdf,
            pages: old_pages,
            summary: 0,
            unbarred: &old_unbarred,
            changes: &old,
            headings: &old_headings,
            looks: &old_looks,
        },
        &Side {
            label: labels.1,
            pdf: &new_pdf,
            pages: new_pages,
            summary,
            unbarred: &new_unbarred,
            changes: &new,
            headings: &new_headings,
            looks: &new_looks,
        },
        results[1].changes.iter().any(|c| c.kind == ChangeKind::Moved),
        &changes[from_old..],
        history,
    );
    write(dir, &[(COMPOSITE.into(), source)])?;
    let out = typst(a, dir, "compile", &[&dir.join(COMPOSITE), &to])?;
    if !out.status.success() {
        return Err(format!(
            "the side-by-side composite failed to compile\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(())
}

/// Compile the marked document in `dir` again to `to` with only the pages
/// that the preamble lists as marked and the summary; `to` is left as it is
/// if that fails.
fn keep_marked_pages(a: &Args, dir: &Path, entry: &str, to: &Path) -> Result<(), String> {
    let entry = dir.join(entry);
    let out = query_key(a, dir, &[], &entry, "<redline-marked>")?;
    let ints = ints(&out.stdout);
    let Some([summary, marked @ ..]) = ints.as_deref() else {
        return Err(format!(
            "cannot find the pages with marks, which --only-changes needs\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    };
    let pages = marked
        .iter()
        .filter(|&&p| p < *summary)
        .map(|p| format!("{p},"))
        .collect::<String>()
        + &format!("{summary}-");
    let part = to.with_extension("pages.pdf");
    let out = typst(a, dir, "compile", &[&entry, &part, &"--pages", &pages])?;
    if !out.status.success() {
        return Err(format!(
            "typst compile --pages failed\n{}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    std::fs::rename(&part, to).map_err(|e| e.to_string())
}

/// `typst query` for the `key` field of the one element with `label`, which
/// the preamble places, in `entry` of the project in `root`.
fn query_key(a: &Args, root: &Path, inputs: &[&str], entry: &Path, label: &str) -> Result<Output, String> {
    let mut args: Vec<&dyn AsRef<OsStr>> = inputs.iter().map(|i| i as &dyn AsRef<OsStr>).collect();
    args.extend([&entry as &dyn AsRef<OsStr>, &label, &"--field", &"key", &"--one"]);
    typst(a, root, "query", &args)
}

/// The number of pages of a PDF that typst wrote, if it has any.
fn pdf_pages(path: &Path) -> Option<usize> {
    let pdf = std::fs::read(path).ok()?;
    let mut pages = 0;
    for (i, _) in pdf.windows(5).enumerate().filter(|(_, w)| *w == b"/Type") {
        let rest = pdf[i + 5..].trim_ascii_start();
        let ends_name = |b: &u8| b.is_ascii_whitespace() || b"/<>[]()%".contains(b);
        pages += (rest.starts_with(b"/Page") && rest.get(5).is_none_or(ends_name)) as usize;
    }
    (pages > 0).then_some(pages)
}

/// `f` and `g` run at the same time.
fn both<A: Send, B>(f: impl FnOnce() -> A + Send, g: impl FnOnce() -> B) -> (A, B) {
    std::thread::scope(|s| {
        let f = s.spawn(f);
        let b = g();
        (f.join().unwrap(), b)
    })
}

/// The output of `typst query --field key --one` for the integers that the
/// preamble's `redline-ints` lists.
fn ints(stdout: &[u8]) -> Option<Vec<usize>> {
    let s = String::from_utf8_lossy(stdout);
    let s = s.trim().strip_prefix('"')?.strip_suffix('"')?.trim();
    if s.is_empty() {
        return Some(vec![]);
    }
    s.split(',').map(|n| n.trim().parse().ok()).collect()
}

fn warn_unbarred(pages: &[usize], label: &str) {
    if !pages.is_empty() {
        let pages: Vec<String> = pages.iter().map(usize::to_string).collect();
        eprintln!(
            "warning: changes on these pages of {label} have no change bars, because the document sets its own page foreground and background there: {}",
            pages.join(", ")
        );
    }
}

/// The version of the typst executable, such as "0.14.2".
fn typst_version(typst: &str) -> Option<String> {
    let out = Command::new(typst).arg("--version").output().ok()?;
    Some(
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .nth(1)?
            .to_string(),
    )
}

/// The major and minor part of a version.
fn minor(v: &str) -> (u32, u32) {
    let mut parts = v.split('.').map(|p| p.parse().unwrap_or(0));
    (parts.next().unwrap_or(0), parts.next().unwrap_or(0))
}

/// A hint if the installed typst differs in minor version from the parser.
fn version_hint(typst: &str) -> Option<String> {
    let installed = typst_version(typst)?;
    let parser = include_str!("../Cargo.toml")
        .lines()
        .find_map(|l| l.strip_prefix("typst-syntax = \""))?
        .trim_end_matches('"');
    (minor(&installed) != minor(parser))
        .then(|| format!("hint: typst {installed} is installed, but typst-redline parses Typst {parser}"))
}

/// Ask on `out` for a Typst file in `dir` and, unless `file_only`, the
/// version to compare it with, reading the answers from `input`: the
/// arguments for that comparison, with the file relative to `dir`; `None` if
/// the user quits; an error if there is nothing to choose from. `root` is the
/// project root as for a comparison.
fn pick(
    input: &mut impl BufRead,
    out: &mut impl Write,
    dir: &Path,
    root: Option<&Path>,
    file_only: bool,
) -> Result<Option<Vec<String>>, String> {
    let io = |e: std::io::Error| e.to_string();
    let mut files: Vec<String> = std::fs::read_dir(dir)
        .map_err(io)?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.is_file() && p.extension().is_some_and(|e| e.eq_ignore_ascii_case("typ")))
        .filter_map(|p| Some(p.file_name()?.to_str()?.to_string()))
        .filter(|f| f != PROJECT_STYLE)
        .collect();
    files.sort();
    if files.is_empty() {
        return Err("No .typ file is in this folder.".into());
    }
    // A file that another one includes is not a document on its own, so it
    // comes after the documents.
    let canonical = |p: &Path| std::fs::canonicalize(p).ok();
    let found: Vec<Option<PathBuf>> = files.iter().map(|f| canonical(&dir.join(f))).collect();
    let mut included_by: Vec<Option<&str>> = vec![None; files.len()];
    for f in &files {
        for g in document_files(&dir.join(f), root).unwrap_or_default() {
            let g = canonical(&g);
            if let Some(i) = found.iter().position(|h| h.is_some() && *h == g)
                && files[i] != *f
            {
                included_by[i].get_or_insert(f);
            }
        }
    }
    let mut order: Vec<usize> = (0..files.len()).collect();
    order.sort_by_key(|&i| included_by[i].is_some());
    let documents = included_by.iter().filter(|b| b.is_none()).count();
    let file = if documents == 1 {
        let file = &files[order[0]];
        writeln!(out, "Using {file}, the only Typst document in this folder.").map_err(io)?;
        file.clone()
    } else {
        let entries: Vec<String> = order
            .iter()
            .map(|&i| match included_by[i] {
                Some(by) => format!("{}  (included by {by})", files[i]),
                None => files[i].clone(),
            })
            .collect();
        let one = |k: &[usize], side| {
            (k.len() > 1 || side).then(|| format!("Give one number from 1 to {}, or q to quit.", entries.len()))
        };
        match choose(input, out, true, "Typst files in this folder:", &entries, one).map_err(io)? {
            Some((k, _)) => files[order[k[0]]].clone(),
            None => return Ok(None),
        }
    };
    if file_only {
        return Ok(Some(vec![file]));
    }
    if git_text(dir, &["rev-parse", "--git-dir"]).is_err() {
        return Err("This folder is not in a git repository, so there is no earlier version to compare with.".into());
    }
    // Each entry and the --since it gives; none for the uncommitted changes,
    // which are compared with HEAD by default.
    let mut entries: Vec<(String, Option<String>)> = vec![];
    let (marked, named) = reviewed_commits(&dir.join(&file).to_string_lossy()).unwrap_or_default();
    if named.or(marked).is_some() {
        entries.push(("the last reviewed version".into(), Some("reviewed".into())));
    }
    let mut paths: Vec<String> = document_files(&dir.join(&file), root)
        .unwrap_or_default()
        .iter()
        .map(|p| p.display().to_string())
        .collect();
    if paths.is_empty() {
        paths.push(".".into());
    }
    let paths: Vec<&str> = paths.iter().map(String::as_str).collect();
    let status = |args: &[&str], paths: &[&str]| {
        git_text(
            dir,
            &[&["--no-optional-locks", "status", "--porcelain"], args, &["--"], paths].concat(),
        )
        .is_ok_and(|s| !s.is_empty())
    };
    let head = git_text(dir, &["rev-parse", "--verify", "-q", "HEAD"]).is_ok();
    if head && (status(&["--untracked-files=no"], &paths) || status(&[], &[&file])) {
        entries.push(("changes since the last commit".into(), None));
    }
    let log = [
        &[
            "log",
            "--first-parent",
            "-n",
            "15",
            "--date=short",
            "--format=%h%x09%p%x09%ad%x09%<(60,trunc)%s",
            "--",
        ],
        &paths[..],
    ]
    .concat();
    // A commit stands for its own change, so it is compared from its parent;
    // a commit without one is not listed.
    for line in git_text(dir, &log).unwrap_or_default().lines() {
        if let [hash, parents, date, subject] = line.splitn(4, '\t').collect::<Vec<_>>()[..]
            && let Some(parent) = parents.split(' ').next().filter(|p| !p.is_empty())
        {
            entries.push((format!("{hash}  {date}  {}", subject.trim_end()), Some(parent.into())));
        }
    }
    if entries.is_empty() {
        return Err(match head {
            true => format!("{file} has no uncommitted changes and no commit to compare with."),
            false => "The repository has no commits yet, so there is no earlier version to compare with.".into(),
        });
    }
    let labels: Vec<&str> = entries.iter().map(|(l, _)| l.as_str()).collect();
    let title = format!(
        "Show the changes to {file}.\nA commit stands for its own change and every change after it.\n\
         Several numbers colour each one's changes on their own; add s for side by side."
    );
    let reviewed = entries[0].1.as_deref() == Some("reviewed");
    let check = |k: &[usize], _| {
        if k.len() > MAX_STEPS {
            Some(format!("Give at most {MAX_STEPS} numbers."))
        } else if reviewed && k.len() > 1 && k[0] == 0 {
            Some("The last reviewed version can only be shown on its own.".into())
        } else {
            None
        }
    };
    let Some((k, side)) = choose(input, out, documents == 1, &title, &labels, check).map_err(io)? else {
        return Ok(None);
    };
    // The entries are newest first; the oldest picked one starts the
    // comparison and each newer one starts a step.
    let mut bases = k.iter().rev().map(|&i| entries[i].1.clone());
    let mut args = vec![file];
    if let Some(since) = bases.next().flatten() {
        args.extend(["--since".into(), since]);
    }
    let steps: Vec<String> = bases.map(|b| b.unwrap_or("HEAD".into())).collect();
    if !steps.is_empty() {
        args.extend(["--steps".into(), steps.join(",")]);
    }
    if side {
        args.extend(["--layout".into(), "side-by-side".into()]);
    }
    Ok(Some(args))
}

/// Print `title` and the numbered `entries` on `out`, after how to get help
/// and quit if this is the `first` question, and read from `input` the
/// numbers of entries, in increasing order, and whether `s` is among them;
/// Enter alone takes the first. `check` says what is wrong with an answer.
/// `None` if the input ends or is `q`.
fn choose(
    input: &mut impl BufRead,
    out: &mut impl Write,
    first: bool,
    title: &str,
    entries: &[impl AsRef<str>],
    check: impl Fn(&[usize], bool) -> Option<String>,
) -> std::io::Result<Option<(Vec<usize>, bool)>> {
    if first {
        writeln!(out, "typst-redline --help lists the options; q quits.")?;
    }
    writeln!(out, "{title}")?;
    for (i, e) in entries.iter().enumerate() {
        writeln!(out, "{:>4}  {}", i + 1, e.as_ref())?;
    }
    loop {
        write!(out, "Number [1]: ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            writeln!(out)?;
            return Ok(None);
        }
        if matches!(line.trim(), "q" | "Q") {
            return Ok(None);
        }
        let (mut picked, mut side, mut valid) = (vec![], false, true);
        for w in line
            .split(|c: char| c.is_whitespace() || c == ',')
            .filter(|w| !w.is_empty())
        {
            match (w, w.parse::<usize>()) {
                ("s" | "S", _) => side = true,
                (_, Ok(n @ 1..)) if n <= entries.len() => picked.push(n - 1),
                _ => valid = false,
            }
        }
        if picked.is_empty() {
            picked.push(0);
        }
        picked.sort();
        picked.dedup();
        let problem = match valid {
            true => check(&picked, side),
            false => Some(format!("Give a number from 1 to {}, or q to quit.", entries.len())),
        };
        match problem {
            None => return Ok(Some((picked, side))),
            Some(p) => writeln!(out, "{p}")?,
        }
    }
}

/// The command line `typst-redline` with `args`, quoted for a POSIX shell,
/// or for PowerShell on Windows.
fn command_line(args: &[String]) -> String {
    let quote = |a: &String| {
        if !a.is_empty() && a.chars().all(|c| c.is_alphanumeric() || "-_./:\\^~=,+@".contains(c)) {
            a.clone()
        } else {
            let quote = if cfg!(windows) { "''" } else { r"'\''" };
            format!("'{}'", a.replace('\'', quote))
        }
    };
    ["typst-redline".to_string()]
        .iter()
        .chain(args)
        .map(quote)
        .collect::<Vec<_>>()
        .join(" ")
}

fn main() -> ExitCode {
    let mut argv: Vec<String> = std::env::args().skip(1).collect();
    let interactive = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let mut parsed = parse_args(&argv, interactive);
    if let Ok(Parsed::Pick { file_only, root }) = &parsed {
        let (stdin, stderr) = (&mut std::io::stdin().lock(), &mut std::io::stderr());
        match pick(stdin, stderr, Path::new("."), root.as_deref(), *file_only) {
            Ok(Some(picked)) => {
                argv.splice(0..0, picked);
                eprintln!("{}", command_line(&argv));
                parsed = parse_args(&argv, false);
            }
            // As without a file and without the questions.
            Ok(None) => return ExitCode::from(2),
            Err(e) => {
                eprintln!("{e}");
                return ExitCode::from(2);
            }
        }
    }
    let args = match parsed {
        Ok(Parsed::Run(a)) => a,
        Ok(Parsed::Print(text)) => {
            // A reader such as `head` may close the pipe early.
            let _ = std::io::stdout().write_all(text.as_bytes());
            return ExitCode::SUCCESS;
        }
        Ok(Parsed::Pick { .. }) => unreachable!(),
        Err(_) if argv.is_empty() => {
            eprint!("{USAGE}");
            return ExitCode::from(2);
        }
        Err(e) => {
            eprintln!("error: {e}\nsee typst-redline --help");
            return ExitCode::from(2);
        }
    };
    let result = if args.mark_reviewed {
        mark_reviewed(&args)
    } else if args.show_reviewed {
        show_reviewed(&args)
    } else if args.list_files {
        list_files(&args)
    } else {
        let file = args.files[0].clone();
        since_reviewed(&args).and_then(|reviewed| {
            let pdf = run(*args, reviewed.as_deref(), None)?;
            let path = std::path::absolute(&file).map_err(|e| e.to_string())?;
            if let Some(r) = reviewed
                && git_text(path.parent().unwrap(), &["rev-parse", "HEAD"]).ok().as_deref() != Some(r.as_str())
            {
                eprintln!("hint: once you have read it, mark the last commit as reviewed: typst-redline {file} --mark-reviewed");
            }
            Ok(pdf.display().to_string())
        })
    };
    match result {
        Ok(line) => {
            if !line.is_empty() {
                println!("{line}");
            }
            ExitCode::SUCCESS
        }
        // A value that a style file, --type or --style gave is a usage error.
        Err(e) if style_error(&e) => {
            eprintln!("error: {e}\nsee typst-redline --help");
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{balanced_cuts, create_new, pdf_pages, pick, reviewed_ref, user_style, without_export_args};
    use std::ffi::OsString;
    use std::path::PathBuf;

    #[test]
    fn page_count_ignores_page_labels_and_the_page_tree() {
        let path = std::env::temp_dir().join(format!("typst-redline-pages-{}.pdf", std::process::id()));
        std::fs::write(
            &path,
            "<< /Type /Pages /Kids [] >> << /Type /Page >> << /Type/Page >> << /Type/Page >> << /Type/PageLabel >> << /Type /PageLabel >> << /Type/Pages >>",
        )
        .unwrap();
        assert_eq!(pdf_pages(&path), Some(3));
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn picker_yields_the_chosen_file_since_before_the_chosen_commit() {
        let dir = std::env::temp_dir().join(format!("typst-redline-pick-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let git = |args: &[&str]| {
            let out = std::process::Command::new("git")
                .current_dir(&dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8(out.stdout).unwrap().trim().to_string()
        };
        git(&["init", "-q"]);
        // The included file sorts first but is listed after the documents.
        for f in ["a-chapter.typ", "a.typ"] {
            std::fs::write(dir.join(f), "Text.\n").unwrap();
        }
        std::fs::write(dir.join("b.typ"), "#include \"a-chapter.typ\"\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-q", "-m", "first"]);
        std::fs::write(dir.join("b.typ"), "#include \"a-chapter.typ\"\nMore.\n").unwrap();
        git(&["commit", "-q", "-am", "second"]);
        let before = git(&["rev-parse", "--short", "HEAD~1"]);
        // Entry 1 is the uncommitted change to the included file, entry 2
        // the second commit; the first commit has no parent and is not listed.
        std::fs::write(dir.join("a-chapter.typ"), "Changed.\n").unwrap();
        let picked = pick(&mut "2\n2\n".as_bytes(), &mut vec![], &dir, None, false).unwrap();
        assert_eq!(picked.unwrap(), ["b.typ", "--since", before.as_str()]);
        // Several numbers make a step of each; s asks for side by side.
        let picked = pick(&mut "2\n1, 2\n".as_bytes(), &mut vec![], &dir, None, false).unwrap();
        assert_eq!(
            picked.unwrap(),
            ["b.typ", "--since", before.as_str(), "--steps", "HEAD"]
        );
        let picked = pick(&mut "2\n2 s\n".as_bytes(), &mut vec![], &dir, None, false).unwrap();
        let side = ["b.typ", "--since", before.as_str(), "--layout", "side-by-side"];
        assert_eq!(picked.unwrap(), side);
        // With the root above it, a document includes files outside its folder.
        std::fs::create_dir(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub/main.typ"), "#include \"/b.typ\"\n").unwrap();
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "third"]);
        std::fs::write(dir.join("b.typ"), "Changed.\n").unwrap();
        git(&["commit", "-q", "-am", "fourth"]);
        let before = git(&["rev-parse", "--short", "HEAD~1"]);
        let picked = pick(&mut "\n".as_bytes(), &mut vec![], &dir.join("sub"), Some(&dir), false).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(picked.unwrap(), ["main.typ", "--since", before.as_str()]);
    }

    #[test]
    fn a_new_entry_is_never_one_that_exists() {
        let dir = std::env::temp_dir();
        let mut tried = vec![];
        let (path, ()) = create_new(&dir, "typst-redline-", |p| {
            tried.push(p.to_path_buf());
            match tried.len() {
                1 => Err(std::io::ErrorKind::AlreadyExists.into()),
                _ => Ok(()),
            }
        })
        .unwrap();
        assert_eq!(tried.len(), 2);
        assert_eq!(path, tried[1]);
    }

    #[test]
    fn cuts_balance_the_weight_of_the_steps() {
        let big_first = [vec![100], vec![1; 9]].concat();
        assert_eq!(balanced_cuts(&big_first, 3), [0, 4]);
        assert_eq!(balanced_cuts(&[1; 10], 3), [2, 5]);
        assert_eq!(balanced_cuts(&[1, 1, 8, 1, 1], 2), [1]);
        assert_eq!(balanced_cuts(&[5, 5], 3), [0]);
        let many: Vec<u64> = (0..4000).map(|i| i % 7 * 10 + 1).collect();
        assert_eq!(balanced_cuts(&many, 6).len(), 5);
    }

    #[test]
    fn reviewed_refs_are_valid_and_distinct() {
        let paths = [
            "doc/main.typ",
            ".hidden/main.typ",
            "x.lock/main.typ",
            "main.typ.lock",
            "dir./main.typ",
            "a..b.typ",
            "my paper.typ",
            "-x.typ",
            "übung.typ",
            "100%.typ",
            "100%25.typ",
        ];
        let names: Vec<String> = paths.iter().map(|p| reviewed_ref(p)).collect();
        for n in &names {
            let ok = std::process::Command::new("git")
                .args(["check-ref-format", n])
                .status()
                .unwrap();
            assert!(ok.success(), "{n}");
        }
        let distinct: std::collections::HashSet<_> = names.iter().collect();
        assert_eq!(distinct.len(), names.len());
    }

    #[test]
    fn a_query_gets_every_argument_but_those_of_the_export() {
        let args = "--ppi 100 --font-path f --open --no-pdf-tags --pages=2 --future x --input a=b --open viewer";
        let args: Vec<String> = args.split(' ').map(String::from).collect();
        assert_eq!(
            without_export_args(&args),
            ["--font-path", "f", "--future", "x", "--input", "a=b"]
        );
    }

    #[test]
    fn the_users_style_file_is_in_the_folder_for_settings() {
        let env = |vars: &'static [(&str, &str)]| {
            move |v: &str| vars.iter().find(|(k, _)| *k == v).map(|(_, x)| OsString::from(x))
        };
        let at = |p: &str| Some(PathBuf::from(p).join("typst-redline").join("style.typ"));
        if cfg!(windows) {
            assert_eq!(user_style(env(&[("APPDATA", "C:/a")])), at("C:/a"));
            assert_eq!(user_style(env(&[])), None);
        } else {
            let both = &[("XDG_CONFIG_HOME", "/x"), ("HOME", "/h")];
            assert_eq!(user_style(env(both)), at("/x"));
            assert_eq!(
                user_style(env(&[("XDG_CONFIG_HOME", ""), ("HOME", "/h")])),
                at("/h/.config")
            );
        }
    }
}
