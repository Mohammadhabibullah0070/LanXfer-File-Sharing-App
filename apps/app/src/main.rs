use std::time::Duration;

use anyhow::Result;
use transfer_core::discovery;
use transfer_core::identity::DeviceIdentity;

slint::include_modules!();

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let identity = DeviceIdentity::generate("lanxfer-desktop")?;
    let ui = MainWindow::new().map_err(|e| anyhow::anyhow!("Slint init failed: {e}"))?;
    ui.set_device_fingerprint(identity.fingerprint_hex().into());

    {
        let weak = ui.as_weak();
        ui.on_pick_files_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                match platform::pick_files() {
                    Ok(files) if files.is_empty() => {
                        ui.set_selected_path("No files selected".into());
                    }
                    Ok(files) => {
                        ui.set_selected_path(format!("{} file(s) selected", files.len()).into());
                    }
                    Err(e) => {
                        ui.set_status_text(format!("Picker error: {e}").into());
                    }
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_pick_folder_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                match platform::pick_folder() {
                    Ok(Some(folder)) => {
                        ui.set_selected_path(folder.display().to_string().into());
                    }
                    Ok(None) => {
                        ui.set_selected_path("No folder selected".into());
                    }
                    Err(e) => {
                        ui.set_status_text(format!("Picker error: {e}").into());
                    }
                }
            }
        });
    }

    {
        let weak = ui.as_weak();
        ui.on_scan_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_status_text("Scanning LAN for 2s...".into());
            }
            let weak_bg = weak.clone();
            std::thread::spawn(move || {
                let text = match discovery::browse_once(Duration::from_secs(2)) {
                    Ok(peers) if peers.is_empty() => "No peers discovered.".to_owned(),
                    Ok(peers) => peers
                        .into_iter()
                        .map(|p| format!("{} [{}] {:?}", p.display_name, p.os_type, p.addrs))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    Err(e) => format!("Discovery error: {e}"),
                };
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(ui) = weak_bg.upgrade() {
                        ui.set_discovered_peers(text.into());
                        ui.set_status_text("Scan complete.".into());
                    }
                });
            });
        });
    }

    ui.run().map_err(|e| anyhow::anyhow!("Slint run failed: {e}"))?;
    Ok(())
}
