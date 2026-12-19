//! The client's address, for the limits counted per address (sign-in, and
//! device-enrollment failures).
//!
//! Without trusted proxies it is the TCP peer. With them
//! (`API_TRUSTED_PROXIES`: addresses or CIDR ranges, such as the edge's
//! published ranges and the container network's gateway), `X-Forwarded-For`
//! is read from the right, where each proxy appended the address it received
//! from, and the first address that isn't a trusted proxy is the client.
//! Anything to its left was written by the client and is never believed. An
//! entry that isn't an address stops the walk at the last trusted hop, so a
//! garbled header can only put a request in a proxy's bucket, never in
//! someone else's.
//! Addresses are never logged.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
};

use axum::http::HeaderMap;

/// One trusted address or range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Range {
    network: IpAddr,
    prefix: u8,
}

impl Range {
    fn parse(raw: &str) -> Option<Range> {
        let (address, prefix) = match raw.split_once('/') {
            Some((address, prefix)) => (address, Some(prefix)),
            None => (raw, None),
        };
        let network: IpAddr = address.parse().ok()?;
        let network = network.to_canonical();
        let max = if network.is_ipv4() { 32 } else { 128 };
        let prefix = match prefix {
            Some(prefix) if prefix.bytes().all(|b| b.is_ascii_digit()) => prefix.parse().ok()?,
            Some(_) => return None,
            None => max,
        };
        (prefix <= max).then_some(Range { network, prefix })
    }

    fn contains(self, address: IpAddr) -> bool {
        match (self.network, address.to_canonical()) {
            (IpAddr::V4(network), IpAddr::V4(address)) => {
                let mask = u32::MAX
                    .checked_shl(32 - u32::from(self.prefix))
                    .unwrap_or(0);
                u32::from(network) & mask == u32::from(address) & mask
            }
            (IpAddr::V6(network), IpAddr::V6(address)) => {
                let mask = u128::MAX
                    .checked_shl(128 - u32::from(self.prefix))
                    .unwrap_or(0);
                u128::from(network) & mask == u128::from(address) & mask
            }
            _ => false,
        }
    }
}

/// The proxies allowed to name the client in `X-Forwarded-For`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedProxies(Vec<Range>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidTrustedProxies;

impl fmt::Display for InvalidTrustedProxies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("API_TRUSTED_PROXIES must be IP addresses or CIDR ranges, separated by commas")
    }
}

impl TrustedProxies {
    /// `10.0.0.5, 172.16.0.0/12, 2400:cb00::/32`; host bits of a range are
    /// ignored.
    pub fn parse(raw: &str) -> Result<Self, InvalidTrustedProxies> {
        raw.split(',')
            .map(|entry| Range::parse(entry.trim()).ok_or(InvalidTrustedProxies))
            .collect::<Result<Vec<_>, _>>()
            .map(TrustedProxies)
    }

    fn contains(&self, address: IpAddr) -> bool {
        self.0.iter().any(|range| range.contains(address))
    }
}

/// The client's address, or `None` when the peer is unknown.
pub fn client_address(
    peer: Option<SocketAddr>,
    headers: &HeaderMap,
    trusted: &TrustedProxies,
) -> Option<IpAddr> {
    let mut client = peer?.ip().to_canonical();
    if !trusted.contains(client) {
        return Some(client);
    }
    let mut hops: Vec<&str> = headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .collect();
    while let Some(hop) = hops.pop() {
        let Ok(hop) = hop.trim().parse::<IpAddr>() else {
            break;
        };
        client = hop.to_canonical();
        if !trusted.contains(client) {
            break;
        }
    }
    Some(client)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn peer(s: &str) -> Option<SocketAddr> {
        Some(SocketAddr::new(ip(s), 4000))
    }

    fn forwarded(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append("x-forwarded-for", value.parse().unwrap());
        }
        headers
    }

    fn trusted(raw: &str) -> TrustedProxies {
        TrustedProxies::parse(raw).unwrap()
    }

    #[test]
    fn with_no_trusted_proxy_the_header_is_ignored() {
        let headers = forwarded(&["1.2.3.4, 5.6.7.8"]);
        assert_eq!(
            client_address(peer("10.0.0.5"), &headers, &TrustedProxies::default()),
            Some(ip("10.0.0.5"))
        );
    }

    #[test]
    fn a_peer_that_isnt_trusted_is_the_client() {
        let headers = forwarded(&["1.2.3.4"]);
        assert_eq!(
            client_address(peer("10.0.0.5"), &headers, &trusted("10.9.9.9")),
            Some(ip("10.0.0.5"))
        );
    }

    #[test]
    fn behind_one_trusted_proxy_the_client_is_the_address_it_added() {
        let headers = forwarded(&["1.2.3.4, 5.6.7.8"]);
        assert_eq!(
            client_address(peer("10.0.0.5"), &headers, &trusted("10.0.0.5")),
            Some(ip("5.6.7.8"))
        );
    }

    #[test]
    fn behind_an_edge_and_a_gateway_the_client_is_the_first_untrusted_address() {
        // The client 203.0.113.7 reaches an edge at 173.245.48.5, which
        // reaches the API through the container gateway 172.18.0.1.
        let proxies = trusted("172.16.0.0/12, 173.245.48.0/20");
        let headers = forwarded(&["203.0.113.7, 173.245.48.5"]);
        assert_eq!(
            client_address(peer("172.18.0.1"), &headers, &proxies),
            Some(ip("203.0.113.7"))
        );
        // Split across two headers, the same.
        let headers = forwarded(&["203.0.113.7", "173.245.48.5"]);
        assert_eq!(
            client_address(peer("172.18.0.1"), &headers, &proxies),
            Some(ip("203.0.113.7"))
        );
    }

    #[test]
    fn what_a_client_writes_to_the_left_is_never_believed() {
        let proxies = trusted("172.16.0.0/12, 173.245.48.0/20");
        let headers = forwarded(&["1.1.1.1, 203.0.113.7, 173.245.48.5"]);
        assert_eq!(
            client_address(peer("172.18.0.1"), &headers, &proxies),
            Some(ip("203.0.113.7"))
        );
        // Even naming a trusted range: the walk stops at 203.0.113.7.
        let headers = forwarded(&["173.245.48.9, 203.0.113.7, 173.245.48.5"]);
        assert_eq!(
            client_address(peer("172.18.0.1"), &headers, &proxies),
            Some(ip("203.0.113.7"))
        );
    }

    #[test]
    fn a_garbled_entry_stops_at_the_last_trusted_hop() {
        let proxies = trusted("172.16.0.0/12, 173.245.48.0/20");
        let headers = forwarded(&["203.0.113.7, unknown, 173.245.48.5"]);
        assert_eq!(
            client_address(peer("172.18.0.1"), &headers, &proxies),
            Some(ip("173.245.48.5"))
        );
    }

    #[test]
    fn when_every_hop_is_trusted_the_leftmost_is_used() {
        let proxies = trusted("172.16.0.0/12, 173.245.48.0/20");
        let headers = forwarded(&["173.245.48.9, 173.245.48.5"]);
        assert_eq!(
            client_address(peer("172.18.0.1"), &headers, &proxies),
            Some(ip("173.245.48.9"))
        );
        assert_eq!(
            client_address(peer("172.18.0.1"), &HeaderMap::new(), &proxies),
            Some(ip("172.18.0.1")),
            "no header: the peer"
        );
    }

    #[test]
    fn ipv6_ranges_and_mapped_ipv4_peers_match() {
        let proxies = trusted("2400:cb00::/32, 10.0.0.5");
        let headers = forwarded(&["2001:db8::1, 2400:cb00:1::7"]);
        assert_eq!(
            client_address(peer("::ffff:10.0.0.5"), &headers, &proxies),
            Some(ip("2001:db8::1"))
        );
    }

    #[test]
    fn an_unknown_peer_has_no_address() {
        assert_eq!(
            client_address(None, &forwarded(&["1.2.3.4"]), &trusted("10.0.0.5")),
            None
        );
    }

    #[test]
    fn the_list_takes_addresses_and_ranges_and_refuses_anything_else() {
        let proxies = trusted(" 10.0.0.5 ,172.16.0.0/12,2400:cb00::/32");
        assert!(proxies.contains(ip("10.0.0.5")));
        assert!(!proxies.contains(ip("10.0.0.6")));
        assert!(proxies.contains(ip("172.31.255.255")));
        assert!(!proxies.contains(ip("172.32.0.0")));
        assert!(proxies.contains(ip("2400:cb00:ffff::1")));
        assert!(!proxies.contains(ip("2400:cb01::1")));
        assert!(
            trusted("10.1.2.3/8").contains(ip("10.200.0.1")),
            "host bits ignored"
        );
        for bad in [
            "",
            "10.0.0.5,",
            "nope",
            "10.0.0.0/33",
            "::/129",
            "10.0.0.0/",
            "10.0.0.0/x",
        ] {
            assert_eq!(
                TrustedProxies::parse(bad),
                Err(InvalidTrustedProxies),
                "{bad:?}"
            );
        }
    }
}
