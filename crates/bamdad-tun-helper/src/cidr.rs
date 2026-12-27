//! CIDR interval arithmetic for split-tunnel routing.
//!
//! Split tunnels route only the selected prefixes into the TUN device. Bypass
//! prefixes (profile endpoints, LAN, country lists) must stay on the physical
//! interface even when they fall inside a selected route, so the helper
//! subtracts them from the tunnel routes before installing anything.

use std::net::{Ipv4Addr, Ipv6Addr};

const V4_BITS: u8 = 32;
const V6_BITS: u8 = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Prefix {
    v6: bool,
    bits: u128,
    len: u8,
}

impl Prefix {
    fn width(self) -> u8 {
        if self.v6 {
            V6_BITS
        } else {
            V4_BITS
        }
    }

    fn host_mask(width: u8, len: u8) -> u128 {
        if width == V6_BITS {
            if len >= V6_BITS {
                0
            } else {
                u128::MAX >> len
            }
        } else {
            let mask = (1u128 << V4_BITS) - 1;
            if len >= V4_BITS {
                0
            } else {
                mask >> len
            }
        }
    }

    fn range(self) -> (u128, u128) {
        let host = Self::host_mask(self.width(), self.len);
        let start = self.bits & !host;
        (start, start | host)
    }

    fn format(self) -> String {
        let start = self.range().0;
        if self.v6 {
            format!("{}/{}", Ipv6Addr::from(start), self.len)
        } else {
            format!("{}/{}", Ipv4Addr::from(start as u32), self.len)
        }
    }
}

fn parse(value: &str) -> Result<Prefix, String> {
    let text = value.trim();
    let (address, prefix) = match text.split_once('/') {
        Some((address, prefix)) => (
            address,
            Some(
                prefix
                    .parse::<u8>()
                    .map_err(|_| format!("invalid prefix length in '{text}'"))?,
            ),
        ),
        None => (text, None),
    };
    let ip = address
        .parse::<std::net::IpAddr>()
        .map_err(|_| format!("invalid CIDR '{text}'"))?;
    let prefix = match ip {
        std::net::IpAddr::V4(_) => {
            let len = prefix.unwrap_or(V4_BITS);
            if len > V4_BITS {
                return Err(format!("invalid IPv4 prefix length in '{text}'"));
            }
            len
        }
        std::net::IpAddr::V6(_) => {
            let len = prefix.unwrap_or(V6_BITS);
            if len > V6_BITS {
                return Err(format!("invalid IPv6 prefix length in '{text}'"));
            }
            len
        }
    };
    let (v6, bits) = match ip {
        std::net::IpAddr::V4(address) => (false, u32::from(address) as u128),
        std::net::IpAddr::V6(address) => (true, u128::from(address)),
    };
    Ok(Prefix {
        v6,
        bits,
        len: prefix,
    })
}

/// Canonical normalized key for a CIDR or bare host address, used to compare
/// route prefixes without depending on formatting or host bits.
pub fn prefix_key(value: &str) -> Option<String> {
    parse(value).ok().map(|prefix| prefix.format())
}

fn merge_intervals(mut intervals: Vec<(u128, u128)>) -> Vec<(u128, u128)> {
    intervals.sort_unstable();
    let mut merged: Vec<(u128, u128)> = Vec::new();
    for (start, end) in intervals {
        if let Some((_, last_end)) = merged.last_mut() {
            if start <= last_end.saturating_add(1) {
                if end > *last_end {
                    *last_end = end;
                }
                continue;
            }
        }
        merged.push((start, end));
    }
    merged
}

fn subtract_interval(start: u128, end: u128, removed: &[(u128, u128)]) -> Vec<(u128, u128)> {
    let mut out = Vec::new();
    let mut cursor = Some(start);
    for &(remove_start, remove_end) in removed {
        let Some(current) = cursor else {
            break;
        };
        if remove_end < current {
            continue;
        }
        if remove_start > end {
            break;
        }
        if remove_start > current {
            out.push((current, remove_start - 1));
        }
        if remove_end >= end {
            cursor = None;
            break;
        }
        if remove_end >= current {
            cursor = Some(remove_end + 1);
        }
    }
    if let Some(current) = cursor {
        if current <= end {
            out.push((current, end));
        }
    }
    out
}

fn interval_to_prefixes(v6: bool, start: u128, end: u128) -> Vec<Prefix> {
    let width = if v6 { V6_BITS } else { V4_BITS };
    let family_mask = if v6 {
        u128::MAX
    } else {
        (1u128 << V4_BITS) - 1
    };
    let mut out = Vec::new();
    let mut current = start;
    loop {
        let max_exponent = if current == 0 {
            width
        } else {
            current.trailing_zeros().min(u32::from(width)) as u8
        };
        let mut len = width - max_exponent.min(width);
        loop {
            let host = Prefix::host_mask(width, len);
            let block_end = (current & !host) | host;
            let block_end = block_end & family_mask;
            if block_end <= end {
                out.push(Prefix {
                    v6,
                    bits: current,
                    len,
                });
                if block_end == end {
                    return out;
                }
                current = block_end + 1;
                break;
            }
            if len >= width {
                return out;
            }
            len += 1;
        }
    }
}

/// Returns `routes` minus every prefix in `bypass`.
///
/// Every output prefix belongs to the requested family, none overlaps a
/// bypass entry, and the union of the result plus the bypass entries equals
/// the union of the input routes. Input strings that are already valid CIDRs
/// are returned canonically.
pub fn subtract_routes(routes: &[String], bypass: &[String]) -> Result<Vec<String>, String> {
    let parsed_bypass: Vec<Prefix> = bypass
        .iter()
        .filter(|value| !value.trim().is_empty())
        .map(|value| parse(value))
        .collect::<Result<_, _>>()?;

    let mut out = Vec::new();
    for route in routes {
        let key = route.trim();
        if key.is_empty() {
            continue;
        }
        let prefix = parse(key)?;
        let (start, end) = prefix.range();
        let removed: Vec<(u128, u128)> = parsed_bypass
            .iter()
            .filter(|entry| entry.v6 == prefix.v6)
            .map(|entry| entry.range())
            .collect();
        let removed = merge_intervals(removed);
        let remaining = subtract_interval(start, end, &removed);
        for (piece_start, piece_end) in remaining {
            for piece in interval_to_prefixes(prefix.v6, piece_start, piece_end) {
                let text = piece.format();
                if !out.contains(&text) {
                    out.push(text);
                }
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::{prefix_key, subtract_routes};

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn empty_bypass_preserves_routes() {
        assert_eq!(
            subtract_routes(&strings(&["198.51.100.0/24"]), &[]).unwrap(),
            strings(&["198.51.100.0/24"])
        );
    }

    #[test]
    fn subtracts_host_from_split_route() {
        let result = subtract_routes(
            &strings(&["198.51.100.0/24"]),
            &strings(&["198.51.100.9/32"]),
        )
        .unwrap();
        assert!(!result.contains(&"198.51.100.0/24".to_string()));
        assert!(!result.iter().any(|route| route == "198.51.100.9/32"));
        assert!(result.iter().any(|route| route == "198.51.100.0/29"));
        assert!(result.iter().any(|route| route == "198.51.100.8/32"));
        assert!(result.iter().any(|route| route == "198.51.100.10/31"));
    }

    #[test]
    fn bypass_outside_route_keeps_route() {
        assert_eq!(
            subtract_routes(
                &strings(&["198.51.100.0/24"]),
                &strings(&["203.0.113.9/32"])
            )
            .unwrap(),
            strings(&["198.51.100.0/24"])
        );
    }

    #[test]
    fn bypass_covering_route_removes_it() {
        assert!(subtract_routes(
            &strings(&["198.51.100.0/24"]),
            &strings(&["198.51.100.0/16"])
        )
        .unwrap()
        .is_empty());
    }

    #[test]
    fn subtracts_ipv6_host_from_split_route() {
        assert_eq!(
            subtract_routes(
                &strings(&["2001:db8::/126"]),
                &strings(&["2001:db8::1/128"])
            )
            .unwrap(),
            strings(&["2001:db8::/128", "2001:db8::2/127"])
        );
    }

    #[test]
    fn families_do_not_cross_subtract() {
        assert_eq!(
            subtract_routes(
                &strings(&["198.51.100.0/24"]),
                &strings(&["2001:db8::1/128"])
            )
            .unwrap(),
            strings(&["198.51.100.0/24"])
        );
        assert_eq!(
            subtract_routes(&strings(&["2001:db8::/32"]), &strings(&["198.51.100.9/32"])).unwrap(),
            strings(&["2001:db8::/32"])
        );
    }

    #[test]
    fn prefix_key_normalizes_hosts_and_networks() {
        assert_eq!(prefix_key("192.0.2.1/24").as_deref(), Some("192.0.2.0/24"));
        assert_eq!(prefix_key("192.0.2.1").as_deref(), Some("192.0.2.1/32"));
        assert_eq!(
            prefix_key("2001:db8::1/32").as_deref(),
            Some("2001:db8::/32")
        );
        assert_eq!(
            prefix_key("2001:db8::1").as_deref(),
            Some("2001:db8::1/128")
        );
        assert!(prefix_key("blackhole").is_none());
    }

    #[test]
    fn rejects_invalid_cidr() {
        assert!(subtract_routes(&strings(&["not-a-cidr"]), &[]).is_err());
        assert!(subtract_routes(
            &strings(&["198.51.100.0/24"]),
            &strings(&["198.51.100.0/33"])
        )
        .is_err());
    }
}
