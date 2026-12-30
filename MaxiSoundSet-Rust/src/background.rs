//! Serialize system scans and persistence away from the UI thread.
use crate::{
    audio_engine::AudioEngine,
    cable_evidence::{self, Recovery},
    conflicts, core_audio,
    settings::Settings,
};
use std::{collections::HashMap, fmt, path::{Path, PathBuf}, sync::mpsc};
use windows::{
    core::{implement, PCWSTR},
    Win32::{
        Foundation::PROPERTYKEY,
        Media::Audio::{
            eRender, DEVICE_STATE, EDataFlow, ERole, IMMDeviceEnumerator,
            IMMNotificationClient, IMMNotificationClient_Impl, MMDeviceEnumerator,
            PKEY_AudioEngine_DeviceFormat,
        },
        System::Com::{CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED},
    },
};

pub enum Scan {
    Inventory,
    BeforeRun,
    Initialize(PathBuf, Option<core_audio::RecoveryChoice>),
}

pub enum Job {
    Scan(u64, Scan),
    WatchDevices,
    Conflicts,
    Save(Settings, PathBuf),
    SaveAppUpdateNotice(crate::app_update::NoticeCache, PathBuf),
    Startup(bool, PathBuf),
    Exit(AudioEngine, Settings, PathBuf, ExitMode, bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExitMode {
    User,
    Cooperative,
    PreserveRecovery,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExitOutcome {
    Restored,
    RecoveryPreserved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CablePresence {
    Active,
    Inactive,
    Absent,
    Unknown,
}

pub struct DeviceScan {
    pub devices: Vec<core_audio::DeviceInfo>,
    pub playback_defaults: [Option<String>; 3],
    pub cable: CablePresence,
    pub stable_ids: HashMap<String, String>,
    pub incomplete: bool,
    pub default_unreadable: bool,
}

#[implement(IMMNotificationClient)]
struct DeviceNotifications(mpsc::Sender<Event>);

#[allow(non_snake_case)]
impl IMMNotificationClient_Impl for DeviceNotifications_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows::core::Result<()> {
        self.OnDeviceAdded(&PCWSTR::null())
    }
    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows::core::Result<()> {
        let _ = self.0.send(Event::TopologyChanged);
        Ok(())
    }
    fn OnDeviceRemoved(&self, id: &PCWSTR) -> windows::core::Result<()> {
        self.OnDeviceAdded(id)
    }
    fn OnDefaultDeviceChanged(&self, flow: EDataFlow, _: ERole, id: &PCWSTR) -> windows::core::Result<()> {
        if flow == eRender { self.OnDeviceAdded(id)?; }
        Ok(())
    }
    fn OnPropertyValueChanged(&self, id: &PCWSTR, key: &PROPERTYKEY) -> windows::core::Result<()> {
        if *key == PKEY_AudioEngine_DeviceFormat { self.OnDeviceAdded(id)?; }
        Ok(())
    }
}

struct DeviceWatch {
    enumerator: IMMDeviceEnumerator,
    callback: IMMNotificationClient,
}

impl DeviceWatch {
    fn new(results: mpsc::Sender<Event>) -> anyhow::Result<Self> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_INPROC_SERVER)? };
        let callback: IMMNotificationClient = DeviceNotifications(results).into();
        unsafe { enumerator.RegisterEndpointNotificationCallback(&callback)?; }
        Ok(Self { enumerator, callback })
    }
}

impl Drop for DeviceWatch {
    fn drop(&mut self) {
        let _ = unsafe { self.enumerator.UnregisterEndpointNotificationCallback(&self.callback) };
    }
}

impl CablePresence {
    fn from_inventory(inventory: &cable_evidence::Inventory) -> Self {
        let mut found_inactive = false;
        for endpoint in &inventory.endpoints {
            if cable_evidence::is_vb_cable_interface(&endpoint.interface) {
                if endpoint.active {
                    return Self::Active;
                }
                found_inactive = true;
            }
        }
        if inventory.enumeration_failed {
            Self::Unknown
        } else if found_inactive {
            Self::Inactive
        } else {
            Self::Absent
        }
    }
}

fn verified_stable_ids(mut ids: HashMap<String, String>, resolve: impl Fn(&str) -> Option<String>) -> HashMap<String, String> {
    // Count before GetDevice filtering. A duplicate property remains ambiguous
    // even if Windows happens to return only one of the two devices.
    let mut counts = HashMap::new();
    for stable in ids.values() {
        *counts.entry(stable.clone()).or_insert(0usize) += 1;
    }
    ids.retain(|id, stable| counts[stable.as_str()] == 1 && resolve(stable).as_ref() == Some(id));
    ids
}

fn scan_devices() -> anyhow::Result<DeviceScan> {
    let _com = core_audio::ComScope::new()?;
    let inventory = cable_evidence::native_inventory(true)?;
    let cable = CablePresence::from_inventory(&inventory);
    // Both playback and loopback selectors use render endpoints. Never turn
    // an unreadable role into evidence that Windows has no default.
    let mut unreadable = [false; 3];
    let playback_defaults = std::array::from_fn(|role| {
        core_audio::default_output_id(role as i32).unwrap_or_else(|error| {
            log::warn!("Read Windows playback role {role} during scan: {error:#}");
            unreadable[role] = true;
            None
        })
    });
    let multimedia = crate::audio_routing::MULTIMEDIA_ROLE as usize;
    let current = &playback_defaults[multimedia];
    let default_unreadable = unreadable[multimedia];
    let mut stable_ids = HashMap::new();
    let devices: Vec<_> = inventory.endpoints.into_iter().filter(|endpoint| endpoint.active).map(|endpoint| {
        let mut device = core_audio::DeviceInfo::from_endpoint(endpoint);
        device.system_default = current.as_deref() == Some(device.id.as_str());
        if let Ok(Some(stable)) = core_audio::endpoint_stable_id(&device.id) {
            stable_ids.insert(device.id.clone(), stable);
        }
        device
    }).collect();
    let incomplete = inventory.enumeration_failed || unreadable.contains(&true)
        || playback_defaults.iter().flatten().any(|id| !devices.iter().any(|d| &d.id == id));
    let stable_ids = if incomplete { HashMap::new() }
        else { verified_stable_ids(stable_ids, |id| core_audio::resolve_stable_id(id).ok().flatten()) };
    Ok(DeviceScan { devices, playback_defaults, cable, stable_ids, incomplete, default_unreadable })
}

#[derive(Debug)]
pub struct PendingRecovery {
    pub routes: Vec<core_audio::RouteRestore>,
    pub roles: Vec<i32>,
    pub volume: bool,
}

impl From<core_audio::RecoveryState> for PendingRecovery {
    fn from(state: core_audio::RecoveryState) -> Self {
        Self { roles: state.pending_roles(), volume: !state.volume_id.is_empty(),
            routes: if state.route_write.is_none() { state.routes } else { Vec::new() } }
    }
}

impl fmt::Display for PendingRecovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Audio recovery pending (volume={}, playback roles={:?})", self.volume, self.roles)
    }
}
impl std::error::Error for PendingRecovery {}

pub(crate) fn finish_audio_exit(
    data: &Path,
    mode: ExitMode,
    recover: impl FnOnce(&Path) -> anyhow::Result<bool>,
) -> anyhow::Result<ExitOutcome> {
    // A marker under a file can surface as NotFound on Windows.
    let metadata = std::fs::symlink_metadata(data)?;
    #[cfg(windows)]
    let reparse = {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    };
    #[cfg(not(windows))]
    let reparse = false;
    anyhow::ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink() && !reparse,
        "Audio recovery directory could not be verified. Retry Exit app."
    );
    let recovery = recover(data);
    if recovery.is_ok() && cable_evidence::recovery(data) == Recovery::Clear {
        return Ok(ExitOutcome::Restored);
    }
    if let Some(state) = core_audio::validated_recovery_state(data)? {
        if mode == ExitMode::PreserveRecovery {
            if let Err(error) = recovery {
                log::warn!("Exit app: recovery remains pending: {error:#}");
            }
            return Ok(ExitOutcome::RecoveryPreserved);
        }
        let pending = PendingRecovery::from(state);
        return Err(match recovery {
            Ok(_) => pending.into(),
            Err(error) => error.context(pending),
        });
    }
    recovery?;
    anyhow::bail!("Audio recovery changed while exit was being verified")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    fn directory(name: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("maxi-beta2-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    #[test]
    fn queued_saves_and_exit_keep_the_latest_settings() {
        let data = directory("save-order");
        let worker = Background::new();
        let mut settings = Settings::default();
        settings.target = 65;
        worker
            .submit(Job::Save(settings.clone(), data.clone()))
            .unwrap();
        settings.target = 100;
        worker
            .submit(Job::Save(settings.clone(), data.clone()))
            .unwrap();
        settings.target = 90;
        worker
            .submit(Job::Exit(AudioEngine::new(), settings, data.clone(), ExitMode::Cooperative, true))
            .unwrap();
        for _ in 0..2 {
            match worker.events.recv_timeout(Duration::from_secs(5)).unwrap() {
                Event::Saved(result) => result.unwrap(),
                _ => panic!("Save events must precede Exit"),
            }
        }
        match worker.events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Exited(_, _, result) => assert_eq!(result.unwrap(), ExitOutcome::Restored),
            _ => panic!("Exit result missing"),
        }
        assert_eq!(Settings::load(&data).unwrap().target, 90);
        std::fs::remove_dir_all(data).unwrap();
    }
    #[test]
    fn duplicate_stable_property_cannot_be_hidden_by_get_device() {
        let rows = HashMap::from([("B".into(),"S".into()),("twin".into(),"S".into()),("C".into(),"wire".into())]);
        let verified = verified_stable_ids(rows, |id| Some(if id=="S" { "B" } else { "C" }.into()));
        assert_eq!(verified,HashMap::from([("C".into(),"wire".into())]));
    }

    #[test]
    fn failed_recovery_still_reports_the_device_scan() {
        let data = directory("invalid-recovery");
        std::fs::write(data.join("recovery.json"), "invalid JSON").unwrap();
        let worker = Background::new();
        worker.submit(Job::Scan(17, Scan::Initialize(data.clone(), None))).unwrap();
        match worker.events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Devices(17, _) => (),
            _ => panic!("Local discovery must publish before the recovery attempt"),
        }
        assert!(matches!(
            worker.events.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Initialized(17, Err(_))
        ));
        assert!(data.join("recovery.json").exists());
        std::fs::remove_dir_all(data).unwrap();
    }
    #[test]
    fn exit_retries_valid_recovery_and_keeps_invalid_markers() {
        let worker = Background::new();
        let data = directory("exit-recovery");
        let marker = data.join("recovery.json");
        // The previous process stopped without deleting a marker that no longer
        // owns any Windows changes. Retrying recovery should finish that exit.
        core_audio::RecoveryState::default().save(&data).unwrap();
        assert_eq!(cable_evidence::recovery(&data), Recovery::Pending);
        worker
            .submit(Job::Exit(AudioEngine::new(), Settings::default(), data.clone(), ExitMode::Cooperative, true))
            .unwrap();
        match worker.events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Exited(_, _, result) => assert_eq!(result.unwrap(), ExitOutcome::Restored),
            _ => panic!("Exit result missing after recovery"),
        }
        assert_eq!(cable_evidence::recovery(&data), Recovery::Clear);

        let invalid_route = r#"{"volume_id":"","original_scalar":0.0,"source_id":"cable","original_defaults":["speaker"],"routes":[{"role":3,"original_id":"speaker","expected_id":"cable"}]}"#;
        std::fs::write(&marker, invalid_route).unwrap();
        assert_eq!(cable_evidence::recovery(&data), Recovery::Pending);
        worker
            .submit(Job::Exit(AudioEngine::new(), Settings::default(), data.clone(), ExitMode::PreserveRecovery, true))
            .unwrap();
        match worker.events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Exited(_, _, result) => {
                assert!(result.unwrap_err().downcast_ref::<PendingRecovery>().is_none());
            }
            _ => panic!("Exit result missing after invalid route recovery"),
        }
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), invalid_route);

        let invalid = r#"{"volume_id":"","original_scalar":3.0,"source_id":"","original_defaults":[]}"#;
        std::fs::write(&marker, invalid).unwrap();
        worker
            .submit(Job::Exit(AudioEngine::new(), Settings::default(), data.clone(), ExitMode::PreserveRecovery, true))
            .unwrap();
        match worker.events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Exited(_, _, result) => {
                assert!(result.unwrap_err().downcast_ref::<PendingRecovery>().is_none());
            }
            _ => panic!("Exit result missing after invalid recovery"),
        }
        assert_eq!(std::fs::read_to_string(marker).unwrap(), invalid);
        std::fs::remove_dir_all(data).unwrap();
    }
    #[test]
    fn exit_is_not_blocked_by_a_settings_write_failure() {
        let directory = directory("exit-save-failure");
        // Recovery is verifiably clear, while settings alone cannot be written.
        let invalid_settings = directory.join("settings.json");
        std::fs::create_dir(&invalid_settings).unwrap();
        std::fs::write(invalid_settings.join("marker.txt"), "unchanged marker").unwrap();
        let worker = Background::new();
        worker
            .submit(Job::Exit(
                AudioEngine::new(),
                Settings::default(),
                directory.clone(),
                ExitMode::Cooperative,
                true,
            ))
            .unwrap();
        match worker.events.recv_timeout(Duration::from_secs(5)).unwrap() {
            Event::Exited(_, _, result) => assert_eq!(result.unwrap(), ExitOutcome::Restored),
            _ => panic!("Exit result missing after settings failure"),
        }
        assert_eq!(
            std::fs::read_to_string(invalid_settings.join("marker.txt")).unwrap(),
            "unchanged marker"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn explicit_deferred_exit_preserves_pending_record_and_cooperative_exit_refuses_it() {
        let data = directory("deferred-exit");
        core_audio::RecoveryState {
            volume_id: "disconnected-output".into(),
            original_scalar: 0.35,
            ..Default::default()
        }.save(&data).unwrap();
        let file = data.join("recovery.json");
        let before = std::fs::read(&file).unwrap();
        fn unavailable(_: &Path) -> anyhow::Result<bool> {
            anyhow::bail!("Injected unavailable endpoint")
        }
        for mode in [ExitMode::User, ExitMode::Cooperative] {
            let error = finish_audio_exit(&data, mode, unavailable).unwrap_err();
            assert!(error.downcast_ref::<PendingRecovery>().is_some_and(|pending| pending.volume));
        }
        assert_eq!(
            finish_audio_exit(&data, ExitMode::PreserveRecovery, unavailable).unwrap(),
            ExitOutcome::RecoveryPreserved
        );
        assert_eq!(std::fs::read(&file).unwrap(), before);
        std::fs::remove_file(file).unwrap();
        std::fs::remove_dir(data).unwrap();
    }

    #[test]
    fn local_component_presence_distinguishes_installed_inactive_absent_and_unknown() {
        let mut inventory = cable_evidence::Inventory::default();
        assert_eq!(CablePresence::from_inventory(&inventory), CablePresence::Absent);
        inventory.enumeration_failed = true;
        inventory.endpoints.push(cable_evidence::Endpoint {
            id: "selected-cable".into(), name: "CABLE Input".into(),
            interface: "VB-Audio Virtual Cable".into(), active: false,
            hardware: cable_evidence::Hardware::Unknown,
        });
        assert_eq!(CablePresence::from_inventory(&inventory), CablePresence::Unknown);
        inventory.enumeration_failed = false;
        assert_eq!(CablePresence::from_inventory(&inventory), CablePresence::Inactive);
        inventory.endpoints[0].active = true;
        inventory.enumeration_failed = true;
        assert_eq!(CablePresence::from_inventory(&inventory), CablePresence::Active);
    }
}
pub enum Event {
    Initialized(u64, anyhow::Result<bool>),
    Devices(u64, anyhow::Result<DeviceScan>),
    TopologyChanged,
    Conflicts(anyhow::Result<Vec<conflicts::AudioApp>>),
    Saved(anyhow::Result<()>),
    Startup(bool, anyhow::Result<()>),
    Exited(AudioEngine, ExitMode, anyhow::Result<ExitOutcome>),
}
pub struct Background {
    pub jobs: mpsc::Sender<Job>,
    pub events: mpsc::Receiver<Event>,
}
impl Background {
    pub fn submit(&self, job: Job) -> anyhow::Result<()> {
        self.jobs
            .send(job)
            .map_err(|_| anyhow::anyhow!("Background worker is unavailable"))
    }
    pub fn new() -> Self {
        let (jobs, requests) = mpsc::channel();
        let (results, events) = mpsc::channel();
        std::thread::spawn(move || {
            // The callback belongs to the MTA and sends events only. This
            // worker can wait for jobs without pumping a COM apartment window.
            let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let mut device_watch = None;
            let mut applied_startup = None;
            let mut history_blocked = false;
            while let Ok(job) = requests.recv() {
                let event = match job {
                    Job::Scan(id, Scan::Initialize(data, choice)) => {
                        let history = core_audio::preserve_history(&data);
                        history_blocked = history.is_err();
                        if results.send(Event::Devices(id, scan_devices())).is_err() {
                            break;
                        }
                        let result = history.and_then(|_| core_audio::recover_choice(&data, choice));
                        Event::Initialized(id, result.map_err(|error| {
                            match core_audio::validated_recovery_state(&data) {
                                Ok(Some(state)) => error.context(PendingRecovery::from(state)),
                                _ => error,
                            }
                        }))
                    }
                    Job::Scan(id, Scan::Inventory | Scan::BeforeRun) => Event::Devices(id, scan_devices()),
                    Job::WatchDevices => {
                        if com.is_ok() && device_watch.is_none() {
                            match DeviceWatch::new(results.clone()) {
                                Ok(watch) => {
                                    device_watch = Some(watch);
                                    log::info!("Windows audio endpoint notifications registered");
                                }
                                Err(error) => log::warn!("Audio endpoint notifications: {error:#}"),
                            }
                        }
                        continue;
                    }
                    Job::Conflicts => Event::Conflicts(conflicts::scan()),
                    Job::Save(mut settings, data) => {
                        if let Some(enabled) = applied_startup {
                            settings.startup = enabled;
                        }
                        Event::Saved(if history_blocked {
                            Err(anyhow::anyhow!("Cannot overwrite preferences before preserving recovery history"))
                        } else { settings.save(&data) })
                    }
                    Job::SaveAppUpdateNotice(cache, data) => {
                        cache.save(&data);
                        continue;
                    }
                    Job::Startup(enabled, exe) => {
                        let result = crate::startup::matches(&exe, enabled).and_then(|same| {
                            if same {
                                Ok(())
                            } else {
                                crate::startup::apply(enabled, &exe)
                            }
                        });
                        if result.is_ok() {
                            applied_startup = Some(enabled);
                        }
                        Event::Startup(enabled, result)
                    }
                    Job::Exit(mut engine, mut settings, data, mode, save_settings) => {
                        if let Some(enabled) = applied_startup {
                            settings.startup = enabled;
                        }
                        log::info!("Exit app: restoring audio and saving settings");
                        let result = engine.shutdown().and_then(|_| finish_audio_exit(&data, mode, core_audio::recover));
                        if result.is_ok() && save_settings && !history_blocked {
                            if let Err(e) = settings.save(&data) {
                                log::error!("Saving settings on exit: {e:#}");
                            }
                        }
                        match &result {
                            Ok(ExitOutcome::Restored) => log::info!("Exit app: audio restored and background process stopped"),
                            Ok(ExitOutcome::RecoveryPreserved) => log::info!("Exit app: background process stopped; pending audio recovery preserved"),
                            Err(_) => {}
                        }
                        log::logger().flush();
                        Event::Exited(engine, mode, result)
                    }
                };
                if results.send(event).is_err() {
                    break;
                }
            }
            drop(device_watch);
            if com.is_ok() { unsafe { CoUninitialize() }; }
        });
        Self { jobs, events }
    }
}
