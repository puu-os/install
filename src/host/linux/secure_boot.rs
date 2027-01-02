// SPDX-License-Identifier: GPL-2.0-or-later
// Copyright (C) Opinsys Oy 2026

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use authenticode::{
    AttributeCertificateIterator, DigestInfo, PeTrait, SPC_INDIRECT_DATA_OBJID,
    SpcAttributeTypeAndOptionalValue, SpcIndirectDataContent, authenticode_digest,
};
use cms::cert::{CertificateChoices, IssuerAndSerialNumber};
use cms::content_info::{CmsVersion, ContentInfo};
use cms::signed_data::{
    CertificateSet, EncapsulatedContentInfo, SignedData, SignerIdentifier, SignerInfo, SignerInfos,
};
use der::{
    Any, Decode, Encode,
    asn1::{ObjectIdentifier, OctetString, SetOfVec},
};
use object::FileKind;
use object::read::pe::{PeFile32, PeFile64};
use openssl::asn1::{Asn1Integer, Asn1Time};
use openssl::bn::{BigNum, MsbOption};
use openssl::error::ErrorStack;
use openssl::hash::{DigestBytes, Hasher, MessageDigest};
use openssl::pkcs7::{Pkcs7, Pkcs7Flags};
use openssl::pkey::{PKey, Private};
use openssl::rsa::Rsa;
use openssl::sha::sha256;
use openssl::sign::Signer;
use openssl::stack::Stack;
use openssl::x509::{X509, X509NameBuilder, extension, store::X509StoreBuilder};
use spki::AlgorithmIdentifierOwned;
use uuid::{Uuid, uuid};
use walkdir::WalkDir;
use x509_cert::{Certificate, attr::Attribute};
use zeroize::Zeroizing;

use crate::host::linux::{crypto, firmware, system};

const IMAGE_SECURITY_DB: Uuid = uuid!("d719b2cb-3d3a-4596-a3bc-dad00e67656f");
const X509_GUID: Uuid = uuid!("a5c059a1-94e4-4aa7-87b5-ab155c2bf072");
const PKCS7_GUID: Uuid = uuid!("4aafd29d-68df-49ee-8aa9-347d375665a7");
const AUTH_ATTRIBUTES: u32 = 0x27;
const KEY_NAMES: [&str; 3] = ["PK", "KEK", "db"];

struct Key {
    private: PKey<Private>,
    cert: X509,
}

impl Key {
    fn generate(name: &str) -> Result<Self> {
        let private = PKey::from_rsa(Rsa::generate(2048)?)?;
        let mut subject = X509NameBuilder::new()?;
        subject.append_entry_by_text("CN", name)?;
        let subject = subject.build();
        let mut number = BigNum::new()?;
        number.rand(128, MsbOption::ONE, false)?;
        let serial = Asn1Integer::from_bn(&number)?;
        let start = Asn1Time::days_from_now(0)?;
        let end = Asn1Time::days_from_now(3650)?;
        let mut cert = X509::builder()?;
        cert.set_version(2)?;
        cert.set_serial_number(&serial)?;
        cert.set_subject_name(&subject)?;
        cert.set_issuer_name(&subject)?;
        cert.set_pubkey(&private)?;
        cert.set_not_before(&start)?;
        cert.set_not_after(&end)?;
        cert.append_extension(extension::BasicConstraints::new().critical().ca().build()?)?;
        cert.append_extension(
            extension::KeyUsage::new()
                .critical()
                .digital_signature()
                .key_cert_sign()
                .build()?,
        )?;
        cert.sign(&private, MessageDigest::sha256())?;
        Ok(Self {
            private,
            cert: cert.build(),
        })
    }

    fn write(&self, base: &Path, name: &str) -> Result<()> {
        let base = base.join(name);
        let pem = Zeroizing::new(self.private.private_key_to_pem_pkcs8()?);
        system::write_file(&base.join(format!("{name}.key")), 0o600, |file| {
            Ok(file.write_all(&pem)?)
        })?;
        let pem = self.cert.to_pem()?;
        system::write_file(&base.join(format!("{name}.pem")), 0o644, |file| {
            Ok(file.write_all(&pem)?)
        })
    }

    fn read(base: &Path, name: &str) -> Result<Self> {
        let base = base.join(name);
        let private = Zeroizing::new(fs::read(base.join(format!("{name}.key")))?);
        let private = PKey::private_key_from_pem(&private)?;
        let cert = X509::from_pem(&fs::read(base.join(format!("{name}.pem")))?)?;
        let public = cert.public_key()?;
        ensure!(
            private.public_eq(&public),
            "Secure Boot {name} key and certificate do not match"
        );
        Ok(Self { private, cert })
    }

    fn detached(&self, data: &[u8]) -> Result<Vec<u8>> {
        let chain = Stack::new()?;
        Ok(Pkcs7::sign(
            &self.cert,
            &self.private,
            &chain,
            data,
            Pkcs7Flags::DETACHED | Pkcs7Flags::BINARY | Pkcs7Flags::NOATTR,
        )?
        .to_der()?)
    }
}

pub(crate) struct SignedEsp {
    keys: [Key; 3],
    owner: Uuid,
}

impl SignedEsp {
    pub(crate) fn sign(base: &Path, esp: &Path) -> Result<Self> {
        let (keys, owner) = load_keys(base)?;
        let [_, _, db] = &keys;
        let mut signed_any = false;
        for entry in WalkDir::new(esp).sort_by_file_name() {
            let entry = entry?;
            if !entry.file_type().is_file() {
                continue;
            }
            let path = entry.path();
            let is_efi = path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("efi"));
            let is_kernel = entry.file_name().as_encoded_bytes().starts_with(b"vmlinuz");
            if !is_efi && !is_kernel {
                continue;
            }
            sign_file(path, db)
                .with_context(|| format!("sign EFI executable {}", path.display()))?;
            signed_any = true;
        }
        ensure!(signed_any, "no EFI executables on the target ESP");
        Ok(Self { keys, owner })
    }

    pub(crate) fn enroll(self) -> Result<()> {
        let [pk, kek, db] = &self.keys;
        let owner = self.owner;
        let mut database = signature_list(db, owner)?;
        if let Some(previous) = firmware::read("db", IMAGE_SECURITY_DB)? {
            let mut rest = previous.as_slice();
            while !rest.is_empty() {
                let list_size =
                    rest.get(16..20)
                        .and_then(|bytes| bytes.try_into().ok())
                        .map(u32::from_le_bytes)
                        .context("truncated EFI signature list")? as usize;
                ensure!(
                    list_size >= 28 && list_size <= rest.len(),
                    "invalid EFI signature list size"
                );
                rest = &rest[list_size..];
            }
            database.extend(previous);
        }
        // Prepare every authenticated payload before changing any firmware variable.
        let updates = [
            (
                "db",
                IMAGE_SECURITY_DB,
                auth_payload("db", IMAGE_SECURITY_DB, &database, kek)?,
            ),
            (
                "KEK",
                firmware::GLOBAL,
                auth_payload("KEK", firmware::GLOBAL, &signature_list(kek, owner)?, pk)?,
            ),
            (
                "PK",
                firmware::GLOBAL,
                auth_payload("PK", firmware::GLOBAL, &signature_list(pk, owner)?, pk)?,
            ),
        ];
        for (name, guid, contents) in updates {
            firmware::write(name, guid, AUTH_ATTRIBUTES, &contents)
                .with_context(|| format!("enroll Secure Boot {name}"))?;
        }
        Ok(())
    }
}

fn load_keys(base: &Path) -> Result<([Key; 3], Uuid)> {
    fs::create_dir_all(base)?;
    let keys_path = system::checked_dir(base, Path::new("keys"))?;
    let mut present = 0;
    for name in KEY_NAMES {
        let dir = system::checked_dir(&keys_path, Path::new(name))?;
        for extension in ["key", "pem"] {
            let path = dir.join(format!("{name}.{extension}"));
            match path.symlink_metadata() {
                Ok(meta) => {
                    ensure!(
                        meta.is_file() && meta.len() <= 1024 * 1024,
                        "invalid Secure Boot key file: {}",
                        path.display()
                    );
                    present += 1;
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error.into()),
            }
        }
    }
    let keys = match present {
        0 => {
            let stage = system::tempdir(base, ".puu-keys-")?;
            let dir = stage.join("keys");
            let keys = [
                Key::generate("PK")?,
                Key::generate("KEK")?,
                Key::generate("db")?,
            ];
            for (key, name) in keys.iter().zip(KEY_NAMES) {
                key.write(&dir, name)?;
            }
            fs::rename(dir, &keys_path).context("publish generated Secure Boot keys")?;
            keys
        }
        6 => [
            Key::read(&keys_path, "PK")?,
            Key::read(&keys_path, "KEK")?,
            Key::read(&keys_path, "db")?,
        ],
        _ => anyhow::bail!("Secure Boot key store is incomplete; refusing to replace the keys"),
    };
    let guid = base.join("GUID");
    let owner = match fs::read_to_string(&guid) {
        Ok(text) => Uuid::parse_str(text.trim()).context("parse Secure Boot key owner GUID")?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let owner = crypto::uuid()?;
            system::write_text(&guid, &format!("{owner}\n"), 0o644)?;
            owner
        }
        Err(error) => return Err(error.into()),
    };
    Ok((keys, owner))
}

fn signature_list(key: &Key, owner: Uuid) -> Result<Vec<u8>> {
    let cert = key.cert.to_der()?;
    let mut payload = X509_GUID.to_bytes_le().to_vec();
    payload.extend(u32::try_from(44 + cert.len())?.to_le_bytes());
    payload.extend(0_u32.to_le_bytes());
    payload.extend(u32::try_from(16 + cert.len())?.to_le_bytes());
    payload.extend(owner.to_bytes_le());
    payload.extend(cert);
    Ok(payload)
}

fn auth_payload(name: &str, guid: Uuid, list: &[u8], key: &Key) -> Result<Vec<u8>> {
    // Setup Mode does not require checking the timestamp for initial enrollment.
    let timestamp = [0; 16];
    let mut message: Vec<_> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
    message.extend(guid.to_bytes_le());
    message.extend(AUTH_ATTRIBUTES.to_le_bytes());
    message.extend(timestamp);
    message.extend(list);
    let signature = key.detached(&message)?;
    let mut payload = timestamp.to_vec();
    payload.extend(u32::try_from(24 + signature.len())?.to_le_bytes());
    payload.extend(0x0200_u16.to_le_bytes());
    payload.extend(0x0ef1_u16.to_le_bytes());
    payload.extend(PKCS7_GUID.to_bytes_le());
    payload.extend(signature);
    payload.extend(list);
    Ok(payload)
}

fn pe(bytes: &[u8]) -> Result<Box<dyn PeTrait + '_>> {
    match FileKind::parse(bytes)? {
        FileKind::Pe32 => Ok(Box::new(PeFile32::parse(bytes)?)),
        FileKind::Pe64 => Ok(Box::new(PeFile64::parse(bytes)?)),
        _ => anyhow::bail!("EFI executable is not a PE image"),
    }
}

struct PeDigest(Result<Hasher, ErrorStack>);

impl digest::Update for PeDigest {
    fn update(&mut self, data: &[u8]) {
        if let Ok(hasher) = &mut self.0
            && let Err(error) = hasher.update(data)
        {
            self.0 = Err(error);
        }
    }
}

fn digest(pe: &dyn PeTrait) -> Result<DigestBytes> {
    let mut digest = PeDigest(Ok(Hasher::new(MessageDigest::sha256())?));
    authenticode_digest(pe, &mut digest)?;
    Ok(digest.0?.finish()?)
}

fn sign_digest(key: &Key, digest: &[u8]) -> Result<Vec<u8>> {
    const SPC_PE_IMAGE: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.3.6.1.4.1.311.2.1.15");
    const SHA256: ObjectIdentifier = ObjectIdentifier::new_unwrap("2.16.840.1.101.3.4.2.1");
    const RSA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.1.1");
    const CONTENT_TYPE: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.3");
    const MESSAGE_DIGEST: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.9.4");
    const SIGNED_DATA: ObjectIdentifier = ObjectIdentifier::new_unwrap("1.2.840.113549.1.7.2");
    // SpcPeImageData with no flags and the standard obsolete link placeholder.
    const PE_IMAGE_DATA: &[u8] = b"\x30\x25\x03\x01\x00\xa0\x20\xa2\x1e\x80\x1c\x00<\x00<\x00<\x00O\x00b\x00s\x00o\x00l\x00e\x00t\x00e\x00>\x00>\x00>";
    let algorithm = |oid| AlgorithmIdentifierOwned {
        oid,
        parameters: Some(Any::null()),
    };
    let content = Any::encode_from(&SpcIndirectDataContent {
        data: SpcAttributeTypeAndOptionalValue {
            value_type: SPC_PE_IMAGE,
            value: Any::from_der(PE_IMAGE_DATA)?,
        },
        message_digest: DigestInfo {
            digest_algorithm: algorithm(SHA256),
            digest: OctetString::new(digest)?,
        },
    })?;
    let attributes = SetOfVec::try_from([
        Attribute {
            oid: CONTENT_TYPE,
            values: SetOfVec::try_from([Any::encode_from(&SPC_INDIRECT_DATA_OBJID)?])?,
        },
        Attribute {
            oid: MESSAGE_DIGEST,
            values: SetOfVec::try_from([Any::encode_from(&OctetString::new(sha256(
                content.value(),
            ))?)?])?,
        },
    ])?;
    let mut signer = Signer::new(MessageDigest::sha256(), &key.private)?;
    let signature = signer.sign_oneshot_to_vec(&attributes.to_der()?)?;
    let certificate = Certificate::from_der(&key.cert.to_der()?)?;
    let signer = SignerInfo {
        version: CmsVersion::V1,
        sid: SignerIdentifier::IssuerAndSerialNumber(IssuerAndSerialNumber {
            issuer: certificate.tbs_certificate.issuer.clone(),
            serial_number: certificate.tbs_certificate.serial_number.clone(),
        }),
        digest_alg: algorithm(SHA256),
        signed_attrs: Some(attributes),
        signature_algorithm: algorithm(RSA),
        signature: OctetString::new(signature)?,
        unsigned_attrs: None,
    };
    let data = SignedData {
        version: CmsVersion::V1,
        digest_algorithms: SetOfVec::try_from([algorithm(SHA256)])?,
        encap_content_info: EncapsulatedContentInfo {
            econtent_type: SPC_INDIRECT_DATA_OBJID,
            econtent: Some(content),
        },
        certificates: Some(CertificateSet(SetOfVec::try_from([
            CertificateChoices::Certificate(certificate),
        ])?)),
        crls: None,
        signer_infos: SignerInfos(SetOfVec::try_from([signer])?),
    };
    Ok(ContentInfo {
        content_type: SIGNED_DATA,
        content: Any::encode_from(&data)?,
    }
    .to_der()?)
}

fn verified(pe: &dyn PeTrait, key: &Key) -> Result<bool> {
    let Some(entries) = AttributeCertificateIterator::new(pe)? else {
        return Ok(false);
    };
    let expected = digest(pe)?;
    let certificate = Certificate::from_der(&key.cert.to_der()?)?;
    let mut trusted = Stack::new()?;
    trusted.push(key.cert.clone())?;
    let store = X509StoreBuilder::new()?.build();
    let flags = Pkcs7Flags::BINARY | Pkcs7Flags::NOINTERN | Pkcs7Flags::NOVERIFY;
    for entry in entries {
        let entry = entry?;
        let Ok(raw) = entry.get_authenticode_signature() else {
            continue;
        };
        if raw.digest() == expected.as_ref()
            && raw.certificates().any(|embedded| embedded == &certificate)
            && let Ok(signature) = Pkcs7::from_der(entry.data)
            && signature
                .verify(&trusted, &store, None, None, flags)
                .is_ok()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn sign_file(path: &Path, key: &Key) -> Result<()> {
    let mut bytes = fs::read(path)?;
    let original = pe(&bytes)?;
    if verified(&*original, key)? {
        return Ok(());
    }
    let offsets = original.offsets()?;
    let table_start = original.certificate_table_range()?.map(|range| range.start);
    drop(original);
    if let Some(start) = table_start {
        bytes.truncate(start);
    }
    let table = bytes
        .get_mut(offsets.security_data_dir..offsets.after_security_data_dir)
        .context("invalid PE certificate directory")?;
    table.fill(0);
    // Avoid doubling a kernel-sized buffer just for alignment and a signature.
    let start = bytes.len().next_multiple_of(8);
    bytes.try_reserve_exact(start - bytes.len())?;
    bytes.resize(start, 0);
    let hash = digest(&*pe(&bytes)?)?;
    let signature = sign_digest(key, &hash)?;
    let entry_size = signature.len() + 8;
    bytes.try_reserve_exact(entry_size.next_multiple_of(8))?;
    bytes.extend(u32::try_from(entry_size)?.to_le_bytes());
    bytes.extend(0x0200_u16.to_le_bytes());
    bytes.extend(2_u16.to_le_bytes());
    bytes.extend(signature);
    bytes.resize(bytes.len().next_multiple_of(8), 0);
    let table_size = bytes.len() - start;
    let table = bytes
        .get_mut(offsets.security_data_dir..offsets.after_security_data_dir)
        .context("invalid PE certificate directory")?;
    let (address, size) = table
        .split_at_mut_checked(4)
        .context("invalid PE certificate directory length")?;
    ensure!(size.len() == 4, "invalid PE certificate directory length");
    address.copy_from_slice(&u32::try_from(start)?.to_le_bytes());
    size.copy_from_slice(&u32::try_from(table_size)?.to_le_bytes());
    ensure!(
        verified(&*pe(&bytes)?, key)?,
        "signature verification failed after signing"
    );
    system::write_file(path, 0o600, |out| Ok(out.write_all(&bytes)?))
}
