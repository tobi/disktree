//! Identity captured on the scanned machine, never inferred from an alias.
use std::net::IpAddr;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostIdentity {
    pub hostname: String,
    pub machine_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ip: Option<String>,
}

impl HostIdentity {
    pub fn current() -> Option<Self> {
        let hostname = if cfg!(target_os = "linux") {
            std::fs::read_to_string("/proc/sys/kernel/hostname").ok()?
        } else {
            String::from_utf8(
                std::process::Command::new("hostname").output().ok()?.stdout,
            )
            .ok()?
        };
        let hostname = hostname.trim().to_owned();
        if hostname.is_empty()
            || !hostname
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || ".-_".contains(c))
        {
            return None;
        }
        let machine_id = std::fs::read_to_string("/etc/machine-id")
            .ok()
            .map(|id| id.trim().to_owned())
            .filter(|id| {
                id.len() == 32 && id.bytes().all(|c| c.is_ascii_hexdigit())
            });
        let ip = current_ip();
        Some(Self {
            hostname,
            machine_id,
            ip,
        })
    }

    /// True when both identities refer to the same machine, ignoring IP
    /// differences (DHCP renewals, LAN vs VPN, or an older cache without `ip`).
    pub fn same_machine(&self, other: &Self) -> bool {
        self.hostname == other.hostname && self.machine_id == other.machine_id
    }
}

fn current_ip() -> Option<String> {
    let conn = std::env::var("SSH_CONNECTION").ok()?;
    parse_ssh_connection_ip(&conn)
}

/// OpenSSH sets `SSH_CONNECTION="<client_ip> <client_port> <server_ip> <server_port>"`.
/// The server IP is the exact interface address the SSH session landed on.
fn parse_ssh_connection_ip(value: &str) -> Option<String> {
    let server = value.split_whitespace().nth(2)?;
    let addr: IpAddr = server.parse().ok()?;
    (!addr.is_loopback() && !addr.is_unspecified()).then(|| addr.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_server_ip_from_ssh_connection() {
        assert_eq!(
            parse_ssh_connection_ip("192.168.1.5 54321 10.0.0.42 22")
                .as_deref(),
            Some("10.0.0.42")
        );
        assert_eq!(
            parse_ssh_connection_ip("fe80::1 54321 fd00::7 22").as_deref(),
            Some("fd00::7")
        );
        assert_eq!(
            parse_ssh_connection_ip("127.0.0.1 54321 127.0.0.1 22"),
            None,
            "loopback is not a useful host identifier"
        );
        assert_eq!(parse_ssh_connection_ip("not-an-ip 1 bogus 22"), None);
    }

    #[test]
    fn same_machine_ignores_ip_and_deserializes_legacy_json() {
        let legacy: HostIdentity = serde_json::from_str(
            r#"{"hostname":"box","machine_id":"abcdefabcdefabcdefabcdefabcdefab"}"#,
        )
        .expect("legacy JSON without ip still parses");
        assert_eq!(legacy.ip, None);
        let with_ip = HostIdentity {
            ip: Some("10.0.0.5".into()),
            ..legacy.clone()
        };
        assert!(legacy.same_machine(&with_ip));
        let other = HostIdentity {
            machine_id: Some("00000000000000000000000000000000".into()),
            ..with_ip
        };
        assert!(!legacy.same_machine(&other));
    }
}
