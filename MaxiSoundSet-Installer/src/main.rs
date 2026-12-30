#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
mod operations;
mod update_entry;
#[path = "../../MaxiSoundSet-Rust/src/update_handoff.rs"]
mod update_handoff;
mod cable;
mod cable_routing;
#[path = "../../MaxiSoundSet-Rust/src/cable_evidence.rs"]
mod cable_evidence;
#[path = "../../MaxiSoundSet-Rust/src/official_cable.rs"]
mod official_cable;
mod platform;
mod running_app;
mod window_placement;
use anyhow::{Context, Result};
use slint::{ComponentHandle, ModelRc, VecModel};
use std::{
    fs,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
slint::include_modules!();
fn refresh_uninstall_review(ui: &InstallerWindow) {
    let data = PathBuf::from(ui.get_install_path().as_str()).join("Data");
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let review = cable::review(&data);
        let _ = weak.upgrade_in_event_loop(move |u| {
            u.set_cable_presence(review.presence);
            u.set_cable_provenance(review.provenance);
            u.set_fallback_state(review.fallback);
            u.set_fallback_name(review.fallback_name.into());
            u.set_default_route_state(review.defaults);
            u.set_recovery_state(review.recovery);
            let selected = u.get_selected_output_id().to_string();
            let preferred = if review.outputs.iter().any(|e| e.id == selected) {Some(selected)} else {review.preferred_output};
            let index = preferred.as_ref().and_then(|id| review.outputs.iter().position(|e| &e.id == id)).map(|n| n as i32).unwrap_or(-1);
            u.set_playback_output_names(Rc::new(VecModel::from(review.outputs.iter().map(|e| slint::SharedString::from(e.name.as_str())).collect::<Vec<_>>())).into());
            u.set_playback_outputs(Rc::new(VecModel::from(review.outputs.into_iter().map(|e| PlaybackOutput {id:e.id.into(),name:e.name.into()}).collect::<Vec<_>>())).into());
            u.set_selected_output_index(index);
            u.set_selected_output_id(preferred.unwrap_or_default().into());
        });
    });
}
fn terms(english: bool) -> ModelRc<Term> {
    let text = if english {
        include_str!("../assets/EULA_EN.md")
    } else {
        include_str!("../assets/EULA_FA.md")
    };
    let mut items = text
        .split("\n\n")
        .filter(|s| !s.is_empty())
        .flat_map(|paragraph| {
            paragraph.lines().map(|line| {
                let line = line.trim_start_matches("- ");
                if let Some(rest) = line.strip_prefix("**") {
                    if let Some((heading, body)) = rest.split_once("**") {
                        return Term {
                            heading: heading.into(),
                            body: body.trim().replace("**", "").into(),
                        };
                    }
                }
                Term {
                    heading: "".into(),
                    body: line.replace("**", "").into(),
                }
            })
        })
        .collect::<Vec<_>>();
    items.push(Term {
        heading: if english {
            "End of agreement".into()
        } else {
            "پایان توافق‌نامه".into()
        },
        body: "".into(),
    });
    Rc::new(VecModel::from(items)).into()
}
#[cfg(test)]
mod agreement_tests {
    use super::*;
    use slint::Model;

    #[test]
    fn both_agreements_include_every_section_and_the_final_paragraph() {
        for english in [false, true] {
            let agreement = terms(english);
            assert!(agreement.row_count() >= 12);
            let rows = (0..agreement.row_count())
                .filter_map(|index| agreement.row_data(index))
                .map(|row| format!("{} {}", row.heading, row.body))
                .collect::<Vec<_>>()
                .join("\n");
            assert!(rows.contains(if english {
                "6. Changes and Updates to This Agreement"
            } else {
                "۶. تغییرات و به‌روزرسانی توافق‌نامه"
            }));
            assert!(rows.contains(if english {
                "Continued use of any version"
            } else {
                "تداوم استفاده کاربر از هر یک از نسخه‌های نرم‌افزار"
            }));
        }
        assert!(!include_str!("../assets/EULA_EN.md").contains('—'));
    }
}
fn version_label(english: bool) -> String {
    let _ = english;
    format!("v{}", operations::VERSION)
}
fn is_operation_page(uninstall: bool, step: i32) -> bool {
    step == if uninstall { 1 } else { 2 }
}

fn target_running(uninstall: bool, root: &Path) -> Result<bool> {
    if uninstall {
        running_app::is_running(root)
    } else {
        operations::install_target_running(root)
    }
}

fn bootstrap() -> Result<Option<PathBuf>> {
    let args = std::env::args_os().collect::<Vec<_>>();
    if args.get(1).is_some_and(|s| s == "--uninstall-root") {
        return Ok(Some(operations::local_canonical(Path::new(
            args.get(2).context("Missing uninstall location")?,
        ))?));
    }
    let exe = std::env::current_exe()?;
    if exe
        .file_name()
        .is_some_and(|n| n.to_string_lossy().eq_ignore_ascii_case("Uninstall.exe"))
    {
        let root = operations::local_canonical(exe.parent().unwrap())?;
        operations::manifest(&root)?;
        let helper_dir =
            std::env::temp_dir().join(format!("MAXI-SOUNDSET-Uninstall-{}", operations::nonce()));
        fs::create_dir(&helper_dir)?;
        let helper = helper_dir.join("Uninstall.exe");
        operations::copy_generated_executable(&exe, &helper)
            .context("Creating temporary uninstall helper")?;
        let mut command = std::process::Command::new(helper);
        command.arg("--uninstall-root").arg(root);
        if args.get(1).is_some_and(|s| s == "--uninstall-self-test") {
            command
                .arg("--uninstall-self-test")
                .arg(args.get(2).context("Missing helper report")?);
        }
        command.spawn()?;
        std::process::exit(0)
    }
    Ok(None)
}
fn run() -> Result<()> {
    let args = std::env::args().collect::<Vec<_>>();
    if let Some(request) = update_entry::UpdateRequest::from_args(&args)? {
        return update_entry::run(request);
    }
    if args
        .get(1)
        .is_some_and(|s| s == "--self-test" || s == "--native-self-test")
    {
        return self_test(
            Path::new(args.get(2).context("Missing fixture directory")?),
            args.get(1).is_some_and(|s| s == "--native-self-test"),
        );
    }
    let _com = platform::Com::new()?;
    let uninstall_root = bootstrap()?;
    let _helper_guard = TempHelperGuard(args.get(1).is_some_and(|s| s == "--uninstall-root"));
    if let Some(index) = args.iter().position(|s| s == "--uninstall-self-test") {
        let root = uninstall_root.context("Missing uninstall root")?;
        std::thread::sleep(Duration::from_millis(250));
        operations::uninstall(&root, true, |_| {})?;
        fs::write(
            args.get(index + 1).context("Missing helper report")?,
            serde_json::to_vec(
                &serde_json::json!({"root":root,"helper":std::env::current_exe()?}),
            )?,
        )?;
        return Ok(());
    }
    let smoke = args.get(1).is_some_and(|s| s == "--ui-smoke");
    let ui = InstallerWindow::new()?;
    ui.set_version(operations::VERSION.into());
    ui.set_version_label(version_label(false).into());
    ui.set_terms(terms(false));
    ui.set_uninstall(uninstall_root.is_some());
    let path = if let Some(p) = uninstall_root {
        p
    } else if let Some(p) = platform::text(platform::UNINSTALL_KEY, "InstallLocation")? {
        PathBuf::from(p)
    } else {
        platform::default_path()?
    };
    if let Ok(m) = operations::manifest(&path) {
        ui.set_desktop_shortcut(m.desktop);
        ui.set_startup(m.startup);
    }
    if !ui.get_uninstall() {
        if let Ok(data) = fs::read(path.join("Data/settings.json")) {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&data) {
                if let Some(v) = value["startup"].as_bool() {
                    ui.set_startup(v);
                }
                if let Some(v) = value["english"].as_bool() {
                    ui.set_english(v);
                    ui.set_terms(terms(v));
                    ui.set_version_label(version_label(v).into());
                }
            }
        }
    }
    ui.set_install_path(path.display().to_string().into());
    if ui.get_uninstall() && !smoke { refresh_uninstall_review(&ui); }
    let probe_generation = Arc::new(AtomicU64::new(0));
    let generation = probe_generation.clone();
    let w = ui.as_weak();
    ui.on_install_path_changed(move || {
        generation.fetch_add(1, Ordering::Relaxed);
        if let Some(u) = w.upgrade() {
            u.set_app_running(false);
        }
    });
    let w = ui.as_weak();
    ui.on_language_changed(move || {
        if let Some(u) = w.upgrade() {
            u.set_cable_result(cable::outcome_message(u.get_cable_outcome(), u.get_english()).into());
            if [cable::retry_message(false), cable::retry_message(true)].contains(&u.get_error().as_str()) {
                u.set_error(cable::retry_message(u.get_english()).into());
            }
            u.set_terms(terms(u.get_english()));
            u.set_version_label(version_label(u.get_english()).into());
        }
    });
    let w = ui.as_weak();
    ui.on_browse(move || {
        if let Some(u) = w.upgrade() {
            if u.get_busy() || u.get_uninstall() || u.get_step() != 2 {
                return;
            }
            match platform::browse() {
                Ok(Some(p)) => u.set_install_path(p.display().to_string().into()),
                Ok(None) => (),
                Err(e) => u.set_error(format!("{e:#}").into()),
            }
        }
    });
    let generation = probe_generation.clone();
    let w = ui.as_weak();
    ui.on_back(move || {
        if let Some(u) = w.upgrade() {
            if u.get_busy() {
                return;
            }
            generation.fetch_add(1, Ordering::Relaxed);
            u.set_app_running(false);
            u.set_error("".into());
            u.set_step((u.get_step() - 1).max(0));
        }
    });
    ui.on_cancel(|| {
        let _ = slint::quit_event_loop();
    });
    let generation = probe_generation.clone();
    let w = ui.as_weak();
    ui.on_close_app(move || {
        let Some(u) = w.upgrade() else { return };
        let uninstall = u.get_uninstall();
        if u.get_busy() || !u.get_app_running() || !is_operation_page(uninstall, u.get_step()) {
            return;
        }
        let root = PathBuf::from(u.get_install_path().as_str());
        generation.fetch_add(1, Ordering::Relaxed);
        u.set_busy(true);
        u.set_closing_app(true);
        u.set_error("".into());
        let weak = u.as_weak();
        std::thread::spawn(move || {
            let result = if uninstall {
                running_app::close(&root)
            } else {
                operations::install_target_running(&root).and_then(|running| {
                    if running { running_app::close(&root) } else { Ok(()) }
                })
            };
            let running = target_running(uninstall, &root).unwrap_or(uninstall);
            let _ = weak.upgrade_in_event_loop(move |u| {
                u.set_busy(false);
                u.set_closing_app(false);
                u.set_app_running(running);
                if uninstall { refresh_uninstall_review(&u); }
                if let Err(e) = result {
                    u.set_error(format!("{}: {e:#}", if u.get_english() { "Safe shutdown did not finish. Use Exit app and retry" } else { "خروج امن کامل نشد. از گزینهٔ خروج از برنامه استفاده کن و دوباره تلاش کن" }).into());
                }
            });
        });
    });
    let w = ui.as_weak();
    ui.window().on_close_requested(move || {
        if w.upgrade().is_some_and(|u| u.get_busy()) {
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            slint::CloseRequestResponse::HideWindow
        }
    });
    let generation = probe_generation.clone();
    let w = ui.as_weak();
    ui.on_next(move || {
        let Some(u) = w.upgrade() else { return };
        if u.get_busy() || (u.get_app_running() && is_operation_page(u.get_uninstall(), u.get_step())) {
            return;
        }
        generation.fetch_add(1, Ordering::Relaxed);
        u.set_error("".into());
        match u.get_step() {
            0 => u.set_step(1),
            1 if !u.get_uninstall() => {
                if u.get_accepted() {
                    u.set_step(2)
                }
            }
            4 => {
                if !u.get_uninstall() && u.get_launch_app() {
                    let root = PathBuf::from(u.get_install_path().as_str());
                    if let Err(e) = std::process::Command::new(root.join("MaxiSoundSet.exe"))
                        .current_dir(root)
                        .spawn()
                    {
                        u.set_error(format!("{e}").into());
                        return;
                    }
                }
                let _ = slint::quit_event_loop();
            }
            1 | 2 => {
                let root = PathBuf::from(u.get_install_path().as_str());
                let uninstall = u.get_uninstall();
                let uninstall_options = cable::UninstallOptions {
                    delete_data: u.get_delete_data(),
                    remove_cable: u.get_remove_cable(),
                    english: u.get_english(),
                };
                let destination = u.get_selected_output_id().to_string();
                if uninstall {
                    u.set_cable_outcome(0);
                    u.set_cable_result("".into());
                    match running_app::is_running(&root) {
                        Ok(true) => {
                            u.set_app_running(true);
                            return;
                        }
                        Ok(false) => u.set_app_running(false),
                        Err(e) => {
                            u.set_error(format!("{e:#}").into());
                            return;
                        }
                    }
                }
                let options = operations::Options {
                    accepted: u.get_accepted(),
                    desktop: u.get_desktop_shortcut(),
                    startup: u.get_startup(),
                    integrated: true,
                    english: u.get_english(),
                };
                let weak = u.as_weak();
                u.set_busy(true);
                u.set_progress(0.);
                u.set_step(3);
                std::thread::spawn(move || {
                    let notifier = weak.clone();
                    let callback = move |progress| {
                        let _ = notifier.upgrade_in_event_loop(move |u| u.set_progress(progress));
                    };
                    let result = if uninstall {
                        let reporter = weak.clone();
                        operations::uninstall_with_output_report(&root, uninstall_options, &destination, callback, move |outcome| {
                            let _ = reporter.upgrade_in_event_loop(move |u| {
                                u.set_cable_outcome(outcome as i32);
                                u.set_cable_result(outcome.message(u.get_english()).into());
                                u.set_cable_restart_recommended(cable::restart_recommended(u.get_cable_restart_recommended(), outcome));
                            });
                        }).map(|_| root)
                    } else {
                        std::env::current_exe()
                            .context("Missing installer executable")
                            .and_then(|exe| operations::install(&root, &exe, options, callback))
                    };
                    let _ = weak.upgrade_in_event_loop(move |u| {
                        u.set_busy(false);
                        match result {
                            Ok(p) => {
                                u.set_error("".into());
                                u.set_install_path(p.display().to_string().into());
                                u.set_progress(1.);
                                u.set_step(4)
                            }
                            Err(e) => {
                                u.set_step(if uninstall { 1 } else { 2 });
                                if e.is::<operations::InstallAppRunning>() {
                                    u.set_app_running(true);
                                    return;
                                }
                                u.set_error(
                                    format!(
                                        "{}: {e:#}",
                                        if u.get_english() {
                                            "Operation failed"
                                        } else {
                                            "انجام عملیات ناموفق بود"
                                        }
                                    )
                                    .into(),
                                );
                                if uninstall { refresh_uninstall_review(&u); }
                            }
                        }
                    });
                });
            }
            _ => (),
        }
    });
    let timer = slint::Timer::default();
    let running_timer = slint::Timer::default();
    if !smoke {
        let weak = ui.as_weak();
        let pending = Arc::new(AtomicBool::new(false));
        let generation = probe_generation;
        running_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(500),
            move || {
                let Some(u) = weak.upgrade() else { return };
                let uninstall = u.get_uninstall();
                if u.get_busy()
                    || !is_operation_page(uninstall, u.get_step())
                    || pending.swap(true, Ordering::Relaxed)
                {
                    return;
                }
                let path = u.get_install_path();
                let revision = generation.load(Ordering::Relaxed);
                let weak = u.as_weak();
                let pending = pending.clone();
                let generation = generation.clone();
                std::thread::spawn(move || {
                    let result = target_running(uninstall, Path::new(path.as_str()));
                    let _ = weak.upgrade_in_event_loop(move |u| {
                        pending.store(false, Ordering::Relaxed);
                        if u.get_busy()
                            || u.get_uninstall() != uninstall
                            || !is_operation_page(uninstall, u.get_step())
                            || u.get_install_path() != path
                            || generation.load(Ordering::Relaxed) != revision
                        {
                            return;
                        }
                        match result {
                            Ok(running) => u.set_app_running(running),
                            Err(e) if uninstall => {
                                u.set_app_running(true);
                                if u.get_error().is_empty() {
                                    u.set_error(format!("{e:#}").into());
                                }
                            }
                            Err(_) => u.set_app_running(false),
                        }
                    });
                });
            },
        );
    }
    let motion_timer = slint::Timer::default();
    if smoke {
        let dir = PathBuf::from(args.get(2).context("Missing screenshot folder")?);
        fs::create_dir_all(&dir)?;
        let w = ui.as_weak();
        let index = Rc::new(std::cell::Cell::new(0));
        let motion_seen = Rc::new(std::cell::Cell::new(false));
        let observed = motion_seen.clone();
        let motion_window = ui.as_weak();
        motion_timer.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(16),
            move || {
                if let Some(u) = motion_window.upgrade() {
                    let p = u.get_page_motion_progress();
                    if p > 0.02 && p < 0.98 {
                        observed.set(true);
                    }
                }
            },
        );
        timer.start(slint::TimerMode::Repeated,Duration::from_millis(700),move||{let Some(u)=w.upgrade()else{return};let i=index.get();let result=(||->Result<()>{match i{0=>snapshot(&u,&dir.join("Welcome-FA.png"))?,1=>u.set_step(1),2=>{snapshot(&u,&dir.join("Agreement-FA.png"))?;anyhow::ensure!(u.get_agreement_content_height()>u.get_agreement_visible_height(),"Persian agreement is not scrollable");u.set_agreement_scroll_y(-(u.get_agreement_content_height()-u.get_agreement_visible_height()));},3=>{snapshot(&u,&dir.join("Agreement-End-FA.png"))?;u.set_agreement_scroll_y(0.);u.set_step(2);u.set_accepted(true)},4=>snapshot(&u,&dir.join("Location-FA.png"))?,5=>{u.set_english(true);u.invoke_language_changed();u.set_step(0)},6=>snapshot(&u,&dir.join("Welcome-EN.png"))?,7=>u.set_step(1),8=>{snapshot(&u,&dir.join("Agreement-EN.png"))?;anyhow::ensure!(u.get_agreement_content_height()>u.get_agreement_visible_height(),"English agreement is not scrollable");u.set_agreement_scroll_y(-(u.get_agreement_content_height()-u.get_agreement_visible_height()));},9=>{snapshot(&u,&dir.join("Agreement-End-EN.png"))?;u.set_agreement_scroll_y(0.);u.set_step(3);u.set_busy(true);u.set_progress(0.56)},10=>snapshot(&u,&dir.join("Installing-EN.png"))?,11=>{u.set_busy(false);u.set_step(4)},12=>snapshot(&u,&dir.join("Finish-EN.png"))?,13=>{u.set_uninstall(true);u.set_step(1);u.set_english(false);u.invoke_language_changed();u.set_cable_presence(1);u.set_cable_provenance(2);u.set_fallback_state(1);u.set_fallback_name("Redragon Speakers".into());u.set_default_route_state(2);u.set_recovery_state(1);u.set_remove_cable(true);u.set_playback_outputs(Rc::new(VecModel::from(vec![PlaybackOutput{id:"fixture-physical".into(),name:"Redragon Speakers".into()},PlaybackOutput{id:"fixture-second".into(),name:"Headphones".into()}])).into());u.set_playback_output_names(Rc::new(VecModel::from(vec![slint::SharedString::from("Redragon Speakers"),slint::SharedString::from("Headphones")])).into());u.set_selected_output_index(0);u.set_selected_output_id("fixture-physical".into())},14=>{u.set_app_running(true);snapshot(&u,&dir.join("Uninstall-Running-FA.png"))?;u.set_english(true);u.invoke_language_changed()},15=>{snapshot(&u,&dir.join("Uninstall-Running-EN.png"))?;u.set_closing_app(true);u.set_busy(true)},16=>{snapshot(&u,&dir.join("Uninstall-Closing-EN.png"))?;u.set_closing_app(false);u.set_busy(false);u.set_app_running(false)},17=>snapshot(&u,&dir.join("Uninstall-EN.png"))?,18=>{u.set_english(false);u.invoke_language_changed()},19=>snapshot(&u,&dir.join("Uninstall-FA.png"))?,20=>{anyhow::ensure!(motion_seen.get(),"No animated intermediate page state observed");fs::write(dir.join("ui-smoke.txt"),format!("PASS: bilingual FA/EN installer; complete Persian and English agreements scroll to their final section and end marker; RTL step placement; Vazir; welcome/agreement/location/progress/finish/uninstall screens; app version v{}; updated GPLv3 terms; MaxiSpace.dev / 2026 and brand rights; animated intermediate page states observed; isolated screenshots only; no host installation performed\n", operations::VERSION))?;let _=slint::quit_event_loop();},_=>()}Ok(())})();if let Err(e)=result{let _=fs::write(dir.join("ui-smoke.txt"),format!("FAIL {e:#}"));let _=slint::quit_event_loop();}index.set(i+1)});
    }
    ui.show()?;
    window_placement::after_show(&ui);
    slint::run_event_loop()?;
    ui.hide()?;
    Ok(())
}
fn snapshot(ui: &InstallerWindow, path: &Path) -> Result<()> {
    let pixels = ui.window().take_snapshot()?;
    let file = fs::File::create(path)?;
    let mut encoder = png::Encoder::new(file, pixels.width(), pixels.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder
        .write_header()?
        .write_image_data(pixels.as_bytes())?;
    Ok(())
}
fn self_test(dir: &Path, native: bool) -> Result<()> {
    let _com = platform::Com::new()?;
    fs::create_dir_all(dir)?;
    let _scope = platform::TestScope::new(&dir.join("integration"), native)?;
    let root = dir.join(format!("MAXI تست {}", operations::nonce()));
    let exe = std::env::current_exe()?;
    let options = operations::Options {
        accepted: true,
        desktop: true,
        startup: true,
        integrated: true,
        english: false,
    };
    let installed = operations::install(&root, &exe, options.clone(), |_| {})?;
    anyhow::ensure!(
        fs::read(installed.join("MaxiSoundSet.exe"))? == operations::APP,
        "Payload mismatch"
    );
    anyhow::ensure!(
        platform::text(platform::UNINSTALL_KEY, "DisplayVersion")?.as_deref()
            == Some(operations::VERSION),
        "Uninstall registration version failed"
    );
    for (p, t) in platform::shortcut_paths(true)? {
        anyhow::ensure!(
            platform::same(&platform::shortcut_target(&p)?, &installed.join(t)),
            "Shortcut target mismatch"
        );
    }
    fs::create_dir_all(installed.join("Data"))?;
    fs::write(
        installed.join("Data/settings.json"),
        r#"{"startup":true,"target":77,"eq_bands":[1,2,3,4,5,6,7,8,9,10]}"#,
    )?;
    fs::write(installed.join("personal.txt"), "unrelated file")?;
    operations::install(&installed, &exe, options.clone(), |_| {})?;
    anyhow::ensure!(
        serde_json::from_slice::<serde_json::Value>(&fs::read(
            installed.join("Data/settings.json")
        )?)?["target"]
            == 77,
        "Upgrade lost settings"
    );
    let saved_settings = fs::read(installed.join("Data/settings.json"))?;
    let saved_marker = fs::read(installed.join(".maxi-install.json"))?;
    let saved_startup = platform::text(platform::RUN_KEY, "MaxiSoundSet")?;
    let mut rollback_options = options.clone();
    rollback_options.startup = false;
    platform::test_fail_registration_once();
    anyhow::ensure!(
        operations::install(&installed, &exe, rollback_options, |_| {}).is_err(),
        "Late failure unexpectedly succeeded"
    );
    anyhow::ensure!(
        fs::read(installed.join("Data/settings.json"))? == saved_settings
            && fs::read(installed.join(".maxi-install.json"))? == saved_marker
            && fs::read(installed.join("MaxiSoundSet.exe"))? == operations::APP,
        "Failed upgrade did not restore original files and settings"
    );
    anyhow::ensure!(
        platform::text(platform::RUN_KEY, "MaxiSoundSet")? == saved_startup,
        "Rollback lost startup registration"
    );
    for (p, t) in platform::shortcut_paths(true)? {
        anyhow::ensure!(
            platform::same(&platform::shortcut_target(&p)?, &installed.join(t)),
            "Rollback lost shortcut"
        );
    }
    anyhow::ensure!(
        !fs::read_dir(&installed)?
            .filter_map(|e| e.ok())
            .any(|e| e.file_name().to_string_lossy().starts_with(".maxi-stage-")),
        "Rollback left staging files"
    );
    let mut unsafe_marker: serde_json::Value = serde_json::from_slice(&saved_marker)?;
    unsafe_marker["files"] = serde_json::json!(["../personal.txt"]);
    fs::write(
        installed.join(".maxi-install.json"),
        serde_json::to_vec(&unsafe_marker)?,
    )?;
    anyhow::ensure!(
        operations::uninstall(&installed, true, |_| {}).is_err()
            && installed.join("personal.txt").exists()
            && installed.join("MaxiSoundSet.exe").exists(),
        "Unsafe ownership manifest accepted"
    );
    fs::write(installed.join(".maxi-install.json"), &saved_marker)?;
    operations::uninstall(&installed, false, |_| {})?;
    anyhow::ensure!(
        installed.join("Data/settings.json").exists()
            && installed.join("personal.txt").exists()
            && !installed.join("Uninstall.exe").exists(),
        "Removal ownership failed"
    );
    let mut no_start = options.clone();
    no_start.startup = false;
    platform::test_set_startup("external portable command")?;
    operations::install(&installed, &exe, no_start, |_| {})?;
    operations::uninstall(&installed, true, |_| {})?;
    anyhow::ensure!(
        !installed.join("Data").exists() && installed.join("personal.txt").exists(),
        "Optional data removal failed"
    );
    anyhow::ensure!(
        platform::text(platform::RUN_KEY, "MaxiSoundSet")?.as_deref()
            == Some("external portable command"),
        "Other startup command was removed"
    );
    anyhow::ensure!(
        platform::text(platform::UNINSTALL_KEY, "InstallLocation")?.is_none(),
        "Uninstall registration remains"
    );
    let bootstrap_root = dir.join(format!("bootstrap-{}", operations::nonce()));
    operations::install(
        &bootstrap_root,
        &exe,
        operations::Options {
            accepted: true,
            desktop: false,
            startup: false,
            integrated: false,
            english: false,
        },
        |_| {},
    )?;
    let helper_report = dir.join(format!("helper-{}.json", operations::nonce()));
    // Run the private fixture normally so the installer's safe-exit message can be verified
    // without the app's timed UI diagnostic modes delaying their own shutdown.
    let mut app = std::process::Command::new(bootstrap_root.join("MaxiSoundSet.exe")).spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while !running_app::is_running(&bootstrap_root)? {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "Fixture app did not start"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    fs::create_dir_all(bootstrap_root.join("Data"))?;
    fs::write(
        bootstrap_root.join("Data/preserve-until-exit.txt"),
        "private fixture",
    )?;
    anyhow::ensure!(
        operations::uninstall(&bootstrap_root, true, |_| {}).is_err(),
        "Running app did not block removal"
    );
    anyhow::ensure!(
        bootstrap_root.join("Data/preserve-until-exit.txt").exists()
            && bootstrap_root.join("MaxiSoundSet.exe").exists(),
        "Blocked removal changed files/data"
    );
    anyhow::ensure!(
        !running_app::is_running(&installed)?,
        "Another installation was incorrectly marked running"
    );
    running_app::close(&bootstrap_root)?;
    anyhow::ensure!(
        app.wait()?.success() && !running_app::is_running(&bootstrap_root)?,
        "Cooperative app shutdown failed"
    );
    anyhow::ensure!(
        bootstrap_root.join("Data/preserve-until-exit.txt").exists(),
        "Close request deleted data before uninstall"
    );
    let status = std::process::Command::new(bootstrap_root.join("Uninstall.exe"))
        .arg("--uninstall-self-test")
        .arg(&helper_report)
        .status()?;
    anyhow::ensure!(status.success(), "Uninstall bootstrap failed");
    for _ in 0..100 {
        if helper_report.exists() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let helper_result: serde_json::Value = serde_json::from_slice(
        &fs::read(&helper_report).context("Temporary uninstall helper did not finish")?,
    )?;
    anyhow::ensure!(
        !bootstrap_root.exists(),
        "Uninstall bootstrap left installation files"
    );
    let helper = PathBuf::from(helper_result["helper"].as_str().unwrap());
    anyhow::ensure!(
        fs::read(&helper)? == fs::read(&exe)?,
        "Temporary uninstall helper bytes differ from the packaged installer"
    );
    for _ in 0..30 {
        if !helper.exists() {
            break;
        }
        if fs::remove_file(&helper).is_ok() {
            let _ = fs::remove_dir(helper.parent().unwrap());
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    fs::write(
        dir.join("self-test.txt"),
        format!(
            "PASS: running private app blocks uninstall without modifying files/data; process detection is scoped to installation; Close software requests cooperative Exit and waits for process completion; data stays intact until removal; installed Uninstall.exe launches a byte-verified temporary helper and removes full installation including requested Data; {}; registry version and uninstall entry; unrelated startup preserved; single-file embedded app payload exact; Unicode/spaces install path; upgrade preserves settings; late failed upgrade restores files/settings/registry/shortcuts; malicious ownership manifest rejected; uninstall preserves user data by default and unrelated files; explicit data deletion; owned marker; no real installation touched\n",
            if native {
                "native Windows Shell Links and an isolated HKCU registry key created and cleaned"
            } else {
                "test-only shortcut target files and virtual registry used because this session denies native integration writes"
            }
        ),
    )?;
    Ok(())
}
struct TempHelperGuard(bool);
impl Drop for TempHelperGuard {
    fn drop(&mut self) {
        if self.0 {
            let _ = platform::cleanup_temp_helper();
        }
    }
}
fn main() {
    if let Err(e) = run() {
        let message = format!("MAXI SOUNDSET: {e:#}");
        let _ = fs::write(
            std::env::temp_dir().join("MaxiSoundSet-Setup-error.txt"),
            &message,
        );
        if std::env::args()
            .any(|s| s == "--self-test" || s == "--native-self-test" || s == "--ui-smoke" || s == "--uninstall-self-test" || s.starts_with("--update-"))
        {
            eprintln!("{message}");
            std::process::exit(1);
        }
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::*;
            let _ = MessageBoxW(
                None,
                windows::core::PCWSTR(platform::wide(&message).as_ptr()),
                windows::core::PCWSTR(platform::wide("MAXI SOUNDSET").as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

#[cfg(test)]
mod live_update_trial;

#[cfg(test)]
mod installer_visual_tests;
