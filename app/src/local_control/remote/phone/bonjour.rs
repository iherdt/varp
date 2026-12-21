//! Lets phones on the same network find this Mac: the phone server is
//! announced over Bonjour as `_varp._tcp`, under the Mac's own name, with its
//! name and addresses in the TXT record. Finding the Mac gives a phone
//! nothing but the way to ask; the person still clicks the six digits the
//! phone shows (protocol/PAIRING.md, Pairing with a Mac nearby).

/// The Bonjour service type phones look for.
pub const SERVICE: &str = "_varp._tcp";

/// The TXT record: `v=1`, `name=`, and as many addresses as fit in `a=`.
fn txt_record(name: &str, addresses: &[String]) -> Vec<u8> {
    let mut record = Vec::new();
    let mut push = |entry: String| {
        let bytes = entry.as_bytes();
        let length = bytes.len().min(255);
        record.push(length as u8);
        record.extend_from_slice(&bytes[..length]);
    };
    push("v=1".to_owned());
    let mut name_entry = format!("name={name}");
    while name_entry.len() > 255 {
        name_entry.pop();
    }
    push(name_entry);
    let mut joined = String::new();
    for address in addresses {
        let next = if joined.is_empty() { address.clone() } else { format!("{joined},{address}") };
        if next.len() + 2 > 255 {
            break;
        }
        joined = next;
    }
    push(format!("a={joined}"));
    record
}

#[cfg(target_os = "macos")]
mod dns_sd {
    use std::ffi::{CString, c_char, c_void};

    #[repr(C)]
    pub struct Opaque {
        _private: [u8; 0],
    }
    pub type Ref = *mut Opaque;
    type Reply = extern "C" fn(Ref, u32, i32, *const c_char, *const c_char, *const c_char, *mut c_void);

    // In libSystem.
    unsafe extern "C" {
        fn DNSServiceRegister(
            sd_ref: *mut Ref,
            flags: u32,
            interface_index: u32,
            name: *const c_char,
            regtype: *const c_char,
            domain: *const c_char,
            host: *const c_char,
            port: u16,
            txt_len: u16,
            txt_record: *const c_void,
            callback: Option<Reply>,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceRefDeallocate(sd_ref: Ref);
    }

    /// Takes the registration down.
    pub fn deallocate(reference: Ref) {
        // SAFETY: a reference DNSServiceRegister gave, deallocated once (it is taken out
        // of HELD first).
        unsafe { DNSServiceRefDeallocate(reference) }
    }

    extern "C" fn ignore(_: Ref, _: u32, _: i32, _: *const c_char, _: *const c_char, _: *const c_char, _: *mut c_void) {}

    /// The registration lasts as long as the returned reference is open: until
    /// Remote Control is turned off, or the app quits (mDNSResponder takes it down then).
    pub fn register(port: u16, txt: &[u8]) -> Result<Ref, i32> {
        let regtype = CString::new(super::SERVICE).expect("no NUL");
        let mut reference: Ref = std::ptr::null_mut();
        // No name: Bonjour uses the Mac's computer name and settles clashes.
        let error = unsafe {
            DNSServiceRegister(
                &mut reference,
                0,
                0,
                std::ptr::null(),
                regtype.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                port.to_be(),
                txt.len().min(u16::MAX as usize) as u16,
                txt.as_ptr().cast(),
                Some(ignore),
                std::ptr::null_mut(),
            )
        };
        if error == 0 { Ok(reference) } else { Err(error) }
    }
}

#[cfg(target_os = "macos")]
struct Held(dns_sd::Ref);
// Only kept and deallocated, never used across threads otherwise.
#[cfg(target_os = "macos")]
unsafe impl Send for Held {}
#[cfg(target_os = "macos")]
static HELD: std::sync::Mutex<Option<Held>> = std::sync::Mutex::new(None);

/// Stops announcing the phone server (Remote Control was turned off).
pub fn withdraw() {
    #[cfg(target_os = "macos")]
    {
        let held = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).take();
        if let Some(Held(reference)) = held {
            dns_sd::deallocate(reference);
            log::info!("phone server no longer announced on the network");
        }
    }
}

/// Announces the phone server; while it is announced, later calls do nothing.
pub fn announce(port: u16, name: &str, addresses: &[String]) {
    #[cfg(target_os = "macos")]
    {
        let mut held = HELD.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if held.is_some() {
            return;
        }
        match dns_sd::register(port, &txt_record(name, addresses)) {
            Ok(reference) => {
                log::info!("phone server announced on the network as {SERVICE}");
                *held = Some(Held(reference));
            }
            Err(error) => log::warn!("phone server not announced on the network: error {error}"),
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (port, name, addresses);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_record_holds_the_name_and_the_addresses_that_fit() {
        let addresses: Vec<String> = (0..40).map(|i| format!("192.168.100.{i}")).collect();
        let record = txt_record("Studio", &addresses);
        let mut entries = Vec::new();
        let mut rest = &record[..];
        while let Some((&length, tail)) = rest.split_first() {
            entries.push(String::from_utf8(tail[..length as usize].to_vec()).unwrap());
            rest = &tail[length as usize..];
        }
        assert_eq!(entries[0], "v=1");
        assert_eq!(entries[1], "name=Studio");
        assert!(entries[2].starts_with("a=192.168.100.0,192.168.100.1,"));
        assert!(entries[2].len() <= 255);
        assert!(!entries[2].ends_with(','));
    }
}
