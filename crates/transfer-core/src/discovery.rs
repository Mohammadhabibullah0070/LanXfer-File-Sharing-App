use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::{CoreError, Result};

pub const SERVICE_TYPE_QUIC: &str = "_lanxfer._udp.local.";

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub instance_name: String,
    pub display_name: String,
    pub os_type: String,
    pub short_id: String,
    pub addrs: Vec<SocketAddr>,
}

/// Advertise this device on the LAN via mDNS/DNS-SD.
pub fn advertise(
    device_name: &str,
    short_id: &str,
    port: u16,
) -> Result<(ServiceDaemon, String)> {
    let daemon = ServiceDaemon::new()
        .map_err(|e| CoreError::Discovery(format!("mdns daemon init failed: {e}")))?;
    let host_name = format!("lanxfer-{short_id}.local.");
    let mut props = HashMap::new();
    props.insert("v".to_owned(), "1".to_owned());
    props.insert("id".to_owned(), short_id.to_owned());
    props.insert("name".to_owned(), device_name.to_owned());
    props.insert("os".to_owned(), std::env::consts::OS.to_owned());

    let info = ServiceInfo::new(
        SERVICE_TYPE_QUIC,
        &format!("{device_name}-{short_id}"),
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

/// Browse for nearby peers for a bounded duration (used in Phase 2 CLI/UI spike).
pub fn browse_once(timeout: Duration) -> Result<Vec<DiscoveredPeer>> {
    let daemon = ServiceDaemon::new()
        .map_err(|e| CoreError::Discovery(format!("mdns daemon init failed: {e}")))?;
    let rx = daemon
        .browse(SERVICE_TYPE_QUIC)
        .map_err(|e| CoreError::Discovery(format!("mdns browse failed: {e}")))?;

    let deadline = std::time::Instant::now() + timeout;
    let mut peers: HashMap<String, DiscoveredPeer> = HashMap::new();

    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(remaining) {
            Ok(ServiceEvent::ServiceResolved(info)) => {
                let port = info.get_port();
                let addrs = info
                    .get_addresses_v4()
                    .into_iter()
                    .map(|ip| SocketAddr::from((ip, port)))
                    .collect();
                let short_id = info
                    .get_property_val_str("id")
                    .unwrap_or("unknown")
                    .to_owned();
                let display_name = info
                    .get_property_val_str("name")
                    .unwrap_or_else(|| info.get_fullname())
                    .to_owned();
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
    Ok(peers.into_values().collect())
}
