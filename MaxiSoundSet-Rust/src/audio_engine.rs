use crate::{
    audio_routing::{self, FULL_ROLES, MULTIMEDIA_ROLE},
    cable_evidence::{self, Recovery},
    core_audio::{
        self, CaptureStream, ComScope, Endpoint, RecoveryGuard, RecoveryState, RenderStream,
    },
    dsp::{self, DspConfig, MeterReading, Normalizer, SampleQueue},
    settings::Settings,
};
use anyhow::{Context, Result};
use std::{
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc::{self, Receiver, Sender},
        Arc, Mutex,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

pub struct Controls {
    pub target: AtomicI32,
    pub boost: AtomicI32,
    pub speed: AtomicI32,
    pub intensity: AtomicI32,
    pub profile: AtomicI32,
    pub leveling: AtomicBool,
    pub treble_smoothing: AtomicBool,
    pub eq_bands: [AtomicI32; 10],
    pub paused: AtomicBool,
    pub stop: AtomicBool,
}
impl Controls {
    fn new() -> Self {
        Self {
            target: AtomicI32::new(100),
            boost: AtomicI32::new(24),
            speed: AtomicI32::new(1),
            intensity: AtomicI32::new(1),
            profile: AtomicI32::new(1),
            leveling: AtomicBool::new(true),
            treble_smoothing: AtomicBool::new(true),
            eq_bands: std::array::from_fn(|_| AtomicI32::new(0)),
            paused: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        }
    }
    fn dsp_config(&self) -> DspConfig {
        DspConfig {
            target: self.target.load(Ordering::Relaxed),
            boost_db: self.boost.load(Ordering::Relaxed),
            speed: self.speed.load(Ordering::Relaxed),
            intensity: self.intensity.load(Ordering::Relaxed),
            profile: self.profile.load(Ordering::Relaxed),
            leveling: self.leveling.load(Ordering::Relaxed),
            treble_smoothing: self.treble_smoothing.load(Ordering::Relaxed),
            eq_bands: std::array::from_fn(|i| {
                self.eq_bands[i].load(Ordering::Relaxed) as f32 / 10.
            }),
            enabled: !self.paused.load(Ordering::Relaxed),
        }
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MeasurementSource {
    Sampled,
    PeakEstimate,
    #[default]
    Unavailable,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CaptureState {
    #[default]
    AwaitingPackets,
    CaptureUnavailable,
    NoRecentPackets,
    ZeroSamples,
    NonzeroSamples,
    NonfiniteSamples,
}

#[derive(Clone, Copy, Debug, Default)]
struct CaptureReading {
    binding: Option<Instant>,
    state: CaptureState,
    packets: u64,
    nonzero_packets: u64,
}

struct CaptureObservation {
    binding: Instant,
    available: bool,
    last_packet: Option<Duration>,
    packets: u64,
    nonzero_packets: u64,
    last_state: CaptureState,
}
impl Default for CaptureObservation {
    fn default() -> Self {
        Self { binding: Instant::now(), available: true, last_packet: None, packets: 0, nonzero_packets: 0, last_state: CaptureState::AwaitingPackets }
    }
}
impl CaptureObservation {
    // Only call for decoded capture data, before DSP. Synthetic queue padding
    // and an empty GetBuffer result are not evidence of received audio.
    fn record(&mut self, frames: usize, samples: &[f32]) {
        self.record_at(self.binding.elapsed(), frames, samples);
    }
    fn record_at(&mut self, now: Duration, frames: usize, samples: &[f32]) {
        if frames == 0 { return; }
        self.last_packet = Some(now);
        self.last_state = CaptureState::ZeroSamples;
        for sample in samples {
            if !sample.is_finite() { self.last_state = CaptureState::NonfiniteSamples; }
            else if *sample != 0.0 {
                self.last_state = CaptureState::NonzeroSamples;
                break;
            }
        }
        self.packets = self.packets.saturating_add(1);
        if self.last_state == CaptureState::NonzeroSamples {
            self.nonzero_packets = self.nonzero_packets.saturating_add(1);
        }
    }
    fn reading(&self) -> CaptureReading {
        self.reading_at(self.binding.elapsed())
    }
    fn reading_at(&self, now: Duration) -> CaptureReading {
        CaptureReading {
            binding: Some(self.binding),
            state: if !self.available { CaptureState::CaptureUnavailable }
                else if self.packets == 0 { CaptureState::AwaitingPackets }
                else if now.saturating_sub(self.last_packet.unwrap_or_default()) > Duration::from_millis(250) { CaptureState::NoRecentPackets }
                else { self.last_state },
            packets: self.packets,
            nonzero_packets: self.nonzero_packets,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct DiagnosticState {
    capture: CaptureState,
    measurement: MeasurementSource,
    paused: bool,
    muted: bool,
    silent: bool,
}
#[derive(Default)]
pub struct DiagnosticTransitions {
    binding: Option<Instant>,
    reported: Option<DiagnosticState>,
    reported_at: Duration,
    saw_packet: bool,
    saw_nonzero: bool,
}
impl DiagnosticTransitions {
    fn should_report(&mut self, now: Duration, value: &AudioSnapshot, paused: bool) -> bool {
        if self.binding != value.capture.binding {
            *self = Self { binding: value.capture.binding, ..Default::default() };
        }
        if self.binding.is_none() { return false; }
        let state = DiagnosticState { capture: value.capture.state,
            measurement: value.source, paused, muted: value.muted, silent: value.silent };
        let milestone = (value.capture.packets > 0 && !self.saw_packet)
            || (value.capture.nonzero_packets > 0 && !self.saw_nonzero);
        let lifecycle = self.reported.is_none_or(|previous| previous.paused != paused);
        // Compare to the last report, not the last poll: a persistent recovery
        // during the cooldown is emitted later. Quiet fluctuations coalesce.
        if lifecycle || milestone || (self.reported != Some(state)
            && now.saturating_sub(self.reported_at) >= Duration::from_secs(1)) {
            self.reported = Some(state);
            self.reported_at = now;
            self.saw_packet |= value.capture.packets > 0;
            self.saw_nonzero |= value.capture.nonzero_packets > 0;
            true
        } else { false }
    }
    // Called by the existing UI snapshot timer, never by the audio packet loop.
    pub fn report(&mut self, now: Duration, value: &AudioSnapshot, paused: bool) {
        if self.should_report(now, value, paused) {
            log::info!("Audio observation: capture={:?}, packets={}, finite_nonzero_packets={}, measurement={:?}, paused={}, muted={}, quiet={}",
                value.capture.state, value.capture.packets, value.capture.nonzero_packets,
                value.source, paused, value.muted, value.silent);
        }
    }
}

#[derive(Clone, Copy, Default)]
pub struct AudioSnapshot {
    pub meters: MeterReading,
    pub muted: bool,
    pub silent: bool,
    pub reference: f32,
    pub source: MeasurementSource,
    capture: CaptureReading,
}
impl AudioSnapshot {
    pub fn captured_nonzero_packets(&self) -> u64 { self.capture.nonzero_packets }
}
#[derive(Debug)]
pub enum AudioEvent {
    PhysicalOutput(String),
    Started,
    Stopped,
    Error(String),
    DeviceInvalidated(String),
    RestoreWarning(String),
}

#[derive(Debug)]
struct PlaybackRouteChanged;

impl std::fmt::Display for PlaybackRouteChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The managed Windows playback route needs to be rechecked")
    }
}

impl std::error::Error for PlaybackRouteChanged {}

fn endpoint_invalidated(error: &anyhow::Error) -> bool {
    use windows::Win32::Media::Audio::{
        AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
    };
    error.chain().any(|cause| cause.downcast_ref::<windows::core::Error>()
        .is_some_and(|error| [AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED,
            AUDCLNT_E_SERVICE_NOT_RUNNING].contains(&error.code())))
}

fn engine_error_event(error: &anyhow::Error) -> AudioEvent {
    let message = format!("{error:#}");
    if endpoint_invalidated(error) || error.is::<PlaybackRouteChanged>() {
        AudioEvent::DeviceInvalidated(message)
    } else {
        AudioEvent::Error(message)
    }
}
pub struct AudioEngine {
    pub controls: Arc<Controls>,
    pub snapshot: Arc<Mutex<AudioSnapshot>>,
    events: Receiver<AudioEvent>,
    sender: Sender<AudioEvent>,
    worker: Option<JoinHandle<()>>,
    #[cfg(feature = "activation-probe")]
    probe_starts: Option<usize>,
}
impl AudioEngine {
    pub fn new() -> Self {
        let (sender, events) = mpsc::channel();
        Self {
            controls: Arc::new(Controls::new()),
            snapshot: Arc::new(Mutex::new(AudioSnapshot::default())),
            sender,
            events,
            worker: None,
            #[cfg(feature = "activation-probe")]
            probe_starts: None,
        }
    }
    pub fn update(&self, s: &Settings) {
        self.controls.target.store(
            s.target.clamp(0, if s.mode == 0 { 100 } else { 200 }),
            Ordering::Relaxed,
        );
        for (control, gain) in self.controls.eq_bands.iter().zip(s.eq_bands) {
            control.store(
                (gain.clamp(-12., 12.) * 10.).round() as i32,
                Ordering::Relaxed,
            );
        }
        self.controls.boost.store(s.boost_db, Ordering::Relaxed);
        self.controls.speed.store(s.speed, Ordering::Relaxed);
        self.controls
            .intensity
            .store(s.intensity, Ordering::Relaxed);
        self.controls.profile.store(s.profile, Ordering::Relaxed);
        self.controls.leveling.store(s.leveling, Ordering::Relaxed);
        self.controls
            .treble_smoothing
            .store(s.treble_smoothing, Ordering::Relaxed);
    }
    pub fn start(&mut self, settings: Settings, data: PathBuf) -> Result<()> {
        #[cfg(feature = "activation-probe")]
        if let Some(count) = &mut self.probe_starts {
            *count += 1;
            anyhow::bail!("Playback is disabled in the activation probe");
        }
        if self.worker.as_ref().is_some_and(|h| !h.is_finished()) {
            anyhow::bail!("Audio engine is already running");
        }
        let _ = self.join_worker();
        self.events.try_iter().for_each(drop);
        self.update(&settings);
        self.controls.paused.store(false, Ordering::Relaxed);
        self.controls.stop.store(false, Ordering::Relaxed);
        let controls = self.controls.clone();
        let snapshot = self.snapshot.clone();
        let events = self.sender.clone();
        self.worker = Some(thread::Builder::new().name("Maxi Audio".into()).spawn(move || {
            let result = (|| -> Result<()> {
                let _com = ComScope::new()?;
                core_audio::recover(&data).context("Previous audio settings could not be recovered before Run")?;
                if controls.stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                if settings.mode == 1 {
                    run_full(&settings, &data, &controls, &snapshot, &events)
                } else {
                    run_system(&settings, &data, &controls, &snapshot, &events)
                }
            })();
            if let Err(error) = result {
                log::error!("Audio engine error: {error:#}");
                let _ = events.send(engine_error_event(&error));
            }
            if let Some(warning) = recovery_warning(&data) {
                let _ = events.send(AudioEvent::RestoreWarning(warning));
            }
            let final_snapshot = *snapshot.lock().unwrap_or_else(|p| p.into_inner());
            log::info!("Audio engine stopped: last_published_snapshot capture={:?}, packets={}, finite_nonzero_packets={}, measurement={:?}; resetting observation", final_snapshot.capture.state, final_snapshot.capture.packets, final_snapshot.capture.nonzero_packets, final_snapshot.source);
            self::snapshot(&snapshot, AudioSnapshot::default());
        })?);
        Ok(())
    }
    pub fn stop(&self) {
        self.controls.stop.store(true, Ordering::Relaxed);
    }
    #[cfg(feature = "activation-probe")]
    pub fn install_probe(&mut self, running: bool) {
        self.probe_starts = Some(0);
        if running {
            let controls = self.controls.clone();
            self.worker = Some(thread::spawn(move || {
                while !controls.stop.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_millis(10));
                }
            }));
        }
    }
    #[cfg(feature = "activation-probe")]
    pub fn probe_intact(&self, running: bool) -> bool {
        self.probe_starts == Some(0)
            && self.worker.as_ref().is_some_and(|h| !h.is_finished()) == running
            && !self.controls.stop.load(Ordering::Relaxed)
    }
    pub fn awaiting_stop(&self) -> bool {
        self.worker.is_some() && self.controls.stop.load(Ordering::Relaxed)
    }
    pub fn pause(&self) -> bool {
        let value = !self.controls.paused.load(Ordering::Relaxed);
        self.controls.paused.store(value, Ordering::Relaxed);
        log::info!("Audio {}", if value { "paused" } else { "resumed" });
        value
    }
    pub fn poll(&mut self) -> Vec<AudioEvent> {
        if self.worker.as_ref().is_some_and(JoinHandle::is_finished) {
            let _ = self.join_worker();
        }
        // A start notification queued before a timed-out Exit must not
        // re-enable the controls while the worker is still shutting down.
        let stopping = self.controls.stop.load(Ordering::Relaxed);
        self.events.try_iter()
            .filter(|event| !stopping || !matches!(event, AudioEvent::Started))
            .collect()
    }
    pub fn shutdown(&mut self) -> Result<()> {
        self.stop();
        let deadline = Instant::now() + Duration::from_secs(5);
        while self.worker.as_ref().is_some_and(|h| !h.is_finished()) {
            anyhow::ensure!(
                Instant::now() < deadline,
                "Audio device is taking too long to stop. Please retry Exit app."
            );
            thread::sleep(Duration::from_millis(10));
        }
        self.join_worker()
    }

    fn join_worker(&mut self) -> Result<()> {
        let Some(worker) = self.worker.take() else { return Ok(()); };
        let result = worker.join().map_err(|_| anyhow::anyhow!("Audio worker panicked"));
        if let Err(error) = &result {
            log::error!("{error:#}");
            snapshot(&self.snapshot, AudioSnapshot::default());
            let _ = self.sender.send(AudioEvent::Error(format!("{error:#}")));
            let _ = self.sender.send(AudioEvent::RestoreWarning(
                "Audio worker failed before recovery could be verified.".into(),
            ));
        }
        let _ = self.sender.send(AudioEvent::Stopped);
        result
    }
}
impl Drop for AudioEngine {
    fn drop(&mut self) {
        if let Err(e) = self.shutdown() {
            log::error!("Shutdown: {e:#}");
        }
    }
}

fn recovery_warning(data: &Path) -> Option<String> {
    match cable_evidence::recovery(data) {
        Recovery::Clear => None,
        Recovery::Invalid => Some("The audio recovery file is invalid.".into()),
        Recovery::Unknown => Some("The audio recovery file could not be read.".into()),
        Recovery::Pending => match core_audio::validated_recovery_state(data) {
            Ok(None) => None,
            Ok(Some(_)) => Some(
                "Audio restoration remains pending. Reconnect the previous device or review playback defaults in Windows sound settings.".into(),
            ),
            Err(error) => Some(format!("The audio recovery file could not be validated: {error:#}")),
        },
    }
}

fn snapshot(store: &Mutex<AudioSnapshot>, value: AudioSnapshot) {
    let mut current = store.lock().unwrap_or_else(|p| p.into_inner());
    *current = value;
}

fn measurement_source(
    capture_available: bool,
    has_packet: bool,
    packet_age: Duration,
    fallback: bool,
) -> MeasurementSource {
    if fallback {
        MeasurementSource::PeakEstimate
    } else if capture_available && has_packet && packet_age <= Duration::from_millis(250) {
        MeasurementSource::Sampled
    } else {
        MeasurementSource::Unavailable
    }
}

fn uses_peak_fallback(capture_available: bool, packet_age: Duration, peak: f32) -> bool {
    !capture_available || (packet_age > Duration::from_millis(250) && peak > 0.001)
}

fn render_defaults() -> Result<[String; 3]> {
    Ok([
        core_audio::default_id(0).context("Read Windows Console playback default")?,
        core_audio::default_id(MULTIMEDIA_ROLE).context("Read Windows Multimedia playback default")?,
        core_audio::default_id(2).context("Read Windows Communications playback default")?,
    ])
}

fn selected_output_default(
    settings: &Settings,
    defaults: Option<&[String; 3]>,
    read_default: impl FnOnce(i32) -> Result<String>,
) -> Result<Option<String>> {
    if !settings.output_id.is_empty() {
        return Ok(None);
    }
    if let Some(defaults) = defaults {
        return Ok(Some(defaults[MULTIMEDIA_ROLE as usize].clone()));
    }
    read_default(MULTIMEDIA_ROLE)
        .map(Some)
        .context("Read Windows Multimedia playback default")
}

pub(crate) fn verify_full_route(source: &str, mut read_default: impl FnMut(i32) -> Result<String>) -> Result<()> {
    (|| {
        for role in FULL_ROLES {
            let current = read_default(role)
                .with_context(|| format!("Read managed Windows playback role {role}"))?;
            anyhow::ensure!(current == source, "Managed Windows playback role {role} is on {current:?}");
        }
        Ok(())
    })().context(PlaybackRouteChanged)
}

fn log_effective_route(mode: &str, source: &str, output: &str, auto_route: bool) {
    // Explicit start/rebind boundary only; failure is diagnostic and must not
    // change routing or prevent audio from starting.
    match core_audio::default_id(MULTIMEDIA_ROLE) {
        Ok(default) => log::info!("Audio effective route: mode={mode}, capture_id={source:?}, output_id={output:?}, auto_route={auto_route}, Windows_multimedia_default={default:?}"),
        Err(error) => log::warn!("Audio effective route: mode={mode}, capture_id={source:?}, output_id={output:?}, auto_route={auto_route}, Windows multimedia default query unavailable: {error:#}"),
    }
    log::info!("Capture observations describe decoded packets, not audibility. No packets or zero-valued packets alone do not establish a device fault; measurement=PeakEstimate is not sampled audio.");
}
fn run_system(
    s: &Settings,
    data: &Path,
    controls: &Controls,
    store: &Mutex<AudioSnapshot>,
    events: &Sender<AudioEvent>,
) -> Result<()> {
    let devices = core_audio::devices().context("Scan active playback endpoints before Windows Run")?;
    let can_route = s.auto_route && audio_routing::selected_cable(s, &devices, &s.source_id);
    let defaults = can_route.then(render_defaults).transpose()?;
    let default = selected_output_default(s, defaults.as_ref(), core_audio::default_id)?;
    let id = audio_routing::resolve_output(s, &devices, default.as_deref())?;
    let mut ep = Endpoint::new(&id).with_context(|| format!("Open Windows playback endpoint {id}"))?;
    let mut original = ep.scalar().context("Read Windows playback master volume")?;
    // On every exit, drop the stream before the guard restores the endpoint.
    let mut recovery;
    let mut capture = start_windows_detector(&ep.id)?;
    let mut detector = capture
        .as_ref()
        .map(|c| crate::loudness::Detector::new(c.format.rate, c.format.channels));
    let mut samples = Vec::new();
    let mut leveler = dsp::WindowsLeveler::default();
    let (mut min, mut max, mut step) = ep.range().context("Read Windows playback volume range")?;
    let mut device_check = Instant::now();
    let mut last = Instant::now();
    let mut last_audio = Instant::now() - Duration::from_secs(1);
    let mut last_packet = Instant::now();
    let mut has_packet = false;
    let mut captured = CaptureObservation { available: capture.is_some(), ..Default::default() };
    let mut last_debug = Instant::now();
    let mut engaged = false;
    let mut was_zero = false;
    if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
    recovery = RecoveryGuard::new(
        RecoveryState {
            volume_id: id,
            original_scalar: original,
            ..Default::default()
        },
        data,
    )?;
    if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
    if let Some(defaults) = defaults.as_ref() {
        let routes = audio_routing::windows_routes(s, &devices, defaults, &ep.id);
        if !routes.is_empty() {
            recovery.route_roles(routes, defaults).context("Normalize Windows playback defaults")?;
        }
    }
    if s.output_id.is_empty() {
        let current = core_audio::default_id(MULTIMEDIA_ROLE).context("Verify Windows Multimedia playback default")?;
        anyhow::ensure!(current == ep.id,
            "{}", audio_routing::guidance(s.english));
    }
    if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
    // Retain normalization only after all startup operations succeed. A failed
    // durable commit still rolls the changed roles back to actual originals.
    if !recovery.state.routes.is_empty() { recovery.replace_routes(Vec::new())?; }
    log::info!(
        "Windows shared-scale leveler started: device={}, target={}, loopback={}",
        ep.id,
        s.target,
        capture.is_some()
    );
    log_effective_route("Windows", &ep.id, &ep.id, s.auto_route);
    if audio_routing::playback(&devices, &ep.id).is_some_and(|d| d.verified_physical) {
        let _ = events.send(AudioEvent::PhysicalOutput(ep.id.clone()));
    }
    let _ = events.send(AudioEvent::Started);
    while !controls.stop.load(Ordering::Relaxed) {
        let dt = last.elapsed().as_secs_f64().clamp(0.001, 0.1);
        last = Instant::now();
        let intensity = controls.intensity.load(Ordering::Relaxed);
        if s.output_id.is_empty() && device_check.elapsed() > Duration::from_secs(1) {
            device_check = Instant::now();
            let id = core_audio::default_id(MULTIMEDIA_ROLE)
                .context("Read Windows Multimedia playback default while running")
                .context(PlaybackRouteChanged)?;
            if id != ep.id {
                let devices = core_audio::devices()?;
                // A new cable default has no forwarder in Windows mode. Stop
                // before opening/actuating it; a fresh Run can normalize safely.
                audio_routing::playback(&devices, &id)
                    .context(audio_routing::guidance(s.english))
                    .context(PlaybackRouteChanged)?;
                drop(capture.take());
                recovery.restore()?;
                if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
                ep = Endpoint::new(&id).with_context(|| format!("Open new Windows playback endpoint {id}"))?;
                original = ep.scalar().context("Read new Windows playback master volume")?;
                recovery = RecoveryGuard::new(
                    RecoveryState {
                        volume_id: id,
                        original_scalar: original,
                        ..Default::default()
                    },
                    data,
                )?;
                capture = start_windows_detector(&ep.id)?;
                detector = capture
                    .as_ref()
                    .map(|c| crate::loudness::Detector::new(c.format.rate, c.format.channels));
                leveler = dsp::WindowsLeveler::default();
                (min, max, step) = ep.range().context("Read new Windows playback volume range")?;
                engaged = false;
                was_zero = false;
                last_audio = Instant::now() - Duration::from_secs(1);
                last_packet = Instant::now();
                has_packet = false;
                captured = CaptureObservation { available: capture.is_some(), ..Default::default() };
                log::info!("Following new default output: {}", ep.id);
                log_effective_route("Windows", &ep.id, &ep.id, s.auto_route);
                if audio_routing::playback(&devices, &ep.id).is_some_and(|d| d.verified_physical) {
                    let _ = events.send(AudioEvent::PhysicalOutput(ep.id.clone()));
                }
            }
        }
        let mut measured = false;
        if let Some(c) = capture.as_ref() {
            while c.next_packet().context("Poll Windows loopback capture")? > 0
                && !controls.stop.load(Ordering::Relaxed)
            {
                let frames = c.read(&mut samples).context("Read Windows loopback capture")?;
                captured.record(frames, &samples);
                if let Some(d) = detector.as_mut() {
                    d.block(&samples, c.format.rate, c.format.channels);
                }
                measured = true;
                last_packet = Instant::now();
                has_packet = true;
            }
        }
        if controls.stop.load(Ordering::Relaxed) { break; }
        let peak = ep.peak()?;
        let muted = ep.muted()?;
        let packet_age = last_packet.elapsed();
        let fallback = uses_peak_fallback(capture.is_some(), packet_age, peak);
        let source = measurement_source(capture.is_some(), has_packet, packet_age, fallback);
        let (rms, level, may_boost, returning) = if fallback {
            let rms = peak as f64 / std::f64::consts::SQRT_2;
            leveler.update_with_intensity(
                rms,
                dt,
                controls.target.load(Ordering::Relaxed),
                controls.speed.load(Ordering::Relaxed),
                intensity,
            );
            (rms, leveler.level, true, false)
        } else if let Some(d) = detector.as_ref() {
            (
                d.rms,
                d.programme.level,
                d.programme.may_boost(),
                d.programme.recovering_after_pause(),
            )
        } else {
            (0., 0., false, false)
        };
        let active = (measured || fallback) && rms > 0.001;
        if active {
            last_audio = Instant::now();
        }
        let target = controls.target.load(Ordering::Relaxed).clamp(0, 100);
        let paused = controls.paused.load(Ordering::Relaxed);
        let leveling = controls.leveling.load(Ordering::Relaxed);
        let mut at_ceiling = false;
        let mut guarded = false;
        if paused {
            if (ep.scalar()? - original).abs() > 0.001 {
                recovery.set_scalar(&ep, original)?;
            }
            engaged = false;
            leveler.correction = 0.;
        } else if target == 0 {
            if ep.scalar()? > 0. {
                recovery.set_scalar(&ep, 0.)?;
            }
            was_zero = true;
        } else if !leveling {
            let desired = target as f32 / 100.;
            if (ep.scalar()? - desired).abs() > 0.001 {
                recovery.set_scalar(&ep, desired)?;
            }
            engaged = false;
            was_zero = false;
            leveler.correction = 0.;
        } else {
            if !engaged || was_zero {
                // Target is a common loudness index; native gain is its actuator/ceiling.
                // In silence use the corresponding percentage until actual samples arrive.
                recovery.set_scalar(&ep, target as f32 / 100.)?;
                leveler.correction = (ep.db()? - max) as f64;
                engaged = true;
                was_zero = false;
            }
            if active && !muted {
                let gain = if fallback {
                    leveler.correction
                } else {
                    leveler.update_measured_with_intensity_after_pause(
                        level,
                        rms,
                        may_boost,
                        returning,
                        dt,
                        target,
                        controls.speed.load(Ordering::Relaxed),
                        intensity,
                    )
                };
                let guard = dsp::target_db(target) + dsp::dynamic_headroom_db(intensity) - dsp::db(rms);
                guarded = gain > guard + 0.25;
                let desired = gain.min(guard);
                at_ceiling = leveler.wanted > 0.25;
                let next = (desired + max as f64).clamp(min as f64, max as f64);
                leveler.constrain((min - max) as f64, 0.0);
                let db = ep.db()? as f64;
                if (db - next).abs() >= (step as f64 / 2.).max(0.1) {
                    recovery.set_db(&ep, next as f32)?;
                }
            }
        }
        let db = ep.db()?;
        let silent = last_audio.elapsed() > Duration::from_millis(120);
        snapshot(
            store,
            AudioSnapshot {
                meters: MeterReading {
                    input: if silent { 0. } else { rms as f32 },
                    output: if muted || silent || ep.scalar()? == 0. {
                        0.
                    } else {
                        (rms * 10_f64.powf((db - max) as f64 / 20.)) as f32
                    },
                    gain_db: db - max,
                    boost_limited: at_ceiling,
                    limited: guarded,
                    ..Default::default()
                },
                muted,
                silent,
                reference: dsp::amplitude(100) as f32,
                source,
                capture: captured.reading(),
            },
        );
        if last_debug.elapsed() > Duration::from_secs(5) {
            log::debug!("Windows leveler: RMS={rms:.5}, programme={level:.5}, target={target}, native_db={db:.1}, guard={guarded}, ceiling={at_ceiling}, fallback={fallback}");
            last_debug = Instant::now();
        }
        thread::sleep(Duration::from_millis(10));
    }
    drop(capture);
    recovery.restore()?;
    Ok(())
}

fn start_windows_detector(id: &str) -> Result<Option<CaptureStream>> {
    match CaptureStream::new(id) {
        Ok(mut capture) => {
            capture.start().context("Start Windows loopback capture")?;
            Ok(Some(capture))
        }
        Err(error) if endpoint_invalidated(&error) => {
            Err(error).with_context(|| format!("Open Windows loopback capture on {id}"))
        }
        Err(error) => {
            log::warn!("Open Windows loopback capture on {id}: {error:#}. Using peak/RMS approximation.");
            Ok(None)
        }
    }
}
fn run_full(
    s: &Settings,
    data: &Path,
    controls: &Controls,
    store: &Mutex<AudioSnapshot>,
    events: &Sender<AudioEvent>,
) -> Result<()> {
    let devices = core_audio::devices().context("Scan active playback endpoints before Full Run")?;
    let source = audio_routing::resolve_source(s, &devices)?;
    let defaults = s.auto_route.then(render_defaults).transpose()?;
    let default = selected_output_default(s, defaults.as_ref(), core_audio::default_id)?;
    let output_id = audio_routing::resolve_output(s, &devices, default.as_deref())?;
    let output_device = audio_routing::playback(&devices, &output_id)
        .context("Resolved Full playback endpoint is unavailable")?;
    // Drop both streams before the guard rolls back an interrupted or failed run.
    let mut recovery;
    let mut capture = CaptureStream::new(&source.id)
        .with_context(|| format!("Open Full loopback capture on {}", source.id))?;
    let rate = capture.format.rate;
    let channels = capture.format.channels;
    let mut render = RenderStream::new(&output_id, &capture.format)
        .with_context(|| format!("Open Full playback stream on {output_id}"))?;
    let mut dsp = Normalizer::new(rate, channels)?;
    let mut input = Vec::with_capacity(rate * channels);
    let mut output = vec![0.0; render.frames * channels];
    let mut queue = SampleQueue::new(rate / 2 * channels);
    let output_ep = Endpoint::new(&output_id)
        .with_context(|| format!("Open Full playback volume controls on {output_id}"))?;
    let output_original = output_ep.scalar().context("Read Full playback master volume")?;
    let output_max_db = output_ep.range().context("Read Full playback volume range")?.1;
    render.start().context("Start Full playback stream")?;
    #[cfg(test)]
    let synthetic = core_audio::test_signal_enabled();
    #[cfg(not(test))]
    let synthetic = false;
    if !synthetic { capture.start().context("Start Full loopback capture stream")?; }
    render.available().context("Verify Full playback stream is ready")?;
    if !synthetic { capture.next_packet().context("Verify Full loopback capture stream is ready")?; }
    if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
    recovery = RecoveryGuard::new(
        RecoveryState {
            volume_id: output_id.clone(),
            original_scalar: output_original,
            ..Default::default()
        },
        data,
    )?;
    if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
    if let Some(defaults) = defaults.as_ref() {
        let routes = audio_routing::full_routes(&source.id, defaults);
        recovery.route_roles(routes, defaults).context("Route Full playback defaults to selected VB-CABLE")?;
        render.available().context("Verify Full playback stream after routing")?;
        capture.next_packet().context("Verify Full loopback capture stream after routing")?;
    }
    if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
    let mut headroom = false;
    if controls.leveling.load(Ordering::Relaxed) && controls.target.load(Ordering::Relaxed) > 0
        && !controls.paused.load(Ordering::Relaxed)
    {
        recovery.set_scalar(&output_ep, 1.).context("Reserve Full playback headroom")?;
        headroom = true;
        log::info!("Full output headroom reserved: original_scalar={output_original:.3}, processing_scalar=1.0");
    }
    if controls.stop.load(Ordering::Relaxed) { return Ok(()); }
    if defaults.is_some() {
        verify_full_route(&source.id, core_audio::default_id)?;
        let committed = audio_routing::committed_full_routes(&recovery.state.routes, output_device);
        recovery.replace_routes(committed).context("Commit Full playback route")?;
    }
    log::info!(
        "Full boost started: {} Hz, {} channels, source={}, output={}, auto_route={}",
        rate,
        channels,
        source.id,
        output_id,
        s.auto_route
    );
    log_effective_route("Full", &source.id, &output_id, s.auto_route);
    if output_device.verified_physical {
        let _ = events.send(AudioEvent::PhysicalOutput(output_id.clone()));
    }
    let _ = events.send(AudioEvent::Started);
    let clock = Instant::now();
    let mut last_packet = 0.0;
    let mut has_packet = false;
    let mut captured = CaptureObservation::default();
    let mut last_audio = 0.0;
    let mut last_silence = 0.0;
    let mut last_debug = 0.0;
    let mut route_check = Instant::now();
    #[cfg(test)]
    let mut test_frames = 0;
    while !controls.stop.load(Ordering::Relaxed) {
        if s.auto_route && route_check.elapsed() > Duration::from_secs(1) {
            route_check = Instant::now();
            verify_full_route(&source.id, core_audio::default_id)?;
        }
        let reserve = controls.leveling.load(Ordering::Relaxed)
            && controls.target.load(Ordering::Relaxed) > 0
            && !controls.paused.load(Ordering::Relaxed);
        if reserve != headroom {
            recovery.set_scalar(&output_ep, if reserve { 1. } else { output_original })
                .context("Adjust Full playback headroom")?;
            headroom = reserve;
            log::info!(
                "Full headroom {}, output_scalar={:.3}",
                if reserve { "enabled" } else { "released" },
                output_ep.scalar()?
            );
        }
        while !controls.stop.load(Ordering::Relaxed) {
            #[cfg(test)]
            if synthetic && !core_audio::test_signal(&mut input, rate, channels, &mut test_frames) {
                break;
            }
            let frames = if synthetic {
                input.len() / channels
            } else {
                if capture.next_packet().context("Poll Full loopback capture")? == 0 { break; }
                capture.read(&mut input).context("Read Full loopback capture")?
            };
            captured.record(frames, &input);
            dsp.process(&mut input, controls.dsp_config());
            queue.add(&input, channels);
            last_packet = clock.elapsed().as_secs_f64();
            has_packet = true;
            if dsp.meters.input > 0.001 {
                last_audio = last_packet;
            }
            if synthetic { break; }
        }
        queue.trim(rate / 10 * channels, channels);
        let available = render.available().context("Check available Full playback frames")?;
        let now = clock.elapsed().as_secs_f64();
        if now - last_packet > 0.03
            && now - last_silence > 0.01
            && queue.len() < rate / 50 * channels
        {
            input.resize(rate / 100 * channels, 0.0);
            input.fill(0.0);
            dsp.process(&mut input, controls.dsp_config());
            queue.add(&input, channels);
            last_silence = now;
        }
        let frames = available.min(queue.len() / channels);
        if frames > 0 {
            let length = frames * channels;
            queue.take(&mut output[..length]);
            render.write(&output[..length]).context("Write Full playback frames")?;
        }
        let silent = now - last_audio > 0.3;
        let mut meters = dsp.meters;
        if silent {
            meters.input = 0.0;
            meters.output = 0.0;
        }
        let muted = output_ep.muted()?;
        let master_db = output_ep.db()? - output_max_db;
        let master_gain = 10_f32.powf(master_db / 20.);
        meters.output *= master_gain;
        meters.gain_db += master_db;
        if muted {
            meters.output = 0.;
        }
        snapshot(
            store,
            AudioSnapshot {
                meters,
                muted,
                silent,
                reference: 0.0,
                source: measurement_source(
                    true,
                    has_packet,
                    Duration::from_secs_f64(now - last_packet),
                    false,
                ),
                capture: captured.reading(),
            },
        );
        if now - last_debug > 5.0 {
            log::debug!("Full boost meter: in={:.4}, out={:.4}, gain={:.1} dB, limiter={}, sibilance_cut={:.1} dB, profile={}, dropped_samples={}", meters.input, meters.output, meters.gain_db, meters.limited, meters.sibilance_db, controls.profile.load(Ordering::Relaxed), queue.dropped);
            last_debug = now;
        }
        thread::sleep(Duration::from_millis(3));
    }
    drop(capture);
    drop(render);
    recovery.restore()?;
    Ok(())
}

#[cfg(test)]
mod source_tests {
    use super::*;

    #[test]
    fn aud_rec_07_timeout_keeps_worker_and_rejects_late_start() {
        use crate::background::{Background, Event, ExitMode, Job};
        let data = std::env::temp_dir().join(format!("exit-delay-{}", std::process::id()));
        std::fs::create_dir(&data).unwrap();
        let marker = data.join("recovery.json");
        core_audio::RecoveryState::default().save(&data).unwrap();
        let before = std::fs::read(&marker).unwrap();
        let mut engine = AudioEngine::new();
        let (release, wait) = mpsc::channel();
        let events = engine.sender.clone();
        let stop = engine.controls.clone();
        engine.worker = Some(thread::spawn(move || {
            while !stop.stop.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(5));
            }
            events.send(AudioEvent::Started).unwrap();
            let _ = wait.recv();
        }));
        let background = Background::new();
        background.submit(Job::Exit(engine, Settings::default(), data.clone(),
            ExitMode::PreserveRecovery, false)).unwrap();
        let Event::Exited(mut engine, _, result) =
            background.events.recv_timeout(Duration::from_secs(10)).unwrap()
        else { panic!("Expected exit result") };
        assert!(result.is_err());
        assert_eq!(std::fs::read(&marker).unwrap(), before);
        assert!(engine.awaiting_stop());
        let late = engine.poll();
        release.send(()).unwrap();
        engine.shutdown().unwrap();
        assert!(!engine.awaiting_stop());
        assert!(late.is_empty(), "Late notification after stop: {late:?}");
        assert!(matches!(&engine.poll()[..], [AudioEvent::Stopped]));
        assert!(engine.poll().is_empty());
        background.submit(Job::Exit(engine, Settings::default(), data.clone(),
            ExitMode::User, false)).unwrap();
        assert!(matches!(background.events.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Exited(_, _, Ok(crate::background::ExitOutcome::Restored))));
        assert!(!marker.exists());
        std::fs::remove_dir(data).unwrap();
    }

    #[test]
    fn aud_rec_08_worker_panic_requires_recovery_before_stopped() {
        let mut engine = AudioEngine::new();
        engine.worker = Some(thread::spawn(|| panic!("Synthetic worker fault")));
        assert!(engine.shutdown().is_err());
        assert!(matches!(engine.poll().as_slice(),
            [AudioEvent::Error(_), AudioEvent::RestoreWarning(_), AudioEvent::Stopped]));
    }

    #[test]
    fn stopped_is_delivered_once_after_worker_exit_and_prior_events() {
        let mut engine = AudioEngine::new();
        let (release, wait_for_release) = mpsc::channel();
        let (sent, wait_for_event) = mpsc::channel();
        let events = engine.sender.clone();
        engine.worker = Some(thread::spawn(move || {
            events.send(AudioEvent::Started).unwrap();
            sent.send(()).unwrap();
            wait_for_release.recv().unwrap();
        }));
        wait_for_event.recv().unwrap();
        let running = engine.poll();
        assert!(matches!(&running[..], [AudioEvent::Started]));
        assert!(engine.worker.is_some());
        release.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while !engine.worker.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < deadline, "The test worker did not finish");
            thread::sleep(Duration::from_millis(1));
        }
        let stopped = engine.poll();
        assert!(matches!(&stopped[..], [AudioEvent::Stopped]));
        assert!(engine.worker.is_none());
        assert!(engine.poll().is_empty());
    }

    #[test]
    fn run_resolves_system_default_from_the_pre_route_observation() {
        let mut settings = Settings { output_id: "explicit speakers".into(), auto_route: false, ..Settings::default() };
        let unavailable = |_| anyhow::bail!("AudioSrv unavailable");
        assert!(selected_output_default(&settings, None, unavailable).unwrap().is_none());

        settings.output_id.clear();
        assert!(selected_output_default(&settings, None, unavailable).is_err());
        let from_worker = selected_output_default(&settings, None, |role| {
            assert_eq!(role, MULTIMEDIA_ROLE);
            Ok("new default".into())
        }).unwrap();
        assert_eq!(from_worker.as_deref(), Some("new default"));
        let snapshots = ["console".into(), "before cable".into(), "communications".into()];
        let from_pre_route = selected_output_default(&settings, Some(&snapshots), unavailable).unwrap();
        assert_eq!(from_pre_route.as_deref(), Some("before cable"));
        assert!(settings.output_id.is_empty());
    }

    #[test]
    fn managed_full_route_verification_requests_refresh_on_mismatch_or_query_failure() {
        let mut observed = Vec::new();
        verify_full_route("selected cable", |role| {
            observed.push(role);
            Ok("selected cable".into())
        }).unwrap();
        assert_eq!(observed, [0, 1]);

        let moved = verify_full_route("selected cable", |role| {
            Ok(if role == MULTIMEDIA_ROLE { "new output" } else { "selected cable" }.into())
        }).unwrap_err();
        assert!(matches!(engine_error_event(&moved), AudioEvent::DeviceInvalidated(raw) if raw.contains("new output")));
        let unreadable = verify_full_route("selected cable", |_| anyhow::bail!("AudioSrv unavailable")).unwrap_err();
        assert!(matches!(engine_error_event(&unreadable), AudioEvent::DeviceInvalidated(raw) if raw.contains("AudioSrv unavailable")));
    }

    /// Owns two recovery markers around a deliberately staged cable default.
    /// Normal shutdown precedes fixture rollback. Driver hangs remain subject
    /// to AudioEngine's bounded shutdown timeout, as in the production app.
    #[test]
    #[ignore = "opt-in native default routing roundtrip; requires MAXI_ROUTE_EVIDENCE_DIR"]
    fn native_windows_cable_normalization_roundtrip() -> Result<()> {
        native_cable_routing_roundtrip(0)
    }

    #[test]
    #[ignore = "opt-in native Full routing roundtrip; run serially with MAXI_ROUTE_EVIDENCE_DIR"]
    fn native_full_cable_routing_roundtrip() -> Result<()> {
        native_cable_routing_roundtrip(1)
    }

    // Exact-name invocations run serially: both cases temporarily change the
    // host's multimedia default and must never execute concurrently.
    fn native_cable_routing_roundtrip(mode: i32) -> Result<()> {
        let _com = ComScope::new()?;
        let mode_name = if mode == 0 { "Windows" } else { "Full" };
        let directory = PathBuf::from(std::env::var_os("MAXI_ROUTE_EVIDENCE_DIR")
            .context("Set MAXI_ROUTE_EVIDENCE_DIR for native routing evidence")?)
            .join(format!("{}-roundtrip-{}-{}", mode_name.to_lowercase(), std::process::id(),
                std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?.as_millis()));
        std::fs::create_dir_all(&directory)?;
        let devices = core_audio::devices()?;
        let initial = render_defaults()?;
        let output = audio_routing::playback(&devices, &initial[1])
            .filter(|device| device.verified_physical)
            .context("Native routing fixture requires a verified physical multimedia default")?;
        let cable = match std::env::var("MAXI_ROUTE_TEST_INPUT_ID") {
            Ok(id) => devices.iter().find(|device| device.vb_cable && device.id == id)
                .context("MAXI_ROUTE_TEST_INPUT_ID must identify an active standard VB-CABLE render endpoint")?,
            Err(std::env::VarError::NotPresent) => devices.iter()
                .find(|device| device.vb_cable && initial.contains(&device.id))
                .or_else(|| devices.iter().find(|device| device.vb_cable))
                .context("Native routing fixture requires installed VB-CABLE")?,
            Err(error) => return Err(error).context("Read MAXI_ROUTE_TEST_INPUT_ID"),
        };
        let endpoint = Endpoint::new(&output.id)?;
        let scalar = endpoint.scalar()?;
        let muted = endpoint.muted()?;
        let mut started_defaults = Vec::new();
        let mut stopped_defaults = Vec::new();
        let result = (|| -> Result<()> {
            // A guard for the deliberate physical -> cable staging operation.
            let mut staging = RecoveryGuard::new(RecoveryState::default(), &directory.join("staging"))?;
            // Successful Windows normalization and Full's orphan-cable policy
            // retain physical defaults. Restore the host's prior cable roles
            // separately, without treating them as a new user preference.
            let cleanup_routes = initial.iter().enumerate()
                .filter(|(role, id)| **id == cable.id && (mode == 0 || *role < 2))
                .map(|(role, id)| core_audio::RouteRestore {
                    role: role as i32, original_id: id.clone(), expected_id: output.id.clone(),
                }).collect();
            let mut cleanup = RecoveryGuard::new(RecoveryState::default(), &directory.join("cleanup"))?;
            // No engine exists yet: a failed preflight must not claim a role
            // that another application changed to the physical output.
            cleanup.restored = true;
            let mut engine = AudioEngine::new();
            for (role, original) in initial.iter().enumerate() {
                anyhow::ensure!(core_audio::default_id(role as i32)? == *original,
                    "Host defaults changed before the routing fixture started");
            }
            staging.route_roles(vec![core_audio::RouteRestore {
                role: 1, original_id: initial[1].clone(), expected_id: cable.id.clone(),
            }], &initial).context("Stage the selected cable on Multimedia")?;
            let staged = render_defaults()?;
            let settings = Settings {
                mode, target: 0, leveling: false, auto_route: true,
                source_id: cable.id.clone(), last_physical_output_id: output.id.clone(),
                ..Default::default()
            };
            let engine_data = directory.join("engine");
            cleanup.replace_routes(cleanup_routes)?;
            if let Err(error) = engine.start(settings.clone(), engine_data.clone()) {
                cleanup.replace_routes(Vec::new())?;
                return Err(error);
            }
            cleanup.restored = false;
            let deadline = Instant::now() + Duration::from_secs(3);
            let mut events = Vec::new();
            loop {
                events.extend(engine.poll());
                anyhow::ensure!(!events.iter().any(|event| matches!(event,
                    AudioEvent::Error(_) | AudioEvent::DeviceInvalidated(_) | AudioEvent::RestoreWarning(_))),
                    "{mode_name} routing failed: {events:?}");
                if events.iter().any(|event| matches!(event, AudioEvent::Started)) { break; }
                anyhow::ensure!(Instant::now() < deadline, "{mode_name} routing did not start: {events:?}");
                thread::sleep(Duration::from_millis(20));
            }
            anyhow::ensure!(events.iter().any(|event| matches!(event,
                AudioEvent::PhysicalOutput(id) if id == &output.id)), "Verified physical binding was not published");
            thread::sleep(Duration::from_millis(100));
            let expected: [String; 3] = std::array::from_fn(|role| {
                if staged[role] == cable.id && (mode == 0 || role < 2) {
                    output.id.clone()
                } else {
                    initial[role].clone()
                }
            });
            started_defaults = render_defaults()?.to_vec();
            if mode == 0 {
                anyhow::ensure!(started_defaults.as_slice() == expected, "Windows did not normalize exactly the selected cable roles");
                anyhow::ensure!(endpoint.scalar()? < 0.001, "Windows target zero was not applied");
            } else {
                anyhow::ensure!(
                    started_defaults == [cable.id.clone(), cable.id.clone(), initial[2].clone()],
                    "Full did not route Console and Multimedia to the selected cable while preserving Communications"
                );
                anyhow::ensure!((endpoint.scalar()? - scalar).abs() < 0.001 && endpoint.muted()? == muted,
                    "Full target zero changed physical volume or mute");
            }
            anyhow::ensure!(!engine.poll().iter().any(|event| matches!(event,
                AudioEvent::Error(_) | AudioEvent::DeviceInvalidated(_) | AudioEvent::RestoreWarning(_))),
                "{mode_name} worker failed after starting");
            anyhow::ensure!(settings.output_id.is_empty(), "System default intent changed");
            engine.shutdown()?;
            let stopped_events = engine.poll();
            anyhow::ensure!(stopped_events.iter().any(|event| matches!(event, AudioEvent::Stopped))
                && !stopped_events.iter().any(|event| matches!(event,
                    AudioEvent::Error(_) | AudioEvent::DeviceInvalidated(_) | AudioEvent::RestoreWarning(_))),
                "{mode_name} worker did not stop cleanly: {stopped_events:?}");
            stopped_defaults = render_defaults()?.to_vec();
            anyhow::ensure!(stopped_defaults.as_slice() == expected, "{mode_name} Stop did not apply its committed restoration policy");
            anyhow::ensure!((endpoint.scalar()? - scalar).abs() < 0.001 && endpoint.muted()? == muted,
                "{mode_name} Stop did not restore volume and mute");
            anyhow::ensure!(!engine_data.join("recovery.json").exists(), "{mode_name} recovery marker remains");
            cleanup.restore()?;
            staging.restore()?;
            Ok(())
        })();
        let restored = render_defaults()?;
        let volume_restored = (endpoint.scalar()? - scalar).abs() < 0.001 && endpoint.muted()? == muted;
        crate::settings::write_json(&directory.join("result.json"), &serde_json::json!({
            "status": if result.is_ok() && restored == initial && volume_restored { "passed" } else { "failed" },
            "error": result.as_ref().err().map(|error| format!("{error:#}")),
            "mode": mode_name,
            "scope": "Actual audio engine, staged selected VB-CABLE multimedia default, remembered verified physical fallback, mode-specific start and Stop role policy, exact fixture baseline restoration; configured target zero, no injected audio, no listening or hardware-amplitude assessment",
            "initial_defaults": initial, "started_defaults": started_defaults, "stopped_defaults": stopped_defaults,
            "restored_defaults": restored, "volume_and_mute_restored": volume_restored,
            "output_id": output.id, "selected_cable": cable.id,
        }))?;
        eprintln!("{mode_name} routing roundtrip evidence: {}", directory.join("result.json").display());
        result?;
        anyhow::ensure!(restored == initial && volume_restored, "Routing fixture did not restore its exact baseline");
        Ok(())
    }

    #[test]
    fn typed_device_invalidation_survives_context_and_preserves_raw_diagnostics() {
        use windows::Win32::Media::Audio::{
            AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
        };
        for code in [AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING] {
            let error = anyhow::Error::new(windows::core::Error::from_hresult(code))
                .context("capture or render operation").context("audio worker");
            let expected = format!("{error:#}");
            match engine_error_event(&error) {
                AudioEvent::DeviceInvalidated(raw) => assert_eq!(raw, expected),
                other => panic!("Typed invalidation must retain its event kind: {other:?}"),
            }
        }
    }

    #[test]
    fn other_hresult_and_literal_code_remain_generic_errors() {
        for error in [
            anyhow::Error::new(windows::core::Error::from_hresult(windows::core::HRESULT(0x80004005u32 as i32)))
                .context("different Windows failure"),
            anyhow::anyhow!("Unrelated text containing 0x88890004"),
        ] {
            let expected = format!("{error:#}");
            match engine_error_event(&error) {
                AudioEvent::Error(raw) => assert_eq!(raw, expected),
                other => panic!("Only the exact typed HRESULT may be mapped: {other:?}"),
            }
        }
    }

    fn observed(capture: &CaptureObservation, age_ms: u64) -> AudioSnapshot {
        let age = Duration::from_millis(age_ms);
        AudioSnapshot {
            source: measurement_source(true, capture.packets > 0, age, false),
            capture: capture.reading_at(age),
            ..Default::default()
        }
    }

    #[test]
    fn capture_observation_separates_absent_zero_nonfinite_and_raw_nonzero() {
        let mut capture = CaptureObservation::default();
        assert_eq!(observed(&capture, 1000).capture.state, CaptureState::AwaitingPackets);
        capture.record_at(Duration::ZERO, 0, &[1.0]);
        assert_eq!(capture.packets, 0);
        // Synthetic zero padding has no capture read and never calls record.
        assert_eq!(observed(&capture, 1000).source, MeasurementSource::Unavailable);
        capture.record_at(Duration::ZERO, 1, &[0.0, -0.0]);
        assert_eq!(observed(&capture, 0).capture.state, CaptureState::ZeroSamples);
        assert_eq!(capture.nonzero_packets, 0);
        assert_eq!(observed(&capture, 0).source, MeasurementSource::Sampled);
        capture.record_at(Duration::ZERO, 1, &[0.0, f32::NAN, f32::INFINITY]);
        assert_eq!(observed(&capture, 0).capture.state, CaptureState::NonfiniteSamples);
        assert_eq!(capture.nonzero_packets, 0);
        // A finite subthreshold sample is packet evidence, not audible signal.
        capture.record_at(Duration::ZERO, 1, &[f32::NAN, f32::MIN_POSITIVE]);
        assert_eq!(observed(&capture, 0).capture.state, CaptureState::NonzeroSamples);
        assert_eq!(capture.nonzero_packets, 1);
        assert_eq!(observed(&capture, 251).capture.state, CaptureState::NoRecentPackets);
        assert_eq!(observed(&capture, 251).source, MeasurementSource::Unavailable);
        capture.record_at(Duration::from_millis(300), 0, &[1.0]);
        assert_eq!(capture.packets, 3);
        assert_eq!(observed(&capture, 301).capture.state, CaptureState::NoRecentPackets);
        let unavailable = CaptureObservation { available: false, ..Default::default() };
        assert_eq!(observed(&unavailable, 0).capture.state, CaptureState::CaptureUnavailable);
    }

    #[test]
    fn diagnostics_report_first_packets_then_coalesce_quiet_transitions() {
        let mut capture = CaptureObservation::default();
        let mut reporter = DiagnosticTransitions::default();
        let mut report = |ms, snapshot: AudioSnapshot| reporter.should_report(Duration::from_millis(ms), &snapshot, false);
        assert!(report(0, observed(&capture, 0)));
        assert!(!report(1, observed(&capture, 0)));
        capture.record_at(Duration::ZERO, 1, &[0.0]);
        assert!(report(10, observed(&capture, 0))); // first real, silent packet
        capture.record_at(Duration::ZERO, 1, &[0.01]);
        assert!(report(20, observed(&capture, 0))); // first finite raw nonzero
        capture.record_at(Duration::ZERO, 1, &[0.0]);
        assert!(!report(30, observed(&capture, 0)));
        capture.record_at(Duration::ZERO, 1, &[0.01]);
        assert!(!report(40, observed(&capture, 0))); // already reported this state
        capture.record_at(Duration::ZERO, 1, &[0.0]);
        assert!(report(1020, observed(&capture, 0))); // last emitted, not last observed
        assert!(!report(1030, observed(&capture, 251)));
        assert!(report(2020, observed(&capture, 251))); // stable loss of recent packets
        capture.record_at(Duration::ZERO, 1, &[0.01]);
        assert!(!report(2030, observed(&capture, 0)));
        assert!(report(3020, observed(&capture, 0))); // recovery survives cooldown
        assert!(!report(5000, observed(&capture, 0))); // no periodic spam
    }

    #[test]
    fn pause_keeps_capture_evidence_but_stop_and_rebind_reset_milestones() {
        let mut capture = CaptureObservation::default();
        let mut reporter = DiagnosticTransitions::default();
        capture.record_at(Duration::ZERO, 1, &[0.01]);
        let value = observed(&capture, 0);
        assert!(reporter.should_report(Duration::ZERO, &value, false));
        assert!(reporter.should_report(Duration::from_millis(10), &value, true));
        capture.record_at(Duration::ZERO, 1, &[0.0]); // capture continues during pause
        let paused = observed(&capture, 0);
        assert_eq!(paused.capture.packets, 2);
        assert_eq!(paused.capture.nonzero_packets, 1);
        assert!(reporter.should_report(Duration::from_millis(20), &paused, false));
        let store = Mutex::new(paused);
        snapshot(&store, AudioSnapshot::default());
        let stopped = *store.lock().unwrap();
        assert_eq!(stopped.capture.packets, 0);
        assert!(!reporter.should_report(Duration::from_millis(30), &stopped, false));
        let mut next = CaptureObservation::default();
        next.binding = capture.binding + Duration::from_secs(1);
        assert!(reporter.should_report(Duration::from_millis(40), &observed(&next, 0), false));
        next.record_at(Duration::ZERO, 1, &[0.01]);
        assert!(reporter.should_report(Duration::from_millis(50), &observed(&next, 0), false));
        // Windows follows another default without a stopped snapshot in between.
        let rebound = CaptureObservation { binding: next.binding + Duration::from_secs(1), ..Default::default() };
        assert!(reporter.should_report(Duration::from_millis(60), &observed(&rebound, 0), false));
        assert_eq!(observed(&rebound, 0).capture.state, CaptureState::AwaitingPackets);
    }

    fn classify(capture: bool, packet: bool, age_ms: u64, peak: f32) -> MeasurementSource {
        let age = Duration::from_millis(age_ms);
        measurement_source(capture, packet, age, uses_peak_fallback(capture, age, peak))
    }

    #[test]
    fn windows_capture_source_transitions() {
        assert_eq!(classify(false, false, 0, 0.0), MeasurementSource::PeakEstimate);
        assert_eq!(classify(true, false, 0, 0.0), MeasurementSource::Unavailable);
        assert_eq!(classify(true, false, 250, 0.5), MeasurementSource::Unavailable);
        assert_eq!(classify(true, true, 0, 0.0), MeasurementSource::Sampled);
        assert_eq!(classify(true, true, 250, 0.0), MeasurementSource::Sampled);
        assert_eq!(classify(true, true, 251, 0.001), MeasurementSource::Unavailable);
        assert_eq!(classify(true, true, 251, 0.0011), MeasurementSource::PeakEstimate);
        assert_eq!(classify(true, true, 0, 0.0), MeasurementSource::Sampled);
    }

    #[test]
    fn silence_mute_and_reset_do_not_change_source_meaning() {
        let silent_sample = AudioSnapshot {
            silent: true,
            muted: true,
            source: classify(true, true, 0, 0.0),
            ..Default::default()
        };
        assert_eq!(silent_sample.source, MeasurementSource::Sampled);
        assert!(silent_sample.silent && silent_sample.muted);
        assert_eq!(AudioSnapshot::default().source, MeasurementSource::Unavailable);
        assert_eq!(classify(true, false, 0, 0.0), MeasurementSource::Unavailable);
    }
}
