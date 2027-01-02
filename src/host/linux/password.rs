// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use openssl::{error::ErrorStack, md::Md, md_ctx::MdCtx};
use zeroize::Zeroizing;

use crate::host::linux::crypto;

const ALPHABET: &[u8; 64] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const DIGEST_LEN: usize = 64;

pub(crate) fn hash(password: &str) -> Result<Zeroizing<String>, ErrorStack> {
    let salt = crypto::random::<16>()?.map(|byte| ALPHABET[usize::from(byte & 63)]);
    sha512_crypt(password.as_bytes(), &salt)
}

// SHA-512-crypt ($6$) is the password encoding consumed by systemd-homed.
// OpenSSL supplies the digest; it does not expose the crypt(3) encoding.
fn sha512_crypt(key: &[u8], salt: &[u8]) -> Result<Zeroizing<String>, ErrorStack> {
    let mut sha = MdCtx::new()?;
    sha.digest_init(Md::sha512())?;
    let mut alternate = Zeroizing::new([0; DIGEST_LEN]);
    let mut result = Zeroizing::new([0; DIGEST_LEN]);
    sha.digest_update(key)?;
    sha.digest_update(salt)?;
    sha.digest_update(key)?;
    finish(&mut sha, &mut alternate)?;

    sha.digest_update(key)?;
    sha.digest_update(salt)?;
    repeat_digest(&mut sha, &alternate, key.len())?;
    let mut bits = key.len();
    while bits != 0 {
        sha.digest_update(if bits % 2 == 1 { &*alternate } else { key })?;
        bits >>= 1;
    }
    finish(&mut sha, &mut result)?;

    for _ in 0..key.len() {
        sha.digest_update(key)?;
    }
    let mut key_digest = Zeroizing::new([0; DIGEST_LEN]);
    finish(&mut sha, &mut key_digest)?;
    for _ in 0..16 + usize::from(result[0]) {
        sha.digest_update(salt)?;
    }
    let mut salt_digest = Zeroizing::new([0; DIGEST_LEN]);
    finish(&mut sha, &mut salt_digest)?;

    for round in 0..5000 {
        let odd = round % 2 == 1;
        if odd {
            repeat_digest(&mut sha, &key_digest, key.len())?;
        } else {
            sha.digest_update(&*result)?;
        }
        if round % 3 != 0 {
            repeat_digest(&mut sha, &salt_digest, salt.len())?;
        }
        if round % 7 != 0 {
            repeat_digest(&mut sha, &key_digest, key.len())?;
        }
        if odd {
            sha.digest_update(&*result)?;
        } else {
            repeat_digest(&mut sha, &key_digest, key.len())?;
        }
        finish(&mut sha, &mut result)?;
    }

    // Reserve the prefix, salt, separator and 86 encoded digest characters up front.
    let mut encoded = Zeroizing::new(String::with_capacity(4 + salt.len() + 86));
    encoded.push_str("$6$");
    encoded.extend(salt.iter().copied().map(char::from));
    encoded.push('$');
    let mut emit = |mut word: u32, chars| {
        for _ in 0..chars {
            encoded.push(char::from(ALPHABET[(word & 63) as usize]));
            word >>= 6;
        }
    };
    for index in 0..21 {
        let word = u32::from_be_bytes([
            0,
            result[(index * 22) % 63],
            result[(index * 22 + 21) % 63],
            result[(index * 22 + 42) % 63],
        ]);
        emit(word, 4);
    }
    emit(u32::from(result[63]), 2);
    Ok(encoded)
}

fn finish(sha: &mut MdCtx, out: &mut [u8; DIGEST_LEN]) -> Result<(), ErrorStack> {
    sha.digest_final(out)?;
    sha.digest_init(Md::sha512())
}

fn repeat_digest(sha: &mut MdCtx, bytes: &[u8; DIGEST_LEN], len: usize) -> Result<(), ErrorStack> {
    for _ in 0..len / DIGEST_LEN {
        sha.digest_update(bytes)?;
    }
    sha.digest_update(&bytes[..len % DIGEST_LEN])
}
