use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

pub use mdns_sd::ServiceDaemon;
use mdns_sd::{ServiceEvent, ServiceInfo};
use serde::{Deserialize, Serialize};

use crate::{CoreError, Result};

pub const SERVICE_TYPE_QUIC: &str = "_lanxfer._udp.local.";
pub const SERVICE_TYPE_TCP: &str = "_lanxfer._tcp.local.";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveredPeer {
    pub instance_name: String,
    pub display_name: String,
    pub os_type: String,
    pub short_id: String,
    pub addrs: Vec<SocketAddr>,
}

/// Actionable discovery report surfaced in CLI and UI diagnostics.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryReport {
    pub peers: Vec<DiscoveredPeer>,
    pub elapsed_ms: u64,
    pub hint: Option<String>,
}

/// Sanitize peer-supplied display names before displaying in UI or logs.
fn sanitize_display_name(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Advertise this device on the LAN via mDNS/DNS-SD.
pub fn advertise(
    device_name: &str,
    short_id: &str,
    port: u16,
) -> Result<(ServiceDaemon, String)> {
    let daemon = ServiceDaemon::new()
        .map_err(|e| CoreError::Discovery(format!("mdns daemon init failed: {e}")))?;
    let clean_name = sanitize_display_name(device_name);
    let host_name = format!("lanxfer-{short_id}.local.");
    let mut props = HashMap::new();
    props.insert("v".to_owned(), "1".to_owned());
    props.insert("id".to_owned(), short_id.to_owned());
    props.insert("name".to_owned(), clean_name.clone());
    props.insert("os".to_owned(), std::env::consts::OS.to_owned());

    let info = ServiceInfo::new(
        SERVICE_TYPE_QUIC,
        &format!("{clean_name}-{short_id}"),
        &host_name,
        "",
        port,
        Some(props),
    )
    .map_err(|e| CoreError::Discovery(format!("invalid service info: {e}")))?
    .enable_addr_auto();

    let fullname = info.get_fullname().to_owned();
    daemon
        .register(info)
        .map_err(|e| CoreError::Discovery(format!("mdns register failed: {e}")))?;
    Ok((daemon, fullname))
}

/// Browse for nearby peers (IPv4 + IPv6 deduplicated) with actionable diagnostics.
pub fn browse_with_diagnostics(timeout: Duration) -> Result<DiscoveryReport> {
    let started = std::time::Instant::now();
    let daemon = ServiceDaemon::new()
        .map_err(|e| CoreError::Discovery(format!("mdns daemon init failed: {e}")))?;
    let rx = daemon
        .browse(SERVICE_TYPE_QUIC)
        .map_err(|e| CoreError::Discovery(format!("mdns browse failed: {e}")))?;

    let deadline = started + timeout;
    let mut peers: HashMap<String, DiscoveredPeer> = HashMap::new();

    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let port = info.get_port();
                let addrs: Vec<SocketAddr> = info
                    .get_addresses()
                    .iter()
                    .map(|ip| SocketAddr::from((ip.to_ip_addr(), port)))
                    .collect();
                let short_id = info
                    .get_property_val_str("id")
                    .unwrap_or("unknown")
                    .to_owned();
                let raw_name = info
                    .get_property_val_str("name")
                    .unwrap_or_else(|| info.get_fullname());
                let display_name = sanitize_display_name(raw_name);
                let os_type = info
                    .get_property_val_str("os")
                    .unwrap_or("unknown")
                    .to_owned();

                peers.insert(
                    short_id.clone(),
                    DiscoveredPeer {
                        instance_name: info.get_fullname().to_owned(),
                        display_name,
                        os_type,
                        short_id,
                        addrs,
                    },
                );
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }

    let _ = daemon.shutdown();
    let list: Vec<DiscoveredPeer> = peers.into_values().collect();
    let hint = if list.is_empty() {
        Some(
            "No mDNS peers found. Check: (1) same Wi-Fi/subnet (no AP isolation/VLAN block), \
             (2) UDP port 5353 allowed in firewall, (3) Android Local Network permission granted. \
             You can always connect manually via IP:port or QR code."
                .to_owned(),
        )
    } else {
        None
    };

    Ok(DiscoveryReport {
        peers: list,
        elapsed_ms: started.elapsed().as_millis() as u64,
        hint,
    })
}

/// Convenience helper returning discovered peers only.
pub fn browse_once(timeout: Duration) -> Result<Vec<DiscoveredPeer>> {
    Ok(browse_with_diagnostics(timeout)?.peers)
}
