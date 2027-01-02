//! Parse the same deliberately small SSH URL language in both executables.
//! No URL decoding or hostname rewriting: the exact spelling selects an SSH
//! configuration entry and identifies a pool and an operator allowlist entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Target<'a> {
    pub url: &'a str,
    pub user: Option<&'a str>,
    pub host: &'a str,
    pub port: Option<u16>,
}

fn name(s: &str) -> bool {
    !matches!(s, "" | "." | "..")
        && !s.starts_with('-')
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
}

impl<'a> Target<'a> {
    pub fn parse(input: &'a str) -> Option<Self> {
        if input.len() > 2048 {
            return None;
        }
        let url = input.strip_suffix('/').unwrap_or(input);
        let authority = url.strip_prefix("ssh://")?;
        let (user, addr) = match authority.split_once('@') {
            Some((u, addr)) if name(u) => (Some(u), addr),
            Some(_) => return None,
            None => (None, authority),
        };
        let (host, port) = if let Some(v6) = addr.strip_prefix('[') {
            let (host, rest) = v6.split_once(']')?;
            host.parse::<std::net::Ipv6Addr>().ok()?;
            (
                host,
                if rest.is_empty() {
                    None
                } else {
                    Some(rest.strip_prefix(':')?)
                },
            )
        } else {
            let (host, port) = addr
                .split_once(':')
                .map_or((addr, None), |(h, p)| (h, Some(p)));
            if !name(host) {
                return None;
            }
            (host, port)
        };
        let port = match port {
            None => None,
            Some(digits) if digits.bytes().all(|b| b.is_ascii_digit()) => {
                Some(digits.parse::<std::num::NonZeroU16>().ok()?.get())
            }
            _ => return None,
        };
        Some(Self {
            url,
            user,
            host,
            port,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_aliases_and_distinguishes_ssh_ports() {
        assert_eq!(
            Target::parse("ssh://deploy_user@My-host:2222/"),
            Some(Target {
                url: "ssh://deploy_user@My-host:2222",
                user: Some("deploy_user"),
                host: "My-host",
                port: Some(2222),
            })
        );
        assert_eq!(Target::parse("ssh://[::1]").unwrap().host, "::1");
        assert_eq!(
            Target::parse("ssh://home@[2001:db8::1]:22").unwrap().port,
            Some(22)
        );
        assert_eq!(Target::parse("ssh://production").unwrap().user, None);
    }

    #[test]
    fn rejects_credentials_options_and_non_authorities() {
        for bad in [
            "",
            "@host",
            "..@host",
            ".",
            "..",
            "-oOption",
            "-user@host",
            "u@-host",
            "a@b@c",
            "u:p@host",
            "host//",
            "host/ting",
            "host/./",
            "host#fragment",
            "host?arg",
            "host:%32%32",
            "host:",
            "host:0",
            "host:+22",
            "host:65536",
            "host:22/path",
            "h%20",
            "h\n",
            "h x",
            "h!",
            "h;",
            "h\\",
            "h`",
            "*",
            "[name]",
            "[::1]22",
            "::1",
            "user@",
            "[::1]/foo",
            "[::1]::",
            "a,b",
            "user:pw@host",
            "u%40x@host",
            "a\0b",
        ] {
            assert!(Target::parse(&format!("ssh://{bad}")).is_none(), "{bad:?}");
        }
    }
}
