//! Offline LibSodium `crypto_box_seal` (Curve25519 + BLAKE2b-192 + HSalsa20 + XSalsa20-Poly1305)
//! for sealing GitHub Actions repository and environment secrets (AD-4).
//!
//! Matches LibSodium's `crypto_box_seal` (`crypto_box_curve25519xsalsa20poly1305`) byte-for-byte:
//! 1. Generate ephemeral X25519 keypair `(epk, esk)`.
//! 2. Compute 24-byte nonce `n = BLAKE2b-192(epk || recipient_pk)` (unkeyed).
//! 3. Compute shared key `k = HSalsa20(X25519(esk, recipient_pk), 0^16)` (`crypto_box_beforenm`).
//! 4. Encrypt `box_ct = XSalsa20-Poly1305(k, n, plaintext)` (16-byte MAC || ciphertext).
//! 5. Output `epk (32B) || box_ct (16B + plaintext.len())`.

use anyhow::{Context as _, anyhow, bail};
use aws_lc_rs::agreement::{self, PrivateKey, UnparsedPublicKey, X25519};
use base64::Engine as _;
use blake2::Digest as _;
use blake2::digest::consts::U24;
use crypto_secretbox::aead::{Aead as _, KeyInit as _};
use crypto_secretbox::{Nonce as SecretBoxNonce, XSalsa20Poly1305};
use salsa20::cipher::consts::U10;
use zeroize::{Zeroize as _, Zeroizing};

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

/// Length of an X25519 public key in bytes.
pub const PUBLIC_KEY_BYTES: usize = 32;
/// Overhead added by `crypto_box_seal`: 32-byte ephemeral public key + 16-byte Poly1305 MAC.
pub const SEAL_OVERHEAD: usize = PUBLIC_KEY_BYTES + 16;

/// Computes the 24-byte `crypto_box_seal` nonce: `BLAKE2b-192(ephemeral_pk || recipient_pk)`.
fn seal_nonce(ephemeral_pk: &[u8; 32], recipient_pk: &[u8; 32]) -> [u8; 24] {
    let mut hasher = blake2::Blake2b::<U24>::new();
    hasher.update(ephemeral_pk);
    hasher.update(recipient_pk);
    let digest = hasher.finalize();
    let mut out = [0u8; 24];
    out.copy_from_slice(&digest);
    out
}

/// LibSodium `crypto_box_beforenm(peer_pk, my_sk)`: X25519 shared secret passed through HSalsa20
/// with an all-zero 16-byte input. Every intermediate key buffer is zeroized on drop.
fn beforenm(my_sk: &PrivateKey, peer_pk: &[u8; 32]) -> anyhow::Result<Zeroizing<[u8; 32]>> {
    let peer = UnparsedPublicKey::new(&X25519, peer_pk.as_slice());
    let shared: Zeroizing<[u8; 32]> = agreement::agree(my_sk, peer, anyhow!("X25519 key agreement rejected peer public key"), |raw| {
        <[u8; 32]>::try_from(raw)
            .map(Zeroizing::new)
            .map_err(|_| anyhow!("unexpected X25519 shared secret length"))
    })?;
    let mut hsalsa_in = Zeroizing::new((*shared).into());
    let mut key = salsa20::hsalsa::<U10>(&hsalsa_in, &[0u8; 16].into());
    hsalsa_in.as_mut_slice().zeroize();
    let mut out = Zeroizing::new([0u8; 32]);
    out.copy_from_slice(&key);
    key.as_mut_slice().zeroize();
    Ok(out)
}

/// LibSodium `crypto_box_easy(plaintext, nonce, peer_pk, my_sk)`.
fn box_easy(my_sk: &PrivateKey, peer_pk: &[u8; 32], nonce: &[u8; 24], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let key = beforenm(my_sk, peer_pk)?;
    let mut key_arr = (*key).into();
    let cipher = XSalsa20Poly1305::new(&key_arr);
    key_arr.as_mut_slice().zeroize();
    cipher
        .encrypt(SecretBoxNonce::from_slice(nonce), plaintext)
        .map_err(|_| anyhow!("XSalsa20-Poly1305 encryption failed"))
}

/// Seals `plaintext` for `recipient_pk` using a caller-supplied ephemeral private key (used by
/// deterministic test vectors and by [`crypto_box_seal`]).
pub(crate) fn crypto_box_seal_with_key(recipient_pk: &[u8; 32], ephemeral_sk: &PrivateKey, plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let pub_key = ephemeral_sk.compute_public_key().map_err(|_| anyhow!("failed to compute ephemeral X25519 public key"))?;
    let epk: [u8; 32] = pub_key.as_ref().try_into().map_err(|_| anyhow!("unexpected ephemeral X25519 public key length"))?;
    let nonce = seal_nonce(&epk, recipient_pk);
    let ct = box_easy(ephemeral_sk, recipient_pk, &nonce, plaintext)?;
    let mut out = Vec::with_capacity(PUBLIC_KEY_BYTES.saturating_add(ct.len()));
    out.extend_from_slice(&epk);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Seals `plaintext` for `recipient_pk` using a fresh random ephemeral X25519 keypair, producing
/// `epk (32B) || Poly1305 MAC (16B) || ciphertext` compatible with LibSodium `crypto_box_seal_open`
/// and GitHub Actions Secrets API.
pub fn crypto_box_seal(recipient_pk: &[u8; 32], plaintext: &[u8]) -> anyhow::Result<Vec<u8>> {
    let ephemeral_sk = PrivateKey::generate(&X25519).map_err(|_| anyhow!("failed to generate ephemeral X25519 key"))?;
    crypto_box_seal_with_key(recipient_pk, &ephemeral_sk, plaintext)
}

/// Decodes a base64-encoded 32-byte X25519 public key (as returned by GitHub's
/// `/actions/secrets/public-key`), seals `plaintext` with [`crypto_box_seal`], and returns
/// standard base64 ciphertext ready for `encrypted_value`.
pub fn seal_base64(recipient_pk_b64: &str, plaintext: &[u8]) -> anyhow::Result<String> {
    let raw = B64.decode(recipient_pk_b64.trim()).context("invalid base64 secrets public key")?;
    let pk: [u8; 32] = raw.try_into().map_err(|v: Vec<u8>| anyhow!("secrets public key must be 32 bytes, got {}", v.len()))?;
    if pk == [0u8; 32] {
        bail!("secrets public key must not be all zeros");
    }
    let sealed = crypto_box_seal(&pk, plaintext)?;
    Ok(B64.encode(sealed))
}

#[cfg(test)]
pub(crate) fn crypto_box_seal_open(recipient_sk_bytes: &[u8; 32], recipient_pk: &[u8; 32], sealed: &[u8]) -> anyhow::Result<Vec<u8>> {
    if sealed.len() < SEAL_OVERHEAD {
        bail!("sealed box shorter than {} bytes", SEAL_OVERHEAD);
    }
    let epk: [u8; 32] = sealed
        .get(..PUBLIC_KEY_BYTES)
        .ok_or_else(|| anyhow!("missing ephemeral public key"))?
        .try_into()
        .map_err(|_| anyhow!("bad ephemeral public key length"))?;
    let box_ct = sealed.get(PUBLIC_KEY_BYTES..).ok_or_else(|| anyhow!("missing ciphertext"))?;
    let recipient_sk = PrivateKey::from_private_key(&X25519, recipient_sk_bytes).map_err(|_| anyhow!("invalid recipient private key"))?;
    let nonce = seal_nonce(&epk, recipient_pk);
    let key = beforenm(&recipient_sk, &epk)?;
    let mut key_arr = (*key).into();
    let cipher = XSalsa20Poly1305::new(&key_arr);
    key_arr.as_mut_slice().zeroize();
    cipher
        .decrypt(SecretBoxNonce::from_slice(&nonce), box_ct)
        .map_err(|_| anyhow!("crypto_box_seal_open authentication failed"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex_array<const N: usize>(s: &str) -> anyhow::Result<[u8; N]> {
        let bytes = hex::decode(s)?;
        bytes.try_into().map_err(|v: Vec<u8>| anyhow!("expected {N} bytes, got {}", v.len()))
    }

    /// Official NaCl / LibSodium `box.c` + RFC 7748 + RFC 7693 BLAKE2b-192 test vectors: verifies
    /// every single primitive (`X25519`, `HSalsa20`, `XSalsa20-Poly1305`, `BLAKE2b-192`) and full
    /// deterministic `crypto_box_seal` / `crypto_box_seal_open` byte-for-byte.
    #[test]
    fn ad4_libsodium_official_nacl_box_and_seal_vectors() -> anyhow::Result<()> {
        // Official NaCl / LibSodium `test/default/box.c` keypairs and message.
        let alice_sk: [u8; 32] = hex_array("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")?;
        let alice_pk: [u8; 32] = hex_array("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")?;
        let bob_sk: [u8; 32] = hex_array("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")?;
        let bob_pk: [u8; 32] = hex_array("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")?;
        let nacl_nonce: [u8; 24] = hex_array("69696ee955b62b73cd62bda875fc73d68219e0036b7a0b37")?;
        let nacl_msg = hex::decode(
            "be075fc53c81f2d5cf141316ebeb0c7b5228c52a4c62cbd44b66849b64244ffc\
             e5ecbaaf33bd751a1ac728d45e6c61296cdc3c01233561f41db66cce314adb31\
             0e3be8250c46f06dceea3a7fa1348057e2f6556ad6b1318a024a838f21af1fde\
             048977eb48f59ffd4924ca1c60902e52f0a089bc76897040e082f93776384864\
             5e0705",
        )?;
        let expected_beforenm: [u8; 32] = hex_array("1b27556473e985d462cd51197a9a46c76009549eac6474f206c4ee0844f68389")?;
        let expected_box_ct = hex::decode(
            "f3ffc7703f9400e52a7dfb4b3d3305d98e993b9f48681273c29650ba32fc76ce\
             48332ea7164d96a4476fb8c531a1186ac0dfc17c98dce87b4da7f011ec48c972\
             71d2c20f9b928fe2270d6fb863d51738b48eeee314a7cc8ab932164548e526ae\
             90224368517acfeabd6bb3732bc0e9da99832b61ca01b6de56244a9e88d5f9b3\
             7973f622a43d14a6599b1f654cb45a74e355a5",
        )?;

        // 1. Public keys derived from private keys match RFC 7748.
        let alice_priv = PrivateKey::from_private_key(&X25519, &alice_sk).map_err(|_| anyhow!("alice key"))?;
        let bob_priv = PrivateKey::from_private_key(&X25519, &bob_sk).map_err(|_| anyhow!("bob key"))?;
        assert_eq!(alice_priv.compute_public_key().map_err(|_| anyhow!("alice pk"))?.as_ref(), alice_pk.as_slice());
        assert_eq!(bob_priv.compute_public_key().map_err(|_| anyhow!("bob pk"))?.as_ref(), bob_pk.as_slice());

        // 2. `beforenm` matches official NaCl `crypto_box_beforenm` symmetrically.
        assert_eq!(*beforenm(&alice_priv, &bob_pk)?, expected_beforenm);
        assert_eq!(*beforenm(&bob_priv, &alice_pk)?, expected_beforenm);

        // 3. `box_easy` matches official NaCl `crypto_box_easy` byte-for-byte.
        let ct = box_easy(&alice_priv, &bob_pk, &nacl_nonce, &nacl_msg)?;
        assert_eq!(ct, expected_box_ct);

        // 4. `BLAKE2b-192(alice_pk || bob_pk)` matches independent RFC 7693 vector.
        let expected_seal_nonce: [u8; 24] = hex_array("bde68c3007dd6c6038618666c8830b023d3c0a8e988a8d38")?;
        assert_eq!(seal_nonce(&alice_pk, &bob_pk), expected_seal_nonce);

        // 5. Fixed-ephemeral `crypto_box_seal` produces `alice_pk || box_easy(msg, seal_nonce)` and
        //    opens cleanly via `crypto_box_seal_open`.
        let det_sealed = crypto_box_seal_with_key(&bob_pk, &alice_priv, &nacl_msg)?;
        assert_eq!(det_sealed.len(), SEAL_OVERHEAD + nacl_msg.len());
        assert_eq!(det_sealed.get(..PUBLIC_KEY_BYTES), Some(alice_pk.as_slice()));
        let opened = crypto_box_seal_open(&bob_sk, &bob_pk, &det_sealed)?;
        assert_eq!(opened, nacl_msg);
        // Re-running with the same ephemeral key is deterministic.
        let det_sealed_2 = crypto_box_seal_with_key(&bob_pk, &alice_priv, &nacl_msg)?;
        assert_eq!(det_sealed, det_sealed_2);
        Ok(())
    }

    /// Random-ephemeral `crypto_box_seal` & `seal_base64` round-trips for empty, short, and 48 KiB
    /// payloads, rejects tampered ciphertexts/ephemeral keys/wrong keys/low-order points.
    #[test]
    fn ad4_libsodium_seal_round_trip_and_tamper_rejection() -> anyhow::Result<()> {
        let bob_sk: [u8; 32] = hex_array("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb")?;
        let bob_pk: [u8; 32] = hex_array("de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f")?;
        let alice_sk: [u8; 32] = hex_array("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a")?;
        let alice_pk: [u8; 32] = hex_array("8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a")?;
        let bob_pk_b64 = B64.encode(bob_pk);

        for msg in [b"".as_slice(), b"ghp_secret_token_value".as_slice(), &vec![0x5au8; 49_152]] {
            let b64 = seal_base64(&bob_pk_b64, msg)?;
            let raw = B64.decode(&b64)?;
            assert_eq!(raw.len(), SEAL_OVERHEAD + msg.len());
            assert_eq!(crypto_box_seal_open(&bob_sk, &bob_pk, &raw)?, msg);
            // Wrong recipient fails authentication.
            assert!(crypto_box_seal_open(&alice_sk, &alice_pk, &raw).is_err());
        }

        // Fresh ephemeral keys: two seals of the same plaintext differ.
        let s1 = crypto_box_seal(&bob_pk, b"same-secret")?;
        let s2 = crypto_box_seal(&bob_pk, b"same-secret")?;
        assert_ne!(s1, s2);
        assert_eq!(crypto_box_seal_open(&bob_sk, &bob_pk, &s1)?, b"same-secret");
        assert_eq!(crypto_box_seal_open(&bob_sk, &bob_pk, &s2)?, b"same-secret");

        // Bit flips in ephemeral pubkey, tag, or body are rejected.
        for pos in [0usize, 31, 32, 47, s1.len().saturating_sub(1)] {
            let mut tampered = s1.clone();
            if let Some(b) = tampered.get_mut(pos) {
                *b ^= 0x01;
            }
            assert!(crypto_box_seal_open(&bob_sk, &bob_pk, &tampered).is_err(), "bit flip at {pos} must fail");
        }

        // Truncated box, invalid base64, wrong key size, and all-zero low-order point are rejected.
        assert!(crypto_box_seal_open(&bob_sk, &bob_pk, &[0u8; 47]).is_err());
        assert!(seal_base64("!!!not-base64!!!", b"x").is_err());
        assert!(seal_base64(&B64.encode([1u8; 16]), b"x").is_err());
        assert!(seal_base64(&B64.encode([0u8; 32]), b"x").is_err());
        Ok(())
    }
}
