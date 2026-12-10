// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

#![deny(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable
)]

mod config;
mod crypto;
mod disk;
mod firmware;
mod image;
mod install;
mod password;
mod secure_boot;
mod system;
mod ui;

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use nix::unistd::geteuid;

use crate::config::{Config, Role};

#[derive(Parser)]
#[command(
    version,
    about,
    after_help = "The installer must run as root and rewrites the selected drive."
)]
struct Args {
    /// Read installer configuration from this YAML file.
    #[arg(long, env = "PUU_INSTALL_CONFIG", value_name = "FILE")]
    config_path: Option<PathBuf>,
    /// Override discovery of a local bootc image directory or OCI archive.
    #[arg(long, value_name = "PATH")]
    source_image: Option<PathBuf>,
    /// Override the k3s cluster role from the configuration.
    #[arg(long, value_enum)]
    k3s_role: Option<Role>,
    /// Read the k3s cluster token from this file.
    #[arg(long, value_name = "FILE")]
    k3s_token_file: Option<PathBuf>,
}

fn run(args: Args) -> Result<()> {
    ensure!(geteuid().is_root(), "must be run as root");
    let config_path = args
        .config_path
        .filter(|path| !path.as_os_str().is_empty())
        .context("no configuration file: pass --config-path or set PUU_INSTALL_CONFIG")?;
    let mut config = Config::load(&config_path)?;
    if let Some(role) = args.k3s_role {
        config.k3s.get_or_insert_default().role = role;
    }
    let token = args
        .k3s_token_file
        .as_deref()
        .map(system::read_secret)
        .transpose()?
        .unwrap_or_default();
    if config
        .k3s
        .as_ref()
        .is_some_and(|k3s| k3s.role == Role::Agent)
    {
        ensure!(
            config
                .k3s
                .as_ref()
                .and_then(|k3s| k3s.server_url.as_ref())
                .is_some()
                && !token.is_empty(),
            "k3s agent role requires k3s.serverUrl and --k3s-token-file"
        );
    }
    system::private_mount_namespace()?;
    let mut source_mounts = system::Mounts::default();
    let source =
        image::ImageSource::discover(&config.image, args.source_image, &mut source_mounts)?;
    ui::run(config, &source, &token, &mut source_mounts)
}

fn dispatch() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_some_and(|arg| arg == install::BOOTC_CHILD) {
        ensure!(geteuid().is_root(), "must be run as root");
        return install::bootc_child(args);
    }
    run(Args::parse())
}

fn main() -> ExitCode {
    match dispatch() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("puu-install: {error:#}");
            ExitCode::FAILURE
        }
    }
}
