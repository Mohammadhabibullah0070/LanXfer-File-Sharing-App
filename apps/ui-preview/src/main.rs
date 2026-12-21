//! Standalone UI-only preview app (Direction B — Warm Everyday).
//! Uses mock data behind typed snapshots so the real engine can replace it later.

use std::rc::Rc;

use anyhow::Result;
use slint::{ModelRc, VecModel};

mod mock_backend;

slint::include_modules!();

fn apply_scenario(ui: &MainWindow, idx: i32) {
    let snap = mock_backend::build_snapshot(mock_backend::Scenario::from_index(idx));
    ui.set_discovery_state(snap.discovery_state.into());
    ui.set_peers(ModelRc::from(Rc::new(VecModel::from(snap.peers))));
    ui.set_selected_files(ModelRc::from(Rc::new(VecModel::from(snap.selected_files))));
    ui.set_selection_summary(snap.selection_summary.into());
    ui.set_incoming_files(ModelRc::from(Rc::new(VecModel::from(snap.incoming_files))));
    ui.set_has_incoming(snap.has_incoming);
    ui.set_transfers(ModelRc::from(Rc::new(VecModel::from(snap.transfers))));
    ui.set_history(ModelRc::from(Rc::new(VecModel::from(snap.history))));
    if let Some(scr) = snap.open_screen {
        ui.set_active_screen(scr);
    }
}

fn main() -> Result<()> {
    let ui = MainWindow::new().map_err(|e| anyhow::anyhow!("Slint init failed: {e}"))?;
    apply_scenario(&ui, 0);

    // Rate-limited mock progress tick (10 Hz max = 100ms timer).
    let timer = slint::Timer::default();
    let weak_timer = ui.as_weak();
    timer.start(
        slint::TimerMode::Repeated,
        std::time::Duration::from_millis(250), // 4 Hz smooth UI update
        move || {
            let Some(ui) = weak_timer.upgrade() else { return };
            if ui.get_active_screen() != 4 || ui.get_scenario_index() != 0 {
                return;
            }
            let model = ui.get_transfers();
            if let Some(mut first) = slint::Model::row_data(&model, 0)
                && first.state == "transferring"
            {
                first.progress = if first.progress >= 0.99 { 0.05 } else { first.progress + 0.01 };
                slint::Model::set_row_data(&model, 0, first);
            }
        },
    );

    {
        let weak = ui.as_weak();
        ui.on_scenario_changed(move |idx| {
            if let Some(ui) = weak.upgrade() {
                apply_scenario(&ui, idx);
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_select_peer(move |id| {
            if let Some(ui) = weak.upgrade() {
                ui.set_selected_peer_name(format!("Selected peer ({id})").into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_search_again_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text("Searching nearby Wi-Fi devices (mock)…".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_accept_incoming(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_has_incoming(false);
                ui.set_toast_text("Accepted incoming transfer (mock).".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_decline_incoming(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_has_incoming(false);
                ui.set_toast_text("Declined incoming transfer (mock).".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_pair_with_pin(move |pin| {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text(format!("Pairing with PIN '{pin}' (mock — no network used).").into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_transfer_action(move |id, action| {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text(format!("Transfer {id}: {action} (mock).").into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_copy_qr_clicked(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text("Invite code copied (mock).".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_confirm_send(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text("Started mock transfer.".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_finish_first_run(move |name| {
            if let Some(ui) = weak.upgrade() {
                ui.set_device_name(name);
                ui.set_toast_text("Welcome! Ready to share locally.".into());
            }
        });
    }
    {
        let weak = ui.as_weak();
        ui.on_dismiss_toast(move || {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text("".into());
            }
        });
    }
    ui.on_send_files_clicked(|| {});
    ui.on_send_folder_clicked(|| {});
    ui.on_open_location(|_| {});
    ui.on_change_save_location(|| {});

    ui.run().map_err(|e| anyhow::anyhow!("Slint run failed: {e}"))?;
    Ok(())
}
