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
    /// Where this Mac is reached by its key, without a VPN (route.rs), while that is on. A
    /// phone from before it reads the code up to the addresses and leaves this out.
    pub route: Option<Route>,
}

/// A Mac on the way by key: its id there, and its relay.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    pub id: [u8; 32],
    pub relay: String,
}

impl Route {
    /// The text form phones keep: `ID@RELAY`.
    pub fn ticket(&self) -> String {
        format!("{}@{}", hex(&self.id), self.relay)
    }

    pub fn from_ticket(ticket: &str) -> Option<Self> {
        let (id, relay) = ticket.split_once('@')?;
        Some(Self {
            id: unhex::<32>(id)?,
            relay: relay.to_owned(),
        })
    }
}

/// What a phone that scanned the code shows the route service to be let onto the relay
/// while it is paired (protocol/ROUTE.md): made from the code's secret, so only a phone
/// with the code knows it, and it says nothing about the secret.
pub fn route_pass(token: &[u8; 16]) -> String {
    let mut input = b"varp-route pass v1\n".to_vec();
    input.extend_from_slice(token);
    hex(digest(&SHA256, &input).as_ref())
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
        if let Some(route) = &self.route {
            bytes.push(1);
            bytes.extend_from_slice(&route.id);
            push_string(&mut bytes, &route.relay, 255);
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

/// What a phone that found the Mac itself sends first: SHA-256 over its key and a random
/// value it keeps to itself until the Mac has said its own. A machine in between that
/// passes the request on has to say its value before it knows the phone's, so it cannot
/// pick one that makes the two screens show the same digits.
pub fn commitment(phone_key_blob: &[u8], phone_nonce: &[u8; NONCE]) -> [u8; 32] {
    let mut input = b"varp-pair-commit-v2".to_vec();
    measured(&mut input, phone_key_blob);
    input.extend_from_slice(phone_nonce);
    let mut commitment = [0u8; 32];
    commitment.copy_from_slice(digest(&SHA256, &input).as_ref());
    commitment
}

/// The six digits both screens show when the phone found the Mac itself, by its name on the
/// network or with the typed code: from both keys and a random value of each side, the
/// phone's promised with `commitment` before the Mac said its own.
pub fn matched_code(
    host_key_blob: &[u8],
    phone_key_blob: &[u8],
    phone_nonce: &[u8; NONCE],
    mac_nonce: &[u8; NONCE],
) -> String {
    let mut input = b"varp-pair-v2".to_vec();
    measured(&mut input, host_key_blob);
    measured(&mut input, phone_key_blob);
    input.extend_from_slice(phone_nonce);
    input.extend_from_slice(mac_nonce);
    let hash = digest(&SHA256, &input);
    let value = u32::from_be_bytes(hash.as_ref()[..4].try_into().expect("four bytes")) % 1_000_000;
    let digits = format!("{value:06}");
    format!("{} {}", &digits[..3], &digits[3..])
}

/// How long each side's random value is.
pub const NONCE: usize = 16;

/// A part with its length in front, so that no two sets of parts read the same.
fn measured(input: &mut Vec<u8>, part: &[u8]) {
    input.extend_from_slice(&(part.len() as u32).to_be_bytes());
    input.extend_from_slice(part);
}

/// Bytes from hex of exactly that length; `None` for anything else.
pub fn unhex<const N: usize>(hex: &str) -> Option<[u8; N]> {
    if hex.len() != N * 2 || !hex.is_ascii() {
        return None;
    }
    let mut bytes = [0u8; N];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(index * 2..index * 2 + 2)?, 16).ok()?;
    }
    Some(bytes)
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// A code short enough to type: six random digits, shown next to the QR code
/// while pairing is open.
pub fn new_typed_code() -> Option<String> {
    let mut bytes = [0u8; 4];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut bytes).ok()?;
    Some(format!("{:06}", u32::from_be_bytes(bytes) % 1_000_000))
}

/// `pair-code <six digits> <name as base64url> <commitment as hex>`: a phone where the
/// person typed the short code → the digits, the phone's name and what it promises
/// (`commitment`). Without the last part it is a phone from before the promise.
pub fn parse_code_command(command: &str) -> Option<(String, String, Option<[u8; 32]>)> {
    let mut parts = command.split(' ');
    if parts.next()? != "pair-code" {
        return None;
    }
    let digits = parts.next()?;
    let name = parts.next().unwrap_or("");
    let promised = match parts.next() {
        Some(hex) => Some(unhex(hex)?),
        None => None,
    };
    if digits.len() != 6 || !digits.bytes().all(|b| b.is_ascii_digit()) || parts.next().is_some() {
        return None;
    }
    Some((digits.to_owned(), phone_name(name), promised))
}

/// `pair <token as hex> <name as base64url>` → the token and the phone's name.
pub fn parse_pair_command(command: &str) -> Option<([u8; 16], String)> {
    let mut parts = command.split(' ');
    if parts.next()? != "pair" {
        return None;
    }
    let hex = parts.next()?;
    let name = parts.next().unwrap_or("");
    if parts.next().is_some() {
        return None;
    }
    let token = unhex(hex)?;
    Some((token, phone_name(name)))
}

/// `pair-nearby <name as base64url> <commitment as hex>`: a phone that found this Mac on
/// the network asks to pair → the phone's name and what it promises (`commitment`).
/// Without the last part it is a phone from before the promise.
pub fn parse_nearby_command(command: &str) -> Option<(String, Option<[u8; 32]>)> {
    let mut parts = command.split(' ');
    if parts.next()? != "pair-nearby" {
        return None;
    }
    let name = parts.next().unwrap_or("");
    let promised = match parts.next() {
        Some(hex) => Some(unhex(hex)?),
        None => None,
    };
    if parts.next().is_some() {
        return None;
    }
    Some((phone_name(name), promised))
}

fn phone_name(encoded: &str) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .map(|name| {
            name.chars()
                .filter(|c| !c.is_control())
                .take(64)
                .collect::<String>()
        })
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
            Some(("482913".to_owned(), "iPhone".to_owned(), None))
        );
        let promised = "ab".repeat(32);
        assert_eq!(
            parse_code_command(&format!("pair-code 482913 aVBob25l {promised}")),
            Some(("482913".to_owned(), "iPhone".to_owned(), Some([0xab; 32])))
        );
        assert_eq!(parse_code_command("pair-code 482913 aVBob25l abab"), None);
        assert_eq!(
            parse_code_command(&format!("pair-code 482913 aVBob25l {promised} x")),
            None
        );
        assert_eq!(parse_code_command("pair-code 48291 aVBob25l"), None);
        assert_eq!(parse_code_command("pair-code 48291x aVBob25l"), None);
        assert_eq!(parse_code_command("pair 482913 aVBob25l"), None);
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
            addresses: vec![
                "192.168.4.20".into(),
                "100.80.1.2".into(),
                "studio.local".into(),
            ],
            route: None,
        }
    }

    /// A phone from before the way by key reads the code up to the addresses: what comes
    /// before stays as it was. And the pass is the one the phone makes (its PairingTests).
    #[test]
    fn the_way_by_key_comes_after_what_an_older_phone_reads() {
        let route = Route {
            id: [7u8; 32],
            relay: "https://relay.example/".to_owned(),
        };
        let mut with = invite();
        with.route = Some(route.clone());
        let (plain, longer) = (invite().text(), with.text());
        assert!(longer.len() > plain.len());
        assert!(longer.starts_with(&plain[..plain.len() - 8]));
        assert_eq!(Route::from_ticket(&route.ticket()), Some(route.clone()));
        assert_eq!(
            route.ticket(),
            format!("{}@https://relay.example/", "07".repeat(32))
        );
        assert_eq!(
            route_pass(&[7u8; 16]),
            "03a31940fe0111530c54f78b9a3cd564ff42dc8e79ad11752be39565d0b9849d"
        );
        // The same as the phone's PairingTests: both sides must agree byte for byte.
        assert_eq!(longer, EXPECTED_TEXT_BY_KEY);
        assert_eq!(route_pass(&with.token), "65ff54fa1cc7567e56b4cb825ac9d9ee762dc7e52f8d9613c5fe298a4ca11879");
    }

    #[test]
    fn the_text_is_the_one_the_phone_reads() {
        // The same invite as the phone's PairingTests: both sides must agree byte for byte.
        assert_eq!(invite().text(), EXPECTED_TEXT);
        assert!(
            EXPECTED_TEXT
                .chars()
                .all(|c| "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ $%*+-./:".contains(c))
        );
    }

    #[test]
    fn the_code_matches_the_phone() {
        assert_eq!(code(b"host", b"phone", &[7u8; 16]), "102 954");
    }

    /// The same values as the phone's PairingTests: both sides must agree digit for digit.
    #[test]
    fn the_matched_code_and_the_promise_match_the_phone() {
        assert_eq!(
            matched_code(b"host", b"phone", &[7u8; 16], &[9u8; 16]),
            "738 510"
        );
        assert_eq!(
            hex(&commitment(b"phone", &[7u8; 16])),
            "d84b9d8b15a936b09a48c39b962c3e1ab0e608d007160a3f8ab12570bf235244"
        );
        // Another value of either side, or another key, gives other digits.
        assert_ne!(
            matched_code(b"host", b"phone", &[7u8; 16], &[8u8; 16]),
            matched_code(b"host", b"phone", &[7u8; 16], &[9u8; 16])
        );
        assert_ne!(
            commitment(b"phone", &[7u8; 16]),
            commitment(b"phonf", &[7u8; 16])
        );
        // Where one key ends and the next begins is part of what is hashed.
        assert_ne!(
            matched_code(b"ho", b"stphone", &[7u8; 16], &[9u8; 16]),
            matched_code(b"host", b"phone", &[7u8; 16], &[9u8; 16])
        );
        assert_eq!(unhex::<2>("0aff"), Some([10, 255]));
        assert_eq!(unhex::<2>("0af"), None);
        assert_eq!(unhex::<2>("0afg"), None);
        assert_eq!(unhex::<2>("0aff00"), None);
    }

    #[test]
    fn the_pair_command() {
        let (token, name) =
            parse_pair_command("pair c8c9cacbcccdcecfd0d1d2d3d4d5d6d7 SWxqYeKAmXMgaVBob25lPw")
                .unwrap();
        assert_eq!(token, invite().token);
        assert_eq!(name, "Ilja\u{2019}s iPhone?");
        assert_eq!(parse_pair_command("pair c8c9 x"), None);
        assert_eq!(parse_pair_command("ls -la"), None);
        assert_eq!(
            parse_nearby_command("pair-nearby aVBob25l"),
            Some(("iPhone".to_owned(), None))
        );
        assert_eq!(
            parse_nearby_command("pair-nearby"),
            Some(("Phone".to_owned(), None))
        );
        let promised = "cd".repeat(32);
        assert_eq!(
            parse_nearby_command(&format!("pair-nearby aVBob25l {promised}")),
            Some(("iPhone".to_owned(), Some([0xcd; 32])))
        );
        assert_eq!(parse_nearby_command("pair-nearby a b"), None);
        assert_eq!(
            parse_nearby_command(&format!("pair-nearby a {promised} b")),
            None
        );
        assert_eq!(parse_nearby_command("pair aVBob25l"), None);
        assert_eq!(
            parse_pair_command("pair c8c9cacbcccdcecfd0d1d2d3d4d5d6d7")
                .unwrap()
                .1,
            "Phone"
        );
    }

    const EXPECTED_TEXT_BY_KEY: &str = "VARP:1/AEAACAQDAQCQMBYIBEFAWDANBYHRAEISCMKBKFQXDAMRUGY4DUPB7SGJZLF4ZTOOZ7INDUWT2TK5NVZAKZVUTUQAAZJXI5LENFXQGDBRHEZC4MJWHAXDILRSGAFDCMBQFY4DALRRFYZAY43UOVSGS3ZONRXWGYLMAEDQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOBYHA4DQOFTIOR2HA4Z2F4XXEZLMMF4S4ZLYMFWXA3DFF4";
    const EXPECTED_TEXT: &str = "VARP:1/AEAACAQDAQCQMBYIBEFAWDANBYHRAEISCMKBKFQXDAMRUGY4DUPB7SGJZLF4ZTOOZ7INDUWT2TK5NVZAKZVUTUQAAZJXI5LENFXQGDBRHEZC4MJWHAXDILRSGAFDCMBQFY4DALRRFYZAY43UOVSGS3ZONRXWGYLM";
}
