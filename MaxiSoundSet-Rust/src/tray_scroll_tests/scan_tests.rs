use super::*;
use background::{Event, Job, Scan};
use std::sync::mpsc::{self, Receiver};

fn fixture() -> (AppWindow, Rc<RefCell<State>>, Receiver<Job>) {
    let ui = reconnect_ui();
    let state = inert_state(
        std::env::temp_dir().join("Data"),
        Settings {
            output_id: "A".into(),
            output_stable_id: Some("stable".into()),
            ..Default::default()
        },
    );
    let (jobs, requests) = mpsc::channel();
    let (_, events) = mpsc::channel();
    state.borrow_mut().background = background::Background { jobs, events };
    (ui, state, requests)
}
fn inventory(id: &str) -> Result<background::DeviceScan> {
    let mut scan = device_scan(vec![reconnect_device(id, "Same speaker", false)]);
    scan.stable_ids.insert(id.into(), "stable".into());
    Ok(scan)
}
fn next_inventory(requests: &Receiver<Job>) -> u64 {
    match requests.try_recv().unwrap() {
        Job::Scan(id, Scan::Inventory) => id,
        _ => panic!("Expected read-only scan"),
    }
}
fn deliver(
    ui: &AppWindow,
    state: &mut State,
    id: u64,
    result: Result<background::DeviceScan>,
) -> bool {
    finish_scan(ui, state, &Rc::new(RefCell::new(None)), id, result)
}

#[test]
fn rec_id_01_all_launch_paths_scan_before_recovery_and_never_start_audio() {
    let (ui, state, requests) = fixture();
    let mut s = state.borrow_mut();
    let now = Instant::now();
    for (arg, upgrade, expected) in [
        (None, false, Launch::Manual),
        (Some("--startup"), false, Launch::Logon),
        (Some("--update-health"), true, Launch::Update),
    ] {
        let launch = Launch::from_startup(arg, upgrade);
        assert_eq!(launch, expected);
        start_device_discovery(&ui, &mut s, launch, true).unwrap();
        assert!(matches!(requests.try_recv(), Ok(Job::WatchDevices)));
        let Job::Scan(id, Scan::Initialize(_, None)) = requests.try_recv().unwrap() else {
            panic!()
        };
        assert!(ui.get_scanning() && !ui.get_devices_ready() && !ui.get_recovery_ready());
        assert!(deliver(
            &ui,
            &mut s,
            id,
            Ok(device_scan(vec![reconnect_device("B", "Speaker", false)]))
        ));
        assert!(!ui.get_scanning() && ui.get_devices_ready() && ui.get_recovering_audio());
        assert_eq!(s.settings.output_id, "A");
        assert!(
            ui.get_output_unavailable() && s.outputs.iter().any(|d| d.available && d.id == "B")
        );
        finish_initialization(&ui, &mut s, id, Err(anyhow::anyhow!("pending")), now);
        assert!(!ui.get_scanning() && !ui.get_recovery_ready() && ui.get_devices_ready());
        assert!(!run_available(&ui, &s) && !ui.get_running() && requests.try_recv().is_err());
    }
}

#[test]
fn rec_id_14_cancel_reverse_results_and_error_never_overwrite_latest() {
    let (ui, state, requests) = fixture();
    let mut s = state.borrow_mut();
    request_device_refresh(&ui, &mut s);
    let old = next_inventory(&requests);
    cancel_scans(&ui, &mut s);
    assert!(!ui.get_scanning());
    request_device_refresh(&ui, &mut s);
    let new = next_inventory(&requests);
    assert!(new > old);
    assert!(!deliver(
        &ui,
        &mut s,
        old,
        Err(anyhow::anyhow!("stale failure"))
    ));
    assert!(ui.get_scanning() && ui.get_device_refresh_state() == 1);
    assert!(deliver(&ui, &mut s, new, inventory("B")));
    assert!(!deliver(&ui, &mut s, old, inventory("A")));
    assert_eq!(s.settings.output_id, "B");
    assert_eq!(s.device_inventory[0].id, "B");
    assert!(!ui.get_scanning() && ui.get_device_refresh_state() == 2);
    request_device_refresh(&ui, &mut s);
    let id = next_inventory(&requests);
    assert!(deliver(
        &ui,
        &mut s,
        id,
        Err(anyhow::anyhow!("service unavailable"))
    ));
    assert!(!ui.get_scanning() && ui.get_device_refresh_state() == 3 && !ui.get_devices_ready());
    assert_eq!(s.settings.output_id, "B");
    request_device_refresh(&ui, &mut s);
    worker_disconnected(&ui, &mut s);
    assert!(!ui.get_scanning() && !s.scans.pending() && !ui.get_devices_ready());
}

#[test]
fn rec_id_14_burst_during_manual_refresh_and_run_is_bounded() {
    let (ui, state, requests) = fixture();
    let mut s = state.borrow_mut();
    let now = Instant::now();
    request_device_refresh(&ui, &mut s);
    let old = next_inventory(&requests);
    for i in 0..10 {
        s.scans
            .topology_changed(now + Duration::from_millis(i * 100));
    }
    assert!(!deliver(&ui, &mut s, old, inventory("stale")));
    assert_eq!(s.settings.output_id, "A");
    assert!(s.save_at.is_none());
    flush_scan(&ui, &mut s, now + Duration::from_millis(999));
    assert!(requests.try_recv().is_err());
    flush_scan(&ui, &mut s, now + Duration::from_secs(1));
    let current = next_inventory(&requests);
    assert!(ui.get_scanning());
    assert!(!deliver(&ui, &mut s, old, inventory("older")));
    assert!(ui.get_scanning());
    assert!(deliver(&ui, &mut s, current, inventory("B")));
    assert_eq!(s.settings.output_id, "B");
    assert!(requests.try_recv().is_err());
    assert!(request_audio_run(&ui, &mut s, RunOrigin::Foreground));
    let Job::Scan(run, Scan::BeforeRun) = requests.try_recv().unwrap() else {
        panic!()
    };
    s.scans.topology_changed(now);
    assert!(!deliver(&ui, &mut s, run, inventory("B")));
    assert!(
        s.pending_run.is_none() && s.starting_run.is_none() && !ui.get_busy() && !ui.get_running()
    );
    flush_scan(&ui, &mut s, now + Duration::from_millis(351));
    let next = next_inventory(&requests);
    assert!(deliver(&ui, &mut s, next, inventory("C")));
    assert_eq!(s.settings.output_id, "C");
    assert!(!ui.get_run_checking() && !ui.get_scanning());
}

#[test]
fn rec_id_01_windows_activation_while_paused_is_read_only() {
    let (ui, state, requests) = fixture();
    let mut s = state.borrow_mut();
    let name = format!("Local\\MaxiSoundSet.RecIdTest.{}", std::process::id());
    let owner = Instance::named(&name).unwrap();
    assert!(owner.owner);
    let now = Instant::now();
    ui.set_running(true);
    ui.set_paused(true);
    for _ in 0..3 {
        let second = Instance::named(&name).unwrap();
        assert!(!second.owner);
    }
    assert!(activation_received(owner.event, &mut s, now));
    assert!(!activation_received(owner.event, &mut s, now));
    flush_scan(&ui, &mut s, now);
    let id = next_inventory(&requests);
    assert!(deliver(&ui, &mut s, id, inventory("B")));
    assert!(ui.get_running() && ui.get_paused() && !ui.get_scanning());
    assert_eq!(s.settings.output_id, "A");
    assert_eq!(s.device_inventory[0].id, "B");
    assert!(s.save_at.is_none() && requests.try_recv().is_err());
    ui.set_running(false);
    ui.set_paused(false);
    s.scans.request(now);
    flush_scan(&ui, &mut s, now);
    let next = next_inventory(&requests);
    assert!(deliver(&ui, &mut s, next, inventory("B")));
    assert_eq!(s.settings.output_id, "B");
    assert!(!ui.get_running());
}

#[test]
fn rec_id_14_cancelled_initialization_after_failed_exit_can_rescan() {
    let (ui, state, requests) = fixture();
    let mut s = state.borrow_mut();
    let now = Instant::now();
    initialize_devices(&ui, &mut s, None).unwrap();
    let Job::Scan(old, Scan::Initialize(_, None)) = requests.try_recv().unwrap() else {
        panic!()
    };
    s.exiting = true;
    cancel_scans(&ui, &mut s);
    s.exiting = false;
    s.scans.request(now);
    ui.set_confirm_recovery_exit(true);
    flush_scan(&ui, &mut s, now);
    assert!(requests.try_recv().is_err() && !ui.get_scanning() && ui.get_scan_queued());
    ui.set_confirm_recovery_exit(false);
    flush_scan(&ui, &mut s, now);
    let fresh = next_inventory(&requests);
    assert!(!deliver(&ui, &mut s, old, inventory("old")));
    finish_initialization(&ui, &mut s, old, Ok(false), now);
    assert!(ui.get_scanning() && !ui.get_recovery_ready());
    assert!(deliver(&ui, &mut s, fresh, inventory("B")));
    assert!(ui.get_devices_ready() && !ui.get_scanning() && !ui.get_scan_queued());
    assert!(!ui.get_recovery_ready());
}

#[test]
fn rec_id_14_post_recovery_refresh_has_its_own_generation() {
    let (ui, state, requests) = fixture();
    let mut s = state.borrow_mut();
    let now = Instant::now();
    initialize_devices(&ui, &mut s, None).unwrap();
    let Job::Scan(id, Scan::Initialize(_, None)) = requests.try_recv().unwrap() else {
        panic!()
    };
    assert!(deliver(&ui, &mut s, id, inventory("A")));
    finish_initialization(&ui, &mut s, id, Ok(true), now);
    assert!(!run_available(&ui, &s));
    flush_scan(&ui, &mut s, now);
    let next = next_inventory(&requests);
    finish_initialization(&ui, &mut s, id, Err(anyhow::anyhow!("old")), now);
    assert!(!deliver(&ui, &mut s, id, inventory("old")));
    assert!(ui.get_scanning() && ui.get_recovery_ready());
    assert!(deliver(&ui, &mut s, next, inventory("B")));
    assert_eq!(s.settings.output_id, "B");
    assert!(run_available(&ui, &s));
}

#[test]
fn rec_id_08_empty_missing_default_and_partial_results_are_distinct() {
    let (ui, state, requests) = fixture();
    let mut s = state.borrow_mut();
    let empty = device_scan(vec![]);
    let mut missing = device_scan(vec![reconnect_device("B", "Speaker", false)]);
    missing.playback_defaults = [None, None, None];
    missing.devices[0].system_default = false;
    let mut partial = device_scan(vec![]);
    partial.incomplete = true;
    partial.cable = background::CablePresence::Unknown;
    for (scan, status, notice) in [(empty, 1, 2), (missing, 2, 2), (partial, 0, 4)] {
        request_device_refresh(&ui, &mut s);
        let id = next_inventory(&requests);
        assert!(deliver(&ui, &mut s, id, Ok(scan)));
        assert_eq!(ui.get_inventory_status(), status);
        assert_eq!(ui.get_device_refresh_state(), notice);
        assert_eq!(s.settings.output_id, "A");
        assert!(!ui.get_scanning());
    }
    assert!(s.complete_cable_scan.is_none());
}

#[test]
#[ignore = "Read-only Windows discovery with an isolated, empty Data directory"]
fn rec_id_01_native_worker() -> Result<()> {
    let ui = reconnect_ui();
    let data = std::env::temp_dir().join(format!("rec-id-native-{}", std::process::id()));
    fs::create_dir(&data)?;
    let state = inert_state(data.clone(), Settings::default());
    let mut s = state.borrow_mut();
    let read = || {
        [0, 1, 2]
            .map(core_audio::default_output_id)
            .into_iter()
            .collect::<Result<Vec<_>>>()
    };
    let before = read()?;
    for launch in [Launch::Manual, Launch::Logon, Launch::Update] {
        start_device_discovery(&ui, &mut s, launch, false)?;
        let Event::Devices(id, result) =
            s.background.events.recv_timeout(Duration::from_secs(10))?
        else {
            panic!()
        };
        let scan = result?;
        anyhow::ensure!(
            scan.playback_defaults.as_slice() == before.as_slice(),
            "Playback defaults changed"
        );
        println!(
            "{launch:?} generation {id}, active render count {}, incomplete {}",
            scan.devices.len(),
            scan.incomplete
        );
        assert!(deliver(&ui, &mut s, id, Ok(scan)));
        let Event::Initialized(recovery_id, result) =
            s.background.events.recv_timeout(Duration::from_secs(10))?
        else {
            panic!()
        };
        assert_eq!(id, recovery_id);
        assert!(matches!(result, Ok(false)));
        finish_initialization(&ui, &mut s, id, result, Instant::now());
        assert!(ui.get_devices_ready() && !ui.get_scanning() && !ui.get_running());
    }
    anyhow::ensure!(before == read()?, "Playback roles changed");
    fs::remove_dir(data)?;
    Ok(())
}
