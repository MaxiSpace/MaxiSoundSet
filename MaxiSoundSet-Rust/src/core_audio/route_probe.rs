//! Native reads only. All route and volume setters below operate on local cells.
use super::*;
use crate::{
    audio_routing,
    background::{finish_audio_exit, ExitMode, ExitOutcome},
    settings::Settings,
};
use std::cell::{Cell, RefCell};
use windows::Win32::Media::Audio::eCapture;
mod live;

#[derive(Debug, PartialEq)]
struct Snapshot {
    playback: [String; 3],
    recording: Vec<Option<String>>,
    levels: Vec<(String, f32, bool)>,
}

fn snapshot() -> Result<Snapshot> {
    let enumerator = enumerator()?;
    let recording = (0..3)
        .map(
            |role| match unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, ERole(role)) } {
                Ok(device) => endpoint_id(&device).map(Some),
                Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
                Err(error) => Err(error.into()),
            },
        )
        .collect::<Result<Vec<_>>>()?;
    let playback = read_defaults(&mut default_output_id)?;
    let mut ids = devices()?.into_iter().map(|d| d.id).collect::<Vec<_>>();
    ids.extend(recording.iter().flatten().cloned());
    ids.sort();
    ids.dedup();
    let levels = ids
        .into_iter()
        .map(|id| {
            let volume: IAudioEndpointVolume = unsafe { device(&id)?.Activate(CLSCTX_ALL, None)? };
            Ok((
                id,
                unsafe { volume.GetMasterVolumeLevelScalar()? },
                unsafe { volume.GetMute()?.as_bool() },
            ))
        })
        .collect::<Result<_>>()?;
    Ok(Snapshot {
        playback,
        recording,
        levels,
    })
}

fn replay(
    data: &Path,
    devices: &[DeviceInfo],
    defaults: &[String; 3],
    source: &DeviceInfo,
    automatic: bool,
    exit: bool,
) -> Result<()> {
    fs::create_dir(data)?;
    let physical = audio_routing::playback(devices, &defaults[1])
        .filter(|d| d.verified_physical)
        .or_else(|| {
            devices
                .iter()
                .find(|d| d.verified_physical && !d.virtual_input)
        })
        .context("No verified physical endpoint for the simulated destination")?;
    let settings = Settings {
        mode: 1,
        auto_route: automatic,
        source_id: source.id.clone(),
        output_id: physical.id.clone(),
        ..Settings::default()
    };
    let input = audio_routing::resolve_source(&settings, devices)?;
    let output = audio_routing::resolve_output(&settings, devices, Some(&defaults[1]))?;
    let destination =
        audio_routing::playback(devices, &output).context("No playback destination")?;
    let roles = RefCell::new(defaults.clone());
    let read = |r: i32| Ok(Some(roles.borrow()[r as usize].clone()));
    let writes = Cell::new(0);
    let write = |id: &str, r: i32| {
        anyhow::ensure!(r == 0 || r == 1, "Communications write");
        writes.set(writes.get() + 1);
        roles.borrow_mut()[r as usize] = id.to_owned();
        Ok(())
    };
    let level = Cell::new(VolumeValue::Scalar(0.37));
    let original = level.get();
    let mut guard = RecoveryGuard::new(
        RecoveryState {
            volume_id: output.clone(),
            original_scalar: 0.37,
            ..Default::default()
        },
        data,
    )?;
    // Never let Drop call the native restoration path, even on a failed assertion.
    guard.restored = true;
    if automatic {
        let plan = audio_routing::full_routes(&input.id, defaults);
        guard.state.capture(
            &inventory()?,
            defaults.iter().chain(std::iter::once(&input.id)),
        );
        guard.route_roles_with(
            plan,
            defaults,
            read,
            write,
            active_output,
            RecoveryState::save,
        )?;
    }
    let set = |guard: &mut RecoveryGuard, value| {
        guard.set_volume_with(
            value,
            |_| Ok(level.get()),
            |v| {
                level.set(v);
                Ok(())
            },
            RecoveryState::save,
        )
    };
    set(&mut guard, VolumeValue::Scalar(1.0))?;
    if automatic {
        crate::audio_engine::verify_full_route(&input.id, |r| {
            Ok(roles.borrow()[r as usize].clone())
        })?;
        let committed = audio_routing::committed_full_routes(&guard.state.routes, destination);
        guard.replace_routes(committed)?;
    }
    assert_eq!(roles.borrow()[2], defaults[2]);
    for role in 0..2 {
        assert_eq!(
            &roles.borrow()[role],
            if automatic {
                &input.id
            } else {
                &defaults[role]
            }
        );
    }
    assert_eq!(validated_recovery_state(data)?.unwrap().volume_id, output);
    set(&mut guard, original)?;
    assert_eq!(level.get(), original);
    set(&mut guard, VolumeValue::Scalar(1.0))?;
    let restore = |pending: &mut RecoveryState, path: &Path| -> Result<()> {
        pending.restore_with(
            RouteContext::native(None),
            |state| {
                assert_eq!(state.volume_id, output);
                checked_volume_restore(
                    || Ok(level.get() == original),
                    || {
                        Ok(state
                            .volume_write
                            .is_some_and(|v| v.requested == level.get()))
                    },
                    || {
                        level.set(original);
                        Ok(())
                    },
                )
            },
            read,
            write,
            active_output,
            |_| anyhow::bail!("Unexpected missing volume"),
            |s| s.save(path),
        )?;
        RecoveryState::remove_completed_marker(path)?;
        Ok(())
    };
    let reload = |path: &Path| -> Result<bool> {
        let Some(mut pending) = validated_recovery_state(path)? else {
            return Ok(false);
        };
        restore(&mut pending, path)?;
        Ok(true)
    };
    if exit {
        assert_eq!(
            finish_audio_exit(data, ExitMode::User, reload)?,
            ExitOutcome::Restored
        );
    } else {
        restore(&mut guard.state, data)?;
    }
    let mut expected = defaults.clone();
    if automatic {
        for id in &mut expected[..2] {
            if *id == input.id {
                id.clone_from(&output);
            }
        }
    }
    assert_eq!(*roles.borrow(), expected);
    assert_eq!(level.get(), original);
    assert!(validated_recovery_state(data)?.is_none());
    let count = writes.get();
    assert_eq!(
        finish_audio_exit(data, ExitMode::User, reload)?,
        ExitOutcome::Restored
    );
    assert_eq!(count, writes.get());
    assert_eq!(
        count,
        if automatic {
            2 + defaults[..2].iter().filter(|id| *id != &input.id).count()
        } else {
            0
        }
    );
    println!(
        "{} auto={automatic} exit={exit} simulated_role_writes={count} restored=true",
        input.name
    );
    Ok(())
}

#[test]
#[ignore = "Read-only native endpoint inventory and simulated recovery in a fresh directory"]
fn aud_rec_09_10_read_only() -> Result<()> {
    let _com = ComScope::new()?;
    let root = PathBuf::from(
        std::env::var_os("MAXI_ROUTE_EVIDENCE_DIR").context("Missing evidence directory")?,
    )
    .join("replay");
    fs::create_dir(&root)?;
    let before = snapshot()?;
    let devices = devices()?;
    let sources = devices.iter().filter(|d| d.vb_cable).collect::<Vec<_>>();
    anyhow::ensure!(!sources.is_empty(), "No VB-CABLE endpoint");
    println!(
        "render={} capture_roles={} volume_reads={}",
        devices.len(),
        before.recording.len(),
        before.levels.len()
    );
    for (index, input) in sources.iter().enumerate() {
        let client: IAudioClient = unsafe { device(&input.id)?.Activate(CLSCTX_ALL, None)? };
        let format = MixFormat::new(&client)?;
        println!(
            "{} mix={} Hz, {} channels, {} bits",
            input.name, format.rate, format.channels, format.bits
        );
        for automatic in [false, true] {
            for exit in [false, true] {
                let data = root.join(format!("{index}-{automatic}-{exit}"));
                replay(&data, &devices, &before.playback, input, automatic, exit)?;
                assert!(snapshot()? == before, "Host audio state changed");
            }
        }
        // A pre-existing cable default is relinquished to the verified physical
        // destination after a successful automatic Full run.
        let mut on_cable = before.playback.clone();
        on_cable[0].clone_from(&input.id);
        for exit in [false, true] {
            let data = root.join(format!("{index}-prior-cable-{exit}"));
            replay(&data, &devices, &on_cable, input, true, exit)?;
            assert!(snapshot()? == before, "Host audio state changed");
        }
    }
    println!(
        "All playback and recording roles, endpoint levels and mute values match the initial reads"
    );
    Ok(())
}
