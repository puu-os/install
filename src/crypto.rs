// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use openssl::{error::ErrorStack, rand::rand_bytes};
use uuid::{Builder, Uuid};

pub(crate) fn random<const N: usize>() -> Result<[u8; N], ErrorStack> {
    let mut bytes = [0; N];
    rand_bytes(&mut bytes)?;
    Ok(bytes)
}

pub(crate) fn uuid() -> Result<Uuid, ErrorStack> {
    Ok(Builder::from_random_bytes(random()?).into_uuid())
}
