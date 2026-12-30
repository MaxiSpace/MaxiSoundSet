use super::*;
use windows::Win32::{
    Devices::FunctionDiscovery::{PKEY_DeviceInterface_FriendlyName, PKEY_Device_FriendlyName},
    Media::Audio::{AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2},
};

fn active(id: &str) -> Result<Vec<u32>> {
    let manager: IAudioSessionManager2 = unsafe { device(id)?.Activate(CLSCTX_ALL, None)? };
    let sessions = unsafe { manager.GetSessionEnumerator()? };
    let mut ids = Vec::new();
    for index in 0..unsafe { sessions.GetCount()? } {
        let session = unsafe { sessions.GetSession(index)? };
        if unsafe { session.GetState()? } == AudioSessionStateActive {
            ids.push(unsafe { session.cast::<IAudioSessionControl2>()?.GetProcessId()? });
        }
    }
    Ok(ids)
}

#[test]
#[ignore = "Read-only session inventory"]
fn live_preflight() -> Result<()> {
    let _com = ComScope::new()?;
    let before = snapshot()?;
    for d in devices()? {
        let (.., level, mute) = before.levels.iter().find(|r| r.0 == d.id).unwrap();
        println!(
            "{} physical={} default={} active={} level={:.2} mute={} peak={:.5}",
            d.name,
            d.verified_physical,
            before.playback.contains(&d.id),
            active(&d.id)?.len(),
            level,
            mute,
            Endpoint::new(&d.id)?.peak()?
        );
    }
    let inputs = unsafe { enumerator()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
    for index in 0..unsafe { inputs.GetCount()? } {
        let input = unsafe { inputs.Item(index)? };
        let name = crate::cable_evidence::property(&input, &PKEY_Device_FriendlyName)?;
        let interface =
            crate::cable_evidence::property(&input, &PKEY_DeviceInterface_FriendlyName)?;
        let id = endpoint_id(&input)?;
        println!(
            "capture {name} [{interface}] default={} active={}",
            before.recording.contains(&Some(id.clone())),
            active(&id)?.len()
        );
    }
    anyhow::ensure!(before == snapshot()?, "Audio state changed");
    Ok(())
}
use crate::{
    audio_engine::{AudioEngine, AudioEvent},
    background::{Background, Event, Job},
};
use anyhow::ensure;
use std::{
    thread,
    time::{Duration, Instant},
};

fn check_idle(before: &Snapshot, source: &str, output: &str, running: bool) -> Result<()> {
    ensure!(snapshot()? == *before, "Host state changed");
    for id in [source, output] {
        ensure!(!before.playback.iter().any(|d| d == id), "Default endpoint");
        ensure!(
            active(id)?
                .iter()
                .all(|p| running && *p == std::process::id()),
            "Another session is active"
        );
        let ep = Endpoint::new(id)?;
        ensure!(!ep.muted()? && ep.scalar()? > 0.0, "Muted endpoint");
        if !running {
            ensure!(ep.peak()? < 0.0001, "Endpoint is busy");
        }
    }
    for d in devices()?.iter().filter(|d| d.vb_cable && d.id != source) {
        ensure!(
            active(&d.id)?.is_empty() && Endpoint::new(&d.id)?.peak()? < 0.0001,
            "Other cable in use"
        );
    }
    let captures = unsafe { enumerator()?.EnumAudioEndpoints(eCapture, DEVICE_STATE_ACTIVE)? };
    let mut found = false;
    for i in 0..unsafe { captures.GetCount()? } {
        let d = unsafe { captures.Item(i)? };
        let interface = crate::cable_evidence::property(&d, &PKEY_DeviceInterface_FriendlyName)?;
        if crate::cable_evidence::is_vb_cable_interface(&interface) {
            found = true;
            let id = endpoint_id(&d)?;
            ensure!(
                !before.recording.contains(&Some(id.clone())) && active(&id)?.is_empty(),
                "Cable recording route in use"
            );
        }
    }
    ensure!(found, "Cannot verify cable recording route");
    Ok(())
}

#[test]
#[ignore = "Opt-in cable correlation; no system setting writes"]
fn cable_correlation() -> Result<()> {
    ensure!(
        std::env::var("MAXI_CABLE_TEST").as_deref() == Ok("short-pulse"),
        "Missing opt-in"
    );
    READ_ONLY_AUDIO.store(true, std::sync::atomic::Ordering::SeqCst);
    let _com = ComScope::new()?;
    let before = snapshot()?;
    let devices = devices()?;
    let find = |name: &str| {
        unique_id(
            devices
                .iter()
                .filter(|d| (d.vb_cable || d.verified_physical) && d.name == name)
                .map(|d| d.id.as_str()),
        )
        .context("Missing or ambiguous endpoint")
    };
    let source = find("CABLE Input (VB-Audio Virtual Cable)")?;
    let other = find("CABLE In 16ch (VB-Audio Virtual Cable)")?;
    let output = find("Realtek Digital Output (Realtek(R) Audio)")?;
    check_idle(&before, source, output, false)?;
    let result = (|| -> Result<()> {
        let ep_a = Endpoint::new(source)?;
        let ep_b = Endpoint::new(other)?;
        let observe = |phase: &str| -> Result<()> {
            thread::sleep(Duration::from_millis(40));
            println!(
                "{phase}: source_peak={:.7} other_peak={:.7} source_sessions={} other_sessions={}",
                ep_a.peak()?,
                ep_b.peak()?,
                active(source)?.len(),
                active(other)?.len()
            );
            Ok(())
        };
        observe("before")?;
        let client: IAudioClient = unsafe { device(source)?.Activate(CLSCTX_ALL, None)? };
        let format = MixFormat::new(&client)?;
        let rate = format.rate;
        let channels = format.channels;
        let mut buf = Vec::new();
        let mut b = CaptureStream::new(other).context("Other link loopback")?;
        b.start().context("Start other loopback")?;
        observe("other loopback started")?;
        let mut sender = RenderStream::new(source, &format).context("Source render")?;
        sender.start().context("Start source render")?;
        observe("silent render started")?;
        let mut sent = 0;
        let mut peak = [0.0_f32; 3];
        let mut foreign = false;
        let mut other_sessions = 0;
        let mut stop = false;
        let clock = Instant::now();
        let hz = 997.0;
        while clock.elapsed() < Duration::from_millis(450) {
            let time = clock.elapsed().as_millis();
            let sessions = active(other)?;
            other_sessions = other_sessions.max(sessions.len());
            foreign |= sessions
                .iter()
                .chain(active(source)?.iter())
                .any(|pid| *pid != std::process::id());
            let current = [ep_a.peak()?, ep_b.peak()?, measure(&b, hz, &mut buf)?];
            if time < 100 {
                ensure!(
                    !foreign && current.iter().all(|v| *v < 0.0001),
                    "Busy during baseline: {current:?} foreign={foreign} other_sessions={other_sessions} frames={sent}"
                );
            }
            for i in 0..peak.len() {
                peak[i] = peak[i].max(current[i]);
            }
            if foreign || current[1] > 0.0001 || current[2] > 0.0001 {
                stop = true;
            }
            if !stop && time >= 100 && sent < rate / 6 {
                let n = sender.available()?.min(rate / 6 - sent);
                let mut samples = Vec::with_capacity(n * channels);
                for i in sent..sent + n {
                    let fade = i.min(rate / 6 - i - 1).min(240) as f32 / 240.;
                    let x =
                        0.008 * fade * (std::f32::consts::TAU * hz * i as f32 / rate as f32).sin();
                    samples.extend(std::iter::repeat_n(x, channels));
                }
                sender.write(&samples)?;
                sent += n;
            }
            thread::sleep(Duration::from_millis(4));
        }
        println!("997 Hz frames={sent} source_peak={:.6} other_peak={:.6} other_tone={:.6} other_sessions={other_sessions} foreign={foreign} stopped={stop}",peak[0],peak[1],peak[2]);
        ensure!(sent > 0 && peak[0] > 0.001, "No verified test signal");
        Ok(())
    })();
    thread::sleep(Duration::from_millis(250));
    ensure!(before == snapshot()?, "Host settings changed");
    println!(
        "Host state unchanged; source_sessions={} other_sessions={}",
        active(source)?.len(),
        active(other)?.len()
    );
    result
}

fn wait_for(engine: &mut AudioEngine, start: bool) -> Result<()> {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        for event in engine.poll() {
            match event {
                AudioEvent::Started if start => return Ok(()),
                AudioEvent::Stopped if !start => return Ok(()),
                AudioEvent::Error(s)
                | AudioEvent::RestoreWarning(s)
                | AudioEvent::DeviceInvalidated(s) => anyhow::bail!("{s}"),
                AudioEvent::Stopped => anyhow::bail!("Unexpected stop"),
                _ => {}
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
    anyhow::bail!("Engine event timeout")
}

// Retain only the measured amplitude at the test frequency.
fn measure(capture: &CaptureStream, frequency: f32, samples: &mut Vec<f32>) -> Result<f32> {
    let mut peak = 0.0_f32;
    let rate = capture.format.rate;
    let channels = capture.format.channels;
    while capture.next_packet()? > 0 {
        let n = capture.read(samples)?;
        if n < rate / 250 {
            continue;
        }
        let (mut x, mut y) = (0.0, 0.0);
        for (i, frame) in samples.chunks_exact(channels).enumerate() {
            let a = std::f32::consts::TAU * frequency * i as f32 / rate as f32;
            x += frame[0] * a.cos();
            y += frame[0] * a.sin();
        }
        peak = peak.max(2.0 * x.hypot(y) / n as f32);
    }
    Ok(peak)
}

fn signal(before: &Snapshot, source: &str, output: &str, frequency: f32) -> Result<()> {
    let mut monitor = CaptureStream::new(output)?;
    monitor.start()?;
    let mut samples = Vec::new();
    thread::sleep(Duration::from_millis(100));
    ensure!(
        measure(&monitor, frequency, &mut samples)? < 0.0001,
        "Test frequency already present"
    );
    check_idle(before, source, output, true)?;
    TEST_FREQUENCY.store(frequency as u32, std::sync::atomic::Ordering::SeqCst);
    let mut detected = 0.0_f32;
    let clock = Instant::now();
    let mut last_check = clock;
    while clock.elapsed() < Duration::from_millis(700) {
        if last_check.elapsed() >= Duration::from_millis(75) {
            check_idle(before, source, output, true)?;
            last_check = Instant::now();
        }
        // Only the engine's test input generates samples.
        detected = detected.max(measure(&monitor, frequency, &mut samples)?);
        if detected > 0.002 && clock.elapsed() > Duration::from_millis(310) {
            break;
        }
        thread::sleep(Duration::from_millis(4));
    }
    TEST_FREQUENCY.store(0, std::sync::atomic::Ordering::SeqCst);
    println!("tone={frequency} Hz destination_amplitude={detected:.6}");
    ensure!(detected > 0.002, "Signal missing at destination");
    Ok(())
}

fn run_case(data: &Path, before: &Snapshot, source: &str, output: &str, exit: bool) -> Result<()> {
    fs::create_dir(data)?;
    check_idle(before, source, output, false)?;
    let settings = Settings {
        mode: 1,
        auto_route: false,
        leveling: false,
        target: 100,
        source_id: source.into(),
        output_id: output.into(),
        ..Settings::default()
    };
    TEST_FREQUENCY.store(0, std::sync::atomic::Ordering::SeqCst);
    let mut engine = AudioEngine::new();
    engine.start(settings.clone(), data.to_owned())?;
    wait_for(&mut engine, true)?;
    let marker = validated_recovery_state(data)?.context("No recovery marker")?;
    ensure!(
        marker.routes.is_empty() && marker.volume_id.is_empty(),
        "Unexpected recovery obligation"
    );
    signal(before, source, output, if exit { 1319.0 } else { 997.0 })?;
    ensure!(
        engine.snapshot.lock().unwrap().captured_nonzero_packets() > 0,
        "No input packets"
    );
    check_idle(before, source, output, true)?;
    if exit {
        let worker = Background::new();
        worker.submit(Job::Exit(
            engine,
            settings,
            data.to_owned(),
            ExitMode::User,
            false,
        ))?;
        let Event::Exited(mut engine, _, result) =
            worker.events.recv_timeout(Duration::from_secs(7))?
        else {
            anyhow::bail!("Unexpected exit event")
        };
        ensure!(result? == ExitOutcome::Restored, "Exit was incomplete");
        wait_for(&mut engine, false)?;
    } else {
        engine.stop();
        wait_for(&mut engine, false)?;
    }
    ensure!(
        validated_recovery_state(data)?.is_none(),
        "Recovery marker retained"
    );
    thread::sleep(Duration::from_millis(200));
    check_idle(before, source, output, false)?;
    println!(
        "{} worker stopped, no active test sessions, marker cleared, host state matched",
        if exit { "Exit" } else { "Stop" }
    );
    Ok(())
}

#[test]
#[ignore = "Explicit opt-in: brief test signals to unused Realtek Digital Output"]
fn live_full_route() -> Result<()> {
    ensure!(
        std::env::var("MAXI_LIVE_ROUTE").as_deref() == Ok("realtek-digital"),
        "Missing target opt-in"
    );
    READ_ONLY_AUDIO.store(true, std::sync::atomic::Ordering::SeqCst);
    let _com = ComScope::new()?;
    let root = PathBuf::from(
        std::env::var_os("MAXI_ROUTE_EVIDENCE_DIR").context("Missing evidence directory")?,
    )
    .join("direct");
    fs::create_dir(&root)?;
    let before = snapshot()?;
    let devices = devices()?;
    let source = unique_id(
        devices
            .iter()
            .filter(|d| d.vb_cable && d.name == "CABLE Input (VB-Audio Virtual Cable)")
            .map(|d| d.id.as_str()),
    )
    .context("Ambiguous input")?;
    let output = unique_id(
        devices
            .iter()
            .filter(|d| {
                d.verified_physical && d.name == "Realtek Digital Output (Realtek(R) Audio)"
            })
            .map(|d| d.id.as_str()),
    )
    .context("Ambiguous output")?;
    println!("Synthetic Full input to Realtek Digital Output, manual Full, no host writes");
    for exit in [false, true] {
        let result = run_case(
            &root.join(if exit { "exit" } else { "stop" }),
            &before,
            source,
            output,
            exit,
        );
        ensure!(snapshot()? == before, "Host state changed");
        result?;
    }
    Ok(())
}
