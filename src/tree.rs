use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;

use typst_redline::plain_path;

/// The files of one version of a project, addressed by root-relative paths
/// with `/` separators.
pub enum Tree {
    Dir(PathBuf),
    /// Files under `prefix` (relative to the toplevel `repo`, empty or ending
    /// in `/`) at `rev`, or in the index if `rev` is `None`.
    Git {
        repo: PathBuf,
        prefix: String,
        rev: Option<String>,
    },
}

impl Tree {
    pub fn list(&self) -> Result<Vec<String>, String> {
        match self {
            Tree::Dir(root) => {
                let mut out = vec![];
                walk(root, "", &mut out).map_err(|e| format!("{}: {e}", root.display()))?;
                Ok(out)
            }
            Tree::Git { repo, prefix, rev } => match rev {
                Some(rev) => ls(repo, prefix, &["ls-tree", "-r", "-z", "--name-only", rev]),
                None => ls(repo, prefix, &["ls-files", "-z"]),
            },
        }
    }

    /// The working-tree files under the root that git does not track (none
    /// for a directory), as a directory tree and their paths. A repository
    /// nested in the working tree is one path, of its folder.
    pub fn untracked(&self) -> Result<(Tree, Vec<String>), String> {
        match self {
            Tree::Dir(root) => Ok((Tree::Dir(root.clone()), vec![])),
            Tree::Git { repo, prefix, .. } => Ok((
                Tree::Dir(repo.join(prefix)),
                ls(repo, prefix, &["ls-files", "-z", "--others"])?,
            )),
        }
    }

    /// The files under the root-relative folder `dir` ("" for the root).
    pub fn sub(&self, dir: &str) -> Tree {
        let slash = if dir.is_empty() { "" } else { "/" };
        match self {
            Tree::Dir(root) => Tree::Dir(root.join(dir)),
            Tree::Git { repo, prefix, rev } => Tree::Git {
                repo: repo.clone(),
                prefix: format!("{prefix}{dir}{slash}"),
                rev: rev.clone(),
            },
        }
    }

    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        if !plain_path(path) {
            return None;
        }
        match self {
            Tree::Dir(root) => std::fs::read(root.join(path)).ok(),
            Tree::Git { repo, prefix, rev } => {
                let object = format!("{}:{prefix}{path}", rev.as_deref().unwrap_or(""));
                read_object(repo, &object).ok()?
            }
        }
    }

    /// Put the files at `paths` in the folder `sub` of `root`, hard-linked
    /// where possible. A linked folder is put as a link to its target, which
    /// [`real_parent`] keeps any write from going through.
    pub fn copy(&self, paths: &[&str], root: &Path, sub: &str) -> Result<(), String> {
        let to = |p: &str| match sub {
            "" => real_parent(root, p),
            sub => real_parent(root, &format!("{sub}/{p}")),
        };
        std::fs::create_dir_all(root).map_err(|e| format!("staging: {e}"))?;
        match self {
            Tree::Dir(dir) => std::fs::canonicalize(dir).and_then(|real| {
                let mut outer = vec![real];
                paths.iter().try_for_each(|p| put(&dir.join(p), &to(p)?, &mut outer))
            }),
            Tree::Git { .. } => self.cat(paths, |p, data| {
                let to = to(p)?;
                clear(&to)?;
                std::fs::write(to, data)
            }),
        }
        .map_err(|e| format!("staging: {e}"))
    }

    /// Run `f` on each existing file in `paths` with its content, read with
    /// one `git cat-file`.
    fn cat(&self, paths: &[&str], mut f: impl FnMut(&str, Vec<u8>) -> std::io::Result<()>) -> std::io::Result<()> {
        let Tree::Git { repo, prefix, rev } = self else {
            unreachable!()
        };
        let mut child = git(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let input: String = paths
            .iter()
            .map(|p| format!("{}:{prefix}{p}\n", rev.as_deref().unwrap_or("")))
            .collect();
        let mut stdin = child.stdin.take().unwrap();
        let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
        let mut out = BufReader::new(child.stdout.take().unwrap());
        for p in paths {
            if let Some(data) = read_batch_entry(&mut out)? {
                f(p, data)?;
            }
        }
        writer.join().unwrap()?;
        child.wait()?;
        Ok(())
    }
}

type Batch = (ChildStdin, BufReader<ChildStdout>);

/// An object such as `rev:path`, `None` if it does not exist. Reads go
/// through one `git cat-file --batch` per repository, because starting git
/// for each file of each version is slow on some systems.
fn read_object(repo: &Path, object: &str) -> std::io::Result<Option<Vec<u8>>> {
    static BATCHES: Mutex<Vec<(PathBuf, Batch)>> = Mutex::new(vec![]);
    let mut batches = BATCHES.lock().unwrap();
    if !batches.iter().any(|(r, _)| r == repo) {
        let mut child = git(repo)
            .args(["cat-file", "--batch"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let io = (
            child.stdin.take().unwrap(),
            BufReader::new(child.stdout.take().unwrap()),
        );
        batches.push((repo.to_path_buf(), io));
    }
    let (stdin, out) = &mut batches.iter_mut().find(|(r, _)| r == repo).unwrap().1;
    writeln!(stdin, "{object}")?;
    read_batch_entry(out)
}

/// One entry of `git cat-file --batch` output: "<oid> <type> <size>" and the
/// content, or "<name> missing".
fn read_batch_entry(out: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let mut header = String::new();
    out.read_line(&mut header)?;
    let Ok(size) = header.trim_end().rsplit(' ').next().unwrap().parse::<usize>() else {
        return Ok(None);
    };
    let mut data = vec![0; size + 1];
    out.read_exact(&mut data)?;
    data.pop();
    Ok(Some(data))
}

/// Paths under `prefix` listed by a git command, relative to `prefix`; an
/// error for a path that is not a plain path on this system.
fn ls(repo: &Path, prefix: &str, args: &[&str]) -> Result<Vec<String>, String> {
    let mut cmd = git(repo);
    cmd.args(args)
        .arg("--")
        .arg(if prefix.is_empty() { "." } else { prefix });
    output(&mut cmd)?
        .split(|&b| b == 0)
        .filter_map(|p| String::from_utf8(p.to_vec()).ok())
        .filter_map(|p| p.strip_prefix(prefix).map(str::to_string))
        // git lists a nested repository as its folder with a trailing `/`.
        .map(|p| p.trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .map(|p| match plain_path(&p) {
            true => Ok(p),
            false => Err(format!(
                "git: cannot use {prefix}{p}, which is not a plain file path on this system"
            )),
        })
        .collect()
}

/// Version control metadata of a working tree, never part of a version.
const VCS_ENTRIES: [&str; 6] = [".git", ".jj", ".hg", ".svn", "_FOSSIL_", ".fslckout"];

fn walk(dir: &Path, rel: &str, out: &mut Vec<String>) -> std::io::Result<()> {
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let name = e.file_name().to_string_lossy().to_string();
        let path = format!("{rel}{name}");
        if VCS_ENTRIES.contains(&name.as_str()) {
            continue;
        }
        if e.file_type()?.is_dir() {
            walk(&e.path(), &format!("{path}/"), out)?;
        } else {
            out.push(path);
        }
    }
    Ok(())
}

/// Put the file or folder `from` at `to`, following links: a folder as a
/// link to it, or where no link can be made, as a copy. `outer` holds the
/// folders being copied, and a link back to one of them is left out, as it
/// would repeat it endlessly; so is a broken link.
fn put(from: &Path, to: &Path, outer: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let Ok(real) = std::fs::canonicalize(from) else {
        return Ok(());
    };
    if !real.is_dir() {
        clear(to)?;
        return std::fs::hard_link(&real, to).or_else(|_| std::fs::copy(&real, to).map(drop));
    }
    if outer.iter().any(|o| o.starts_with(&real)) || link(&real, to).is_ok() {
        return Ok(());
    }
    outer.push(real);
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let name = e?.file_name();
        if !VCS_ENTRIES.contains(&name.to_string_lossy().as_ref()) {
            put(&from.join(&name), &to.join(&name), outer)?;
        }
    }
    outer.pop();
    Ok(())
}

/// `root` joined with the root-relative `path`, after making each folder on
/// the way a real folder, so that a write there goes through no link. A
/// linked folder on the way is replaced by a folder of links to its entries.
pub fn real_parent(root: &Path, path: &str) -> std::io::Result<PathBuf> {
    let mut dir = root.to_path_buf();
    let mut parts: Vec<&str> = path.split('/').collect();
    parts.pop();
    for part in parts {
        dir.push(part);
        match std::fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => std::fs::create_dir(&dir)?,
            Ok(m) if m.is_symlink() => {
                let target = std::fs::canonicalize(&dir).ok();
                std::fs::remove_file(&dir).or_else(|_| std::fs::remove_dir(&dir))?;
                std::fs::create_dir(&dir)?;
                for e in target.iter().flat_map(std::fs::read_dir).flatten() {
                    let e = e?;
                    let (from, name) = (e.path(), e.file_name());
                    if !VCS_ENTRIES.contains(&name.to_string_lossy().as_ref()) {
                        link(&from, &dir.join(name))?;
                    }
                }
            }
            Ok(_) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(root.join(path))
}

#[cfg(unix)]
fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, at)
}

#[cfg(windows)]
fn link(target: &Path, at: &Path) -> std::io::Result<()> {
    match target.is_dir() {
        true => std::os::windows::fs::symlink_dir(target, at),
        false => std::os::windows::fs::symlink_file(target, at),
    }
}

/// Remove the file at `path`, if any, so that what is written there next is
/// a new file and not one hard-linked to a source.
pub fn clear(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

pub fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir);
    cmd
}

/// Stdout of a command that must succeed.
pub fn output(cmd: &mut Command) -> Result<Vec<u8>, String> {
    let out = cmd.output().map_err(|e| format!("cannot run git: {e}"))?;
    if !out.status.success() {
        let msg = String::from_utf8_lossy(&out.stderr);
        let msg = msg.trim().trim_start_matches("fatal: ").trim_start_matches("error: ");
        return Err(format!("git: {msg}"));
    }
    Ok(out.stdout)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_listing_leaves_out_version_control_metadata() {
        let dir = std::env::temp_dir().join(format!("typst-redline-vcs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".hg")).unwrap();
        std::fs::write(dir.join(".hg/store"), "").unwrap();
        std::fs::write(dir.join(".fslckout"), "").unwrap();
        std::fs::write(
            dir.join("main.typ"),
            "Text.
",
        )
        .unwrap();
        let listed = Tree::Dir(dir.clone()).list().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(listed, ["main.typ"]);
    }
}
