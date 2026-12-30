//! Opt-in, software-only evidence. Never calls run(), bootstrap(), or a backend handler.
use super::{InstallerBounds, InstallerWindow, PlaybackOutput};
use slint::{ComponentHandle, Model, VecModel, platform::{
    software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    Clipboard, Key, Platform, PlatformError, PointerEventButton, WindowAdapter, WindowEvent,
}};
use std::{cell::{Cell, RefCell}, path::{Path, PathBuf}, rc::Rc, time::Duration};

struct Headless(Rc<MinimalSoftwareWindow>, Rc<Cell<Duration>>, Rc<RefCell<Option<String>>>, Rc<Cell<usize>>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> { Ok(self.0.clone()) }
    fn duration_since_start(&self) -> Duration { self.1.get() }
    fn clipboard_text(&self, clipboard: Clipboard) -> Option<String> {
        if !matches!(clipboard, Clipboard::DefaultClipboard) { return None; }
        self.3.set(self.3.get() + 1); self.2.borrow().clone()
    }
    fn set_clipboard_text(&self, text: &str, clipboard: Clipboard) {
        if matches!(clipboard, Clipboard::DefaultClipboard) { *self.2.borrow_mut() = Some(text.into()); }
    }
}

fn settle(clock: &Cell<Duration>) {
    // The page reveal first starts at a 16 ms timer, then animates for 240 ms.
    for _ in 0..10 {
        clock.set(clock.get() + Duration::from_millis(40));
        slint::platform::update_timers_and_animations();
    }
}

fn click(ui: &InstallerWindow, b: InstallerBounds) {
    let position = slint::LogicalPosition::new(b.x + b.width / 2., b.y + b.height / 2.);
    for event in [WindowEvent::PointerMoved { position },
        WindowEvent::PointerPressed { position, button: PointerEventButton::Left },
        WindowEvent::PointerReleased { position, button: PointerEventButton::Left }] {
        ui.window().dispatch_event(event);
    }
}
fn click_primary(ui: &InstallerWindow) { click(ui, ui.get_visual_primary_bounds()); }
fn key(ui: &InstallerWindow, text: impl Into<slint::SharedString>) {
    let text = text.into();
    ui.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
    ui.window().dispatch_event(WindowEvent::KeyReleased { text });
}
fn chord(ui: &InstallerWindow, modifiers: &[Key], text: &str) {
    for modifier in modifiers { ui.window().dispatch_event(WindowEvent::KeyPressed { text: (*modifier).into() }); }
    key(ui, text);
    for modifier in modifiers.iter().rev() { ui.window().dispatch_event(WindowEvent::KeyReleased { text: (*modifier).into() }); }
}
fn save_png(directory: &Path, label: &str, size: slint::PhysicalSize, pixels: &[slint::Rgb8Pixel]) {
    let mut encoder = png::Encoder::new(std::fs::OpenOptions::new().write(true).create_new(true).open(directory.join(format!("{label}.png"))).unwrap(), size.width, size.height);
    encoder.set_color(png::ColorType::Rgb); encoder.set_depth(png::BitDepth::Eight);
    encoder.write_header().unwrap().write_image_data(&pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect::<Vec<_>>()).unwrap();
}

fn fits(b: InstallerBounds, width: f32, height: f32) -> bool {
    b.width > 0. && b.height > 0. && b.x >= -0.5 && b.y >= -0.5
        && b.x + b.width <= width + 0.5 && b.y + b.height <= height + 0.5
}

fn clipboard_checks(ui: &InstallerWindow, adapter: &MinimalSoftwareWindow, clock: &Cell<Duration>, clipboard: &RefCell<Option<String>>, reads: &Cell<usize>, failures: &mut Vec<String>) {
    let mut check = |ok: bool, label: &str| { if !ok { failures.push(format!("Clipboard: {label}")); } };
    let layout = || {
        settle(clock); ui.window().request_redraw();
        let size = ui.window().size(); let mut pixels = vec![slint::Rgb8Pixel::default(); (size.width * size.height) as usize];
        adapter.draw_if_needed(|renderer| { renderer.render(&mut pixels, size.width as usize); });
    };
    for english in [false, true] {
        ui.set_english(english); ui.set_uninstall(false); ui.set_busy(false); ui.set_step(2); ui.set_error("".into()); layout();
        for (select, paste) in [("a", "v"), ("ش", "ر"), ("A", "V")] {
            ui.set_install_path("old/path".into()); click(ui, ui.get_visual_path_bounds());
            chord(ui, &[Key::Control], select); *clipboard.borrow_mut() = Some("C:\\آزمایش🙂".into());
            let before = reads.get(); chord(ui, &[Key::Control], paste);
            check(ui.get_install_path() == "C:\\آزمایش🙂" && reads.get() == before + 1, "Latin/Persian/Caps paste must replace selection exactly once");
        }
        ui.set_install_path("right-control-alone".into()); click(ui, ui.get_visual_path_bounds());
        let before = reads.get(); key(ui, Key::ControlR);
        check(ui.get_install_path() == "right-control-alone" && reads.get() == before, "Right Ctrl alone must never read clipboard or change text");
        chord(ui, &[Key::ControlR], "a"); *clipboard.borrow_mut() = Some("right-control-paste".into());
        chord(ui, &[Key::ControlR], "v");
        check(ui.get_install_path() == "right-control-paste" && reads.get() == before + 1, "Right Ctrl+V must paste once through the normal modifier path");
        ui.set_install_path("a😀ب".into()); click(ui, ui.get_visual_path_bounds());
        chord(ui, &[Key::Control], &slint::SharedString::from(Key::Home));
        chord(ui, &[Key::Shift], &slint::SharedString::from(Key::RightArrow));
        *clipboard.borrow_mut() = Some("ی".into()); let before = reads.get(); chord(ui, &[Key::Control], "ر");
        check(ui.get_install_path() == "ی😀ب" && reads.get() == before + 1, &format!("Unicode selection must preserve surrounding characters: en={english}, actual={:?}, reads={before}->{}, expected=ی😀ب", ui.get_install_path(), reads.get()));
        chord(ui, &[Key::Control], &slint::SharedString::from(Key::End));
        *clipboard.borrow_mut() = Some("🟢".into()); chord(ui, &[Key::Control], "v");
        check(ui.get_install_path() == "ی😀ب🟢", &format!("Ctrl+V must insert at the caret without selecting the whole path: en={english}, actual={:?}, reads={}, expected=ی😀ب🟢", ui.get_install_path(), reads.get()));
        chord(ui, &[Key::Control], "ش"); let before = reads.get(); key(ui, "فارسی");
        check(ui.get_install_path() == "فارسی" && reads.get() == before, "ordinary Persian typing must remain native");
        for modifier in [Key::Shift, Key::Alt, Key::Meta] {
            ui.set_install_path("abcdef".into()); click(ui, ui.get_visual_path_bounds()); chord(ui, &[Key::Control], "a");
            let before = reads.get(); chord(ui, &[Key::Control, modifier], "v"); key(ui, "X");
            check(ui.get_install_path() == "X" && reads.get() == before, "forbidden paste chord must preserve selection and never read clipboard");
            ui.set_install_path("abcdef".into()); key(ui, Key::End); chord(ui, &[Key::Control, modifier], "a"); key(ui, "X");
            check(ui.get_install_path() == "abcdefX" && reads.get() == before, "forbidden select-all chord must preserve caret");
        }
        for empty in [None, Some(String::new())] {
            *clipboard.borrow_mut() = empty; ui.set_install_path("unchanged".into()); click(ui, ui.get_visual_path_bounds()); chord(ui, &[Key::Control], "a");
            let before = reads.get(); chord(ui, &[Key::Control], "v");
            check(ui.get_install_path() == "unchanged" && reads.get() == before + 1, "None/empty clipboard must leave text unchanged");
            click(ui, ui.get_visual_paste_bounds());
            check(ui.get_install_path() == "unchanged" && reads.get() == before + 2, "None/empty Paste path action must also leave text unchanged");
        }
        *clipboard.borrow_mut() = Some("C:\\مسیر کامل🙂".into()); ui.set_install_path("replace the entire path".into());
        let before = reads.get(); click(ui, ui.get_visual_paste_bounds());
        check(ui.get_install_path() == "C:\\مسیر کامل🙂" && reads.get() == before + 1, "Paste path button must replace the whole field exactly once");
        for state in 0..3 {
            ui.set_busy(false); ui.set_uninstall(false); ui.set_step(2); ui.set_install_path("kept".into()); layout(); click(ui, ui.get_visual_path_bounds());
            if state == 0 { ui.set_busy(true); } else if state == 1 { ui.set_uninstall(true); ui.set_step(1); } else { ui.set_step(0); }
            layout(); let before = reads.get(); chord(ui, &[Key::Control], "v");
            if state == 0 { click(ui, ui.get_visual_paste_bounds()); }
            check(ui.get_install_path() == "kept" && reads.get() == before, "busy/uninstall/hidden path must never read clipboard or mutate text");
        }
    }
}

#[test]
#[ignore = "Opt-in headless installer evidence; writes PNGs only to MAXI_INSTALLER_VISUAL_DIR"]
fn installer_headless_visual_matrix() {
    let directory = PathBuf::from(std::env::var_os("MAXI_INSTALLER_VISUAL_DIR")
        .expect("Set an explicit output directory for visual evidence"));
    assert!(directory.is_absolute(), "Evidence directory must be absolute");
    let workspace = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap();
    let directory = directory.canonicalize().expect("Root must create a fresh evidence directory first");
    assert!(directory.is_dir() && directory != workspace && directory.starts_with(&workspace), "Evidence directory must be strictly beneath the workspace");
    let adapter = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let clock = Rc::new(Cell::new(Duration::ZERO));
    let clipboard = Rc::new(RefCell::new(None));
    let clipboard_reads = Rc::new(Cell::new(0));
    slint::platform::set_platform(Box::new(Headless(adapter.clone(), clock.clone(), clipboard.clone(), clipboard_reads.clone()))).unwrap();
    let ui = InstallerWindow::new().unwrap();
    assert!(!ui.get_delete_data() && !ui.get_remove_cable(), "Destructive options must default to false");
    // The fixture callbacks only increment counters.
    let next_calls = Rc::new(Cell::new(0));
    let observed = next_calls.clone();
    ui.on_next(move || observed.set(observed.get() + 1));
    let close_calls = Rc::new(Cell::new(0));
    let observed_close = close_calls.clone();
    ui.on_close_app(move || observed_close.set(observed_close.get() + 1));
    let browse_calls = Rc::new(Cell::new(0));
    let observed_browse = browse_calls.clone();
    ui.on_browse(move || observed_browse.set(observed_browse.get() + 1));
    ui.set_version("visual-fixture".into());
    ui.set_version_label("v1.0.4 · Visual fixture".into());
    let output = "Fixture physical speakers / خروجی فیزیکی آزمایشی — USB High Definition Audio Device with a deliberately long name";
    ui.set_fallback_name(output.into());
    ui.show().unwrap(); // MinimalSoftwareWindow has no native window or event loop.
    let mut failures = Vec::new();
    let mut scroll_samples = Vec::new();
    let dense_only = std::env::var_os("MAXI_INSTALLER_VISUAL_DENSE_ONLY").is_some();
    let mut captures = 0;
    let legal_rows = (super::terms(false).row_count(), super::terms(true).row_count());
    let sizes = std::env::var("MAXI_INSTALLER_VISUAL_SIZES").ok().map(|value| {
        value.split(',').map(|size| {
            let (w, h) = size.split_once('x').expect("Expected comma-separated WIDTHxHEIGHT");
            (w.parse::<f32>().unwrap(), h.parse::<f32>().unwrap())
        }).collect::<Vec<_>>()
    }).unwrap_or_else(|| vec![(960., 680.), (800., 520.)]);
    for scale in [1., 1.5] {
        ui.window().dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor: scale });
        for &(width, height) in &sizes {
            adapter.set_size(slint::LogicalSize::new(width, height));
            for english in [false, true] {
                ui.set_english(english);
                ui.set_terms(super::terms(english)); // Pure include_str legal text parser.
                ui.set_install_path(if english {
                    r"C:\MaxiSoundSet-VisualFixture\A deliberately long installation folder\MAXI SOUNDSET"
                } else { r"C:\MaxiSoundSet-VisualFixture\پوشه آزمایشی با نام طولانی برای بررسی مسیر نصب\MAXI SOUNDSET" }.into());
                for scenario in ["welcome", "agreement-top", "agreement-end", "location", "install-running", "install-closing", "progress", "finish",
                    "uninstall-default", "uninstall-unknown", "uninstall-running", "uninstall-closing",
                    "uninstall-no-output", "uninstall-output", "uninstall-dense-top", "uninstall-dense-bottom", "error-long",
                    "uninstall-welcome", "uninstall-progress", "uninstall-finish"] {
                    if dense_only && !matches!(scenario, "install-running" | "install-closing" | "uninstall-dense-top" | "uninstall-dense-bottom" | "error-long") { continue; }
                    ui.set_uninstall(scenario.starts_with("uninstall"));
                    ui.set_busy(false); ui.set_app_running(false); ui.set_closing_app(false);
                    ui.set_delete_data(false); ui.set_remove_cable(false); ui.set_accepted(false);
                    ui.set_selected_output_id("".into()); ui.set_selected_output_index(-1);
                    ui.set_playback_outputs(Rc::new(VecModel::from(vec![PlaybackOutput {
                        id: "fixture-physical-output".into(), name: output.into(),
                    }])).into());
                    ui.set_playback_output_names(Rc::new(VecModel::from(vec![slint::SharedString::from(output)])).into());

                    ui.set_cable_presence(1); ui.set_cable_provenance(2); ui.set_fallback_state(1);
                    ui.set_default_route_state(2); ui.set_recovery_state(1);
                    ui.set_error("".into()); ui.set_agreement_scroll_y(0.);
                    ui.set_cable_result("".into()); ui.set_cable_restart_recommended(false);
                    ui.set_step(match scenario {
                        "welcome" | "uninstall-welcome" => 0, "location" | "install-running" | "install-closing" | "error-long" => 2,
                        "progress" | "uninstall-progress" => 3, "finish" | "uninstall-finish" => 4, _ => 1,
                    });
                    match scenario {
                        "progress" | "uninstall-progress" => {
                            ui.set_busy(true); ui.set_progress(0.56);
                            ui.set_message(if scenario == "uninstall-progress" {
                                if english { "Removing installed application files…" } else { "در حال حذف فایل‌های نصب‌شده برنامه…" }
                            } else if english { "Copying included application files…" } else { "در حال کپی فایل‌های همراه برنامه…" }.into());
                        }
                        "uninstall-finish" => {
                            ui.set_cable_restart_recommended(true);
                            ui.set_cable_result("Synthetic cable removal status: the official setup completed and Windows playback outputs were checked. وضعیت آزمایشی: نصاب رسمی پایان یافت و خروجی‌های پخش ویندوز بررسی شدند.".into());
                        }
                        "uninstall-unknown" => ui.set_cable_presence(3),
                        "install-running" | "uninstall-running" => ui.set_app_running(true),
                        "install-closing" => { ui.set_closing_app(true); ui.set_busy(true); }
                        "uninstall-closing" => { ui.set_app_running(true); ui.set_closing_app(true); ui.set_busy(true); }
                        "uninstall-no-output" => ui.set_remove_cable(true),
                        "uninstall-output" => {
                            ui.set_remove_cable(true); ui.set_selected_output_index(0);
                            ui.set_selected_output_id("fixture-physical-output".into());
                        }
                        "uninstall-dense-top" | "uninstall-dense-bottom" => {
                            ui.set_remove_cable(true); ui.set_app_running(true);
                            ui.set_playback_outputs(Rc::new(VecModel::<PlaybackOutput>::default()).into());
                            ui.set_playback_output_names(Rc::new(VecModel::<slint::SharedString>::default()).into());
                            ui.set_cable_restart_recommended(true);
                            ui.set_cable_result("Synthetic cable status: installation history and current audio outputs require review before removal. وضعیت آزمایشی کابل و خروجی‌های صوتی باید پیش از حذف بررسی شوند.".into());
                            ui.set_error("Synthetic diagnostic with long path C:\\MaxiSoundSet-VisualFixture\\MAXI SOUNDSET. خطای آزمایشی با مسیر نصب طولانی.".into());
                        }
                        "error-long" => ui.set_error((if english {
                            "Operation failed. Check for a file in use or missing write permission: C:\\MaxiSoundSet-VisualFixture\\A deliberately long installation folder\\Uninstall.exe. Choose another folder and retry. "
                        } else { "انجام عملیات ناموفق بود. بررسی کن که فایل در حال استفاده نباشد و اجازه نوشتن داشته باشی. مسیر طولانی برای آزمون نمایش خطا اینجا آمده است. C:\\MaxiSoundSet-VisualFixture\\پوشه آزمایشی طولانی\\Uninstall.exe. " }).repeat(4).into()),
                        _ => {}
                    }
                    settle(&clock);
                    // Scroll content/text geometry is resolved by renderer layout,
                    // not when properties or the synthetic clock alone change.
                    let size = ui.window().size();
                    let mut pixels = vec![slint::Rgb8Pixel::default(); (size.width * size.height) as usize];
                    for _ in 0..2 {
                        ui.window().request_redraw();
                        adapter.draw_if_needed(|renderer| { renderer.render(&mut pixels, size.width as usize); });
                        settle(&clock);
                    }
                    let error_at_top = ui.get_visual_error_bounds();
                    let has_error = !ui.get_error().is_empty();
                    if scenario.starts_with("uninstall") {
                        let b = ui.get_visual_card_bounds();
                        let position = slint::LogicalPosition::new(b.x + b.width / 2., b.y + b.height / 2.);
                        let before_scroll = ui.get_visual_page_scroll_y();
                        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
                        ui.window().dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0., delta_y: if scenario == "uninstall-dense-bottom" { -100000. } else { 100000. } });
                        settle(&clock);
                        if scenario == "uninstall-dense-bottom" { scroll_samples.push(format!("{width}x{height} scale={scale} en={english} {scenario}: range={} offset={before_scroll}->{}", ui.get_visual_page_scroll_range(), ui.get_visual_page_scroll_y())); }
                    }
                    if scenario.starts_with("agreement") {
                        let range = ui.get_agreement_content_height() - ui.get_agreement_visible_height();
                        if range <= 20. { failures.push(format!("Agreement not scrollable: en={english} content={} visible={} rows={legal_rows:?}", ui.get_agreement_content_height(), ui.get_agreement_visible_height())); }
                        if scenario == "agreement-end" {
                            let b = ui.get_visual_card_bounds();
                            let position = slint::LogicalPosition::new(b.x + b.width / 2., b.y + b.height / 2.);
                            ui.window().dispatch_event(WindowEvent::PointerMoved { position });
                            ui.window().dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0., delta_y: -100000. });
                            settle(&clock);
                            ui.window().request_redraw();
                            adapter.draw_if_needed(|renderer| { renderer.render(&mut pixels, size.width as usize); });
                            let actual_range = ui.get_agreement_content_height() - ui.get_agreement_visible_height();
                            scroll_samples.push(format!("{width}x{height} scale={scale} en={english} agreement-end: range={range}->{actual_range} offset={}", ui.get_agreement_scroll_y()));
                            if (ui.get_agreement_scroll_y() + actual_range).abs() >= 1. { failures.push(format!("Agreement end unreachable after wheel/layout: en={english} offset={} range={actual_range}", ui.get_agreement_scroll_y())); }
                        }
                    }
                    let label = format!("{width}x{height}-scale{scale}-{}-{scenario}", if english { "EN" } else { "FA" });
                    ui.window().request_redraw();
                    assert!(adapter.draw_if_needed(|renderer| { renderer.render(&mut pixels, size.width as usize); }));
                    save_png(&directory, &label, size, &pixels);
                    captures += 1;
                    if scenario == "uninstall-default" {
                        let row = ui.get_visual_delete_data_bounds(); let native = ui.get_visual_delete_data_box_bounds();
                        if (row.height - 24.).abs() > 0.5 || (native.width - 18.).abs() > 0.1 || (native.height - 18.).abs() > 0.1 { failures.push(format!("{label}: uninstall checkbox row/glyph geometry failed")); }
                        click(&ui, row);
                        for checked in [true, false] {
                            if !checked { key(&ui, " "); }
                            if ui.get_delete_data() != checked || !ui.get_visual_delete_data_focused() { failures.push(format!("{label}: uninstall checkbox pointer/Space focus failed, checked={checked}")); }
                            let path = ui.get_install_path(); let before_reads = clipboard_reads.get();
                            *clipboard.borrow_mut() = Some("must-not-paste-into-uninstaller".into()); chord(&ui, &[Key::Control], "v");
                            if ui.get_install_path() != path || clipboard_reads.get() != before_reads { failures.push(format!("{label}: focused uninstall checkbox allowed path paste")); }
                            settle(&clock); ui.window().request_redraw();
                            adapter.draw_if_needed(|renderer| { renderer.render(&mut pixels, size.width as usize); });
                            save_png(&directory, &format!("{label}-focused-{}", if checked { "checked" } else { "unchecked" }), size, &pixels); captures += 1;
                        }
                        if ui.get_delete_data() || ui.get_remove_cable() { failures.push(format!("{label}: uninstall focus probe failed to preserve default-false destructive options")); }
                    }
                    let (viewport, content) = if scenario.starts_with("agreement") { (ui.get_visual_agreement_viewport_bounds(), ui.get_visual_agreement_content_bounds()) } else { (ui.get_visual_page_viewport_bounds(), ui.get_visual_page_content_bounds()) };
                    let clearance = viewport.x + viewport.width - 14. - (content.x + content.width);
                    if (clearance - 18.).abs() > 0.5 { failures.push(format!("{label}: text content/scrollbar clearance={clearance}")); }
                    if scenario.starts_with("agreement") {
                        let consent = ui.get_visual_consent_bounds();
                        let native = ui.get_visual_consent_box_bounds();
                        let gap = consent.y - (viewport.y + viewport.height);
                        scroll_samples.push(format!("{label}: legal viewport/consent gap={gap}, consent-height={}, native={native:?}, scrollbar-clearance={clearance}", consent.height));
                        if !(11.9..=16.1).contains(&gap) || (consent.height - 24.).abs() > 0.5 || (native.width - 18.).abs() > 0.1 || (native.height - 18.).abs() > 0.1 { failures.push(format!("{label}: consent spacing/glyph geometry failed")); }
                        if scenario == "agreement-top" {
                            click(&ui, consent);
                            for checked in [true, false] {
                                if !checked { key(&ui, " "); }
                                if ui.get_accepted() != checked || !ui.get_visual_consent_focused() { failures.push(format!("{label}: native checkbox pointer/Space focus failed, checked={checked}")); }
                                settle(&clock); ui.window().request_redraw();
                                adapter.draw_if_needed(|renderer| { renderer.render(&mut pixels, size.width as usize); });
                                save_png(&directory, &format!("{label}-focused-{}", if checked { "checked" } else { "unchecked" }), size, &pixels);
                                captures += 1;
                            }
                        }
                    }
                    if scenario.starts_with("uninstall-dense") { scroll_samples.push(format!("{label}: content={} page actual/pref={}/{} status bounds={:?} pref={} error={:?}", ui.get_visual_content_height(), ui.get_visual_page_height(), ui.get_visual_page_preferred_height(), ui.get_visual_status_bounds(), ui.get_visual_status_preferred_height(), ui.get_visual_error_bounds())); }
                    for (name, bounds) in [("card", ui.get_visual_card_bounds()), ("footer", ui.get_visual_footer_bounds()), ("primary", ui.get_visual_primary_bounds())] {
                        if !fits(bounds.clone(), width, height) { failures.push(format!("{label}: {name} outside {width}x{height}: {bounds:?}")); }
                    }
                    let header_end = if english { ui.get_visual_language_bounds() } else { ui.get_visual_logo_bounds() };
                    let primary = ui.get_visual_primary_bounds();
                    if (header_end.x + header_end.width - (width - 24.)).abs() > 1. || (if english { primary.x + primary.width - (width - 24.) } else { primary.x - 24. }).abs() > 1. { failures.push(format!("{label}: header/footer do not fill and mirror the window: header={header_end:?}, primary={primary:?}")); }
                    if !matches!(scenario, "finish" | "uninstall-finish") {
                        let mut buttons = [ui.get_visual_cancel_bounds(), ui.get_visual_back_bounds(), ui.get_visual_primary_bounds()];
                        if buttons.iter().any(|b| !fits(b.clone(), width, height)) { failures.push(format!("{label}: footer action is outside the window: {buttons:?}")); }
                        buttons.sort_by(|a, b| a.x.total_cmp(&b.x));
                        for pair in buttons.windows(2) {
                            if pair[0].x + pair[0].width + 8. > pair[1].x { failures.push(format!("{label}: footer buttons overlap: {pair:?}")); }
                        }
                    }
                    if scenario == "uninstall-dense-bottom" && (ui.get_visual_page_scroll_range() <= 0. || (ui.get_visual_page_scroll_y() + ui.get_visual_page_scroll_range()).abs() > 1.) {
                        failures.push(format!("{label}: actual pointer scroll did not reach content bottom"));
                    }
                    let error = ui.get_visual_error_bounds();
                    if has_error {
                        let footer = ui.get_visual_footer_bounds();
                        if !fits(error.clone(), width, height) || !(20.0..=88.5).contains(&error.height)
                            || error.y + error.height > footer.y || error.y < viewport.y + viewport.height - 0.5
                            || (error_at_top.y - error.y).abs() > 0.5 || ui.get_visual_error_scroll_y().abs() > 0.5
                        {
                            failures.push(format!("{label}: diagnostic did not stay visible above the footer: {error:?}, page={viewport:?}, footer={footer:?}"));
                        }
                    } else if error.height > 0.5 {
                        failures.push(format!("{label}: empty diagnostic reserved layout space: {error:?}"));
                    }
                    if scenario == "error-long" {
                        let position = slint::LogicalPosition::new(error.x + error.width / 2., error.y + error.height / 2.);
                        let page_offset = ui.get_visual_page_scroll_y();
                        let range = ui.get_visual_error_scroll_range();
                        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
                        ui.window().dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0., delta_y: -100000. });
                        settle(&clock);
                        let offset = ui.get_visual_error_scroll_y();
                        if range <= 0. || (offset + range).abs() > 1. || (page_offset - ui.get_visual_page_scroll_y()).abs() > 0.5 {
                            failures.push(format!("{label}: long diagnostic could not scroll independently: range={range} offset={offset}"));
                        }
                    }
                    if matches!(scenario, "install-running" | "install-closing" | "uninstall-dense-top") {
                        let close = ui.get_visual_close_bounds();
                        if !fits(close.clone(), width, height) || close.y + close.height > viewport.y + viewport.height { failures.push(format!("{label}: Close is not visible at the top of the scroll area: {close:?}")); }
                        let warning = ui.get_visual_warning_bounds();
                        if warning.y + warning.height - (close.y + close.height) < 12. { failures.push(format!("{label}: Close lacks bottom padding: close={close:?}, warning={warning:?}")); }
                        let before_close = close_calls.get();
                        click(&ui, close);
                        let close_allowed = scenario != "install-closing";
                        if close_calls.get() != before_close + i32::from(close_allowed) { failures.push(format!("{label}: Close pointer eligibility failed")); }
                    }
                    if matches!(scenario, "install-running" | "install-closing") {
                        let position = slint::LogicalPosition::new(viewport.x + viewport.width / 2., viewport.y + viewport.height / 2.);
                        ui.window().dispatch_event(WindowEvent::PointerMoved { position });
                        ui.window().dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0., delta_y: -100000. });
                        settle(&clock);
                        let browse = ui.get_visual_browse_bounds();
                        let paste = ui.get_visual_paste_bounds();
                        for control in [&browse, &paste] {
                            if control.y < viewport.y - 0.5 || control.y + control.height > viewport.y + viewport.height + 0.5 {
                                failures.push(format!("{label}: location action is outside the scroll viewport: {control:?}"));
                            }
                        }
                        let before_browse = browse_calls.get();
                        let before_reads = clipboard_reads.get();
                        let old_path = ui.get_install_path();
                        let fixture_path = r"C:\MaxiSoundSet-VisualFixture\Other location";
                        let old_clipboard = clipboard.replace(Some(fixture_path.into()));
                        click(&ui, browse.clone());
                        click(&ui, paste);
                        if scenario == "install-running" {
                            if browse_calls.get() != before_browse + 1 || clipboard_reads.get() != before_reads + 1 || ui.get_install_path() != fixture_path {
                                failures.push(format!("{label}: Browse/Paste pointer actions did not work after scrolling"));
                            }
                            ui.set_busy(true);
                            click(&ui, browse);
                            ui.set_busy(false);
                            if browse_calls.get() != before_browse + 1 { failures.push(format!("{label}: Browse remained actionable while busy")); }
                        } else if browse_calls.get() != before_browse || clipboard_reads.get() != before_reads || ui.get_install_path() != old_path {
                            failures.push(format!("{label}: Browse/Paste remained actionable during shutdown"));
                        }
                        ui.set_install_path(old_path);
                        *clipboard.borrow_mut() = old_clipboard;
                        // The next fixture can reuse step 2, so restore its scroll origin with a wheel event.
                        ui.window().dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0., delta_y: 100000. });
                        settle(&clock);
                    }
                    let before = next_calls.get();
                    click_primary(&ui);
                    let allowed = !matches!(scenario, "agreement-top" | "agreement-end" | "install-running" | "install-closing" | "progress" | "uninstall-progress" | "uninstall-running" | "uninstall-closing" | "uninstall-no-output" | "uninstall-dense-top" | "uninstall-dense-bottom");
                    if next_calls.get() != before + i32::from(allowed) { failures.push(format!("{label}: pointer action eligibility failed")); }
                    // Positive control at unchanged geometry detects coordinate misses.
                    if !allowed {
                        let prior = (ui.get_busy(), ui.get_app_running(), ui.get_accepted(), ui.get_selected_output_id(), ui.get_closing_app());
                        ui.set_busy(false);
                        if scenario == "install-closing" {
                            click_primary(&ui);
                            if next_calls.get() != before { failures.push(format!("{label}: Install remained actionable during shutdown without the busy flag")); }
                        }
                        ui.set_app_running(false); ui.set_closing_app(false); ui.set_accepted(true);
                        ui.set_selected_output_id("fixture-physical-output".into()); click_primary(&ui);
                        if next_calls.get() != before + 1 { failures.push(format!("{label}: enabled positive-control click missed")); }
                        ui.set_busy(prior.0); ui.set_app_running(prior.1); ui.set_accepted(prior.2); ui.set_closing_app(prior.4);
                        ui.set_selected_output_id(prior.3); click_primary(&ui);
                        if next_calls.get() != before + 1 { failures.push(format!("{label}: disabled action remained actionable")); }
                    }
                    if !matches!(scenario, "uninstall-no-output" | "uninstall-output" | "uninstall-dense-top" | "uninstall-dense-bottom") {
                        assert!(!ui.get_delete_data() && !ui.get_remove_cable(), "Probe changed default destructive options");
                    }
                }
            }
        }
    }
    clipboard_checks(&ui, &adapter, &clock, &clipboard, &clipboard_reads, &mut failures);
    ui.set_delete_data(false); ui.set_remove_cable(false); ui.hide().unwrap();
    let report = format!("{captures} actual Slint software PNGs; legal rows FA/EN={legal_rows:?}; synthetic clock only; local next/close/browse counters only; no production callbacks; in-memory clipboard checks in FA/EN, {} default-clipboard reads, no OS clipboard.\n{}\n{}\n", clipboard_reads.get(), scroll_samples.join("\n"), failures.join("\n"));
    use std::io::Write;
    std::fs::OpenOptions::new().write(true).create_new(true).open(directory.join("visual-report.txt")).unwrap().write_all(report.as_bytes()).unwrap();
    assert!(failures.is_empty(), "{report}");
}
