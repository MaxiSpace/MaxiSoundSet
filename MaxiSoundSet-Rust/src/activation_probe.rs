use super::*;
use anyhow::ensure;
use std::process::{Child, Command};
use windows::{core::PCWSTR, Win32::System::StationsAndDesktops::*};

pub struct Probe {
    key: String,
    mode: String,
}

pub fn start(args: &[String]) -> Result<Option<Probe>> {
    if args.get(1).map(String::as_str) != Some("--activation-probe") {
        return Ok(None);
    }
    ensure!(
        args.len() == 4 && args[2].len() == 32 && args[2].bytes().all(|b| b.is_ascii_hexdigit()),
        "Expected a unique 32-digit hex key"
    );
    ensure!(
        matches!(args[3].as_str(), "idle" | "running" | "paused"),
        "Invalid probe mode"
    );
    Ok(Some(Probe {
        key: args[2].clone(),
        mode: args[3].clone(),
    }))
}

// The UI thread owns this desktop until process exit. Never switch the input desktop.
pub fn isolate_desktop(key: &str) -> Result<()> {
    let name = core_audio::wide(&format!("MaxiProbe{key}"));
    unsafe {
        let desktop = CreateDesktopW(
            PCWSTR(name.as_ptr()),
            PCWSTR::null(),
            None,
            DESKTOP_CONTROL_FLAGS(0),
            0x01ff,
            None,
        )?;
        SetThreadDesktop(desktop)?;
    }
    Ok(())
}

fn playback() -> Result<Vec<Option<(String, f32, bool)>>> {
    use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED};
    std::thread::spawn(|| {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
        }
        let result = (0..3)
            .map(|role| {
                core_audio::default_output_id(role)?
                    .map(|id| {
                        let endpoint = core_audio::Endpoint::new(&id)?;
                        Ok((id, endpoint.scalar()?, endpoint.muted()?))
                    })
                    .transpose()
            })
            .collect();
        unsafe {
            CoUninitialize();
        }
        result
    })
    .join()
    .map_err(|_| anyhow::anyhow!("Playback read failed"))?
}

type Outcome = Rc<RefCell<Option<Result<()>>>>;

impl Probe {
    pub fn run(
        self,
        ui: &AppWindow,
        state: &Rc<RefCell<State>>,
        native: &Rc<RefCell<Option<native_tray::Tray>>>,
    ) -> (slint::Timer, Outcome) {
        let timer = slint::Timer::default();
        let outcome = Outcome::default();
        let result = outcome.clone();
        let ui = ui.as_weak();
        let state = state.clone();
        state.borrow_mut().engine.install_probe(self.mode != "idle");
        let native = native.clone();
        let started = Instant::now();
        let mut baseline = None;
        let mut child: Option<Child> = None;
        let mut child_pid = 0;
        let mut exit = None;
        let mut hidden = false;
        timer.start(slint::TimerMode::Repeated, Duration::from_millis(20), move || {
            let mut check = || -> Result<bool> {
                let ui = ui.upgrade().context("Window lost")?;
                let s = state.borrow();
                ensure!(started.elapsed() < Duration::from_secs(15), "Timeout: hidden={hidden}, second={child_pid}, scan={}, visible={}", s.scans.generation(), ui.window().is_visible());
                if baseline.is_none() {
                    if native.borrow().is_none() || s.scans.pending() || s.scans.recovery.is_some() { return Ok(false); }
                    ensure!(ui.get_devices_ready() && ui.get_recovery_ready() && s.complete_cable_scan.is_some(), "Startup scan failed");
                    ensure!(ui.window().is_visible() && s.scans.generation() == 1, "Expected first scan and visible window");
                    ui.set_running(self.mode != "idle");
                    ui.set_paused(self.mode == "paused");
                    s.engine.controls.paused.store(ui.get_paused(), std::sync::atomic::Ordering::Relaxed);
                    baseline = Some((fs::read(s.data.join("settings.json"))?, playback()?));
                    native_tray::post_own_close()?;
                    return Ok(false);
                }
                if !hidden {
                    if ui.window().is_visible() { return Ok(false); }
                    hidden = true;
                    let process = Command::new(std::env::current_exe()?)
                        .args(["--activation-probe", &self.key, &self.mode]).spawn()?;
                    child_pid = process.id();
                    child = Some(process);
                }
                if exit.is_none() {
                    exit = child.as_mut().unwrap().try_wait()?;
                }
                if let Some(status) = exit { ensure!(status.success(), "Second process: {status}"); }
                let generation = s.scans.generation();
                ensure!(generation <= 2 && s.scans.recovery.is_none(), "Unexpected scan or recovery");
                ensure!(ui.get_running() == (self.mode != "idle") && ui.get_paused() == (self.mode == "paused"), "Audio state changed");
                ensure!(s.engine.controls.paused.load(std::sync::atomic::Ordering::Relaxed) == ui.get_paused() && s.engine.probe_intact(ui.get_running()), "Engine state changed");
                ensure!(s.settings.output_id == "probe-absent" && s.settings.default_volume == 37 && ui.get_target() == 37, "Preferences changed");
                if generation < 2 || s.scans.pending() || exit.is_none() || !ui.window().is_visible() { return Ok(false); }
                ensure!(ui.get_devices_ready() && !ui.get_scanning() && s.complete_cable_scan.is_some(), "Incomplete refresh");
                ensure!(s.outputs.get(ui.get_output_index() as usize).is_some_and(|o| o.id == "probe-absent" && !o.available), "Lost absent device");
                let (settings, roles) = baseline.as_ref().unwrap();
                ensure!(&fs::read(s.data.join("settings.json"))? == settings && s.save_at.is_none(), "Settings write");
                ensure!(&playback()? == roles, "Playback defaults, mute or volume changed");
                let receipt = serde_json::json!({
                    "mode": self.mode, "owner": std::process::id(), "second": child_pid,
                    "exit": 0, "hidden_then_visible": hidden, "generations": [1,2],
                    "active_outputs": s.device_inventory.len(), "engine_start_attempts": 0,
                    "worker_unchanged": true, "paused": ui.get_paused(),
                    "settings_identical": true, "absent_output_retained": true, "target": ui.get_target(),
                    "roles_volume_mute_unchanged": true, "synthetic_audio": true
                });
                fs::write(s.data.join("receipt.json"), receipt.to_string())?;
                Ok(true)
            };
            let finish = match check() {
                Ok(false) => return,
                Ok(true) => Ok(()),
                Err(e) => Err(e),
            };
            *result.borrow_mut() = Some(finish);
            let _ = slint::quit_event_loop();
        });
        (timer, outcome)
    }
}
