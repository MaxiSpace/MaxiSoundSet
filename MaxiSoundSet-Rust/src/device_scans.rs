use super::*;
use background::{Job, Scan};

// Slint 1.18's software renderer ignores item rotation. Rotate the vector
// path itself, once per frame at startup, and reuse it at the current DPI.
pub(super) fn prepare_refresh_icon(ui: &AppWindow) -> Result<()> {
    const ICON: &str = include_str!("../assets/refresh.svg");
    const FRAMES: usize = 48;
    let frames = (0..FRAMES)
        .map(|i| {
            let degrees = i as f32 * 360. / FRAMES as f32;
            let svg = ICON.replacen(
                "<path ",
                &format!(r#"<path transform="rotate({degrees} 12 12)" "#),
                1,
            );
            slint::Image::load_from_svg_data(svg.as_bytes())
                .map_err(|_| anyhow::anyhow!("Could not render the device refresh icon"))
        })
        .collect::<Result<Vec<_>>>()?;
    ui.set_refresh_frames(Rc::new(VecModel::from(frames)).into());
    Ok(())
}

pub(super) fn inventory_status(scan: &background::DeviceScan) -> i32 {
    if scan.incomplete {
        0
    } else if scan.devices.is_empty() {
        1
    } else if scan.playback_defaults[audio_routing::MULTIMEDIA_ROLE as usize].is_none() {
        2
    } else {
        0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Launch {
    Manual,
    Logon,
    Update,
}
impl Launch {
    pub fn from_startup(first: Option<&str>, update: bool) -> Self {
        if update {
            Self::Update
        } else if first == Some("--startup") {
            Self::Logon
        } else {
            Self::Manual
        }
    }
}

pub(super) fn start_device_discovery(
    ui: &AppWindow,
    state: &mut State,
    launch: Launch,
    watch: bool,
) -> Result<()> {
    log::info!("Starting local audio discovery ({launch:?})");
    if ui.get_refresh_frames().row_count() == 0 {
        if let Err(error) = prepare_refresh_icon(ui) {
            log::warn!("{error:#}");
        }
    }
    if watch {
        state.background.submit(Job::WatchDevices)?;
    }
    initialize_devices(ui, state, None)
}

// One serialized worker, one active observation and at most one follow-up.
// Recovery can outlive its initial observation. Never discard its outcome
// merely because a newer inventory is needed.
#[derive(Default)]
pub(super) struct ScanCycle {
    serial: u64,
    pub active: Option<u64>,
    pub recovery: Option<u64>,
    due: Option<Instant>,
    limit: Option<Instant>,
    topology_dirty: bool,
    retry_after_stop: bool,
}

impl ScanCycle {
    #[cfg(feature = "activation-probe")]
    pub fn generation(&self) -> u64 { self.serial }

    pub fn pending(&self) -> bool {
        self.active.is_some() || self.due.is_some()
    }

    pub fn request(&mut self, now: Instant) {
        self.due = Some(now);
    }

    pub fn recover_after_stop(&mut self, now: Instant) {
        self.retry_after_stop = true;
        self.request(now);
    }

    pub fn topology_changed(&mut self, now: Instant) {
        self.topology_dirty = true;
        let limit = *self.limit.get_or_insert(now + Duration::from_secs(1));
        if self.due.is_none_or(|due| due > now) {
            self.due = Some((now + Duration::from_millis(350)).min(limit));
        }
    }
    fn clear_queue(&mut self) {
        self.topology_dirty = false;
        self.retry_after_stop = false;
        self.due = None;
        self.limit = None;
    }
}

pub(super) fn submit_scan(ui: &AppWindow, state: &mut State, scan: Scan) -> Result<()> {
    let cycle = &mut state.scans;
    anyhow::ensure!(
        cycle.active.is_none() && cycle.recovery.is_none() && !state.exiting,
        "Audio check already in progress or closing"
    );
    let recovery = matches!(scan, Scan::Initialize(..));
    let before_run = matches!(scan, Scan::BeforeRun);
    cycle.serial += 1;
    let id = cycle.serial;
    cycle.clear_queue();
    ui.set_scan_queued(false);
    if let Err(error) = state.background.submit(Job::Scan(id, scan)) {
        ui.set_scanning(false);
        ui.set_devices_ready(false);
        ui.set_device_refresh_state(3);
        state.complete_cable_scan = None;
        return Err(error);
    }
    cycle.active = Some(id);
    if recovery {
        cycle.recovery = Some(id);
        ui.set_recovery_exit_available(false);
        ui.set_recovery_ready(false);
    }
    ui.set_recovering_audio(recovery);
    ui.set_scanning(true);
    if !before_run && !ui.get_running() {
        ui.set_devices_ready(false);
    }
    if ui.get_device_refresh_state() != 1 {
        ui.set_device_refresh_state(0);
    }
    Ok(())
}

pub(super) fn initialize_devices(
    ui: &AppWindow,
    state: &mut State,
    choice: Option<core_audio::RecoveryChoice>,
) -> Result<()> {
    submit_scan(ui, state, Scan::Initialize(state.data.clone(), choice))
}

pub(super) fn flush_scan(ui: &AppWindow, state: &mut State, now: Instant) {
    ui.set_scan_queued(state.scans.due.is_some());
    if !state.scans.due.is_some_and(|due| due <= now)
        || state.scans.active.is_some()
        || state.scans.recovery.is_some()
        || state.exiting
        || state.components.busy
        || ui.get_confirm_recovery_exit()
        || ui.get_busy()
    {
        return;
    }
    // Only a joined worker with an unresolved warning can request this retry.
    // Ordinary activation and device notifications remain inventory-only.
    let result = if state.scans.retry_after_stop {
        initialize_devices(ui, state, None)
    } else {
        submit_scan(ui, state, Scan::Inventory)
    };
    if let Err(error) = result {
        log::error!("Audio inventory: {error:#}");
    }
}

pub(super) fn cancel_scans(ui: &AppWindow, state: &mut State) {
    state.scans.clear_queue();
    ui.set_scan_queued(false);
    state.scans.active = None;
    state.scans.recovery = None;
    state.pending_run = None;
    ui.set_run_checking(false);
    ui.set_recovering_audio(false);
    ui.set_scanning(false);
    if ui.get_device_refresh_state() == 1 {
        ui.set_device_refresh_state(0);
    }
}

pub(super) fn finish_scan(
    ui: &AppWindow,
    state: &mut State,
    osd: &Rc<RefCell<Option<osd::Osd>>>,
    id: u64,
    result: Result<background::DeviceScan>,
) -> bool {
    if state.scans.active != Some(id) || state.exiting {
        return false;
    }
    state.scans.active = None;
    ui.set_scanning(false);
    if state.scans.due.is_some() && (state.pending_run.is_none() || state.scans.topology_dirty) {
        // Device change during the read: do not publish even a successful stale
        // result or let it rewrite the remembered endpoint before the retry.
        if let Some(run) = state.pending_run.take() {
            ui.set_run_checking(false);
            ui.set_busy(false);
            if state.hotkey_pending_audio == Some(HotkeyPendingAudio::Start) {
                state.hotkey_pending_audio = None;
            }
            report_run_problem(
                ui,
                run.origin,
                if ui.get_english() {
                    "Devices changed. Check the selection and select Run again."
                } else {
                    "دستگاه‌ها تغییر کردند. انتخاب را بررسی کن و دوباره اجرا را بزن."
                },
            );
        }
        if !ui.get_running() {
            ui.set_devices_ready(false);
        }
        return false;
    }
    if state.pending_run.is_some() {
        // A window-open request does not invalidate a fresh Run preflight.
        finish_audio_run(ui, state, osd, result);
    } else {
        apply_device_result(ui, state, result);
    }
    true
}

pub(super) fn worker_disconnected(ui: &AppWindow, state: &mut State) {
    if state.exiting || (!state.scans.pending() && state.scans.recovery.is_none()) {
        return;
    }
    let recovering = state.scans.recovery.is_some();
    if state.pending_run.is_some() {
        ui.set_busy(false);
        state.hotkey_pending_audio = None;
    }
    cancel_scans(ui, state);
    apply_device_result(
        ui,
        state,
        Err(anyhow::anyhow!("Audio discovery worker stopped")),
    );
    if recovering {
        apply_initialization_result(ui, state, Err(anyhow::anyhow!("Recovery worker stopped")));
    }
}

pub(super) fn finish_initialization(
    ui: &AppWindow,
    state: &mut State,
    id: u64,
    result: Result<bool>,
    now: Instant,
) {
    if state.scans.recovery != Some(id) || state.exiting {
        return;
    }
    if matches!(result, Ok(true)) {
        // Recovery changed the defaults. Give this observation its own ID.
        state.scans.request(now);
        ui.set_devices_ready(false);
    }
    apply_initialization_result(ui, state, result.map(|_| ()));
}
