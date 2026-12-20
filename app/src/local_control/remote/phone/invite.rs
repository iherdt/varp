//! The pairing code a Mac shows (protocol/PAIRING.md in the phone app's
//! repository): what the phone needs to reach this Mac, the pin of its host
//! key, and a one-time secret.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::digest::{SHA256, digest};

pub const PREFIX: &str = "VARP:1/";
/// How long a code can be used.
pub const LIFETIME: Duration = Duration::from_secs(3 * 60);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Invite {
    pub mac_id: [u8; 32],
    pub token: [u8; 16],
    pub port: u16,
    pub expires: SystemTime,
    pub name: String,
    pub addresses: Vec<String>,
}

impl Invite {
    /// The text form: what the QR code holds, and what is copied.
    pub fn text(&self) -> String {
        let mut bytes = vec![1u8];
        bytes.extend_from_slice(&self.mac_id);
        bytes.extend_from_slice(&self.token);
        bytes.extend_from_slice(&self.port.to_be_bytes());
        let seconds = self
            .expires
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
            .min(u64::from(u32::MAX)) as u32;
        bytes.extend_from_slice(&seconds.to_be_bytes());
        push_string(&mut bytes, &self.name, 64);
        let addresses: Vec<_> = self.addresses.iter().take(8).collect();
        bytes.push(addresses.len() as u8);
        for address in addresses {
            push_string(&mut bytes, address, 255);
        }
        format!("{PREFIX}{}", base32(&bytes))
    }

    pub fn is_expired(&self, now: SystemTime) -> bool {
        now >= self.expires
    }
}

/// Length first, cut on a character boundary at `max` bytes.
fn push_string(bytes: &mut Vec<u8>, value: &str, max: usize) {
    let mut end = value.len().min(max);
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    bytes.push(end as u8);
    bytes.extend_from_slice(&value.as_bytes()[..end]);
}

/// RFC 4648 base32, upper case, no padding.
pub fn base32(data: &[u8]) -> String {
    const ALPHABET: &[u8; 32] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    let mut out = String::with_capacity(data.len() * 8 / 5 + 1);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for &byte in data {
        buffer = (buffer << 8) | u32::from(byte);
        bits += 8;
        while bits >= 5 {
            out.push(ALPHABET[((buffer >> (bits - 5)) & 31) as usize] as char);
            bits -= 5;
        }
    }
    if bits > 0 {
        out.push(ALPHABET[((buffer << (5 - bits)) & 31) as usize] as char);
    }
    out
}

/// SHA-256 of a host key's public blob: the Mac ID that pins it.
pub fn mac_id(host_key_blob: &[u8]) -> [u8; 32] {
    let mut id = [0u8; 32];
    id.copy_from_slice(digest(&SHA256, host_key_blob).as_ref());
    id
}

/// The six digits both screens show ("102 954").
pub fn code(host_key_blob: &[u8], phone_key_blob: &[u8], token: &[u8]) -> String {
    let mut input = b"varp-pair-v1".to_vec();
    input.extend_from_slice(host_key_blob);
    input.extend_from_slice(phone_key_blob);
    input.extend_from_slice(token);
    let hash = digest(&SHA256, &input);
    let value = u32::from_be_bytes(hash.as_ref()[..4].try_into().expect("four bytes")) % 1_000_000;
    let digits = format!("{value:06}");
    format!("{} {}", &digits[..3], &digits[3..])
}

/// A code short enough to type: six random digits, shown next to the QR code
/// while pairing is open.
pub fn new_typed_code() -> Option<String> {
    let mut bytes = [0u8; 4];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).ok()?;
    Some(format!("{:06}", u32::from_be_bytes(bytes) % 1_000_000))
}

/// The secret that stands in for a code's in the six matching digits when
/// the phone typed the short code: both sides derive it from what was typed.
pub fn typed_token(digits: &str) -> [u8; 16] {
    let mut input = b"varp-pair-typed-v1".to_vec();
    input.extend_from_slice(digits.as_bytes());
    let mut token = [0u8; 16];
    token.copy_from_slice(&digest(&SHA256, &input).as_ref()[..16]);
    token
}

/// `pair-code <six digits> <name as base64url>`: a phone where the person
/// typed the short code → the digits and the phone's name.
pub fn parse_code_command(command: &str) -> Option<(String, String)> {
    let mut parts = command.split(' ');
    if parts.next()? != "pair-code" {
        return None;
    }
    let digits = parts.next()?;
    let name = parts.next().unwrap_or("");
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) || parts.next().is_some() {
        return None;
    }
    Some((digits.to_owned(), phone_name(name)))
}

/// `pair <token as hex> <name as base64url>` → the token and the phone's name.
pub fn parse_pair_command(command: &str) -> Option<([u8; 16], String)> {
    let mut parts = command.split(' ');
    if parts.next()? != "pair" {
        return None;
    }
    let hex = parts.next()?;
    let name = parts.next().unwrap_or("");
    if hex.len() != 32 || parts.next().is_some() {
        return None;
    }
    let mut token = [0u8; 16];
    for (index, byte) in token.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some((token, phone_name(name)))
}

/// The secret that stands in for a code's in the six digits when a phone
/// found the Mac on the network instead of scanning its code.
pub const NEARBY: [u8; 16] = [0; 16];

/// `pair-nearby <name as base64url>`: a phone that found this Mac on the
/// network asks to pair → the phone's name.
pub fn parse_nearby_command(command: &str) -> Option<String> {
    let mut parts = command.split(' ');
    if parts.next()? != "pair-nearby" {
        return None;
    }
    let name = parts.next().unwrap_or("");
    if parts.next().is_some() {
        return None;
    }
    Some(phone_name(name))
}

fn phone_name(encoded: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|name| name.chars().filter(|c| !c.is_control()).take(64).collect::<String>())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Phone".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_typed_code_is_six_digits_and_a_name() {
        assert_eq!(
            parse_code_command("pair-code 482913 aVBob25l"),
            Some(("482913".to_owned(), "iPhone".to_owned()))
        );
        assert_eq!(parse_code_command("pair-code 48291 aVBob25l"), None);
        assert_eq!(parse_code_command("pair-code 48291x aVBob25l"), None);
        assert_eq!(parse_code_command("pair 482913 aVBob25l"), None);
        assert_ne!(typed_token("482913"), typed_token("482914"));
        let code = new_typed_code().expect("randomness");
        assert!(code.len() == 6 && code.bytes().all(|b| b.is_ascii_digit()));
    }

    fn invite() -> Invite {
        Invite {
            mac_id: std::array::from_fn(|i| i as u8),
            token: std::array::from_fn(|i| 200 + (i % 50) as u8),
            port: 8278,
            expires: UNIX_EPOCH + Duration::from_secs(1_800_000_000),
            name: "Studio".to_owned(),
            addresses: vec!["192.168.4.20".into(), "100.80.1.2".into(), "studio.local".into()],
        }
    }

    #[test]
    fn the_text_is_the_one_the_phone_reads() {
        // The same invite as the phone's PairingTests: both sides must agree byte for byte.
        assert_eq!(invite().text(), EXPECTED_TEXT);
        assert!(EXPECTED_TEXT.chars().all(|c| "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:".contains(c)));
    }

    #[test]
    fn the_code_matches_the_phone() {
        assert_eq!(code(b"host", b"phone", &[7u8; 16]), "102 954");
    }

    #[test]
    fn the_pair_command() {
        let (token, name) = parse_pair_command(
            "pair c8c9cacbcccdcecfd0d1d2d3d4d5d6d7 SWxqYeKAmXMgaVBob25lPw",
        )
        .unwrap();
        assert_eq!(token, invite().token);
        assert_eq!(name, "Ilja\u{2019}s iPhone?");
        assert_eq!(parse_pair_command("pair c8c9 x"), None);
        assert_eq!(parse_pair_command("ls -la"), None);
        assert_eq!(parse_nearby_command("pair-nearby aVBob25l").as_deref(), Some("iPhone"));
        assert_eq!(parse_nearby_command("pair-nearby").as_deref(), Some("Phone"));
        assert_eq!(parse_nearby_command("pair-nearby a b"), None);
        assert_eq!(parse_nearby_command("pair aVBob25l"), None);
        assert_eq!(parse_pair_command("pair c8c9cacbcccdcecfd0d1d2d3d4d5d6d7").unwrap().1, "Phone");
    }

    const EXPECTED_TEXT: &str = "VARP:1/AEAACAQDAQCQMBYIBEFAWDANBYHRAEISCMKBKFQXDAMRUGY4DUPB7SGJZLF4ZTOOZ7INDUWT2TK5NVZAKZVUTUQAAZJXI5LENFXQGDBRHEZC4MJWHAXDILRSGAFDCMBQFY4DALRRFYZAY43UOVSGS3ZONRXWGYLM";
}
