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

use anyhow::{Result, ensure};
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
    #[arg(
        long,
        env = "PUU_INSTALL_CONFIG",
        default_value = "/usr/share/puu-install/config.yaml",
        value_name = "FILE"
    )]
    config_path: PathBuf,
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
    let mut config = Config::load(&args.config_path)?;
    let cluster = config.take_cluster(args.k3s_role, args.k3s_token_file.as_deref())?;
    system::private_mount_namespace()?;
    let mut source_mounts = system::Mounts::default();
    let source = if config.editions.is_some() {
        ensure!(
            args.source_image.is_none(),
            "--source-image cannot override configured editions"
        );
        None
    } else {
        Some(image::ImageSource::discover(
            &config.image,
            args.source_image,
            &mut source_mounts,
        )?)
    };
    ui::run(config, source, cluster, &mut source_mounts)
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
