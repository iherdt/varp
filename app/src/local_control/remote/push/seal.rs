//! A message for one phone: AES-256-GCM with the key that phone handed over,
//! a random nonce, and `varp-push-v1` as additional data. What travels is
//! base64 of nonce, ciphertext and tag (`protocol/PUSH.md` in the phone app's
//! repository).

use base64::Engine as _;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::rand::{SecureRandom as _, SystemRandom};

const ALSO: &[u8] = b"varp-push-v1";

/// `None` when the key is not one (32 bytes).
pub(super) fn seal(key: &[u8], plain: &[u8]) -> Option<String> {
    let mut nonce = [0u8; NONCE_LEN];
    SystemRandom::new().fill(&mut nonce).ok()?;
    seal_with(key, nonce, plain)
}

fn seal_with(key: &[u8], nonce: [u8; NONCE_LEN], plain: &[u8]) -> Option<String> {
    let key = LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key).ok()?);
    let mut sealed = plain.to_vec();
    key.seal_in_place_append_tag(
        Nonce::assume_unique_for_key(nonce),
        Aad::from(ALSO),
        &mut sealed,
    )
    .ok()?;
    let mut all = nonce.to_vec();
    all.append(&mut sealed);
    Some(base64::engine::general_purpose::STANDARD.encode(all))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same bytes the phone app opens in its own test
    /// (`protocol/fixtures/push-message.txt`).
    #[test]
    fn a_message_is_sealed_as_the_phone_opens_it() {
        let key: Vec<u8> = (0..32).collect();
        let nonce: [u8; NONCE_LEN] = std::array::from_fn(|i| 100 + i as u8);
        let plain = r#"{"v":1,"id":"fixture","kind":"done","at":1800000000000,"machine":"M","host":"studio","agent":{"id":"claude","name":"Claude Code"},"session":{"id":"s-1","name":"API"},"text":"Done. Both drafts are in the folder.","worked":252}"#;
        assert_eq!(
            seal_with(&key, nonce, plain.as_bytes()).as_deref(),
            Some(
                "ZGVmZ2hpamtsbW5vMzmoREPYerxXBn3S+AMDhTa3dG+pQNEZzr/IasGBwSf6jGLsbnPvJsfCQA/Ncvr/K2uo1xB6bQqXkM++hu/AqDKuliz6aVNq+BvPeTP5RZMAEXAWi+fsobqfQuZBaGw46lOoXAgh2QvXn/zpgGPZhUcJuj2CFdhB1hyz8rXQbeVPs7rbDEExQqYndD/yojXmtP3fNX16pL4T/x8ghTOf2NFhbn7t8MOUDiDV1dZW56H4lOOJddwmp1hlYymk9Gzuq11jysF7VHUqGksFKlaWbTJmtC6lL2PPmX1m9tbXJNkzetuqGhdrikoaDHMBjBuoXg=="
            )
        );
    }

    #[test]
    fn every_message_has_its_own_nonce_and_a_short_key_seals_nothing() {
        let key = [7u8; 32];
        let one = seal(&key, b"a").expect("sealed");
        let other = seal(&key, b"a").expect("sealed");
        assert_ne!(one, other);
        // 12 bytes of nonce, 1 of text, 16 of tag.
        assert_eq!(one.len(), 40);
        assert_eq!(seal(&key[..16], b"a"), None);
    }
}
