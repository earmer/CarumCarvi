use std::{fmt, net::Ipv6Addr};

use crate::error::{Error, ErrorKind, Result};

pub const DEFAULT_PORT: u16 = 5900;

/// Parsed remote VNC/Screen Sharing endpoint.
///
/// Accepts:
/// - `hostname` (defaults to port 5900)
/// - `hostname:port`
/// - `192.168.1.10` or `192.168.1.10:5901`
/// - bare IPv6 `::1` or `fe80::1` (defaults to port 5900)
/// - bracketed IPv6 `[::1]` or `[::1]:5901`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Endpoint {
    pub host: String,
    pub port: u16,
}

impl Endpoint {
    pub fn parse(raw: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed
                .chars()
                .any(|c| c.is_whitespace() || c.is_control())
        {
            return Err(Error::new(ErrorKind::InvalidEndpoint));
        }

        if let Some(rest) = trimmed.strip_prefix('[') {
            let (addr, tail) = rest
                .split_once(']')
                .ok_or_else(|| Error::new(ErrorKind::InvalidEndpoint))?;
            if addr.parse::<Ipv6Addr>().is_err() {
                return Err(Error::new(ErrorKind::InvalidEndpoint));
            }
            let port = if tail.is_empty() {
                DEFAULT_PORT
            } else if let Some(port_str) = tail.strip_prefix(':') {
                parse_port(port_str)?
            } else {
                return Err(Error::new(ErrorKind::InvalidEndpoint));
            };
            return Ok(Self {
                host: addr.to_owned(),
                port,
            });
        }

        // Bare IPv6 address (contains multiple colons, no brackets).
        if trimmed.matches(':').count() > 1 {
            if trimmed.parse::<Ipv6Addr>().is_err() {
                return Err(Error::new(ErrorKind::InvalidEndpoint));
            }
            return Ok(Self {
                host: trimmed.to_owned(),
                port: DEFAULT_PORT,
            });
        }

        if let Some((host, port_str)) = trimmed.split_once(':') {
            if host.is_empty() {
                return Err(Error::new(ErrorKind::InvalidEndpoint));
            }
            return Ok(Self {
                host: host.to_owned(),
                port: parse_port(port_str)?,
            });
        }

        Ok(Self {
            host: trimmed.to_owned(),
            port: DEFAULT_PORT,
        })
    }

    pub fn display_string(&self) -> String {
        let is_ipv6 = self.host.contains(':');
        if self.port == DEFAULT_PORT {
            self.host.clone()
        } else if is_ipv6 {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

impl fmt::Display for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display_string())
    }
}

fn parse_port(raw: &str) -> Result<u16> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Error::new(ErrorKind::InvalidEndpoint));
    }
    let port: u16 = raw
        .parse()
        .map_err(|_| Error::new(ErrorKind::InvalidEndpoint))?;
    if port == 0 {
        return Err(Error::new(ErrorKind::InvalidEndpoint));
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_endpoints() {
        assert_eq!(
            Endpoint::parse("  mac.local  ").unwrap(),
            Endpoint {
                host: "mac.local".into(),
                port: 5900
            }
        );
        assert_eq!(
            Endpoint::parse("192.168.1.42:5901").unwrap(),
            Endpoint {
                host: "192.168.1.42".into(),
                port: 5901
            }
        );
        assert_eq!(
            Endpoint::parse("::1").unwrap(),
            Endpoint {
                host: "::1".into(),
                port: 5900
            }
        );
        assert_eq!(
            Endpoint::parse("[fe80::1]:5902").unwrap(),
            Endpoint {
                host: "fe80::1".into(),
                port: 5902
            }
        );
        assert_eq!(
            Endpoint::parse("[::1]").unwrap(),
            Endpoint {
                host: "::1".into(),
                port: 5900
            }
        );
    }

    #[test]
    fn rejects_invalid_endpoints() {
        for bad in [
            "",
            "   ",
            "host:0",
            "host:65536",
            "host:abc",
            "host:",
            ":5900",
            "[::1",
            "[not-ipv6]:5900",
            "[::1]foo",
            "bad host",
            "host:+5900",
        ] {
            assert!(Endpoint::parse(bad).is_err(), "expected error for {bad:?}");
        }
    }

    #[test]
    fn formats_endpoints_cleanly() {
        assert_eq!(Endpoint::parse("mac.local").unwrap().to_string(), "mac.local");
        assert_eq!(
            Endpoint::parse("mac.local:5901").unwrap().to_string(),
            "mac.local:5901"
        );
        assert_eq!(Endpoint::parse("::1").unwrap().to_string(), "::1");
        assert_eq!(
            Endpoint::parse("[::1]:5901").unwrap().to_string(),
            "[::1]:5901"
        );
    }
}
