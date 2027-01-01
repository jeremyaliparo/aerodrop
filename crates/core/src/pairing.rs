use anyhow::{bail, Context, Result};
use std::net::{IpAddr, SocketAddr};

#[derive(Debug, Clone, PartialEq)]
pub struct PairingQr {
    pub ip: IpAddr,
    pub port: u16,
    pub fp: [u8; 32],
    pub token: [u8; 32],
    pub id: String,
    pub name: String,
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(b as char)
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn percent_decode(s: &str) -> Result<String> {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                bail!("truncated percent escape");
            }
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).context("bad percent escape")?;
            out.push(u8::from_str_radix(hex, 16).context("bad percent escape")?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).context("percent-decoded value is not UTF-8")
}

fn hex32(s: &str, field: &str) -> Result<[u8; 32]> {
    let v = hex::decode(s).with_context(|| format!("bad hex in {field}"))?;
    v.try_into()
        .map_err(|_| anyhow::anyhow!("{field} must be 32 bytes"))
}

impl PairingQr {
    pub fn uri(&self) -> String {
        format!(
            "aerodrop://{}?fp={}&t={}&id={}&n={}",
            SocketAddr::new(self.ip, self.port),
            hex::encode(self.fp),
            hex::encode(self.token),
            self.id,
            percent_encode(&self.name)
        )
    }

    pub fn parse(s: &str) -> Result<Self> {
        let rest = s
            .strip_prefix("aerodrop://")
            .context("bad scheme (expected aerodrop://)")?;
        let (authority, query) = rest.split_once('?').context("missing query string")?;
        let addr: SocketAddr = authority
            .parse()
            .context("bad authority (expected ip:port)")?;
        let mut fp = None;
        let mut t = None;
        let mut id = None;
        let mut n = None;
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let (k, v) = pair.split_once('=').context("bad query pair")?;
            match k {
                "fp" => fp = Some(hex32(v, "fp")?),
                "t" => t = Some(hex32(v, "t")?),
                "id" => id = Some(v.to_string()),
                "n" => n = Some(percent_decode(v)?),
                _ => {}
            }
        }
        let id = id.context("missing id")?;
        if id.is_empty() {
            bail!("empty id");
        }
        Ok(Self {
            ip: addr.ip(),
            port: addr.port(),
            fp: fp.context("missing fp")?,
            token: t.context("missing t")?,
            id,
            name: n.context("missing n")?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::IpAddr;

    #[test]
    fn roundtrip_incl_spaces_unicode() {
        let q = PairingQr {
            ip: IpAddr::from([192, 168, 1, 20]),
            port: 47820,
            fp: [7u8; 32],
            token: [9u8; 32],
            id: "abc123".into(),
            name: "Jérémy PC 😀 & sons".into(),
        };
        let uri = q.uri();
        assert!(
            uri.starts_with("aerodrop://192.168.1.20:47820?fp="),
            "{uri}"
        );
        assert_eq!(PairingQr::parse(&uri).unwrap(), q);
    }

    #[test]
    fn roundtrip_ipv6() {
        let q = PairingQr {
            ip: "2001:db8::1".parse().unwrap(),
            port: 47820,
            fp: [3u8; 32],
            token: [5u8; 32],
            id: "v6node".into(),
            name: "IPv6 Peer".into(),
        };
        let uri = q.uri();
        assert!(uri.starts_with("aerodrop://[2001:db8::1]:47820?fp="), "{uri}");
        assert_eq!(PairingQr::parse(&uri).unwrap(), q);
    }

    #[test]
    fn rejects_bad_input() {
        let good = PairingQr {
            ip: IpAddr::from([127, 0, 0, 1]),
            port: 1,
            fp: [0u8; 32],
            token: [0u8; 32],
            id: "x".into(),
            name: "n".into(),
        }
        .uri();
        assert!(PairingQr::parse(&good.replace("aerodrop://", "http://")).is_err());
        assert!(PairingQr::parse("aerodrop://127.0.0.1:1?fp=00").is_err()); // missing fields
        assert!(PairingQr::parse(&good.replace(&hex::encode([0u8; 32]), "zz")).is_err()); // bad hex
        assert!(PairingQr::parse(&good.replace("n=n", "n=%zz")).is_err()); // bad percent
        assert!(PairingQr::parse("aerodrop://nope?fp=00&t=00&id=x&n=y").is_err());
    }
}
