use bytes::Bytes;
use futures_util::StreamExt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

use crate::upstream::ProxyError;

/// IPv4 embedded in the well-known NAT64 prefix `64:ff9b::/96` (RFC 6052).
fn nat64_well_known_ipv4(v6: Ipv6Addr) -> Option<Ipv4Addr> {
    let o = v6.octets();
    let well_known = o[0] == 0x00
        && o[1] == 0x64
        && o[2] == 0xff
        && o[3] == 0x9b
        && o[4..12].iter().all(|b| *b == 0);
    if well_known {
        Some(Ipv4Addr::new(o[12], o[13], o[14], o[15]))
    } else {
        None
    }
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4() {
                return IpAddr::V4(v4);
            }
            if let Some(v4) = nat64_well_known_ipv4(v6) {
                return IpAddr::V4(v4);
            }
            IpAddr::V6(v6)
        }
        other => other,
    }
}

/// Carrier-grade NAT, `100.64.0.0/10` (RFC 6598).
fn is_cgnat(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    o[0] == 100 && (64..128).contains(&o[1])
}

pub(super) fn is_blocked_ip(ip: IpAddr) -> bool {
    match canonical_ip(ip) {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_private()
                || is_cgnat(v4)
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_unspecified()
                || v4.is_multicast()
        }
        IpAddr::V6(v6) => {
            v6.is_loopback()
                || v6.is_unique_local()
                || v6.is_unicast_link_local()
                || v6.is_unspecified()
                || v6.is_multicast()
        }
    }
}

/// DNS resolver that never returns a blocked address. reqwest connects to
/// these results, so a later lookup cannot rebind onto a private IP.
pub(super) struct PrivateIpBlockingResolver;

impl reqwest::dns::Resolve for PrivateIpBlockingResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_owned();
        Box::pin(async move {
            let looked_up = tokio::net::lookup_host((host.as_str(), 0))
                .await
                .map_err(|err| -> Box<dyn std::error::Error + Send + Sync> { Box::new(err) })?;
            let allowed: Vec<SocketAddr> = looked_up
                .filter(|addr| !is_blocked_ip(addr.ip()))
                .map(|mut addr| {
                    addr.set_port(0);
                    addr
                })
                .collect();
            if allowed.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::ConnectionAborted,
                    "resolved addresses are blocked by private-network policy",
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(allowed.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

#[allow(dead_code)]
pub(super) async fn read_response_limited(
    resp: reqwest::Response,
    limit: usize,
) -> Result<Bytes, ProxyError> {
    if let Some(len) = resp.content_length()
        && len > limit as u64
    {
        return Err(ProxyError::TooLarge);
    }

    let initial_capacity = resp
        .content_length()
        .unwrap_or(0)
        .min(limit as u64)
        .min(1024 * 1024) as usize;
    let mut buf: Vec<u8> = Vec::with_capacity(initial_capacity);
    let mut stream = resp.bytes_stream();
    while let Some(next) = stream.next().await {
        let chunk = next.map_err(|e| ProxyError::Upstream(e.to_string()))?;
        if chunk.is_empty() {
            continue;
        }
        if buf.len().saturating_add(chunk.len()) > limit {
            return Err(ProxyError::TooLarge);
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(Bytes::from(buf))
}

#[derive(Debug)]
pub(super) struct BearerChallenge {
    pub(super) realm: String,
    pub(super) service: String,
    pub(super) scope: Option<String>,
}

pub(super) fn parse_bearer_challenge(header: &str) -> Option<BearerChallenge> {
    // Example: Bearer realm="https://auth.docker.io/token",service="registry.docker.io",scope="repository:library/alpine:pull"
    let header = header.trim();
    if !header.to_ascii_lowercase().starts_with("bearer ") {
        return None;
    }
    let rest = header[7..].trim();
    let mut realm = None;
    let mut service = None;
    let mut scope = None;
    for part in rest.split(',') {
        let part = part.trim();
        let (k, v) = part.split_once('=')?;
        let k = k.trim().to_ascii_lowercase();
        let mut v = v.trim().to_string();
        if v.starts_with('"') && v.ends_with('"') && v.len() >= 2 {
            v = v[1..v.len() - 1].to_string();
        }
        match k.as_str() {
            "realm" => realm = Some(v),
            "service" => service = Some(v),
            "scope" => scope = Some(v),
            _ => {}
        }
    }
    Some(BearerChallenge {
        realm: realm?,
        service: service?,
        scope,
    })
}
