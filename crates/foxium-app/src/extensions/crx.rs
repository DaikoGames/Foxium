//! Reading and verifying a Chrome extension package (CRX3).
//!
//! Chrome distributes extensions as CRX files: a ZIP archive with a signed
//! header in front of it. Foxium reads that format directly so a package
//! downloaded from the Chrome Web Store endpoint is checked the way Chrome
//! checks it, rather than being trusted because of where it came from.
//!
//! The layout, from `components/crx_file/crx3.proto`:
//!
//! ```text
//! [4 octets] "Cr24"
//! [4 octets] version, little-endian (3)
//! [4 octets] header length, little-endian
//! [N octets] CrxFileHeader protobuf
//! [M octets] ZIP archive
//! ```
//!
//! `CrxFileHeader` carries `sha256_with_rsa` proofs (a SubjectPublicKeyInfo
//! key and its signature), optional `sha256_with_ecdsa` proofs, and the
//! `signed_header_data` protobuf. Every proof signs:
//!
//! ```text
//! "CRX3 SignedData\0" | uint32-le(len(signed_header_data))
//!                     | signed_header_data | archive
//! ```
//!
//! The extension id is not in the file as a string: it is the first 16 bytes
//! of SHA-256 of the signing key, with each hexadecimal digit `0`–`f` moved to
//! `a`–`p` ([`extension_id`]). That is what keeps a Chrome extension's
//! identity across updates.
//!
//! What this module does not do: it does not verify CRX2 packages (Chrome
//! refuses them for new installs, so Foxium refuses them too instead of
//! accepting an older, weaker signature), and it does not verify ECDSA proofs
//! — a package with only an ECDSA proof is refused with a clear error rather
//! than accepted unsigned. The Chrome Web Store adds a publisher proof of that
//! kind to every package it serves, and a package from the store also carries
//! the developer's RSA proof, which is the one this module checks.

use ring::digest::{self, SHA256};
use ring::signature::{RSA_PKCS1_2048_8192_SHA256, UnparsedPublicKey};

/// The largest CRX file Foxium reads, before signature checking.
pub const MAX_CRX_BYTES: usize = 200 * 1024 * 1024;

/// The largest header section Foxium accepts. Real headers are a few hundred
/// bytes; the cap stops a hostile file from asking for a huge allocation.
const MAX_HEADER_BYTES: usize = 1024 * 1024;

/// The most signatures one header may carry.
const MAX_PROOFS: usize = 8;

/// The most protobuf fields one header or proof may contain.
const MAX_FIELDS: usize = 64;

const MAGIC: &[u8; 4] = b"Cr24";

/// The prefix of the signed message. `\0` is the byte 0, not the text.
const SIGNED_PREFIX: &[u8] = b"CRX3 SignedData\0";

// Field numbers from crx3.proto.
const FIELD_SHA256_WITH_RSA: u32 = 2;
const FIELD_SHA256_WITH_ECDSA: u32 = 3;
const FIELD_SIGNED_HEADER_DATA: u32 = 10_000;
const FIELD_PUBLIC_KEY: u32 = 1;
const FIELD_SIGNATURE: u32 = 2;
const FIELD_CRX_ID: u32 = 1;

/// A verified CRX3 package.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrxPackage {
    /// The Chrome extension id: 32 characters in `a`–`p`.
    pub id: String,
    /// The `signed_header_data` bytes, verified by the signature.
    pub signed_header: Vec<u8>,
    /// Every byte after the header: the ZIP archive.
    pub zip: Vec<u8>,
}

/// Why a CRX file was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrxError {
    /// The file does not start with `Cr24`.
    NotCrx,
    /// The file is a CRX of another version. Only version 3 is accepted.
    UnsupportedVersion(u32),
    /// The file is signed only with an algorithm Foxium does not verify.
    UnsupportedSignature(&'static str),
    /// The file ends before its header or archive does.
    Truncated,
    /// The file is larger than [`MAX_CRX_BYTES`].
    TooLarge,
    /// The header is not a `CrxFileHeader`, or a value in it is out of range.
    BadHeader(String),
    /// The archive does not match the signature.
    SignatureInvalid(String),
}

impl std::fmt::Display for CrxError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotCrx => write!(formatter, "this file is not a CRX package"),
            Self::UnsupportedVersion(version) => write!(
                formatter,
                "this is a CRX{version} package; Foxium accepts CRX3 only"
            ),
            Self::UnsupportedSignature(algorithm) => write!(
                formatter,
                "this package is signed with {algorithm}, which Foxium cannot verify"
            ),
            Self::Truncated => write!(formatter, "the CRX package is cut short"),
            Self::TooLarge => write!(
                formatter,
                "the CRX package is larger than {} MB",
                MAX_CRX_BYTES / (1024 * 1024)
            ),
            Self::BadHeader(message) => write!(formatter, "the CRX header is invalid: {message}"),
            Self::SignatureInvalid(message) => {
                write!(formatter, "the package signature does not verify: {message}")
            }
        }
    }
}

impl std::error::Error for CrxError {}

/// The Chrome extension id of a public key.
///
/// SHA-256 of the key, first 16 bytes, each hexadecimal digit moved to
/// `a`–`p`: `0` is `a`, `15` is `p`. Chrome uses the letters so an id can
/// never be mistaken for an IP address.
pub fn extension_id(public_key: &[u8]) -> String {
    let hash = digest::digest(&SHA256, public_key);
    hash.as_ref()[..16]
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .map(|nibble| char::from(b'a' + nibble))
        .collect()
}

/// Parses and verifies one CRX3 file.
///
/// # Errors
///
/// A [`CrxError`] for every reason a package can be refused: the wrong format,
/// a cut-short file, a header that does not parse, a signature that does not
/// verify, or a signed id that does not match the signing key.
pub fn parse(bytes: &[u8]) -> Result<CrxPackage, CrxError> {
    parse_with_limit(bytes, MAX_CRX_BYTES)
}

/// [`parse`], with the size limit as a parameter so a test can reach the check
/// without allocating two hundred megabytes.
fn parse_with_limit(bytes: &[u8], limit: usize) -> Result<CrxPackage, CrxError> {
    if bytes.len() > limit {
        return Err(CrxError::TooLarge);
    }
    if bytes.len() < 12 {
        return Err(CrxError::Truncated);
    }
    if &bytes[..4] != MAGIC {
        return Err(CrxError::NotCrx);
    }
    let version = u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    if version != 3 {
        return Err(CrxError::UnsupportedVersion(version));
    }
    let header_size = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if header_size > MAX_HEADER_BYTES {
        return Err(CrxError::BadHeader(format!(
            "the header section is {header_size} bytes, over the {MAX_HEADER_BYTES} byte limit"
        )));
    }
    let archive_start = 12 + header_size;
    if archive_start >= bytes.len() {
        return Err(CrxError::Truncated);
    }
    let header = &bytes[12..archive_start];
    let zip = &bytes[archive_start..];

    let header = Header::parse(header).map_err(CrxError::BadHeader)?;
    let signed_header = header.signed_header_data;
    let message = signed_message(&signed_header, zip);

    if header.rsa.is_empty() {
        return if header.ecdsa_proofs > 0 {
            Err(CrxError::UnsupportedSignature("an ECDSA key"))
        } else {
            Err(CrxError::SignatureInvalid("the header holds no signature".into()))
        };
    }

    // Every RSA proof that verifies is a candidate. A package with several
    // developer proofs is valid when one of them names the id.
    let mut verified: Vec<String> = Vec::new();
    for proof in &header.rsa {
        if verify_rsa(&proof.public_key, &message, &proof.signature) {
            verified.push(extension_id(&proof.public_key));
        }
    }
    if verified.is_empty() {
        return Err(CrxError::SignatureInvalid(
            "no RSA proof in the header verifies with its key".into(),
        ));
    }

    let id = match header.crx_id {
        Some(crx_id) => {
            if crx_id.len() != 16 {
                return Err(CrxError::BadHeader(format!(
                    "the signed crx_id is {} bytes, not 16",
                    crx_id.len()
                )));
            }
            let expected = id_from_bytes(&crx_id);
            let Some(id) = verified.iter().find(|id| **id == expected).cloned() else {
                return Err(CrxError::SignatureInvalid(
                    "the signed crx_id does not match the signing key".into(),
                ));
            };
            id
        }
        // A CRX3 file written before signed_header_data was required.
        None => verified.remove(0),
    };

    Ok(CrxPackage {
        id,
        signed_header,
        zip: zip.to_vec(),
    })
}

/// The id for 16 raw bytes, without hashing them again.
fn id_from_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0x0f])
        .map(|nibble| char::from(b'a' + nibble))
        .collect()
}

/// The buffer every proof signs.
fn signed_message(signed_header: &[u8], zip: &[u8]) -> Vec<u8> {
    let length = u32::try_from(signed_header.len()).unwrap_or(u32::MAX);
    let mut message = Vec::with_capacity(SIGNED_PREFIX.len() + 4 + signed_header.len() + zip.len());
    message.extend_from_slice(SIGNED_PREFIX);
    message.extend_from_slice(&length.to_le_bytes());
    message.extend_from_slice(signed_header);
    message.extend_from_slice(zip);
    message
}

/// Verifies one RSA PKCS#1 v1.5 SHA-256 signature.
///
/// The key in a CRX header is a SubjectPublicKeyInfo block. `ring` takes the
/// bare `RSAPublicKey` in some versions, so the second attempt unwraps the
/// SubjectPublicKeyInfo and tries the inner key: a package that verifies with
/// either encoding is accepted, and a package with neither is refused.
fn verify_rsa(public_key: &[u8], message: &[u8], signature: &[u8]) -> bool {
    let verify = |key: &[u8]| {
        UnparsedPublicKey::new(&RSA_PKCS1_2048_8192_SHA256, key)
            .verify(message, signature)
            .is_ok()
    };
    if verify(public_key) {
        return true;
    }
    match rsapublickey_from_spki(public_key) {
        Some(inner) => verify(inner),
        None => false,
    }
}

/// The `RSAPublicKey` inside a `SubjectPublicKeyInfo`.
///
/// `SubjectPublicKeyInfo ::= SEQUENCE { algorithm AlgorithmIdentifier,
///                                      subjectPublicKey BIT STRING }`
///
/// The BIT STRING starts with one unused-bits octet, then the inner key.
fn rsapublickey_from_spki(spki: &[u8]) -> Option<&[u8]> {
    let (tag, outer, rest) = der_item(spki, 0)?;
    if tag != 0x30 || !rest.is_empty() {
        return None;
    }
    let (tag, _algorithm, rest) = der_item(outer, 0)?;
    if tag != 0x30 {
        return None;
    }
    let (tag, bit_string, rest) = der_item(rest, 0)?;
    if tag != 0x03 || !rest.is_empty() {
        return None;
    }
    let (unused, key) = bit_string.split_first()?;
    if *unused != 0 || key.is_empty() {
        return None;
    }
    Some(key)
}

/// Reads one DER item: `(tag, value, bytes after it)`.
fn der_item(bytes: &[u8], position: usize) -> Option<(u8, &[u8], &[u8])> {
    let tag = *bytes.get(position)?;
    let first = *bytes.get(position + 1)?;
    let (length, start) = if first < 0x80 {
        (first as usize, position + 2)
    } else {
        let count = (first & 0x7f) as usize;
        if count == 0 || count > 4 {
            return None;
        }
        let mut length = 0usize;
        for index in 0..count {
            length = (length << 8) | *bytes.get(position + 2 + index)? as usize;
        }
        (length, position + 2 + count)
    };
    let end = start.checked_add(length)?;
    if end > bytes.len() {
        return None;
    }
    Some((tag, &bytes[start..end], &bytes[end..]))
}

/// A parsed `CrxFileHeader`.
struct Header {
    rsa: Vec<Proof>,
    ecdsa_proofs: usize,
    signed_header_data: Vec<u8>,
    crx_id: Option<Vec<u8>>,
}

/// One `AsymmetricKeyProof`.
struct Proof {
    public_key: Vec<u8>,
    signature: Vec<u8>,
}

impl Header {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let mut header = Self {
            rsa: Vec::new(),
            ecdsa_proofs: 0,
            signed_header_data: Vec::new(),
            crx_id: None,
        };
        for (number, field) in fields(bytes)? {
            let Field::Bytes(value) = field else {
                continue;
            };
            match number {
                FIELD_SHA256_WITH_RSA => {
                    if header.rsa.len() >= MAX_PROOFS {
                        return Err(format!("more than {MAX_PROOFS} signatures"));
                    }
                    header.rsa.push(Proof::parse(value)?);
                }
                FIELD_SHA256_WITH_ECDSA => header.ecdsa_proofs += 1,
                FIELD_SIGNED_HEADER_DATA => {
                    if !header.signed_header_data.is_empty() {
                        return Err("two signed headers".into());
                    }
                    header.signed_header_data = value.to_vec();
                }
                _ => {}
            }
        }
        if header.signed_header_data.is_empty() {
            return Err("the header has no signed_header_data".into());
        }
        // SignedData { bytes crx_id = 1 }
        let mut crx_id = None;
        for (number, field) in fields(&header.signed_header_data)? {
            if number == FIELD_CRX_ID
                && let Field::Bytes(value) = field
            {
                crx_id = Some(value.to_vec());
            }
        }
        header.crx_id = crx_id;
        Ok(header)
    }
}

impl Proof {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        let mut public_key = Vec::new();
        let mut signature = Vec::new();
        for (number, field) in fields(bytes)? {
            let Field::Bytes(value) = field else {
                continue;
            };
            match number {
                FIELD_PUBLIC_KEY => public_key = value.to_vec(),
                FIELD_SIGNATURE => signature = value.to_vec(),
                _ => {}
            }
        }
        if public_key.is_empty() || signature.is_empty() {
            return Err("a signature is missing its key or its bytes".into());
        }
        Ok(Self {
            public_key,
            signature,
        })
    }
}

/// One protobuf field value, for the two wire types this format uses.
enum Field<'a> {
    /// Wire type 2: a length-delimited value.
    Bytes(&'a [u8]),
    /// Wire type 0, 1 or 5: a number, which no Foxium field is.
    Skipped,
}

/// Reads the fields of one protobuf message.
///
/// Only what `crx3.proto` needs: variable-length keys, wire types 0, 1, 2 and
/// 5, and an error for anything else. Groups (wire types 3 and 4) are refused:
/// they are deprecated and no CRX header contains them.
fn fields(bytes: &[u8]) -> Result<Vec<(u32, Field<'_>)>, String> {
    let mut out = Vec::new();
    let mut cursor = Cursor::new(bytes);
    while !cursor.at_end() {
        let key = cursor.varint().ok_or("a field key is cut short")?;
        let number = u32::try_from(key >> 3).map_err(|_| "a field number is too large")?;
        if number == 0 {
            return Err("a field number is zero".into());
        }
        let value = match key & 0x07 {
            0 => {
                cursor.varint().ok_or("a number field is cut short")?;
                Field::Skipped
            }
            1 => {
                cursor.take(8).ok_or("a fixed64 field is cut short")?;
                Field::Skipped
            }
            2 => {
                let value = cursor
                    .length_delimited()
                    .ok_or("a bytes field is cut short")?;
                Field::Bytes(value)
            }
            5 => {
                cursor.take(4).ok_or("a fixed32 field is cut short")?;
                Field::Skipped
            }
            wire => return Err(format!("unsupported wire type {wire}")),
        };
        out.push((number, value));
        if out.len() > MAX_FIELDS {
            return Err(format!("more than {MAX_FIELDS} fields"));
        }
    }
    Ok(out)
}

/// A reader over one protobuf message.
struct Cursor<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> Cursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn at_end(&self) -> bool {
        self.position >= self.bytes.len()
    }

    fn varint(&mut self) -> Option<u64> {
        let mut value = 0u64;
        for shift in 0..10 {
            let byte = *self.bytes.get(self.position)?;
            self.position += 1;
            value |= u64::from(byte & 0x7f) << (shift * 7);
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }

    fn take(&mut self, count: usize) -> Option<&'a [u8]> {
        let end = self.position.checked_add(count)?;
        let slice = self.bytes.get(self.position..end)?;
        self.position = end;
        Some(slice)
    }

    fn length_delimited(&mut self) -> Option<&'a [u8]> {
        let length = usize::try_from(self.varint()?).ok()?;
        self.take(length)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use ring::rand::SystemRandom;
    use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};

    /// A fixed test key so the tests are the same on every machine. It signs
    /// nothing outside this module. `openssl genpkey -outform DER` writes an
    /// RSA key in its PKCS#1 form, so [`pkcs8_from_pkcs1`] wraps it before
    /// `ring` reads it.
    const TEST_KEY: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/g51/crx-test-key.pk1"
    ));
    /// The matching SubjectPublicKeyInfo block, as a CRX header carries it.
    const TEST_PUBLIC_KEY: &[u8] = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/g51/crx-test-pub.spki"
    ));

    /// A ZIP-shaped payload. `crx` never opens the archive, so the tests use
    /// bytes that are recognisable rather than a real ZIP.
    const ZIP: &[u8] = b"PK\x03\x04 an archive would be here";

    fn key_pair() -> RsaKeyPair {
        RsaKeyPair::from_pkcs8(&pkcs8_from_pkcs1(TEST_KEY))
            .expect("the wrapped test key is a PKCS#8 RSA key")
    }

    /// Wraps a PKCS#1 `RSAPrivateKey` into an unencrypted PKCS#8 v1 key.
    fn pkcs8_from_pkcs1(pkcs1: &[u8]) -> Vec<u8> {
        /// AlgorithmIdentifier { rsaEncryption, NULL }
        const ALGORITHM: [u8; 15] = [
            0x30, 0x0d, 0x06, 0x09, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01, 0x05,
            0x00,
        ];
        fn length(value: usize, out: &mut Vec<u8>) {
            if value < 0x80 {
                out.push(value as u8);
            } else if value < 0x100 {
                out.extend_from_slice(&[0x81, value as u8]);
            } else {
                out.extend_from_slice(&[0x82, (value >> 8) as u8, value as u8]);
            }
        }

        let mut body = vec![0x02, 0x01, 0x00];
        body.extend_from_slice(&ALGORITHM);
        body.push(0x04);
        length(pkcs1.len(), &mut body);
        body.extend_from_slice(pkcs1);

        let mut out = vec![0x30];
        length(body.len(), &mut out);
        out.extend_from_slice(&body);
        out
    }

    fn encode_varint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn field_bytes(number: u32, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        encode_varint(u64::from(number) << 3 | 2, &mut out);
        encode_varint(bytes.len() as u64, &mut out);
        out.extend_from_slice(bytes);
        out
    }

    fn sign(message: &[u8]) -> Vec<u8> {
        let key = key_pair();
        let mut signature = vec![0u8; key.public().modulus_len()];
        key.sign(
            &RSA_PKCS1_SHA256,
            &SystemRandom::new(),
            message,
            &mut signature,
        )
        .expect("the test key signs");
        signature
    }

    /// A `SignedData` protobuf. With `None` it holds one unrelated field, so
    /// the header is still a real CRX3 header but names no id.
    fn signed_data(crx_id: Option<&[u8]>) -> Vec<u8> {
        match crx_id {
            Some(id) => field_bytes(FIELD_CRX_ID, id),
            None => field_bytes(99, b"foxium"),
        }
    }

    fn message(signed_header: &[u8], zip: &[u8]) -> Vec<u8> {
        signed_message(signed_header, zip)
    }

    /// Builds a CRX3 file around `zip` with the test key.
    fn build(zip: &[u8], crx_id: Option<&[u8]>) -> Vec<u8> {
        let signed_header = signed_data(crx_id);
        let signature = sign(&message(&signed_header, zip));
        let mut proof = field_bytes(FIELD_PUBLIC_KEY, TEST_PUBLIC_KEY);
        proof.extend(field_bytes(FIELD_SIGNATURE, &signature));
        let mut header = field_bytes(FIELD_SHA256_WITH_RSA, &proof);
        header.extend(field_bytes(FIELD_SIGNED_HEADER_DATA, &signed_header));

        let mut out = Vec::new();
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&3u32.to_le_bytes());
        out.extend_from_slice(&(header.len() as u32).to_le_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(zip);
        out
    }

    fn expected_id() -> String {
        extension_id(TEST_PUBLIC_KEY)
    }

    #[test]
    fn a_signed_package_parses_and_reports_its_chrome_id() {
        let hash = digest::digest(&SHA256, TEST_PUBLIC_KEY);
        let file = build(ZIP, Some(&hash.as_ref()[..16]));

        let package = parse(&file).expect("a package this module just signed must verify");
        assert_eq!(package.id, expected_id());
        assert_eq!(package.id.len(), 32);
        assert!(
            package.id.chars().all(|character| ('a'..='p').contains(&character)),
            "the id must use a-p only: {}",
            package.id
        );
        assert_eq!(package.zip, ZIP);
        assert_eq!(package.signed_header, signed_data(Some(&hash.as_ref()[..16])));
    }

    #[test]
    fn a_package_without_a_signed_id_still_reports_the_key_id() {
        let file = build(ZIP, None);
        let package = parse(&file).expect("a package without a signed id is still signed");
        assert_eq!(package.id, expected_id());
        // The signed header is kept as it was signed, it simply names no id.
        assert_eq!(package.signed_header, signed_data(None));
    }

    #[test]
    fn a_changed_archive_is_refused() {
        let hash = digest::digest(&SHA256, TEST_PUBLIC_KEY);
        let mut file = build(ZIP, Some(&hash.as_ref()[..16]));
        let last = file.len() - 1;
        file[last] ^= 0x01;
        let error = parse(&file).expect_err("a changed archive must not verify");
        assert!(matches!(error, CrxError::SignatureInvalid(_)), "{error:?}");
        assert!(error.to_string().contains("signature does not verify"));
    }

    #[test]
    fn a_package_with_a_cut_short_body_is_refused() {
        let hash = digest::digest(&SHA256, TEST_PUBLIC_KEY);
        let file = build(ZIP, Some(&hash.as_ref()[..16]));
        assert_eq!(parse(&file[..10]).unwrap_err(), CrxError::Truncated);
        // Header intact, archive cut in half: the signature cannot match.
        let cut = 12 + u32::from_le_bytes([file[8], file[9], file[10], file[11]]) as usize;
        let error = parse(&file[..cut]).expect_err("an empty archive is not a package");
        assert_eq!(error, CrxError::Truncated);
        let error = parse(&file[..cut + 4]).expect_err("a shorter archive must not verify");
        assert!(
            matches!(error, CrxError::BadHeader(_) | CrxError::SignatureInvalid(_)),
            "{error:?}"
        );
    }

    #[test]
    fn a_file_that_is_not_a_crx_is_refused() {
        assert_eq!(parse(b"PK\x03\x04not a crx at all").unwrap_err(), CrxError::NotCrx);
        assert_eq!(parse(b"Cr2").unwrap_err(), CrxError::Truncated);
    }

    #[test]
    fn crx2_is_refused_instead_of_accepted_with_a_weaker_check() {
        let mut file = Vec::new();
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&2u32.to_le_bytes());
        file.extend_from_slice(&0u32.to_le_bytes());
        file.extend_from_slice(ZIP);
        assert_eq!(parse(&file).unwrap_err(), CrxError::UnsupportedVersion(2));
        assert!(parse(&file).unwrap_err().to_string().contains("CRX3 only"));
    }

    #[test]
    fn an_ecdsa_only_package_is_refused_not_trusted() {
        let signed_header = signed_data(Some(&[0u8; 16]));
        let mut header = field_bytes(FIELD_SHA256_WITH_ECDSA, b"proof");
        header.extend(field_bytes(FIELD_SIGNED_HEADER_DATA, &signed_header));
        let mut file = Vec::new();
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&3u32.to_le_bytes());
        file.extend_from_slice(&(header.len() as u32).to_le_bytes());
        file.extend_from_slice(&header);
        file.extend_from_slice(ZIP);
        assert_eq!(
            parse(&file).unwrap_err(),
            CrxError::UnsupportedSignature("an ECDSA key")
        );
    }

    #[test]
    fn a_signed_id_that_does_not_match_the_key_is_refused() {
        let wrong = [0u8; 16];
        let file = build(ZIP, Some(&wrong));
        let error = parse(&file).expect_err("the signature names another key's id");
        assert!(matches!(error, CrxError::SignatureInvalid(_)), "{error:?}");
        assert!(error.to_string().contains("crx_id"));
    }

    #[test]
    fn a_header_without_signatures_is_refused() {
        let signed_header = signed_data(None);
        let header = field_bytes(FIELD_SIGNED_HEADER_DATA, &signed_header);
        let mut file = Vec::new();
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&3u32.to_le_bytes());
        file.extend_from_slice(&(header.len() as u32).to_le_bytes());
        file.extend_from_slice(&header);
        file.extend_from_slice(ZIP);
        assert!(matches!(
            parse(&file).unwrap_err(),
            CrxError::SignatureInvalid(_)
        ));
    }

    #[test]
    fn a_header_without_signed_data_is_refused() {
        let signature = sign(&message(b"", ZIP));
        let mut proof = field_bytes(FIELD_PUBLIC_KEY, TEST_PUBLIC_KEY);
        proof.extend(field_bytes(FIELD_SIGNATURE, &signature));
        let header = field_bytes(FIELD_SHA256_WITH_RSA, &proof);
        let mut file = Vec::new();
        file.extend_from_slice(MAGIC);
        file.extend_from_slice(&3u32.to_le_bytes());
        file.extend_from_slice(&(header.len() as u32).to_le_bytes());
        file.extend_from_slice(&header);
        file.extend_from_slice(ZIP);
        let error = parse(&file).unwrap_err();
        assert!(matches!(error, CrxError::BadHeader(_)), "{error:?}");
        assert!(error.to_string().contains("signed_header_data"));
    }

    #[test]
    fn an_oversized_file_is_refused_before_it_is_read() {
        let hash = digest::digest(&SHA256, TEST_PUBLIC_KEY);
        let file = build(ZIP, Some(&hash.as_ref()[..16]));
        assert_eq!(
            parse_with_limit(&file, file.len() - 1).unwrap_err(),
            CrxError::TooLarge
        );
        assert!(parse_with_limit(&file, file.len()).is_ok());
        assert!(MAX_CRX_BYTES >= 100 * 1024 * 1024, "the cap must fit real stores");
    }

    #[test]
    fn the_id_maps_each_hexadecimal_digit_to_a_letter() {
        // SHA-256 of 32 zero bytes starts 66687aad f862bd77…, so the id starts
        // gggihkkn…; the mapping is checked against a value computed by hand
        // from that hash.
        assert_eq!(extension_id(&[0u8; 32]), "gggihkknpigclnhhgmipmbiliojpioca");
        assert_eq!(id_from_bytes(&[0x00, 0x0f]), "aaap");
        assert_eq!(id_from_bytes(&[0xab, 0xcd]), "klmn");
    }

    #[test]
    fn a_subject_public_key_info_unwraps_to_its_rsa_key() {
        let inner = rsapublickey_from_spki(TEST_PUBLIC_KEY).expect("a plain RSA SPKI unwraps");
        assert_eq!(&inner[..2], &[0x30, 0x82], "the inner value is an RSAPublicKey");
        assert!(inner.len() < TEST_PUBLIC_KEY.len());
        assert!(rsapublickey_from_spki(b"not der").is_none());
    }
}
