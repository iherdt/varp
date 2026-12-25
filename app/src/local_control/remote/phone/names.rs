//! How this Mac finds the relay by its name (route.rs): the system is asked, as by every other
//! program on it.
//!
//! The resolver iroh has of its own reads the system's name servers itself, and where it finds none
//! that answers it asks public ones: Cloudflare's, Google's and Quad9's. With this one nobody else
//! hears of the name, and names that only a VPN or the own network knows are found too. The phone
//! apps have the same (route/client in their repository).

use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::pin::Pin;
use std::time::Duration;

use iroh::dns::{BoxIter, DnsError, DnsResolver, Resolver, TxtRecordData};

pub(super) fn of_the_system() -> DnsResolver {
    DnsResolver::custom(SystemNames)
}

#[derive(Debug)]
struct SystemNames;

/// What a resolver answers, once it can.
type Answer<T> = Pin<Box<dyn Future<Output = Result<BoxIter<T>, DnsError>> + Send>>;

/// How soon a name that was not found is asked for again.
const AGAIN: Duration = Duration::from_millis(500);

/// The addresses of a name that are of one kind. The system is asked until it knows the name, and
/// iroh waits 3 seconds for that. Without a network the system says no at once, and that is not
/// passed on: after every try that fails iroh pauses twice as long before it tries the relay again,
/// up to half a minute.
fn ask<T: Send + 'static>(host: String, kind: fn(IpAddr) -> Option<T>) -> Answer<T> {
    Box::pin(async move {
        loop {
            // (The port is only there because the question wants one.)
            if let Ok(found) = tokio::net::lookup_host((host.as_str(), 0u16)).await {
                let found: Vec<T> = found.filter_map(|address| kind(address.ip())).collect();
                let found: BoxIter<T> = Box::new(found.into_iter());
                return Ok(found);
            }
            tokio::time::sleep(AGAIN).await;
        }
    })
}

impl Resolver for SystemNames {
    fn lookup_ipv4(&self, host: String) -> Answer<Ipv4Addr> {
        ask(host, |ip| match ip {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
    }

    fn lookup_ipv6(&self, host: String) -> Answer<Ipv6Addr> {
        ask(host, |ip| match ip {
            IpAddr::V6(ip) => Some(ip),
            IpAddr::V4(_) => None,
        })
    }

    /// Only lookup services ask for these, and there are none here.
    fn lookup_txt(&self, _host: String) -> Answer<TxtRecordData> {
        let none: BoxIter<TxtRecordData> = Box::new(std::iter::empty());
        Box::pin(std::future::ready(Ok(none)))
    }

    /// The system keeps the answers, not this.
    fn clear_cache(&self) {}

    fn reset(&self) -> Box<dyn Resolver> {
        Box::new(SystemNames)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use super::*;

    #[tokio::test]
    async fn the_system_is_asked_for_names() {
        let names = of_the_system();
        let soon = Duration::from_secs(5);
        let mut found = names.lookup_ipv4("localhost", soon).await.expect("the system knows localhost");
        assert!(found.any(|ip| ip == Ipv4Addr::LOCALHOST));
        // That there is no address of a kind is an answer, too.
        assert_eq!(names.lookup_ipv6("127.0.0.1", soon).await.expect("an answer").count(), 0);
        // A name nobody can have: the system says no at once, and it is asked for until time is up.
        let (asked, second) = (Instant::now(), Duration::from_secs(1));
        assert!(names.lookup_ipv4("x".repeat(300), second).await.is_err());
        assert!(asked.elapsed() >= second);
    }
}
