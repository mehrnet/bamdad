# Country CIDR bypass lists

These lists are used by the unified CIDR-only routing profile. They are
IPv4 + IPv6 aggregated blocks from ipdeny.com (`<cc>-aggregated.zone` and
`ipv6/ipaddresses/blocks/<cc>.zone`), refreshed 2026-12-08.

They are compiled into `bamdad-core` via `include_str!`, so every platform
uses the same route set regardless of the installed core.
