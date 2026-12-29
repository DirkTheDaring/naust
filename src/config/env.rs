use std::net::SocketAddr;

use super::ConfigError;

pub(super) fn env_str_any(keys: &[&'static str]) -> Option<(&'static str, String)> {
    for k in keys {
        if let Ok(v) = std::env::var(k) {
            let v = v.trim().to_string();
            if !v.is_empty() {
                return Some((*k, v));
            }
        }
    }
    None
}

pub(super) fn env_str_opt(keys: &[&'static str]) -> Option<String> {
    env_str_any(keys).map(|(_, v)| v)
}

pub(super) fn env_bool_opt(keys: &[&'static str]) -> Result<Option<bool>, ConfigError> {
    let Some((key, v)) = env_str_any(keys) else {
        return Ok(None);
    };
    let norm = v.trim().to_ascii_lowercase();
    match norm.as_str() {
        "1" | "true" | "yes" | "on" => Ok(Some(true)),
        "0" | "false" | "no" | "off" => Ok(Some(false)),
        _ => Err(ConfigError::InvalidEnvValue {
            key,
            expected: "boolean (true/false, 1/0, yes/no, on/off)",
        }),
    }
}

pub(super) fn env_u64_opt(keys: &[&'static str]) -> Result<Option<u64>, ConfigError> {
    let Some((key, v)) = env_str_any(keys) else {
        return Ok(None);
    };
    v.trim()
        .parse::<u64>()
        .map(Some)
        .map_err(|_| ConfigError::InvalidEnvValue {
            key,
            expected: "unsigned 64-bit integer",
        })
}

pub(super) fn env_usize_opt(keys: &[&'static str]) -> Result<Option<usize>, ConfigError> {
    let Some((key, v)) = env_str_any(keys) else {
        return Ok(None);
    };
    v.trim()
        .parse::<usize>()
        .map(Some)
        .map_err(|_| ConfigError::InvalidEnvValue {
            key,
            expected: "unsigned integer",
        })
}

pub(super) fn env_socket_addr_opt(
    keys: &[&'static str],
) -> Result<Option<SocketAddr>, ConfigError> {
    let Some((key, v)) = env_str_any(keys) else {
        return Ok(None);
    };
    v.parse::<SocketAddr>()
        .map(Some)
        .map_err(|_| ConfigError::InvalidEnvValue {
            key,
            expected: "valid socket address (e.g. '127.0.0.1:5000' or '[::1]:5000')",
        })
}

pub(super) fn parse_cidrs_opt(
    env_val: Option<(&'static str, String)>,
    file_val: Option<Vec<String>>,
) -> Result<Vec<ipnet::IpNet>, ConfigError> {
    let mut out = Vec::new();
    if let Some((key, s)) = env_val {
        for token in s.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Ok(net) = token.parse::<ipnet::IpNet>() {
                out.push(net);
            } else if let Ok(ip) = token.parse::<std::net::IpAddr>() {
                out.push(ipnet::IpNet::from(ip));
            } else {
                return Err(ConfigError::InvalidEnvValue {
                    key,
                    expected: "valid IP address or CIDR network",
                });
            }
        }
    } else if let Some(list) = file_val {
        for token in list.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            if let Ok(net) = token.parse::<ipnet::IpNet>() {
                out.push(net);
            } else if let Ok(ip) = token.parse::<std::net::IpAddr>() {
                out.push(ipnet::IpNet::from(ip));
            } else {
                return Err(ConfigError::InvalidValue {
                    field: "trusted_bypass_cidrs / trusted_proxies",
                    message: "contains invalid IP address or CIDR network entry".into(),
                });
            }
        }
    }
    Ok(out)
}
