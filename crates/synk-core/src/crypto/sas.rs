//! Short Authentication String: the 6-digit code both users compare during pairing.

use ring::digest::{Context, SHA256};

use super::sha256;

const COMMIT_LABEL: &[u8] = b"synk-commit-v2";
const SAS_LABEL: &[u8] = b"synk-sas-v2";

/// Commitment the phone sends before it reveals its nonce: `SHA256("synk-commit-v2" || np)`.
pub fn sas_commitment(np: &[u8; 32]) -> [u8; 32] {
    let mut input = [0u8; COMMIT_LABEL.len() + 32];
    input[..COMMIT_LABEL.len()].copy_from_slice(COMMIT_LABEL);
    input[COMMIT_LABEL.len()..].copy_from_slice(np);
    sha256(&input)
}

/// 6-digit pairing code bound to this TLS session (`ekm`), both certificates and both nonces:
/// `u32_be(SHA256("synk-sas-v2" || ekm || fp_phone || fp_host || np || nw)[0..4]) % 1_000_000`.
pub fn derive_pairing_code(
    ekm: &[u8; 32],
    fp_phone: &[u8; 32],
    fp_host: &[u8; 32],
    np: &[u8; 32],
    nw: &[u8; 32],
) -> String {
    let mut ctx = Context::new(&SHA256);
    ctx.update(SAS_LABEL);
    for part in [ekm, fp_phone, fp_host, np, nw] {
        ctx.update(part);
    }
    let digest = ctx.finish();
    let d = digest.as_ref();
    let raw = u32::from_be_bytes([d[0], d[1], d[2], d[3]]);
    format!("{:06}", raw % 1_000_000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::random_bytes;

    fn fixed() -> [[u8; 32]; 5] {
        [[1; 32], [2; 32], [3; 32], [4; 32], [5; 32]]
    }

    #[test]
    fn pairing_code_matches_pinned_vector() {
        let [ekm, fp_phone, fp_host, np, nw] = fixed();
        assert_eq!(
            derive_pairing_code(&ekm, &fp_phone, &fp_host, &np, &nw),
            "927976"
        );
    }

    #[test]
    fn commitment_matches_pinned_vector_and_differs_per_nonce() {
        assert_eq!(
            hex::encode(sas_commitment(&[7; 32])),
            "6e29e40291ab95505c30f290d8d571baa9f3bd587a1da51b7cc2681afe693fa3"
        );
        assert_ne!(sas_commitment(&[7; 32]), sas_commitment(&[8; 32]));
        let mut flipped = [7u8; 32];
        flipped[31] ^= 1;
        assert_ne!(sas_commitment(&[7; 32]), sas_commitment(&flipped));
    }

    #[test]
    fn any_single_input_byte_change_alters_the_code() {
        let mut collisions = 0;
        for _ in 0..1000 {
            let base: [[u8; 32]; 5] = std::array::from_fn(|_| random_bytes::<32>());
            let code = |p: &[[u8; 32]; 5]| derive_pairing_code(&p[0], &p[1], &p[2], &p[3], &p[4]);
            let original = code(&base);
            assert_eq!(original.len(), 6);
            assert!(original.bytes().all(|b| b.is_ascii_digit()));

            let which = usize::from(random_bytes::<1>()[0]) % 5;
            let byte = usize::from(random_bytes::<1>()[0]) % 32;
            let mut changed = base;
            changed[which][byte] ^= 1 << (random_bytes::<1>()[0] % 8);
            if code(&changed) == original {
                collisions += 1;
            }
        }
        assert!(collisions <= 5, "too many collisions: {collisions}");
    }

    #[test]
    fn every_input_position_matters() {
        let base = fixed();
        let code = |p: &[[u8; 32]; 5]| derive_pairing_code(&p[0], &p[1], &p[2], &p[3], &p[4]);
        let original = code(&base);
        for which in 0..5 {
            let mut changed = base;
            changed[which][0] ^= 0x80;
            assert_ne!(code(&changed), original, "input {which} is not bound");
        }
        let mut swapped = base;
        swapped.swap(1, 2);
        assert_ne!(
            code(&swapped),
            original,
            "phone and host fingerprints must not be interchangeable"
        );
    }
}
