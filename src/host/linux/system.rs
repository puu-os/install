// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use nix::errno::Errno;
use nix::mount::{MntFlags, MsFlags, mount, umount2};
use nix::sched::{CloneFlags, unshare};
use scopeguard::{ScopeGuard, guard};
use zeroize::Zeroizing;

use crate::host::linux::crypto;

pub(crate) const RUN: &str = "/run/puu-install";

pub(crate) fn private_mount_namespace() -> Result<()> {
    unshare(CloneFlags::CLONE_NEWNS).context("create private mount namespace")?;
    make_mounts_private().context("isolate mount propagation")
}

pub(crate) fn make_mounts_private() -> nix::Result<()> {
    mount::<str, str, str, str>(None, "/", None, MsFlags::MS_PRIVATE | MsFlags::MS_REC, None)
}

/// Resolve a relative directory beneath a trusted base, allowing missing directories.
pub(crate) fn checked_dir(base: &Path, relative: &Path) -> Result<PathBuf> {
    let mut path = base.to_owned();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            anyhow::bail!("invalid deployment path {}", relative.display());
        };
        path.push(name);
        match path.symlink_metadata() {
            Ok(meta) => ensure!(meta.is_dir(), "not a directory: {}", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(error).with_context(|| format!("inspect {}", path.display())),
        }
    }
    Ok(path)
}

#[derive(Default)]
pub(crate) struct Mounts(Vec<PathBuf>);

impl Mounts {
    pub(crate) fn mount(
        &mut self,
        source: &Path,
        target: &Path,
        kind: Option<&str>,
        flags: MsFlags,
        data: Option<&str>,
    ) -> Result<()> {
        fs::create_dir_all(target).with_context(|| format!("create {}", target.display()))?;
        ensure!(
            target.symlink_metadata()?.is_dir(),
            "invalid mount point {}",
            target.display()
        );
        mount(Some(source), target, kind, flags, data)
            .with_context(|| format!("mount {} at {}", source.display(), target.display()))?;
        self.record(target);
        Ok(())
    }

    pub(crate) fn bind(&mut self, source: &Path, target: &Path) -> Result<()> {
        self.mount(source, target, None, MsFlags::MS_BIND, None)
    }

    pub(crate) fn record(&mut self, target: &Path) {
        self.0.push(target.to_owned());
    }

    pub(crate) fn cleanup(&mut self) -> Result<()> {
        while let Some(path) = self.0.last() {
            umount2(path, MntFlags::empty())
                .with_context(|| format!("unmount {}", path.display()))?;
            self.0.pop();
        }
        Ok(())
    }
}

impl Drop for Mounts {
    fn drop(&mut self) {
        while let Some(path) = self.0.pop() {
            if let Err(error) = umount2(&path, MntFlags::empty())
                && !matches!(error, Errno::EINVAL | Errno::ENOENT)
            {
                eprintln!("puu-install: unmount {}: {error}", path.display());
            }
        }
    }
}

pub(crate) fn read_secret(path: &Path) -> Result<Zeroizing<String>> {
    const MAX_TOKEN: usize = 16 * 1024;
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    // Read the first line without leaving copies in a BufReader or growing a String.
    let mut bytes = Zeroizing::new(vec![0; MAX_TOKEN + 1]);
    let mut len = 0;
    while len < bytes.len() {
        let count = match file.read(&mut bytes[len..]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        if let Some(end) = bytes[len..len + count].iter().position(|&b| b == b'\n') {
            len += end;
            break;
        }
        len += count;
    }
    ensure!(len <= MAX_TOKEN, "k3s token exceeds {MAX_TOKEN} bytes");
    let token = str::from_utf8(&bytes[..len])
        .context("invalid UTF-8 in k3s token")?
        .trim_ascii();
    ensure!(
        !token.chars().any(char::is_control),
        "control character in k3s token"
    );
    Ok(Zeroizing::new(token.to_owned()))
}

fn temp_path(parent: &Path, prefix: &str) -> Result<PathBuf> {
    Ok(parent.join(format!("{prefix}{}", hex::encode(crypto::random::<16>()?))))
}

pub(crate) type TempDir = ScopeGuard<PathBuf, fn(PathBuf)>;

pub(crate) fn tempdir(parent: &Path, prefix: &str) -> Result<TempDir> {
    let path = temp_path(parent, prefix)?;
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    Ok(guard(path, |path| {
        if let Err(error) = fs::remove_dir_all(&path)
            && error.kind() != io::ErrorKind::NotFound
        {
            eprintln!("puu-install: remove {}: {error}", path.display());
        }
    }))
}

pub(crate) fn write_file(
    path: &Path,
    mode: u32,
    write: impl FnOnce(&mut File) -> Result<()>,
) -> Result<()> {
    (|| -> Result<()> {
        let parent = path.parent().context("file has no parent directory")?;
        fs::create_dir_all(parent)?;
        let temp = temp_path(parent, ".puu-")?;
        let mut file = File::options()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temp)?;
        let temp = guard(temp, |path| {
            if let Err(error) = remove_file(&path) {
                eprintln!("puu-install: {error:#}");
            }
        });
        file.set_permissions(fs::Permissions::from_mode(mode))?;
        write(&mut file)?;
        file.sync_all()?;
        fs::rename(&*temp, path)?;
        ScopeGuard::into_inner(temp);
        File::open(parent)?.sync_all()?;
        Ok(())
    })()
    .with_context(|| format!("write {}", path.display()))
}

pub(crate) fn write_text(path: &Path, text: &str, mode: u32) -> Result<()> {
    write_file(path, mode, |file| Ok(file.write_all(text.as_bytes())?))
}

pub(crate) fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.with_context(|| format!("remove {}", path.display())),
    }
}

pub(crate) struct Log(File);

impl Log {
    pub(crate) fn open() -> Result<Self> {
        fs::create_dir_all(RUN)?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NOFOLLOW)
            .open(format!("{RUN}/install.log"))?;
        Ok(Self(file))
    }

    pub(crate) fn follow(&self) -> Result<(File, u64)> {
        let reader = self.0.try_clone()?;
        // The handles share a cursor; get the starting offset without seeking.
        let offset = self.0.metadata()?.len();
        Ok((reader, offset))
    }

    pub(crate) fn line(&mut self, message: &str) -> Result<()> {
        Ok(writeln!(self.0, "{message}")?)
    }

    pub(crate) fn run(&mut self, command: &mut Command) -> Result<()> {
        self.run_child(command, |_, child| Ok(child.wait()?))
    }

    pub(crate) fn run_monitored(
        &mut self,
        command: &mut Command,
        mut update: impl FnMut(&mut Self, Duration) -> Result<()>,
    ) -> Result<()> {
        let mut report = Ok(());
        self.run_child(command, |log, child| {
            let start = Instant::now();
            loop {
                if let Some(status) = child.try_wait()? {
                    return Ok(status);
                }
                // Reap the child before returning any reporting error.
                if report.is_ok() {
                    report = update(log, start.elapsed());
                }
                thread::sleep(Duration::from_millis(500));
            }
        })?;
        report
    }

    fn run_child(
        &mut self,
        command: &mut Command,
        wait: impl FnOnce(&mut Self, &mut Child) -> Result<ExitStatus>,
    ) -> Result<()> {
        let program = command.get_program().to_string_lossy().into_owned();
        self.line(&format!("$ {program}"))?;
        let output = Stdio::from(self.0.try_clone()?);
        let error = Stdio::from(self.0.try_clone()?);
        let mut child = command
            .stdin(Stdio::null())
            .stdout(output)
            .stderr(error)
            .spawn()
            .with_context(|| format!("execute {program}"))?;
        let status = wait(self, &mut child).with_context(|| format!("wait for {program}"))?;
        ensure!(
            status.success(),
            "{program} failed ({status}); see {RUN}/install.log"
        );
        Ok(())
    }
}

pub(crate) fn resolve_program(program: &str) -> Result<PathBuf> {
    which::which(program).with_context(|| format!("find executable {program}"))
}
