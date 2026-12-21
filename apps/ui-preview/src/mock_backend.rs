//! Typed command/event interface with mock scenarios.
//! The real `transfer-core` engine can replace `MockBackend` without changing any `.slint` file.

use crate::{FileRow, HistoryRow, PeerItem, TransferItem};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    Normal,
    Searching,
    NoDevices,
    DiscoveryBlocked,
    FiftyDevices,
    TenThousandFiles,
    UnicodeAndRtl,
    AllTransferStates,
    AllErrors,
    FirstRun,
}

impl Scenario {
    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::Searching,
            2 => Self::NoDevices,
            3 => Self::DiscoveryBlocked,
            4 => Self::FiftyDevices,
            5 => Self::TenThousandFiles,
            6 => Self::UnicodeAndRtl,
            7 => Self::AllTransferStates,
            8 => Self::AllErrors,
            9 => Self::FirstRun,
            _ => Self::Normal,
        }
    }
}

/// Complete UI snapshot produced by the mock backend for a scenario.
pub struct MockSnapshot {
    pub discovery_state: &'static str,
    pub peers: Vec<PeerItem>,
    pub selected_files: Vec<FileRow>,
    pub selection_summary: String,
    pub incoming_files: Vec<FileRow>,
    pub has_incoming: bool,
    pub transfers: Vec<TransferItem>,
    pub history: Vec<HistoryRow>,
    pub open_screen: Option<i32>,
}

pub fn build_snapshot(scenario: Scenario) -> MockSnapshot {
    let default_incoming = vec![
        FileRow { name: "IMG_4821.jpg".into(), meta: "4.2 MB".into() },
        FileRow { name: "IMG_4822.jpg".into(), meta: "3.9 MB".into() },
        FileRow { name: "clip_beach.mp4".into(), meta: "172.1 MB".into() },
        FileRow { name: "trip_notes.pdf".into(), meta: "4.0 MB".into() },
    ];
    let default_history = vec![
        HistoryRow {
            id: "h1".into(),
            title: "Project deck.key".into(),
            peer_name: "Office Laptop".into(),
            when_label: "Today, 1:14 PM".into(),
            size_label: "48.2 MB".into(),
            state: "completed".into(),
            state_label: "Completed".into(),
            state_icon: "✓".into(),
            can_retry: false,
        },
        HistoryRow {
            id: "h2".into(),
            title: "Vacation RAWs".into(),
            peer_name: "Maya's Pixel 9".into(),
            when_label: "Yesterday".into(),
            size_label: "6.4 GB".into(),
            state: "partly_failed".into(),
            state_label: "Partly failed".into(),
            state_icon: "⚠".into(),
            can_retry: true,
        },
        HistoryRow {
            id: "h3".into(),
            title: "Archive.zip".into(),
            peer_name: "Guest Tablet".into(),
            when_label: "Mon".into(),
            size_label: "2.1 GB".into(),
            state: "declined".into(),
            state_label: "Declined".into(),
            state_icon: "✕".into(),
            can_retry: false,
        },
    ];
    let default_peers = vec![
        PeerItem {
            id: "p1".into(),
            name: "Maya's Pixel 9".into(),
            platform_icon: "📱".into(),
            platform_label: "Android".into(),
            trust_state: "trusted".into(),
            trust_label: "Trusted".into(),
        },
        PeerItem {
            id: "p2".into(),
            name: "Office Laptop".into(),
            platform_icon: "💻".into(),
            platform_label: "Windows".into(),
            trust_state: "new".into(),
            trust_label: "New device".into(),
        },
        PeerItem {
            id: "p3".into(),
            name: "Home Desktop".into(),
            platform_icon: "🖥".into(),
            platform_label: "Linux".into(),
            trust_state: "key_changed".into(),
            trust_label: "Identity changed".into(),
        },
    ];

    match scenario {
        Scenario::Normal => MockSnapshot {
            discovery_state: "ready",
            peers: default_peers,
            selected_files: vec![
                FileRow { name: "Quarterly_Report_Final.pdf".into(), meta: "12.4 MB".into() },
                FileRow { name: "Design_Mockups.fig".into(), meta: "98.0 MB".into() },
                FileRow { name: "Demo_Clip.mp4".into(), meta: "32.0 MB".into() },
            ],
            selection_summary: "3 items • 142.4 MB".into(),
            incoming_files: default_incoming,
            has_incoming: true,
            transfers: vec![
                TransferItem {
                    id: "t1".into(),
                    title: "Family Photos 2026".into(),
                    peer_name: "Maya's Pixel 9".into(),
                    state: "transferring".into(),
                    state_label: "Transferring".into(),
                    state_icon: "↑".into(),
                    current_file: "DSC_0142.jpg".into(),
                    files_label: "42 / 120 files".into(),
                    bytes_label: "1.4 GB / 3.8 GB".into(),
                    speed_label: "84.2 MB/s".into(),
                    eta_label: "28s left".into(),
                    progress: 0.37,
                    error_what: "".into(),
                    error_next: "".into(),
                    is_serious_error: false,
                },
                TransferItem {
                    id: "t2".into(),
                    title: "Backup Folder".into(),
                    peer_name: "Office Laptop".into(),
                    state: "paused".into(),
                    state_label: "Paused".into(),
                    state_icon: "❚❚".into(),
                    current_file: "archive_03.bin".into(),
                    files_label: "3 / 8 files".into(),
                    bytes_label: "2.1 GB / 7.0 GB".into(),
                    speed_label: "Paused".into(),
                    eta_label: "—".into(),
                    progress: 0.30,
                    error_what: "".into(),
                    error_next: "".into(),
                    is_serious_error: false,
                },
            ],
            history: default_history,
            open_screen: Some(0),
        },
        Scenario::Searching => MockSnapshot {
            discovery_state: "searching",
            peers: vec![],
            selected_files: vec![],
            selection_summary: "No files selected".into(),
            incoming_files: vec![],
            has_incoming: false,
            transfers: vec![],
            history: default_history,
            open_screen: Some(0),
        },
        Scenario::NoDevices => MockSnapshot {
            discovery_state: "empty",
            peers: vec![],
            selected_files: vec![],
            selection_summary: "No files selected".into(),
            incoming_files: vec![],
            has_incoming: false,
            transfers: vec![],
            history: default_history,
            open_screen: Some(0),
        },
        Scenario::DiscoveryBlocked => MockSnapshot {
            discovery_state: "blocked",
            peers: vec![],
            selected_files: vec![],
            selection_summary: "No files selected".into(),
            incoming_files: vec![],
            has_incoming: false,
            transfers: vec![],
            history: default_history,
            open_screen: Some(0),
        },
        Scenario::FiftyDevices => {
            let peers = (1..=50)
                .map(|i| PeerItem {
                    id: format!("p{i}").into(),
                    name: format!("Device #{i:02} — Studio Room").into(),
                    platform_icon: if i % 3 == 0 { "📱" } else if i % 2 == 0 { "💻" } else { "🖥" }.into(),
                    platform_label: if i % 3 == 0 { "Android" } else if i % 2 == 0 { "Windows" } else { "macOS" }.into(),
                    trust_state: if i % 4 == 0 { "trusted" } else { "new" }.into(),
                    trust_label: if i % 4 == 0 { "Trusted" } else { "New device" }.into(),
                })
                .collect();
            MockSnapshot {
                discovery_state: "ready",
                peers,
                selected_files: vec![],
                selection_summary: "0 items • 0 B".into(),
                incoming_files: default_incoming,
                has_incoming: false,
                transfers: vec![],
                history: default_history,
                open_screen: Some(0),
            }
        }
        Scenario::TenThousandFiles => {
            let files = (0..10_000)
                .map(|i| FileRow {
                    name: format!("photos/2026/batch_{:02}/IMG_{i:05}.dng", i / 500).into(),
                    meta: "104.8 MB".into(),
                })
                .collect();
            MockSnapshot {
                discovery_state: "ready",
                peers: default_peers,
                selected_files: files,
                selection_summary: "10,000 items • 1.0 TB".into(),
                incoming_files: default_incoming,
                has_incoming: true,
                transfers: vec![],
                history: default_history,
                open_screen: Some(1),
            }
        }
        Scenario::UnicodeAndRtl => MockSnapshot {
            discovery_state: "ready",
            peers: vec![
                PeerItem {
                    id: "u1".into(),
                    name: "هاتف مايا الشخصي — جوال العمل".into(),
                    platform_icon: "📱".into(),
                    platform_label: "Android".into(),
                    trust_state: "trusted".into(),
                    trust_label: "Trusted".into(),
                },
                PeerItem {
                    id: "u2".into(),
                    name: "Very_Long_Desktop_Hostname_With_Unicode_日本語_Édition_2026_Final_v2".into(),
                    platform_icon: "💻".into(),
                    platform_label: "Windows".into(),
                    trust_state: "new".into(),
                    trust_label: "New device".into(),
                },
                PeerItem {
                    id: "u3".into(),
                    name: "המחשב הנייד של אלכס".into(),
                    platform_icon: "🖥".into(),
                    platform_label: "Linux".into(),
                    trust_state: "trusted".into(),
                    trust_label: "Trusted".into(),
                },
            ],
            selected_files: vec![
                FileRow { name: "تقرير_المشروع_النهائي_٢٠٢٦.pdf".into(), meta: "8.4 MB".into() },
                FileRow { name: "旅行の写真_京都_🌸_超長いファイル名テスト_final.zip".into(), meta: "2.3 GB".into() },
            ],
            selection_summary: "2 items • 2.31 GB".into(),
            incoming_files: default_incoming,
            has_incoming: true,
            transfers: vec![],
            history: default_history,
            open_screen: Some(0),
        },
        Scenario::AllTransferStates => MockSnapshot {
            discovery_state: "ready",
            peers: default_peers,
            selected_files: vec![],
            selection_summary: "0 items".into(),
            incoming_files: default_incoming,
            has_incoming: false,
            transfers: [
                ("connecting", "Connecting", "◎", 0.05),
                ("waiting", "Waiting for acceptance", "⏳", 0.05),
                ("transferring", "Transferring", "↑", 0.48),
                ("paused", "Paused", "❚❚", 0.52),
                ("resuming", "Resuming", "▶", 0.60),
                ("verifying", "Verifying", "✓", 0.96),
                ("completed", "Completed", "✓", 1.0),
                ("partly_failed", "Partly failed", "⚠", 0.78),
                ("declined", "Declined", "✕", 0.0),
                ("cancelled", "Cancelled", "✕", 0.22),
            ]
            .into_iter()
            .enumerate()
            .map(|(i, (st, label, icon, prog))| TransferItem {
                id: format!("st-{i}").into(),
                title: format!("Sample transfer — {label}").into(),
                peer_name: "Maya's Pixel 9".into(),
                state: st.into(),
                state_label: label.into(),
                state_icon: icon.into(),
                current_file: "movie_4k.mkv".into(),
                files_label: "4 / 10 files".into(),
                bytes_label: "1.2 GB / 2.5 GB".into(),
                speed_label: if st == "transferring" { "92 MB/s".into() } else { label.into() },
                eta_label: if st == "transferring" { "14s left".into() } else { "—".into() },
                progress: prog,
                error_what: "".into(),
                error_next: "".into(),
                is_serious_error: false,
            })
            .collect(),
            history: default_history,
            open_screen: Some(4),
        },
        Scenario::AllErrors => MockSnapshot {
            discovery_state: "blocked",
            peers: default_peers,
            selected_files: vec![],
            selection_summary: "0 items".into(),
            incoming_files: default_incoming,
            has_incoming: false,
            transfers: vec![
                TransferItem {
                    id: "e1".into(), title: "Home Desktop".into(), peer_name: "Home Desktop".into(),
                    state: "error".into(), state_label: "Changed device key".into(), state_icon: "🛑".into(),
                    current_file: "".into(), files_label: "".into(), bytes_label: "".into(), speed_label: "".into(), eta_label: "".into(),
                    progress: 0.0,
                    error_what: "This device's identity changed since you last trusted it. It may have reinstalled LanXfer, or someone else may be pretending to be it.".into(),
                    error_next: "Verify the device in person before choosing Re-pair. Do not send private files until confirmed.".into(),
                    is_serious_error: true,
                },
                TransferItem {
                    id: "e2".into(), title: "1.0 TB Archive".into(), peer_name: "Office Laptop".into(),
                    state: "error".into(), state_label: "Disk full".into(), state_icon: "💾".into(),
                    current_file: "".into(), files_label: "".into(), bytes_label: "".into(), speed_label: "".into(), eta_label: "".into(),
                    progress: 0.0,
                    error_what: "Not enough free storage space to save these files.".into(),
                    error_next: "Free up space or pick another destination folder.".into(),
                    is_serious_error: false,
                },
                TransferItem {
                    id: "e3".into(), title: "Work Folder".into(), peer_name: "Maya's Pixel 9".into(),
                    state: "error".into(), state_label: "Permission denied".into(), state_icon: "🔒".into(),
                    current_file: "".into(), files_label: "".into(), bytes_label: "".into(), speed_label: "".into(), eta_label: "".into(),
                    progress: 0.0,
                    error_what: "LanXfer couldn't access the chosen folder.".into(),
                    error_next: "Grant folder access in your system settings and try again.".into(),
                    is_serious_error: false,
                },
                TransferItem {
                    id: "e4".into(), title: "Photos Backup".into(), peer_name: "Maya's Pixel 9".into(),
                    state: "error".into(), state_label: "Network lost".into(), state_icon: "⚠".into(),
                    current_file: "".into(), files_label: "".into(), bytes_label: "".into(), speed_label: "".into(), eta_label: "".into(),
                    progress: 0.0,
                    error_what: "Connection dropped before the transfer finished.".into(),
                    error_next: "Reconnect to the same Wi-Fi and tap Retry to resume.".into(),
                    is_serious_error: false,
                },
                TransferItem {
                    id: "e5".into(), title: "vacation_4k.mp4".into(), peer_name: "Office Laptop".into(),
                    state: "error".into(), state_label: "Checksum mismatch".into(), state_icon: "⚠".into(),
                    current_file: "".into(), files_label: "".into(), bytes_label: "".into(), speed_label: "".into(), eta_label: "".into(),
                    progress: 0.0,
                    error_what: "The file arrived damaged, so it wasn't saved.".into(),
                    error_next: "Tap Retry to send it again safely.".into(),
                    is_serious_error: false,
                },
            ],
            history: default_history,
            open_screen: Some(4),
        },
        Scenario::FirstRun => MockSnapshot {
            discovery_state: "ready",
            peers: default_peers,
            selected_files: vec![],
            selection_summary: "0 items".into(),
            incoming_files: default_incoming,
            has_incoming: false,
            transfers: vec![],
            history: default_history,
            open_screen: Some(7),
        },
    }
}
