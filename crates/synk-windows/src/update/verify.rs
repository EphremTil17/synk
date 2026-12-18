//! Ed25519 signature verification and strict fail-closed public key handling.

use std::fmt::Write as _;
use std::io::Read;

use ring::digest::{Context, SHA256};
use ring::signature::{UnparsedPublicKey, ED25519};

use super::url::SemVer;

/// Permanent domain-separation prefix for Synk Windows update signatures (`docs/update-signing.md`).
///
/// The signed payload is UTF-8 with LF line endings:
/// `synk-update-v1\n<version>\n<sha256>\n`
/// where `<version>` is the release version without a leading `v` and `<sha256>` is the 64-char
/// lowercase hex SHA-256 of the installer bytes. This format never changes without a new prefix.
pub(crate) const SIGNED_MESSAGE_PREFIX: &str = "synk-update-v1";

const HASH_CHUNK_BYTES: usize = 64 * 1024;

/// Official release Ed25519 update public key (32 raw bytes, compiled from `update-public-key.hex`).
///
/// The key lives alone in `crates/synk-windows/src/update/update-public-key.hex` (64 lowercase
/// hexadecimal characters and one LF newline), so the compiler and `.github/workflows/release.yml`
/// read the exact same file.
pub(crate) const UPDATE_PUBLIC_KEY: [u8; 32] =
    decode_hex_key_file(include_str!("update-public-key.hex"));

/// Parse a dedicated key file containing exactly 64 lowercase hexadecimal characters followed by a
/// single LF newline (`\n`) into 32 raw bytes.
const fn parse_hex_key_file(content: &str) -> Result<[u8; 32], &'static str> {
    const fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            _ => None,
        }
    }
    let bytes = content.as_bytes();
    if bytes.len() != 65 || bytes[64] != b'\n' {
        return Err("update-public-key.hex must be exactly 64 lowercase hex chars plus one LF");
    }
    let mut out = [0u8; 32];
    let mut i = 0;
    while i < 32 {
        let Some(hi) = nibble(bytes[i * 2]) else {
            return Err("update-public-key.hex must be lowercase hexadecimal");
        };
        let Some(lo) = nibble(bytes[i * 2 + 1]) else {
            return Err("update-public-key.hex must be lowercase hexadecimal");
        };
        out[i] = (hi << 4) | lo;
        i += 1;
    }
    Ok(out)
}

/// Decode `update-public-key.hex` at compile time, failing the build if the file is malformed.
const fn decode_hex_key_file(content: &str) -> [u8; 32] {
    match parse_hex_key_file(content) {
        Ok(key) => key,
        Err(msg) => panic!("{}", msg),
    }
}

/// Parse a `.sig` file payload: one line of standard padded base64 encoding a 64-byte Ed25519
/// signature (88 ASCII base64 characters, with an optional single trailing LF or CRLF).
pub(crate) fn parse_signature_bytes(raw: &[u8]) -> Result<[u8; 64], String> {
    let text = std::str::from_utf8(raw)
        .map_err(|_| "signature file must be valid UTF-8 base64".to_owned())?;
    let line = text.strip_suffix('\n').unwrap_or(text);
    let line = line.strip_suffix('\r').unwrap_or(line);
    if line.len() != 88 {
        return Err(format!(
            "signature must be one 88-character base64 line (got {} bytes)",
            line.len()
        ));
    }
    let decoded = decode_base64(line)?;
    decoded
        .try_into()
        .map_err(|v: Vec<u8>| format!("signature must decode to 64 bytes (got {})", v.len()))
}

/// Build the exact UTF-8 LF message signed for an installer release.
pub(crate) fn format_signed_message(version: SemVer, sha256_hex: &str) -> Vec<u8> {
    format!("{SIGNED_MESSAGE_PREFIX}\n{version}\n{sha256_hex}\n").into_bytes()
}

/// Stream `reader` through SHA-256 in bounded chunks and return the 64-character lowercase hex digest.
pub(crate) fn sha256_hex_reader(mut reader: impl Read) -> Result<String, String> {
    let mut ctx = Context::new(&SHA256);
    let mut buf = vec![0u8; HASH_CHUNK_BYTES];
    loop {
        let n = reader
            .read(&mut buf)
            .map_err(|err| format!("could not read installer for verification: {err}"))?;
        if n == 0 {
            break;
        }
        ctx.update(&buf[..n]);
    }
    let digest = ctx.finish();
    let mut hex = String::with_capacity(64);
    for byte in digest.as_ref() {
        let _ = write!(hex, "{byte:02x}");
    }
    Ok(hex)
}

/// Stream SHA-256 over `reader`, rebuild `synk-update-v1\n<version>\n<sha256>\n`, and verify
/// `signature` with `public_key`.
pub(crate) fn verify_reader_ed25519(
    reader: impl Read,
    version: SemVer,
    signature: &[u8; 64],
    public_key: &[u8; 32],
) -> Result<(), String> {
    let sha256_hex = sha256_hex_reader(reader)?;
    let message = format_signed_message(version, &sha256_hex);
    verify_bytes_ed25519(&message, signature, public_key)
}

/// Verify an Ed25519 signature over `payload` with `key`.
pub(crate) fn verify_bytes_ed25519(
    payload: &[u8],
    signature: &[u8; 64],
    key: &[u8; 32],
) -> Result<(), String> {
    UnparsedPublicKey::new(&ED25519, key)
        .verify(payload, signature)
        .map_err(|_| "update signature verification failed".to_owned())
}

/// Encode `bytes` as standard base64 with `=` padding (test-only helper; nothing in Synk signs).
#[cfg(test)]
pub(super) fn encode_base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(char::from(TABLE[((triple >> 18) & 0x3F) as usize]));
        out.push(char::from(TABLE[((triple >> 12) & 0x3F) as usize]));
        out.push(if chunk.len() > 1 {
            char::from(TABLE[((triple >> 6) & 0x3F) as usize])
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            char::from(TABLE[(triple & 0x3F) as usize])
        } else {
            '='
        });
    }
    out
}

/// Decode standard base64 strictly (no ignoring invalid characters; exact padding check).
pub(crate) fn decode_base64(input: &str) -> Result<Vec<u8>, String> {
    let bytes = input.as_bytes();
    if bytes.is_empty() || !bytes.len().is_multiple_of(4) {
        return Err("invalid base64 length".to_owned());
    }
    let val = |b: u8| -> Result<u8, String> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(format!("invalid base64 byte {b:#x}")),
        }
    };
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for (idx, chunk) in bytes.as_chunks::<4>().0.iter().enumerate() {
        let is_last = idx + 1 == bytes.len() / 4;
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        let pad_c = chunk[2] == b'=';
        let pad_d = chunk[3] == b'=';
        if (pad_c || pad_d) && !is_last {
            return Err("unexpected base64 padding".to_owned());
        }
        if pad_c && !pad_d {
            return Err("invalid base64 padding".to_owned());
        }
        let c = if pad_c { 0 } else { val(chunk[2])? };
        let d = if pad_d { 0 } else { val(chunk[3])? };
        if pad_c && (b & 0x0F) != 0 {
            return Err("non-zero base64 padding bits".to_owned());
        }
        if !pad_c && pad_d && (c & 0x03) != 0 {
            return Err("non-zero base64 padding bits".to_owned());
        }
        out.push((a << 2) | (b >> 4));
        if !pad_c {
            out.push((b << 4) | (c >> 2));
        }
        if !pad_d {
            out.push((c << 6) | d);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use ring::rand::SystemRandom;
    use ring::signature::{Ed25519KeyPair, KeyPair};

    use super::*;

    fn sign_v1(pair: &Ed25519KeyPair, version: SemVer, installer: &[u8]) -> [u8; 64] {
        let sha = sha256_hex_reader(installer).unwrap();
        let msg = format_signed_message(version, &sha);
        pair.sign(&msg).as_ref().try_into().unwrap()
    }

    #[test]
    fn valid_key_verifies_and_rejects_tamper_wrong_version_wrong_key_and_format_variants() {
        let rng = SystemRandom::new();
        let pkcs8_a = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair_a = Ed25519KeyPair::from_pkcs8(pkcs8_a.as_ref()).unwrap();
        let pub_a: [u8; 32] = pair_a.public_key().as_ref().try_into().unwrap();

        let pkcs8_b = Ed25519KeyPair::generate_pkcs8(&rng).unwrap();
        let pair_b = Ed25519KeyPair::from_pkcs8(pkcs8_b.as_ref()).unwrap();
        let pub_b: [u8; 32] = pair_b.public_key().as_ref().try_into().unwrap();

        let v050 = SemVer::parse_tag("0.5.0").unwrap();
        let v051 = SemVer::parse_tag("0.5.1").unwrap();
        let installer = b"MZ-genuine-setup-bytes";
        let sig_bytes = sign_v1(&pair_a, v051, installer);
        let sig_b64 = format!("{}\n", encode_base64(&sig_bytes));
        let parsed_sig = parse_signature_bytes(sig_b64.as_bytes()).unwrap();
        assert_eq!(parsed_sig, sig_bytes);

        // Exact key + exact version + exact bytes verify cleanly.
        assert!(verify_reader_ed25519(&installer[..], v051, &parsed_sig, &pub_a).is_ok());

        // 1. Tampered exe: flip one bit.
        let mut tampered = installer.to_vec();
        tampered[5] ^= 0x01;
        assert!(verify_reader_ed25519(&tampered[..], v051, &parsed_sig, &pub_a).is_err());

        // 2. Flipped byte in signature.
        let mut bad_sig = parsed_sig;
        bad_sig[0] ^= 0x01;
        assert!(verify_reader_ed25519(&installer[..], v051, &bad_sig, &pub_a).is_err());

        // 3. Valid signature for a different file.
        let other_sig = sign_v1(&pair_a, v051, b"MZ-other-file");
        assert!(verify_reader_ed25519(&installer[..], v051, &other_sig, &pub_a).is_err());

        // 4. Valid signature for a different version of the same bytes (rollback attack).
        let old_ver_sig = sign_v1(&pair_a, v050, installer);
        assert!(verify_reader_ed25519(&installer[..], v051, &old_ver_sig, &pub_a).is_err());

        // 5. Signature made by another key.
        let wrong_key_sig = sign_v1(&pair_b, v051, installer);
        assert!(verify_reader_ed25519(&installer[..], v051, &wrong_key_sig, &pub_a).is_err());
        assert!(verify_reader_ed25519(&installer[..], v051, &parsed_sig, &pub_b).is_err());

        // 6. Signature over CRLF message or uppercase SHA-256 hex is refused (AC-3).
        let sha_lower = sha256_hex_reader(&installer[..]).unwrap();
        let crlf_msg = format!("synk-update-v1\r\n0.5.1\r\n{sha_lower}\r\n");
        let crlf_sig: [u8; 64] = pair_a
            .sign(crlf_msg.as_bytes())
            .as_ref()
            .try_into()
            .unwrap();
        assert!(verify_reader_ed25519(&installer[..], v051, &crlf_sig, &pub_a).is_err());

        let upper_msg = format!(
            "synk-update-v1\n0.5.1\n{}\n",
            sha_lower.to_ascii_uppercase()
        );
        let upper_sig: [u8; 64] = pair_a
            .sign(upper_msg.as_bytes())
            .as_ref()
            .try_into()
            .unwrap();
        assert!(verify_reader_ed25519(&installer[..], v051, &upper_sig, &pub_a).is_err());

        // 7. Malformed .sig inputs (AC-3): empty, short, long, non-base64, multi-line, bad padding.
        for bad in [
            &b""[..],
            &b"short"[..],
            &vec![b'!'; 64][..],
            &vec![b'A'; 88][..], // non-padded 88 bytes (decodes to 66 bytes, not 64)
            &format!("{}\nextra\n", encode_base64(&sig_bytes)).into_bytes()[..],
            &format!("{}==\n", "!".repeat(86)).into_bytes()[..],
            &format!("{}B==\n", "A".repeat(85)).into_bytes()[..], // non-zero padding bits
        ] {
            assert!(
                parse_signature_bytes(bad).is_err(),
                "must reject malformed signature ({} bytes)",
                bad.len()
            );
        }
    }

    #[test]
    fn docs_update_signing_format_matches_code_byte_for_byte() {
        // AC-6: read docs/update-signing.md as raw bytes (no newline translation) so CRLF drift
        // or message-format drift fails this test.
        let doc_path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/update-signing.md");
        let raw = std::fs::read(&doc_path).expect("docs/update-signing.md must exist");
        assert!(
            !raw.contains(&b'\r'),
            "docs/update-signing.md must use LF line endings"
        );
        let text = std::str::from_utf8(&raw).unwrap();
        let expected_layout = format!("{SIGNED_MESSAGE_PREFIX}\\n<version>\\n<sha256>\\n");
        assert!(
            text.contains(&expected_layout),
            "docs/update-signing.md must document exact byte layout {expected_layout:?}"
        );
        let sample = format_signed_message(
            SemVer::parse_tag("0.5.1").unwrap(),
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        );
        assert_eq!(
            sample,
            b"synk-update-v1\n0.5.1\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n"
        );
        assert!(
            text.contains("never changes without a new prefix"),
            "docs/update-signing.md must state the format never changes without a new prefix"
        );
    }

    fn test_keypair_from_fixture() -> (Ed25519KeyPair, [u8; 32]) {
        let pem = include_str!("../../tests/test-update-key.pem");
        let b64: String = pem.lines().filter(|l| !l.starts_with("-----")).collect();
        let pkcs8 = decode_base64(&b64).unwrap();
        let pair = Ed25519KeyPair::from_pkcs8_maybe_unchecked(&pkcs8).unwrap();
        let pub_bytes: [u8; 32] = pair.public_key().as_ref().try_into().unwrap();
        (pair, pub_bytes)
    }

    #[test]
    fn parse_hex_key_file_requires_exact_64_lowercase_hex_chars_and_lf() {
        let valid = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n";
        let decoded = parse_hex_key_file(valid).unwrap();
        assert_eq!(decoded[0], 0x01);
        assert_eq!(decoded[31], 0xef);

        for bad in [
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef", // missing LF
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\r\n", // CRLF
            "0123456789ABCDEF0123456789abcdef0123456789abcdef0123456789abcdef\n", // uppercase
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef \n", // trailing space
            "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\n",
            "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz\n",
        ] {
            assert!(
                parse_hex_key_file(bad).is_err(),
                "must reject malformed key file {bad:?}"
            );
        }
    }

    #[test]
    fn committed_trust_root_is_not_zero_and_not_test_key() {
        // AC-21 / AC-32: UPDATE_PUBLIC_KEY is compiled from update-public-key.hex, is non-zero,
        // and is not the committed test key. No test reads update-public-key.hex to sign or verify.
        let (_pair, test_pub) = test_keypair_from_fixture();
        assert_ne!(UPDATE_PUBLIC_KEY, [0u8; 32]);
        assert_ne!(
            UPDATE_PUBLIC_KEY, test_pub,
            "UPDATE_PUBLIC_KEY must be the real release key, not the test key"
        );
    }

    #[test]
    fn openssl_signed_fixture_verifies_in_rust_and_rejects_wrong_version_or_tamper() {
        // AC-7 cross-check: .sig produced by `release.yml`'s OpenSSL 3 `sign` job steps with
        // `crates/synk-windows/tests/test-update-key.pem` over `b"MZ-stand-in-installer-for-ac7-ac8"`
        // for version `0.5.1` must verify in Rust against that key's 32-byte public half.
        let (_pair, test_pub) = test_keypair_from_fixture();
        let stand_in = b"MZ-stand-in-installer-for-ac7-ac8";
        let openssl_sig_b64 =
            b"/tfSFLBH+20jBXMYVkhpKfFJt57hymEUq+cjgi3EVNsPZSt80Kq46J670G36FdrNGHIxVFJmxU9fzx6O5tX+Dw==\n";
        let sig = parse_signature_bytes(openssl_sig_b64).unwrap();
        let v051 = SemVer::parse_tag("0.5.1").unwrap();
        let v052 = SemVer::parse_tag("0.5.2").unwrap();

        assert!(verify_reader_ed25519(&stand_in[..], v051, &sig, &test_pub).is_ok());
        assert!(verify_reader_ed25519(&stand_in[..], v052, &sig, &test_pub).is_err());

        let mut flipped = stand_in.to_vec();
        flipped[0] ^= 0x01;
        assert!(verify_reader_ed25519(&flipped[..], v051, &sig, &test_pub).is_err());
    }
}
