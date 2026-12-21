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
                let next_p = if first.progress >= 1.0 { 0.05 } else { (first.progress + 0.01).min(1.0) };
                first.progress = next_p;
                let total_gb = 3.8_f32;
                let done_gb = total_gb * next_p;
                let total_files = 120_u32;
                let done_files = ((total_files as f32) * next_p).round() as u32;
                let speed_mb_s = 84.2_f32;
                let rem_bytes_mb = ((total_gb - done_gb).max(0.0)) * 1024.0;
                let eta_s = (rem_bytes_mb / speed_mb_s).ceil() as u32;
                first.bytes_label = format!("{done_gb:.1} GB / {total_gb:.1} GB").into();
                first.files_label = format!("{done_files} / {total_files} files").into();
                first.eta_label = if next_p >= 1.0 {
                    "Almost done".into()
                } else {
                    format!("{eta_s}s left").into()
                };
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
    let toast_timer = Rc::new(slint::Timer::default());
    let show_toast = {
        let weak = ui.as_weak();
        let timer = Rc::clone(&toast_timer);
        move |msg: String| {
            if let Some(ui) = weak.upgrade() {
                ui.set_toast_text(msg.into());
                let weak_clear = weak.clone();
                timer.start(
                    slint::TimerMode::SingleShot,
                    std::time::Duration::from_secs(3),
                    move || {
                        if let Some(ui) = weak_clear.upgrade() {
                            ui.set_toast_text("".into());
                        }
                    },
                );
            }
        }
    };

    {
        let weak = ui.as_weak();
        let toast = show_toast.clone();
        ui.on_cycle_visibility(move || {
            if let Some(ui) = weak.upgrade() {
                let next = (ui.get_visibility_index() + 1) % 3;
                ui.set_visibility_index(next);
                let label = match next {
                    0 => "Visible to everyone nearby",
                    1 => "Visible to trusted devices only",
                    _ => "Hidden from nearby devices",
                };
                toast(label.to_owned());
            }
        });
    }

    {
        let weak = ui.as_weak();
        let toast = show_toast.clone();
        ui.on_transfer_action(move |id, action| {
            if let Some(ui) = weak.upgrade() {
                let model = ui.get_transfers();
                let mut human_title = "transfer".to_owned();
                for i in 0..slint::Model::row_count(&model) {
                    if let Some(mut item) = slint::Model::row_data(&model, i)
                        && item.id == id
                    {
                        human_title = item.title.to_string();
                        match action.as_str() {
                            "pause" => {
                                item.state = "paused".into();
                                item.state_label = "Paused".into();
                                item.state_icon = "pause".into();
                                item.speed_label = "Paused".into();
                                item.eta_label = "—".into();
                                slint::Model::set_row_data(&model, i, item);
                            }
                            "resume" => {
                                item.state = "transferring".into();
                                item.state_label = "Transferring".into();
                                item.state_icon = "send".into();
                                item.speed_label = "84.2 MB/s".into();
                                item.eta_label = "22s left".into();
                                slint::Model::set_row_data(&model, i, item);
                            }
                            "cancel" => {
                                item.state = "cancelled".into();
                                item.state_label = "Cancelled".into();
                                item.state_icon = "close".into();
                                item.speed_label = "Cancelled".into();
                                item.eta_label = "—".into();
                                slint::Model::set_row_data(&model, i, item);
                            }
                            _ => {}
                        }
                        break;
                    }
                }
                let msg = match action.as_str() {
                    "pause" => format!("Paused {human_title}"),
                    "resume" => format!("Resumed {human_title}"),
                    "cancel" => format!("Cancelled {human_title}"),
                    "repair" => format!("Re-pair approved for {human_title}"),
                    "retry" => format!("Retrying {human_title}"),
                    _ => format!("Updated {human_title}"),
                };
                toast(msg);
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
