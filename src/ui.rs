// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::fs;
use std::io::{self, Write};
use std::process::Command;

use anyhow::{Context, Result};
use dialoguer::{Confirm, FuzzySelect, Input, MultiSelect, Password, Select};
use indicatif::{ProgressBar, ProgressStyle};
use nix::sys::reboot::{RebootMode, reboot};
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use nix::unistd::sync;
use zeroize::Zeroizing;

use crate::config::{Config, GIB, MIB, validate_hostname, validate_username};
use crate::disk::{self, Disk};
use crate::image::ImageSource;
use crate::install::{self, Options};
use crate::{firmware, system::Mounts};

const LOCALES: [(&str, &str); 10] = [
    ("English (US)", "en_US.UTF-8"),
    ("English (UK)", "en_GB.UTF-8"),
    ("Finnish", "fi_FI.UTF-8"),
    ("Swedish", "sv_SE.UTF-8"),
    ("Norwegian", "nb_NO.UTF-8"),
    ("Danish", "da_DK.UTF-8"),
    ("German", "de_DE.UTF-8"),
    ("French", "fr_FR.UTF-8"),
    ("Italian", "it_IT.UTF-8"),
    ("Spanish", "es_ES.UTF-8"),
];

#[derive(Clone, Copy)]
enum Action {
    Install,
    Shell,
    Reboot,
    Firmware,
    Back,
}

pub(crate) fn run(
    mut config: Config,
    image: &ImageSource,
    token: &str,
    mounts: &mut Mounts,
) -> Result<()> {
    let version = image
        .version
        .as_deref()
        .map(terminal_text)
        .unwrap_or_default();
    println!(
        "{} {version}\nImage: {}",
        config.branding.name, image.target
    );
    loop {
        let choice = choose(
            "Welcome",
            &[
                ("Install system", Action::Install),
                ("Open recovery shell", Action::Shell),
                ("Reboot machine", Action::Reboot),
                ("Quit", Action::Back),
            ],
        )?;
        match choice {
            Action::Shell => recovery_shell()?,
            Action::Reboot if confirm("Reboot without installing?")? => {
                return restart(mounts, false);
            }
            Action::Install => match wizard(&mut config)? {
                Review::Back => (),
                Review::Firmware => return restart(mounts, true),
                Review::Install(options) => {
                    println!("Installing. Do not remove the media or turn off the machine.");
                    let result = install_committed(&config, image, token, options);
                    if let Err(error) = result {
                        eprintln!(
                            "Installation failed: {error:#}\nLog: /run/puu-install/install.log"
                        );
                        if confirm("Open a recovery shell?")? {
                            recovery_shell()?;
                        }
                        return Err(error);
                    }
                    println!(
                        "Installation complete. Remove the installation media when rebooting."
                    );
                    if confirm("Reboot into the installed system?")? {
                        return restart(mounts, false);
                    }
                    return mounts.cleanup();
                }
            },
            Action::Back => return mounts.cleanup(),
            Action::Firmware | Action::Reboot => (),
        }
    }
}

enum Review {
    Install(Options),
    Firmware,
    Back,
}

fn wizard(config: &mut Config) -> Result<Review> {
    let Some(disk) = select_disk(config.minimum_bytes()?)? else {
        return Ok(Review::Back);
    };
    let hostname: String = Input::new()
        .with_prompt("Hostname")
        .default(config.identity.hostname.clone())
        .validate_with(|value: &String| validate_hostname(value.trim()))
        .interact_text()?;
    let username: String = Input::new()
        .with_prompt("User name")
        .validate_with(|value: &String| validate_username(value.trim()))
        .interact_text()?;
    let Some(locale) = select_locale(&config.identity.locale)? else {
        return Ok(Review::Back);
    };
    let shell = match Select::new()
        .with_prompt("Login shell")
        .items(["Bash", "Zsh"])
        .default(0)
        .interact_opt()?
    {
        Some(0) => "/bin/bash",
        Some(1) => "/bin/zsh",
        _ => return Ok(Review::Back),
    };
    let Some(timezone) = select_timezone(&config.identity.timezone)? else {
        return Ok(Review::Back);
    };
    let setup_mode = match firmware::setup_mode() {
        Ok(value) => value == Some(true),
        Err(error) => {
            eprintln!("Secure Boot setup status unavailable: {error:#}");
            false
        }
    };
    let hibernate = disk::swap_bytes().and_then(|bytes| {
        let required = config
            .minimum_bytes()?
            .checked_add(bytes)
            .context("partition sizes overflow")?;
        Ok((bytes, required))
    });
    let mut flags = Vec::new();
    if setup_mode {
        flags.push(("Enroll Secure Boot keys", true));
    } else {
        println!("Secure Boot enrollment requires firmware Setup Mode.");
    }
    match hibernate {
        Ok((_, required)) if disk.size >= required => flags.push(("Enable hibernation", false)),
        Ok((_, required)) => println!("Hibernation requires {} of disk space.", size(required)),
        Err(ref error) => eprintln!("Hibernation unavailable: {error:#}"),
    }
    let mut actions = vec![("Configure installation", Action::Install)];
    if !setup_mode {
        actions.push(("Reboot to firmware settings", Action::Firmware));
    }
    actions.push(("Back", Action::Back));
    loop {
        match choose("System options", &actions)? {
            Action::Install => break,
            Action::Firmware if confirm("Reboot into the firmware setup menu?")? => {
                return Ok(Review::Firmware);
            }
            Action::Firmware => (),
            _ => return Ok(Review::Back),
        }
    }
    let mut secure_boot = false;
    let mut swap = 0;
    if !flags.is_empty() {
        let labels: Vec<_> = flags.iter().map(|(label, _)| label).collect();
        let Some(selected) = MultiSelect::new()
            .with_prompt("Options (Space to toggle)")
            .items(&labels)
            .interact_opt()?
        else {
            return Ok(Review::Back);
        };
        for (index, (_, enroll)) in flags.iter().enumerate() {
            if selected.contains(&index) {
                if *enroll {
                    secure_boot = true;
                } else if let Ok((bytes, _)) = hibernate {
                    swap = bytes;
                }
            }
        }
    }
    let username = username.trim().to_owned();
    let hostname = hostname.trim();
    let password = password()?;
    println!(
        "\nTarget: {} ({}, {})\nHostname: {hostname}\nUser: {username}\nShell: {shell}\nLocale: {locale}\nTime zone: {timezone}\nSecure Boot enrollment: {}\nHibernation: {}",
        disk.path.display(),
        terminal_text(&disk.model),
        size(disk.size),
        yes_no(secure_boot),
        yes_no(swap != 0)
    );
    if !confirm(&format!(
        "Permanently erase {} and install?",
        disk.path.display()
    ))? {
        return Ok(Review::Back);
    }
    config.identity.hostname = hostname.to_owned();
    config.identity.locale = locale;
    config.identity.timezone = timezone;
    Ok(Review::Install(Options {
        disk,
        swap,
        secure_boot,
        username,
        shell,
        password,
    }))
}

fn install_committed(
    config: &Config,
    image: &ImageSource,
    token: &str,
    options: Options,
) -> Result<()> {
    let style = ProgressStyle::with_template("Deploying image [{wide_bar}] {pos}%")?;
    let bar = ProgressBar::new(100).with_style(style);
    let ignore = SigAction::new(SigHandler::SigIgn, SaFlags::empty(), SigSet::empty());
    // SAFETY: this single-threaded installer temporarily ignores SIGINT during disk writes.
    let previous = unsafe { sigaction(Signal::SIGINT, &ignore)? };
    let result = install::run(
        config,
        image,
        token,
        options,
        |step| {
            writeln!(io::stdout().lock(), "{step}")?;
            Ok(())
        },
        |percent| match percent {
            Some(percent) => bar.set_position(percent),
            None => bar.finish_and_clear(),
        },
    );
    // SAFETY: restore the action returned by the kernel for this same signal.
    let restored = unsafe { sigaction(Signal::SIGINT, &previous) };
    result?;
    restored.context("restore interrupt handler")?;
    Ok(())
}

fn select_disk(minimum: u64) -> Result<Option<Disk>> {
    loop {
        let mut available = Vec::new();
        let mut labels = Vec::new();
        for disk in disk::list()? {
            let description = format!(
                "{} — {} ({})",
                disk.path.display(),
                terminal_text(&disk.model),
                size(disk.size)
            );
            if let Some(reason) = &disk.unavailable {
                eprintln!("{description}: {reason}");
            } else if disk.size < minimum {
                eprintln!("{description}: needs at least {}", size(minimum));
            } else {
                available.push(disk);
                labels.push(description);
            }
        }
        labels.extend(["Refresh drives".into(), "Back".into()]);
        match Select::new()
            .with_prompt("Target drive")
            .items(&labels)
            .default(0)
            .interact_opt()?
        {
            Some(index) if index == available.len() => continue,
            Some(index) => return Ok(available.into_iter().nth(index)),
            None => return Ok(None),
        }
    }
}

fn select_locale(current: &str) -> Result<Option<String>> {
    let mut labels = vec![format!("Configured ({current})")];
    labels.extend(LOCALES.iter().map(|(label, _)| (*label).into()));
    Ok(Select::new()
        .with_prompt("Language")
        .items(&labels)
        .default(0)
        .interact_opt()?
        .map(|index| {
            index
                .checked_sub(1)
                .and_then(|index| LOCALES.get(index))
                .map_or(current, |(_, locale)| *locale)
                .into()
        }))
}

fn select_timezone(current: &str) -> Result<Option<String>> {
    let table = match fs::read_to_string("/usr/share/zoneinfo/zone1970.tab") {
        Ok(table) => table.into(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            include_str!("zone1970.tab").into()
        }
        Err(error) => return Err(error).context("read zoneinfo table"),
    };
    let table: std::borrow::Cow<'_, str> = table;
    let mut zones = vec![current, "UTC"];
    zones.extend(
        table
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split('\t').nth(2)),
    );
    zones.sort_unstable();
    zones.dedup();
    let index = zones
        .binary_search(&current)
        .map_err(|_| anyhow::anyhow!("configured time zone not found"))?;
    Ok(FuzzySelect::new()
        .with_prompt("Time zone (type to search)")
        .items(&zones)
        .default(index)
        .interact_opt()?
        .and_then(|index| zones.get(index))
        .map(ToString::to_string))
}

fn password() -> Result<Zeroizing<String>> {
    loop {
        let value = Zeroizing::new(
            Password::new()
                .with_prompt("Password")
                .validate_with(|value: &String| {
                    if value.contains(['\n', '\r', '\0']) {
                        Err("Invalid password")
                    } else {
                        Ok(())
                    }
                })
                .interact()?,
        );
        let repeated = Zeroizing::new(Password::new().with_prompt("Repeat password").interact()?);
        if *value == *repeated {
            return Ok(value);
        }
        eprintln!("Passwords do not match.");
    }
}

fn choose(prompt: &str, choices: &[(&str, Action)]) -> Result<Action> {
    let labels: Vec<_> = choices.iter().map(|(label, _)| label).collect();
    Ok(Select::new()
        .with_prompt(prompt)
        .items(&labels)
        .default(0)
        .interact_opt()?
        .and_then(|index| choices.get(index))
        .map_or(Action::Back, |(_, action)| *action))
}

fn confirm(prompt: &str) -> Result<bool> {
    Ok(Confirm::new()
        .with_prompt(prompt)
        .default(false)
        .interact_opt()?
        == Some(true))
}

fn recovery_shell() -> Result<()> {
    let shell = if std::path::Path::new("/bin/bash").is_file() {
        "/bin/bash"
    } else {
        "/bin/sh"
    };
    let status = Command::new(shell)
        .status()
        .context("start recovery shell")?;
    if !status.success() {
        eprintln!("Recovery shell exited with {status}");
    }
    Ok(())
}

fn restart(mounts: &mut Mounts, setup: bool) -> Result<()> {
    mounts.cleanup()?;
    if setup {
        firmware::reboot_to_setup()?;
    }
    sync();
    reboot(RebootMode::RB_AUTOBOOT)
        .map(|never| match never {})
        .context("reboot")
}

fn terminal_text(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

fn size(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{:.1} GiB", bytes as f64 / GIB as f64)
    } else {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    }
}

fn yes_no(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}
