//! `Pathname`, `Dir`, `File`, `FileUtils`, `Utils` and process execution.
//!
//! Everything that changes the file system runs only during `def install`
//! (when an [`InstallContext`](crate::InstallContext) is present). Relative
//! paths resolve against the interpreter's working directory, which starts at
//! the build directory; the process-wide current directory is never changed.

use std::fs;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::rc::Rc;

use crate::ErrorKind;
use crate::interp::{Args, Flow, Interp, R, fail, invalid, pattern_text, unsupported};
use crate::value::Value;

const PATH_METHODS: &str = "/, +, join, to_s, basename, dirname, parent, extname, sub_ext, relative_path_from, exist?, directory?, file?, symlink?, executable?, children, entries, glob, read, readlines, realpath, mkpath, write, atomic_write, append_lines, install, install_symlink, install_metafiles, make_symlink, make_relative_symlink, write_exec_script, write_env_script, env_script_all_files, chmod, unlink, delete, rmtree, rename";

/// `FileUtils` methods that a formula may call without a receiver.
pub(crate) const FILEUTILS: &[&str] = &[
    "cp",
    "cp_r",
    "mv",
    "rm",
    "rm_f",
    "rm_r",
    "rm_rf",
    "rmtree",
    "mkdir",
    "mkdir_p",
    "makedirs",
    "mkpath",
    "ln",
    "ln_s",
    "ln_sf",
    "ln_sr",
    "chmod",
    "chmod_R",
    "touch",
    "install",
    "rmdir",
    "cd",
    "chdir",
    "pwd",
    "remove_dir",
    "remove_file",
    "copy",
    "move",
    "compare_file",
    "identical?",
];

fn io_error<'a>(line: usize, what: String, e: &std::io::Error) -> Flow<'a> {
    fail(ErrorKind::Io, line, format!("{what}: {e}"))
}

#[cfg(unix)]
fn symlink(target: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

#[cfg(not(unix))]
fn symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlinks need a Unix system",
    ))
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn exists_or_symlink(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok()
}

/// Remove a file, symlink or whole directory tree.
fn remove_any(p: &Path) -> std::io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub(crate) fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let target = fs::read_link(src)?;
        remove_any(dst)?;
        symlink(&target, dst)
    } else if meta.is_dir() {
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        fs::copy(src, dst).map(|_| ())
    }
}

/// Move like `FileUtils.mv`: rename, or copy and delete across file systems.
fn move_path(src: &Path, dst: &Path) -> std::io::Result<()> {
    match fs::rename(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            copy_recursive(src, dst)?;
            remove_any(src)
        }
        Err(e) => Err(e),
    }
}

/// `target` relative to the directory `base`, both absolute.
pub(crate) fn relative_path(target: &Path, base: &Path) -> PathBuf {
    let t: Vec<Component<'_>> = target.components().collect();
    let b: Vec<Component<'_>> = base.components().collect();
    let common = t.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    let mut out = PathBuf::new();
    for _ in common..b.len() {
        out.push("..");
    }
    for c in &t[common..] {
        out.push(c.as_os_str());
    }
    if out.as_os_str().is_empty() {
        out.push(".");
    }
    out
}

fn basename(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.to_string_lossy().into_owned())
}

/// Ruby's `File.extname`: `.gz` for `a.tar.gz`, empty for dotfiles.
fn extname(name: &str) -> &str {
    let trimmed = name.trim_start_matches('.');
    match trimmed.rfind('.') {
        Some(i) if i + 1 < trimmed.len() => &trimmed[i..],
        _ => "",
    }
}

impl<'a> Interp<'a> {
    pub(crate) fn abs(&self, p: &Path) -> PathBuf {
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.cwd.join(p)
        }
    }

    pub(crate) fn require_install(&self, line: usize, what: &str) -> Result<(), Flow<'a>> {
        if self.install.is_none() {
            return Err(invalid(
                line,
                format!(
                    "{what} changes files and may only run inside `def install`, but the file calls it while loading. Move it into `def install`"
                ),
            ));
        }
        Ok(())
    }

    fn arg_path(&self, v: &Value<'a>, line: usize, what: &str) -> Result<PathBuf, Flow<'a>> {
        Ok(PathBuf::from(self.text(v, line, what)?))
    }

    /// Flatten path arguments (strings, paths and arrays of them).
    fn path_list(
        &self,
        values: &[Value<'a>],
        line: usize,
        what: &str,
    ) -> Result<Vec<PathBuf>, Flow<'a>> {
        let mut out = Vec::new();
        for v in values {
            match v {
                Value::Array(items) => out.extend(self.path_list(&items.borrow(), line, what)?),
                other => out.push(self.arg_path(other, line, what)?),
            }
        }
        Ok(out)
    }

    pub(crate) fn path_method(
        &mut self,
        recv: Value<'a>,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let Value::Path(p) = &recv else {
            unreachable!("path_method on non-path")
        };
        let p: PathBuf = (**p).clone();
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        let full = self.abs(&p);
        Ok(match name {
            "/" | "+" | "join" => {
                let mut out = p;
                for a in &args.pos {
                    out.push(self.text(a, line, &format!("the argument of `Pathname#{name}`"))?);
                }
                Value::path(out)
            }
            "to_s" | "to_str" | "to_path" => Value::str(p.to_string_lossy()),
            "basename" => {
                let mut b = basename(&p);
                if let Some(ext) = args.pos.first() {
                    let ext = ext.to_s();
                    if ext == ".*" {
                        let e = extname(&b).len();
                        b.truncate(b.len() - e);
                    } else if let Some(s) = b.strip_suffix(ext.as_str()) {
                        b = s.to_string();
                    }
                }
                Value::path(b)
            }
            "dirname" | "parent" => Value::path(
                p.parent()
                    .map_or_else(|| PathBuf::from("."), Path::to_path_buf),
            ),
            "extname" => Value::str(extname(&basename(&p))),
            "sub_ext" => {
                let b = basename(&p);
                let stem = &b[..b.len() - extname(&b).len()];
                Value::path(p.with_file_name(format!("{stem}{}", arg0.to_s())))
            }
            "absolute?" => Value::Bool(p.is_absolute()),
            "relative?" => Value::Bool(!p.is_absolute()),
            "relative_path_from" => {
                let base =
                    self.abs(&self.arg_path(&arg0, line, "the base of `relative_path_from`")?);
                Value::path(relative_path(&full, &base))
            }
            "expand_path" | "cleanpath" => Value::path(full),
            "exist?" => Value::Bool(full.exists()),
            "directory?" => Value::Bool(full.is_dir()),
            "file?" => Value::Bool(full.is_file()),
            "symlink?" => {
                Value::Bool(fs::symlink_metadata(&full).is_ok_and(|m| m.file_type().is_symlink()))
            }
            "executable?" => Value::Bool(is_executable(&full)),
            "readable?" => Value::Bool(full.exists()),
            "empty?" | "zero?" => Value::Bool(if full.is_dir() {
                fs::read_dir(&full)
                    .map(|mut d| d.next().is_none())
                    .unwrap_or(false)
            } else {
                fs::metadata(&full).is_ok_and(|m| m.len() == 0)
            }),
            "size" => Value::Int(
                fs::metadata(&full)
                    .map_err(|e| io_error(line, format!("cannot read {}", full.display()), &e))?
                    .len() as i64,
            ),
            "children" | "entries" | "each_child" => {
                let mut names: Vec<String> = fs::read_dir(&full)
                    .map_err(|e| io_error(line, format!("cannot list {}", full.display()), &e))?
                    .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect();
                names.sort();
                let items: Vec<Value<'a>> =
                    names.into_iter().map(|n| Value::path(p.join(n))).collect();
                if name == "each_child" {
                    let Some(b) = args.block.clone() else {
                        return Err(invalid(line, "`each_child` needs a block"));
                    };
                    for i in items {
                        self.yield_block(&b, vec![i], line)?;
                    }
                    recv
                } else {
                    Value::array(items)
                }
            }
            "glob" => {
                let pat = self.text(&arg0, line, "the pattern of `Pathname#glob`")?;
                let mut out = Vec::new();
                for m in glob(&full, &pat) {
                    out.push(Value::path(p.join(m)));
                }
                Value::array(out)
            }
            "read" | "binread" => Value::str(
                fs::read_to_string(&full)
                    .map_err(|e| io_error(line, format!("cannot read {}", full.display()), &e))?,
            ),
            "readlines" => {
                let s = fs::read_to_string(&full)
                    .map_err(|e| io_error(line, format!("cannot read {}", full.display()), &e))?;
                Value::array(s.split_inclusive('\n').map(Value::str).collect())
            }
            "realpath" => {
                Value::path(fs::canonicalize(&full).map_err(|e| {
                    io_error(line, format!("cannot resolve {}", full.display()), &e)
                })?)
            }
            "readlink" => {
                Value::path(fs::read_link(&full).map_err(|e| {
                    io_error(line, format!("cannot read link {}", full.display()), &e)
                })?)
            }
            "==" | "eql?" => Value::Bool(match &arg0 {
                Value::Path(o) => **o == p,
                Value::Str(s) => p == Path::new(&**s),
                _ => false,
            }),
            "<=>" => {
                Value::Int(p.cmp(&self.arg_path(&arg0, line, "the argument of `<=>`")?) as i64)
            }
            "mkpath"
            | "mkdir"
            | "write"
            | "binwrite"
            | "atomic_write"
            | "append_lines"
            | "install"
            | "install_symlink"
            | "install_metafiles"
            | "make_symlink"
            | "make_relative_symlink"
            | "write_exec_script"
            | "write_env_script"
            | "env_script_all_files"
            | "chmod"
            | "unlink"
            | "delete"
            | "rmtree"
            | "rmdir"
            | "rename"
            | "cp"
            | "touch" => {
                self.require_install(line, &format!("`Pathname#{name}`"))?;
                self.path_mutation(&p, &full, name, args, line)?;
                recv
            }
            // Pathname has most String methods through `to_s` in practice.
            "start_with?" | "end_with?" | "include?" | "sub" | "gsub" | "split" | "length"
            | "size_str" => {
                return self.call_method(Value::str(p.to_string_lossy()), name, args, line);
            }
            _ => return self.object_method(recv, name, args, line, PATH_METHODS),
        })
    }

    fn path_mutation(
        &mut self,
        p: &Path,
        full: &Path,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> Result<(), Flow<'a>> {
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        let shown = p.display().to_string();
        match name {
            "mkpath" => fs::create_dir_all(full)
                .map_err(|e| io_error(line, format!("cannot create {shown}"), &e)),
            "mkdir" => fs::create_dir(full)
                .map_err(|e| io_error(line, format!("cannot create {shown}"), &e)),
            "write" | "binwrite" | "atomic_write" => {
                if name == "write" && exists_or_symlink(full) {
                    return Err(fail(
                        ErrorKind::Io,
                        line,
                        format!(
                            "will not overwrite {shown}; `Pathname#write` refuses to replace an existing file"
                        ),
                    ));
                }
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        io_error(line, format!("cannot create {}", parent.display()), &e)
                    })?;
                }
                let content = self.text(&arg0, line, "the content of `write`")?;
                fs::write(full, content)
                    .map_err(|e| io_error(line, format!("cannot write {shown}"), &e))
            }
            "append_lines" => {
                if !full.exists() {
                    return Err(fail(
                        ErrorKind::Io,
                        line,
                        format!("cannot append to {shown}: it does not exist"),
                    ));
                }
                let mut content = self.text(&arg0, line, "the content of `append_lines`")?;
                if !content.ends_with('\n') {
                    content.push('\n');
                }
                fs::OpenOptions::new()
                    .append(true)
                    .open(full)
                    .and_then(|mut f| f.write_all(content.as_bytes()))
                    .map_err(|e| io_error(line, format!("cannot append to {shown}"), &e))
            }
            "install" => {
                let mut pairs: Vec<(PathBuf, String)> = Vec::new();
                let push_hash = |me: &Self,
                                 pairs: &mut Vec<(PathBuf, String)>,
                                 h: &Value<'a>|
                 -> Result<(), Flow<'a>> {
                    if let Value::Hash(h) = h {
                        for (k, v) in h.borrow().iter() {
                            pairs.push((
                                me.arg_path(k, line, "an `install` source")?,
                                me.text(v, line, "an `install` target name")?,
                            ));
                        }
                    }
                    Ok(())
                };
                for v in &args.pos {
                    match v {
                        Value::Hash(_) => push_hash(self, &mut pairs, v)?,
                        _ => {
                            for src in self.path_list(
                                std::slice::from_ref(v),
                                line,
                                "an `install` source",
                            )? {
                                let b = basename(&src);
                                pairs.push((src, b));
                            }
                        }
                    }
                }
                if let Some(kw) = &args.kw {
                    push_hash(self, &mut pairs, kw)?;
                }
                if pairs.is_empty() {
                    eprintln!("Warning: tried to install an empty list to {shown}");
                }
                let renamed = full.starts_with(self.prefix.join("etc"));
                for (src, new_name) in pairs {
                    self.install_one(&src, full, &new_name, renamed, line)?;
                }
                Ok(())
            }
            // brew's Pathname#install_metafiles(from = Dir.pwd).
            "install_metafiles" => {
                self.require_install(line, "`install_metafiles`")?;
                let from = match args.pos.first() {
                    Some(v) => self.abs(&self.arg_path(v, line, "a source directory")?),
                    None => self.cwd.clone(),
                };
                fs::create_dir_all(full)
                    .map_err(|e| io_error(line, format!("cannot create {shown}"), &e))?;
                let entries = fs::read_dir(&from)
                    .map_err(|e| io_error(line, format!("cannot read {}", from.display()), &e))?;
                for entry in entries.flatten() {
                    let path = entry.path();
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let real = fs::canonicalize(&path).unwrap_or(path.clone());
                    if real.is_dir()
                        || fs::metadata(&real).map_or(true, |m| m.len() == 0)
                        || !crate::is_metafile(&name)
                    {
                        continue;
                    }
                    let target = full.join(&name);
                    move_path(&real, &target)
                        .map_err(|e| io_error(line, format!("cannot install {name}"), &e))?;
                    use std::os::unix::fs::PermissionsExt as _;
                    let _ = fs::set_permissions(&target, fs::Permissions::from_mode(0o644));
                }
                Ok(())
            }
            "install_symlink" => {
                let mut pairs: Vec<(PathBuf, String)> = Vec::new();
                for v in args.all() {
                    match &v {
                        Value::Hash(h) => {
                            for (k, t) in h.borrow().iter() {
                                pairs.push((
                                    self.arg_path(k, line, "an `install_symlink` source")?,
                                    self.text(t, line, "an `install_symlink` name")?,
                                ));
                            }
                        }
                        _ => {
                            for src in self.path_list(
                                std::slice::from_ref(&v),
                                line,
                                "an `install_symlink` source",
                            )? {
                                let b = basename(&src);
                                pairs.push((src, b));
                            }
                        }
                    }
                }
                fs::create_dir_all(full)
                    .map_err(|e| io_error(line, format!("cannot create {shown}"), &e))?;
                let dstdir = fs::canonicalize(full)
                    .map_err(|e| io_error(line, format!("cannot resolve {shown}"), &e))?;
                for (src, new_name) in pairs {
                    let mut src = if src.is_absolute() {
                        src
                    } else {
                        dstdir.join(src)
                    };
                    if let Some(parent) = src.parent()
                        && let Ok(real) = fs::canonicalize(parent)
                    {
                        src = real.join(basename(&src));
                    }
                    let link = dstdir.join(&new_name);
                    if fs::symlink_metadata(&link).is_ok_and(|m| !m.is_dir()) {
                        fs::remove_file(&link).map_err(|e| {
                            io_error(line, format!("cannot replace {}", link.display()), &e)
                        })?;
                    }
                    symlink(&relative_path(&src, &dstdir), &link).map_err(|e| {
                        io_error(line, format!("cannot link {}", link.display()), &e)
                    })?;
                }
                Ok(())
            }
            "make_symlink" | "make_relative_symlink" => {
                let target = self.arg_path(&arg0, line, "the target of the symlink")?;
                let target = if name == "make_relative_symlink" {
                    let parent = full.parent().unwrap_or(Path::new("/"));
                    relative_path(&self.abs(&target), parent)
                } else {
                    target
                };
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        io_error(line, format!("cannot create {}", parent.display()), &e)
                    })?;
                }
                symlink(&target, full)
                    .map_err(|e| io_error(line, format!("cannot link {shown}"), &e))
            }
            "write_exec_script" => {
                let targets = self.path_list(&args.pos, line, "an exec script target")?;
                fs::create_dir_all(full)
                    .map_err(|e| io_error(line, format!("cannot create {shown}"), &e))?;
                for t in targets {
                    let script = full.join(basename(&t));
                    let body = format!("#!/bin/bash\nexec \"{}\" \"$@\"\n", t.display());
                    if exists_or_symlink(&script) {
                        return Err(fail(
                            ErrorKind::Io,
                            line,
                            format!("will not overwrite {}", script.display()),
                        ));
                    }
                    fs::write(&script, body).map_err(|e| {
                        io_error(line, format!("cannot write {}", script.display()), &e)
                    })?;
                }
                Ok(())
            }
            "write_env_script" => {
                let target = self.arg_path(&arg0, line, "the target of `write_env_script`")?;
                let (extra, env) = match (args.pos.get(1), &args.kw) {
                    (Some(Value::Hash(_)), _) => (String::new(), args.pos[1].clone()),
                    (Some(Value::Array(a)), Some(kw)) => (
                        a.borrow()
                            .iter()
                            .map(Value::to_s)
                            .collect::<Vec<_>>()
                            .join(" "),
                        kw.clone(),
                    ),
                    (Some(other), Some(kw)) => (other.to_s(), kw.clone()),
                    (None, Some(kw)) => (String::new(), kw.clone()),
                    _ => {
                        return Err(invalid(
                            line,
                            "`write_env_script` needs a target and a hash of environment variables",
                        ));
                    }
                };
                let mut export = String::new();
                if let Value::Hash(h) = &env {
                    for (k, v) in h.borrow().iter() {
                        export.push_str(&format!("{}=\"{}\" ", k.to_s(), v.to_s()));
                    }
                }
                if let Some(parent) = full.parent() {
                    fs::create_dir_all(parent).map_err(|e| {
                        io_error(line, format!("cannot create {}", parent.display()), &e)
                    })?;
                }
                if exists_or_symlink(full) {
                    return Err(fail(
                        ErrorKind::Io,
                        line,
                        format!("will not overwrite {shown}"),
                    ));
                }
                // Same bytes as Homebrew's heredoc, including the double space when there are no arguments.
                let body = format!(
                    "#!/bin/bash\n{export}exec \"{}\" {extra} \"$@\"\n",
                    target.display()
                );
                fs::write(full, body)
                    .map_err(|e| io_error(line, format!("cannot write {shown}"), &e))?;
                set_mode(full, 0o555)
                    .map_err(|e| io_error(line, format!("cannot chmod {shown}"), &e))
            }
            "env_script_all_files" => {
                let dst = self.abs(&self.arg_path(&arg0, line, "the target directory")?);
                let env = args
                    .pos
                    .get(1)
                    .cloned()
                    .or_else(|| args.kw.clone())
                    .unwrap_or_else(|| Value::hash(Vec::new()));
                fs::create_dir_all(&dst)
                    .map_err(|e| io_error(line, format!("cannot create {}", dst.display()), &e))?;
                let mut files: Vec<PathBuf> = fs::read_dir(full)
                    .map_err(|e| io_error(line, format!("cannot list {shown}"), &e))?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .filter(|p| !p.is_dir())
                    .collect();
                files.sort();
                for f in files {
                    let new_file = dst.join(basename(&f));
                    if exists_or_symlink(&new_file) {
                        return Err(fail(
                            ErrorKind::Io,
                            line,
                            format!("{} already exists", new_file.display()),
                        ));
                    }
                    move_path(&f, &new_file)
                        .map_err(|e| io_error(line, format!("cannot move {}", f.display()), &e))?;
                    let wrapper = Value::path(f.clone());
                    self.path_method(
                        wrapper,
                        "write_env_script",
                        Args {
                            pos: vec![Value::path(new_file), env.clone()],
                            ..Args::default()
                        },
                        line,
                    )?;
                }
                Ok(())
            }
            "chmod" => {
                let Value::Int(mode) = arg0 else {
                    return Err(invalid(
                        line,
                        format!(
                            "`chmod` needs an octal mode such as 0755, not {}",
                            arg0.inspect()
                        ),
                    ));
                };
                set_mode(full, mode as u32)
                    .map_err(|e| io_error(line, format!("cannot chmod {shown}"), &e))
            }
            "unlink" | "delete" => fs::remove_file(full)
                .map_err(|e| io_error(line, format!("cannot delete {shown}"), &e)),
            "rmdir" => fs::remove_dir(full)
                .map_err(|e| io_error(line, format!("cannot remove {shown}"), &e)),
            "rmtree" => {
                remove_any(full).map_err(|e| io_error(line, format!("cannot remove {shown}"), &e))
            }
            "rename" => {
                let to = self.abs(&self.arg_path(&arg0, line, "the new name")?);
                fs::rename(full, &to)
                    .map_err(|e| io_error(line, format!("cannot rename {shown}"), &e))
            }
            "touch" => fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(full)
                .map(|_| ())
                .map_err(|e| io_error(line, format!("cannot touch {shown}"), &e)),
            _ => Err(unsupported(
                line,
                &format!("`Pathname#{name}`"),
                PATH_METHODS,
            )),
        }
    }

    /// `Pathname#install_p`: move one source into `dir` as `new_name`.
    fn install_one(
        &mut self,
        src: &Path,
        dir: &Path,
        new_name: &str,
        renamed: bool,
        line: usize,
    ) -> Result<(), Flow<'a>> {
        let src_full = self.abs(src);
        if !exists_or_symlink(&src_full) {
            return Err(fail(
                ErrorKind::Io,
                line,
                format!(
                    "cannot install `{}`: it does not exist in {}. The formula expects a file the download does not contain",
                    src.display(),
                    self.cwd.display()
                ),
            ));
        }
        let mut dst = dir.join(new_name);
        if renamed {
            // `etc.install` keeps an existing, changed config and writes `*.default`.
            if src_full.is_dir() {
                let mut children: Vec<PathBuf> = fs::read_dir(&src_full)
                    .map_err(|e| io_error(line, format!("cannot list {}", src_full.display()), &e))?
                    .filter_map(|e| e.ok().map(|e| e.path()))
                    .collect();
                children.sort();
                for c in children {
                    let b = basename(&c);
                    self.install_one(&c, &dst, &b, true, line)?;
                }
                return Ok(());
            }
            if dst.is_file() && fs::read(&dst).ok() != fs::read(&src_full).ok() {
                dst = dir.join(format!("{new_name}.default"));
            }
        }
        fs::create_dir_all(dir)
            .map_err(|e| io_error(line, format!("cannot create {}", dir.display()), &e))?;
        if dst.is_dir() && !fs::symlink_metadata(&dst).is_ok_and(|m| m.file_type().is_symlink()) {
            dst = dst.join(basename(&src_full));
        }
        if self.install.is_some_and(|c| c.verbose) {
            eprintln!("==> install {} -> {}", src_full.display(), dst.display());
        }
        move_path(&src_full, &dst).map_err(|e| {
            io_error(
                line,
                format!("cannot move {} to {}", src_full.display(), dst.display()),
                &e,
            )
        })
    }

    pub(crate) fn fs_module_method(
        &mut self,
        m: &str,
        name: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let arg0 = args.pos.first().cloned().unwrap_or(Value::Nil);
        match (m, name) {
            ("Dir", "[]" | "glob") => {
                let base = match args.kw("base") {
                    Some(b) => self.abs(&self.arg_path(&b, line, "the `base:` of `Dir.glob`")?),
                    None => self.cwd.clone(),
                };
                let mut out = Vec::new();
                for pat in self.path_list(&args.pos, line, "a glob pattern")? {
                    for hit in glob(&base, &pat.to_string_lossy()) {
                        out.push(Value::str(hit));
                    }
                }
                if let Some(b) = args.block.clone() {
                    for v in out {
                        self.yield_block(&b, vec![v], line)?;
                    }
                    return Ok(Value::Nil);
                }
                Ok(Value::array(out))
            }
            ("Dir", "home") => Ok(Value::str(self.home())),
            ("Dir", "pwd" | "getwd") => Ok(Value::str(self.cwd.to_string_lossy())),
            ("Dir", "exist?") => Ok(Value::Bool(
                self.abs(&self.arg_path(&arg0, line, "a directory")?)
                    .is_dir(),
            )),
            ("Dir", "children" | "entries") => {
                let dir = self.abs(&self.arg_path(&arg0, line, "a directory")?);
                let mut names: Vec<String> = fs::read_dir(&dir)
                    .map_err(|e| io_error(line, format!("cannot list {}", dir.display()), &e))?
                    .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
                    .collect();
                names.sort();
                Ok(Value::array(names.into_iter().map(Value::str).collect()))
            }
            ("Dir", "mkdir") | ("FileUtils", _) => {
                let r = self.fileutils(if m == "Dir" { "mkdir" } else { name }, args, line);
                r.unwrap_or_else(|| Err(unsupported(line, &format!("`FileUtils.{name}`"), "cp, cp_r, mv, rm, rm_f, rm_r, rm_rf, mkdir, mkdir_p, ln, ln_s, ln_sf, chmod, chmod_R, touch, install, rmdir, cd")))
            }
            ("Dir", "chdir") => self.fileutils("cd", args, line).expect("cd is handled"),
            ("File", "join") => {
                // Ruby joins at the boundaries only: `https://x` keeps its `//`.
                let mut parts = args.pos.iter().map(Value::to_s);
                let first = parts.next().unwrap_or_default();
                let joined = parts.fold(first, |left, right| {
                    format!(
                        "{}/{}",
                        left.trim_end_matches('/'),
                        right.trim_start_matches('/')
                    )
                });
                Ok(Value::str(joined))
            }
            ("File", "basename") => {
                let p = self.arg_path(&arg0, line, "a path")?;
                let mut b = basename(&p);
                if let Some(ext) = args.pos.get(1) {
                    let ext = ext.to_s();
                    if ext == ".*" {
                        let e = extname(&b).len();
                        b.truncate(b.len() - e);
                    } else if let Some(s) = b.strip_suffix(ext.as_str()) {
                        b = s.to_string();
                    }
                }
                Ok(Value::str(b))
            }
            ("File", "dirname") => {
                let p = self.arg_path(&arg0, line, "a path")?;
                Ok(Value::str(p.parent().map_or_else(
                    || ".".to_string(),
                    |d| {
                        let s = d.to_string_lossy().into_owned();
                        if s.is_empty() { ".".into() } else { s }
                    },
                )))
            }
            ("File", "extname") => Ok(Value::str(extname(&basename(
                &self.arg_path(&arg0, line, "a path")?,
            )))),
            ("File", "expand_path") => {
                let p = self.arg_path(&arg0, line, "a path")?;
                let p = match p.to_string_lossy().strip_prefix('~') {
                    Some(rest) => PathBuf::from(format!("{}{rest}", self.home())),
                    None => p,
                };
                let base = match args.pos.get(1) {
                    Some(b) => self.abs(&self.arg_path(b, line, "a base directory")?),
                    None => self.cwd.clone(),
                };
                Ok(Value::str(
                    crate::interp::normalize(&base.join(p)).to_string_lossy(),
                ))
            }
            (
                "File",
                "exist?" | "file?" | "directory?" | "symlink?" | "executable?" | "readable?"
                | "size?" | "zero?" | "empty?" | "read" | "readlines" | "readlink" | "realpath"
                | "size",
            ) => {
                let p = self.arg_path(&arg0, line, "a path")?;
                let r = self.path_method(
                    Value::path(p),
                    if name == "size?" { "size" } else { name },
                    Args::default(),
                    line,
                );
                match (name, r) {
                    ("size?", Err(_)) => Ok(Value::Nil),
                    ("read" | "readlines" | "size", r) => r,
                    ("readlink" | "realpath", r) => r.map(|v| Value::str(v.to_s())),
                    (_, r) => r,
                }
            }
            ("File", "write") => {
                self.require_install(line, "`File.write`")?;
                let p = self.abs(&self.arg_path(&arg0, line, "a path")?);
                let content = args.pos.get(1).map(Value::to_s).unwrap_or_default();
                fs::write(&p, &content)
                    .map_err(|e| io_error(line, format!("cannot write {}", p.display()), &e))?;
                Ok(Value::Int(content.len() as i64))
            }
            ("File", "delete" | "unlink") => {
                self.require_install(line, "`File.delete`")?;
                for p in self.path_list(&args.pos, line, "a path")? {
                    let p = self.abs(&p);
                    fs::remove_file(&p).map_err(|e| {
                        io_error(line, format!("cannot delete {}", p.display()), &e)
                    })?;
                }
                Ok(Value::Nil)
            }
            ("File", "rename") => {
                self.require_install(line, "`File.rename`")?;
                let from = self.abs(&self.arg_path(&arg0, line, "a path")?);
                let to = self.abs(&self.arg_path(
                    args.pos.get(1).unwrap_or(&Value::Nil),
                    line,
                    "a path",
                )?);
                fs::rename(&from, &to)
                    .map_err(|e| io_error(line, format!("cannot rename {}", from.display()), &e))?;
                Ok(Value::Int(0))
            }
            ("File", "symlink") => {
                self.require_install(line, "`File.symlink`")?;
                let target = self.arg_path(&arg0, line, "a path")?;
                let link = self.abs(&self.arg_path(
                    args.pos.get(1).unwrap_or(&Value::Nil),
                    line,
                    "a path",
                )?);
                symlink(&target, &link)
                    .map_err(|e| io_error(line, format!("cannot link {}", link.display()), &e))?;
                Ok(Value::Int(0))
            }
            ("File", "chmod") => self
                .fileutils("chmod", args, line)
                .expect("chmod is handled"),
            // brew's Utils.git_head / git_short_head of a git checkout (the
            // build directory when the source came from git).
            ("Utils", "git_head" | "git_short_head") => {
                let repo = match args.pos.first() {
                    Some(v) => self.abs(&self.arg_path(v, line, "a repository path")?),
                    None => self.cwd.clone(),
                };
                let mut command = vec![
                    Value::str("git"),
                    Value::str("-C"),
                    Value::path(repo),
                    Value::str("rev-parse"),
                ];
                if name == "git_short_head" {
                    let length = args
                        .kw("length")
                        .map_or_else(String::new, |v| format!("={}", v.to_s()));
                    command.push(Value::str(format!("--short{length}")));
                }
                command.push(Value::str("HEAD"));
                let (out, ok) = self.run_command(&command, &[], true, line)?;
                Ok(if ok {
                    Value::str(out.trim())
                } else {
                    Value::Nil
                })
            }
            ("Utils", "safe_popen_read" | "popen_read") => {
                let (out, ok) = self.run_command(&args.pos, &[], true, line)?;
                if !ok && name == "safe_popen_read" {
                    return Err(fail(
                        ErrorKind::Command,
                        line,
                        format!("`{}` failed", command_line(&args.pos)),
                    ));
                }
                Ok(Value::str(out))
            }
            ("Pathname", "glob") => {
                let pat = self.text(&arg0, line, "a glob pattern")?;
                Ok(Value::array(
                    glob(&self.cwd, &pat).into_iter().map(Value::path).collect(),
                ))
            }
            _ => Err(unsupported(
                line,
                &format!("`{m}.{name}`"),
                match m {
                    "Dir" => {
                        "Dir[], Dir.glob, Dir.home, Dir.pwd, Dir.exist?, Dir.children, Dir.mkdir, Dir.chdir"
                    }
                    "File" => {
                        "File.join, basename, dirname, extname, expand_path, exist?, file?, directory?, symlink?, executable?, read, readlines, write, delete, rename, symlink, chmod"
                    }
                    "Utils" => "Utils.safe_popen_read, Utils.popen_read",
                    _ => "",
                },
            )),
        }
    }

    fn home(&self) -> String {
        if self.install.is_none() && !matches!(self.dsl, crate::interp::Dsl::Brewfile(_)) {
            // Homebrew's API placeholder for the user's home directory.
            return "/$HOME".to_string();
        }
        self.env_get("HOME").unwrap_or_else(|| "/".to_string())
    }

    /// `FileUtils` methods, also callable without a receiver inside a
    /// formula. `None` if `name` is not one of them.
    pub(crate) fn fileutils(&mut self, name: &str, args: Args<'a>, line: usize) -> Option<R<'a>> {
        if !FILEUTILS.contains(&name) {
            return None;
        }
        Some(self.fileutils_inner(name, args, line))
    }

    fn fileutils_inner(&mut self, name: &str, args: Args<'a>, line: usize) -> R<'a> {
        if name == "pwd" {
            return Ok(Value::str(self.cwd.to_string_lossy()));
        }
        if name == "cd" || name == "chdir" {
            let dir = self.abs(&self.arg_path(
                args.pos.first().unwrap_or(&Value::Nil),
                line,
                "the directory of `cd`",
            )?);
            if !dir.is_dir() {
                return Err(fail(
                    ErrorKind::Io,
                    line,
                    format!("cannot cd into {}: it is not a directory", dir.display()),
                ));
            }
            let Some(b) = args.block.clone() else {
                self.cwd = dir;
                return Ok(Value::Nil);
            };
            let saved = std::mem::replace(&mut self.cwd, dir);
            let r = self.yield_block(&b, Vec::new(), line);
            self.cwd = saved;
            return r;
        }
        if name == "compare_file" || name == "identical?" {
            let a = self.abs(&self.arg_path(
                args.pos.first().unwrap_or(&Value::Nil),
                line,
                "a path",
            )?);
            let b =
                self.abs(&self.arg_path(args.pos.get(1).unwrap_or(&Value::Nil), line, "a path")?);
            return Ok(Value::Bool(
                fs::read(&a)
                    .ok()
                    .is_some_and(|x| fs::read(&b).ok() == Some(x)),
            ));
        }
        self.require_install(line, &format!("`{name}`"))?;
        let err = |what: String, e: std::io::Error| io_error(line, what, &e);
        match name {
            "mkdir" | "mkdir_p" | "makedirs" | "mkpath" => {
                for p in self.path_list(&args.pos, line, "a directory")? {
                    let p = self.abs(&p);
                    let r = if name == "mkdir" {
                        fs::create_dir(&p)
                    } else {
                        fs::create_dir_all(&p)
                    };
                    r.map_err(|e| err(format!("cannot create {}", p.display()), e))?;
                }
            }
            "rm" | "rm_f" | "rm_r" | "rm_rf" | "rmtree" | "remove_file" | "remove_dir"
            | "rmdir" => {
                for p in self.path_list(&args.pos, line, "a path")? {
                    let p = self.abs(&p);
                    let r = match name {
                        "rm" | "remove_file" => fs::remove_file(&p),
                        "rm_f" => fs::remove_file(&p).or_else(|e| {
                            if e.kind() == std::io::ErrorKind::NotFound {
                                Ok(())
                            } else {
                                Err(e)
                            }
                        }),
                        "rmdir" | "remove_dir" => fs::remove_dir(&p),
                        "rm_r" => {
                            if exists_or_symlink(&p) {
                                remove_any(&p)
                            } else {
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::NotFound,
                                    "no such file or directory",
                                ))
                            }
                        }
                        _ => remove_any(&p),
                    };
                    r.map_err(|e| err(format!("cannot remove {}", p.display()), e))?;
                }
            }
            "cp" | "cp_r" | "mv" | "copy" | "move" | "install" | "ln" | "ln_s" | "ln_sf"
            | "ln_sr" => {
                let Some((dst, srcs)) = args.pos.split_last() else {
                    return Err(invalid(
                        line,
                        format!("`{name}` needs a source and a destination"),
                    ));
                };
                let dst = self.arg_path(dst, line, "the destination")?;
                let dst_full = self.abs(&dst);
                let srcs = self.path_list(srcs, line, "a source")?;
                for src in srcs {
                    let target = if dst_full.is_dir() {
                        dst_full.join(basename(&src))
                    } else {
                        dst_full.clone()
                    };
                    match name {
                        "ln_s" | "ln_sf" | "ln_sr" => {
                            if name != "ln_s" && exists_or_symlink(&target) && !target.is_dir() {
                                fs::remove_file(&target).map_err(|e| {
                                    err(format!("cannot replace {}", target.display()), e)
                                })?;
                            }
                            let link_to = if name == "ln_sr" {
                                relative_path(
                                    &self.abs(&src),
                                    target.parent().unwrap_or(Path::new("/")),
                                )
                            } else {
                                src.clone()
                            };
                            symlink(&link_to, &target)
                                .map_err(|e| err(format!("cannot link {}", target.display()), e))?;
                        }
                        "ln" => fs::hard_link(self.abs(&src), &target)
                            .map_err(|e| err(format!("cannot link {}", target.display()), e))?,
                        "mv" | "move" => move_path(&self.abs(&src), &target)
                            .map_err(|e| err(format!("cannot move {}", src.display()), e))?,
                        _ => {
                            let s = self.abs(&src);
                            if s.is_dir() && name != "cp_r" {
                                return Err(invalid(
                                    line,
                                    format!(
                                        "`{name}` cannot copy the directory {}; use `cp_r`",
                                        src.display()
                                    ),
                                ));
                            }
                            copy_recursive(&s, &target)
                                .map_err(|e| err(format!("cannot copy {}", src.display()), e))?;
                            if name == "install"
                                && let Some(Value::Int(mode)) = args.kw("mode")
                            {
                                set_mode(&target, mode as u32).map_err(|e| {
                                    err(format!("cannot chmod {}", target.display()), e)
                                })?;
                            }
                        }
                    }
                }
            }
            "chmod" | "chmod_R" => {
                let Some(Value::Int(mode)) = args.pos.first() else {
                    return Err(invalid(
                        line,
                        format!("`{name}` needs an octal mode such as 0755 as its first argument"),
                    ));
                };
                for p in self.path_list(&args.pos[1..], line, "a path")? {
                    let p = self.abs(&p);
                    set_mode(&p, *mode as u32)
                        .map_err(|e| err(format!("cannot chmod {}", p.display()), e))?;
                }
            }
            "touch" => {
                for p in self.path_list(&args.pos, line, "a path")? {
                    let p = self.abs(&p);
                    fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&p)
                        .map_err(|e| err(format!("cannot touch {}", p.display()), e))?;
                }
            }
            _ => unreachable!("fileutils name list"),
        }
        Ok(Value::Nil)
    }

    /// Run a command. A single string argument with spaces runs through
    /// `/bin/sh -c`, like Ruby's `system`. A leading hash sets environment
    /// variables. Returns stdout (when captured) and whether it succeeded.
    pub(crate) fn run_command(
        &mut self,
        args: &[Value<'a>],
        extra_env: &[(String, String)],
        capture: bool,
        line: usize,
    ) -> Result<(String, bool), Flow<'a>> {
        self.run_process(args, extra_env, capture, true, line)
    }

    fn run_process(
        &mut self,
        args: &[Value<'a>],
        extra_env: &[(String, String)],
        capture: bool,
        shell: bool,
        line: usize,
    ) -> Result<(String, bool), Flow<'a>> {
        self.require_install(line, "running a command")?;
        let mut env: Vec<(String, String)> = extra_env.to_vec();
        let mut rest = args;
        if let Some((Value::Hash(h), tail)) = args.split_first() {
            for (k, v) in h.borrow().iter() {
                env.push((k.to_s(), v.to_s()));
            }
            rest = tail;
        }
        let mut words = Vec::new();
        for v in rest {
            match v {
                Value::Array(items) => words.extend(items.borrow().iter().map(Value::to_s)),
                other => words.push(self.text(other, line, "a command argument")?),
            }
        }
        if words.is_empty() {
            return Err(invalid(line, "no command to run"));
        }
        let shell_form = shell
            && words.len() == 1
            && words[0].contains([' ', '|', '&', ';', '>', '<', '$', '*', '`']);
        if let Some(ctx) = self.install.filter(|ctx| ctx.prebuilt_only) {
            // Programs that only move or mark prebuilt files.
            const FILE_TOOLS: &[&str] = &[
                "chmod",
                "chown",
                "cp",
                "ln",
                "mkdir",
                "mv",
                "rm",
                "rmdir",
                "touch",
                "tar",
                "unzip",
                "gunzip",
                "ditto",
                "xattr",
                "codesign",
                "install_name_tool",
                "PlistBuddy",
                "true",
                "echo",
            ];
            let program = if shell_form {
                words[0].split_whitespace().next().unwrap_or("")
            } else {
                words[0].as_str()
            };
            let path = PathBuf::from(program);
            let allowed = if path.components().count() > 1 {
                let full = self.abs(&path);
                full.starts_with(&ctx.keg)
                    || (full.starts_with("/usr/bin")
                        || full.starts_with("/bin")
                        || full.starts_with("/usr/libexec"))
                        && full.file_name().is_some_and(|name| {
                            FILE_TOOLS.contains(&name.to_string_lossy().as_ref())
                        })
            } else {
                FILE_TOOLS.contains(&program)
            };
            // A newline starts a second command in `sh -c`, like `;`.
            if !allowed
                || (shell_form && words[0].contains(['|', '&', ';', '`', '$', '\n', '\r']))
            {
                return Err(fail(
                    ErrorKind::NeedsBuild,
                    line,
                    format!(
                        "`def install` runs `{}`, which builds from source",
                        words.join(" ")
                    ),
                ));
            }
        }
        let mut cmd = if shell_form {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(&words[0]);
            c
        } else {
            let program = PathBuf::from(&words[0]);
            let program = if program.components().count() > 1 {
                self.abs(&program)
            } else {
                program
            };
            let mut c = Command::new(program);
            c.args(&words[1..]);
            c
        };
        cmd.current_dir(&self.cwd).stdin(Stdio::null());
        if self.install.is_some_and(|ctx| ctx.clean_env) {
            cmd.env_clear();
        }
        for (k, v) in self.env.iter().chain(env.iter()) {
            cmd.env(k, v);
        }
        if self.install.is_some_and(|c| c.verbose) {
            eprintln!("==> {}", words.join(" "));
        }
        if capture {
            let out = cmd.stderr(Stdio::inherit()).output().map_err(|e| {
                fail(
                    ErrorKind::Command,
                    line,
                    format!("cannot run `{}`: {e}", words.join(" ")),
                )
            })?;
            Ok((
                String::from_utf8_lossy(&out.stdout).into_owned(),
                out.status.success(),
            ))
        } else {
            let status = cmd
                .stdout(Stdio::from(std::io::stderr()))
                .stderr(Stdio::inherit())
                .status()
                .map_err(|e| {
                    fail(
                        ErrorKind::Command,
                        line,
                        format!("cannot run `{}`: {e}", words.join(" ")),
                    )
                })?;
            Ok((String::new(), status.success()))
        }
    }

    /// `inreplace paths, before, after` and the block form.
    pub(crate) fn inreplace(&mut self, args: Args<'a>, line: usize) -> R<'a> {
        self.require_install(line, "`inreplace`")?;
        let Some(first) = args.pos.first() else {
            return Err(invalid(line, "`inreplace` needs a file"));
        };
        let paths = self.path_list(std::slice::from_ref(first), line, "an `inreplace` file")?;
        let global = args.kw("global").is_none_or(|v| v.truthy());
        let audit = args.kw("audit_result").is_none_or(|v| v.truthy());
        for p in paths {
            let full = self.abs(&p);
            let content = fs::read_to_string(&full).map_err(|e| {
                io_error(line, format!("inreplace cannot read `{}`", p.display()), &e)
            })?;
            let new = if let Some(b) = args.block.clone() {
                let buf = Rc::new(std::cell::RefCell::new(content.clone()));
                self.yield_block(&b, vec![Value::Inreplace(buf.clone())], line)?;
                buf.borrow().clone()
            } else if let Some(Value::Regex(src)) = args.pos.get(1) {
                let buf = Value::Inreplace(Rc::new(std::cell::RefCell::new(content.clone())));
                let method = if global { "gsub!" } else { "sub!" };
                let src = src.clone();
                let rep = args
                    .pos
                    .get(2)
                    .cloned()
                    .ok_or_else(|| invalid(line, "`inreplace` needs a replacement"))?;
                let call = Args {
                    pos: vec![Value::Regex(src.clone()), rep],
                    ..Args::default()
                };
                match self.string_regex_method(&buf, &src, method, call, line) {
                    Ok(_) => buf.to_s(),
                    // Without `audit`, a pattern that matches nothing changes nothing.
                    Err(_) if !audit => content.clone(),
                    Err(error) => return Err(error),
                }
            } else {
                let before = pattern_text(args.pos.get(1).unwrap_or(&Value::Nil), line)?;
                let after = args
                    .pos
                    .get(2)
                    .map(Value::to_s)
                    .ok_or_else(|| invalid(line, "`inreplace` needs a replacement"))?;
                if global {
                    content.replace(&before, &after)
                } else {
                    content.replacen(&before, &after, 1)
                }
            };
            if audit && new == content {
                return Err(fail(
                    ErrorKind::Invalid,
                    line,
                    format!(
                        "inreplace failed: nothing changed in {}. The formula does not match the downloaded source",
                        p.display()
                    ),
                ));
            }
            fs::write(&full, new).map_err(|e| {
                io_error(line, format!("inreplace cannot write {}", p.display()), &e)
            })?;
        }
        Ok(Value::Nil)
    }

    /// `generate_completions_from_executable` (Homebrew `formula.rb`).
    pub(crate) fn generate_completions(
        &mut self,
        args: Args<'a>,
        completion_dirs: [PathBuf; 4],
        bin_dirs: [PathBuf; 2],
        line: usize,
    ) -> R<'a> {
        self.require_install(line, "`generate_completions_from_executable`")?;
        let commands: Vec<String> = args.pos.iter().map(Value::to_s).collect();
        let Some(executable) = commands.first().cloned() else {
            return Err(invalid(
                line,
                "`generate_completions_from_executable` needs the executable to run",
            ));
        };
        let base_name = match args.kw("base_name") {
            Some(v) if !matches!(v, Value::Nil) => v.to_s(),
            _ if bin_dirs
                .iter()
                .any(|d| executable.starts_with(&*d.to_string_lossy())) =>
            {
                basename(Path::new(&executable))
            }
            _ => self.name.clone(),
        };
        let format = args
            .kw("shell_parameter_format")
            .filter(|v| !matches!(v, Value::Nil));
        let format_name = format
            .as_ref()
            .map(|f| (matches!(f, Value::Sym(_)), f.to_s()));
        let shells: Vec<String> = match args.kw("shells") {
            Some(Value::Array(a)) => a.borrow().iter().map(Value::to_s).collect(),
            _ => match format_name.as_ref().map(|(_, s)| s.as_str()) {
                Some("cobra" | "typer") => {
                    vec!["bash".into(), "zsh".into(), "fish".into(), "pwsh".into()]
                }
                _ => vec!["bash".into(), "zsh".into(), "fish".into()],
            },
        };
        let [bash, zsh, fish, pwsh] = completion_dirs;
        for shell in shells {
            let script = match shell.as_str() {
                "bash" => bash.join(&base_name),
                "zsh" => zsh.join(format!("_{base_name}")),
                "fish" => fish.join(format!("{base_name}.fish")),
                "pwsh" => pwsh.join(format!("_{base_name}.ps1")),
                other => {
                    return Err(invalid(
                        line,
                        format!(
                            "`shells:` contains `{other}`; supported shells are bash, zsh, fish and pwsh"
                        ),
                    ));
                }
            };
            let param = if shell == "pwsh" {
                "powershell".to_string()
            } else {
                shell.clone()
            };
            let mut env = vec![("SHELL".to_string(), shell.clone())];
            let mut extra: Vec<String> = Vec::new();
            match &format_name {
                None => extra.push(param),
                Some((true, f)) => match f.as_str() {
                    "arg" => extra.push(format!("--shell={param}")),
                    "clap" => env.push(("COMPLETE".into(), param)),
                    "click" => {
                        let prog = basename(Path::new(&executable))
                            .to_uppercase()
                            .replace('-', "_");
                        env.push((format!("_{prog}_COMPLETE"), format!("{param}_source")));
                    }
                    "cobra" => extra.extend(["completion".to_string(), param]),
                    "flag" => extra.push(format!("--{param}")),
                    "none" => {}
                    "typer" => {
                        env.push((
                            "_TYPER_COMPLETE_TEST_DISABLE_SHELL_DETECTION".into(),
                            "1".into(),
                        ));
                        extra.extend(["--show-completion".to_string(), param]);
                    }
                    other => extra.push(format!("{other}{shell}")),
                },
                Some((false, f)) => extra.push(format!("{f}{shell}")),
            }
            let mut argv: Vec<Value<'a>> = commands.iter().map(Value::str).collect();
            argv.extend(extra.into_iter().map(Value::str));
            // Never route through the shell: the executable path may contain spaces.
            let (out, ok) = self.run_process(&argv, &env, true, false, line)?;
            if !ok {
                return Err(fail(
                    ErrorKind::Command,
                    line,
                    format!(
                        "`{}` failed while generating {shell} completions",
                        command_line(&argv)
                    ),
                ));
            }
            self.path_mutation(
                &script,
                &script,
                "write",
                Args {
                    pos: vec![Value::str(out)],
                    ..Args::default()
                },
                line,
            )?;
        }
        Ok(Value::Nil)
    }
}

fn command_line(args: &[Value<'_>]) -> String {
    args.iter()
        .filter(|v| !matches!(v, Value::Hash(_)))
        .map(Value::to_s)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Shell glob over the file system: `*`, `?`, `[abc]`, `{a,b}` and `**`.
/// Relative patterns are matched under `base` and returned relative.
pub(crate) fn glob(base: &Path, pattern: &str) -> Vec<String> {
    let mut out = Vec::new();
    for pat in expand_braces(pattern) {
        let (root, prefix, rest) = match pat.strip_prefix('/') {
            Some(r) => (PathBuf::from("/"), "/".to_string(), r.to_string()),
            None => (base.to_path_buf(), String::new(), pat.clone()),
        };
        let segs: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).collect();
        let mut hits = Vec::new();
        walk(&root, &prefix, &segs, &mut hits);
        hits.sort();
        hits.dedup();
        out.extend(hits);
    }
    out
}

fn walk(dir: &Path, prefix: &str, segs: &[&str], out: &mut Vec<String>) {
    let Some((seg, rest)) = segs.split_first() else {
        if !prefix.is_empty() {
            out.push(prefix.trim_end_matches('/').to_string());
        }
        return;
    };
    let join = |name: &str| {
        if prefix.is_empty() || prefix.ends_with('/') {
            format!("{prefix}{name}")
        } else {
            format!("{prefix}/{name}")
        }
    };
    if *seg == "**" {
        walk(dir, prefix, rest, out);
        let Ok(entries) = fs::read_dir(dir) else {
            return;
        };
        let mut names: Vec<String> = entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with('.'))
            .collect();
        names.sort();
        for n in names {
            walk(&dir.join(&n), &join(&n), segs, out);
        }
        return;
    }
    if !seg.contains(['*', '?', '[']) {
        let next = dir.join(seg);
        let ok = if rest.is_empty() {
            exists_or_symlink(&next)
        } else {
            next.is_dir()
        };
        if ok {
            walk(&next, &join(seg), rest, out);
        }
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    for n in names {
        if n.starts_with('.') && !seg.starts_with('.') {
            continue;
        }
        if fnmatch(seg.as_bytes(), n.as_bytes()) {
            let next = dir.join(&n);
            if rest.is_empty() || next.is_dir() {
                walk(&next, &join(&n), rest, out);
            }
        }
    }
}

fn expand_braces(pattern: &str) -> Vec<String> {
    let b = pattern.as_bytes();
    let Some(open) = b.iter().position(|&c| c == b'{') else {
        return vec![pattern.to_string()];
    };
    let mut depth = 0;
    let mut close = None;
    let mut commas = Vec::new();
    for (i, &c) in b.iter().enumerate().skip(open) {
        match c {
            b'{' => depth += 1,
            b'}' => {
                depth -= 1;
                if depth == 0 {
                    close = Some(i);
                    break;
                }
            }
            b',' if depth == 1 => commas.push(i),
            _ => {}
        }
    }
    let Some(close) = close else {
        return vec![pattern.to_string()];
    };
    let (head, tail) = (&pattern[..open], &pattern[close + 1..]);
    let mut bounds = vec![open];
    bounds.extend(commas);
    bounds.push(close);
    let mut out = Vec::new();
    for w in bounds.windows(2) {
        let alt = &pattern[w[0] + 1..w[1]];
        out.extend(expand_braces(&format!("{head}{alt}{tail}")));
    }
    out
}

fn fnmatch(pat: &[u8], name: &[u8]) -> bool {
    let (mut p, mut n) = (0, 0);
    let (mut star_p, mut star_n) = (None, 0);
    while n < name.len() {
        if p < pat.len() {
            match pat[p] {
                b'*' => {
                    star_p = Some(p);
                    star_n = n;
                    p += 1;
                    continue;
                }
                b'?' => {
                    p += 1;
                    n += 1;
                    continue;
                }
                b'[' => {
                    if let Some((matched, len)) = class_match(&pat[p..], name[n]) {
                        if matched {
                            p += len;
                            n += 1;
                            continue;
                        }
                    } else if name[n] == b'[' {
                        p += 1;
                        n += 1;
                        continue;
                    }
                }
                b'\\' if p + 1 < pat.len() => {
                    if pat[p + 1] == name[n] {
                        p += 2;
                        n += 1;
                        continue;
                    }
                }
                c if c == name[n] => {
                    p += 1;
                    n += 1;
                    continue;
                }
                _ => {}
            }
        }
        match star_p {
            Some(sp) => {
                p = sp + 1;
                star_n += 1;
                n = star_n;
            }
            None => return false,
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// Match `c` against a `[...]` class at the start of `pat`; returns whether
/// it matched and the class length.
fn class_match(pat: &[u8], c: u8) -> Option<(bool, usize)> {
    let mut i = 1;
    let negate = matches!(pat.get(1), Some(b'!' | b'^'));
    if negate {
        i += 1;
    }
    let mut hit = false;
    let mut first = true;
    while i < pat.len() {
        if pat[i] == b']' && !first {
            return Some((hit != negate, i + 1));
        }
        first = false;
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            hit |= pat[i] <= c && c <= pat[i + 2];
            i += 3;
        } else {
            hit |= pat[i] == c;
            i += 1;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fnmatch_basics() {
        assert!(fnmatch(b"README.*", b"README.md"));
        assert!(!fnmatch(b"README.*", b"readme.md"));
        assert!(fnmatch(b"*", b"kiss"));
        assert!(fnmatch(b"LICENSE", b"LICENSE"));
        assert!(fnmatch(b"[a-c]?.txt", b"bx.txt"));
        assert!(!fnmatch(b"[!a-c]?.txt", b"bx.txt"));
        assert_eq!(expand_braces("a.{md,txt}"), vec!["a.md", "a.txt"]);
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative_path(Path::new("/a/b/c"), Path::new("/a/d")),
            PathBuf::from("../b/c")
        );
        assert_eq!(
            relative_path(
                Path::new("/k/App.app/Contents/MacOS/cww"),
                Path::new("/k/bin")
            ),
            PathBuf::from("../App.app/Contents/MacOS/cww")
        );
    }
}
