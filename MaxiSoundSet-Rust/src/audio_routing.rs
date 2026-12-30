//! Exact endpoint selection and role plans. No audio or Windows mutations here.
use crate::{
    core_audio::{DeviceInfo, RouteRestore},
    settings::Settings,
};
use anyhow::{Context, Result};

pub const MULTIMEDIA_ROLE: i32 = 1;
pub const FULL_ROLES: [i32; 2] = [0, MULTIMEDIA_ROLE];

pub fn initial_source(devices: &[DeviceInfo]) -> Option<String> {
    let mut official = devices.iter().filter(|d| d.vb_cable);
    if let Some(current) = official.clone().find(|d| d.system_default) {
        return Some(current.id.clone());
    }
    let first = official.next()?;
    official.next().is_none().then(|| first.id.clone())
}

pub fn guidance(english: bool) -> &'static str {
    if english {
        "Choose a playback device in this app, then select Run."
    } else {
        "در همین برنامه یک دستگاه پخش انتخاب کن، سپس «اجرا» را بزن."
    }
}

pub fn selected_cable(s: &Settings, devices: &[DeviceInfo], id: &str) -> bool {
    id == s.source_id && devices.iter().any(|d| d.id == id && d.vb_cable)
}

pub fn playback<'a>(devices: &'a [DeviceInfo], id: &str) -> Option<&'a DeviceInfo> {
    devices.iter().find(|d| d.id == id && !d.virtual_input)
}

pub fn resolve_source<'a>(s: &Settings, devices: &'a [DeviceInfo]) -> Result<&'a DeviceInfo> {
    anyhow::ensure!(
        !s.source_id.is_empty(),
        "{}",
        if s.english { "Choose a virtual input." }
        else { "یک ورودی مجازی انتخاب کن." }
    );
    let source = devices.iter().find(|d| d.id == s.source_id && d.virtual_input)
        .with_context(|| {
            if s.english { "Selected input unavailable. Reconnect or enable it, or choose another input." }
            else { "ورودی انتخابی در دسترس نیست. آن را وصل یا فعال کن، یا ورودی دیگری انتخاب کن." }
        })?;
    anyhow::ensure!(
        !s.auto_route || source.vb_cable,
        "{}",
        if s.english { "Choose a VB-CABLE input." }
        else { "ورودی VB-CABLE را انتخاب کن." }
    );
    Ok(source)
}

pub fn resolve_output(s: &Settings, devices: &[DeviceInfo], current: Option<&str>) -> Result<String> {
    if !s.output_id.is_empty() {
        anyhow::ensure!(
            playback(devices, &s.output_id).is_some(),
            "{}",
            if s.english { "Selected output unavailable. Reconnect it or choose another output." }
            else { "خروجی انتخابی در دسترس نیست. آن را دوباره وصل کن یا خروجی دیگری انتخاب کن." }
        );
        return Ok(s.output_id.clone());
    }
    let message = guidance(s.english);
    let current = current.context(message)?;
    if playback(devices, current).is_some() { return Ok(current.into()); }
    // A name, another virtual endpoint, or a missing remembered endpoint is not
    // evidence of where the selected cable should be heard.
    anyhow::ensure!(selected_cable(s, devices, current), "{message}");
    anyhow::ensure!(s.mode == 1 || s.auto_route, "{message}");
    let remembered = playback(devices, &s.last_physical_output_id)
        .filter(|d| d.verified_physical).context(message)?;
    Ok(remembered.id.clone())
}

pub fn windows_routes(s: &Settings, devices: &[DeviceInfo], defaults: &[String; 3], output: &str) -> Vec<RouteRestore> {
    if !s.auto_route { return Vec::new(); }
    defaults.iter().enumerate()
        .filter(|(_, id)| selected_cable(s, devices, id))
        .map(|(role, id)| RouteRestore { role: role as i32, original_id: id.clone(), expected_id: output.into() })
        .collect()
}

pub fn full_routes(source: &str, defaults: &[String; 3]) -> Vec<RouteRestore> {
    FULL_ROLES.into_iter().map(|role| RouteRestore {
        role, original_id: defaults[role as usize].clone(), expected_id: source.into(),
    }).collect()
}

pub fn committed_full_routes(routes: &[RouteRestore], output: &DeviceInfo) -> Vec<RouteRestore> {
    routes.iter().cloned().filter_map(|mut route| {
        if route.original_id == route.expected_id {
            // Successful Full may relinquish an existing cable default only
            // when the selected playback destination is verified physical.
            if !output.verified_physical { return None; }
            route.original_id = output.id.clone();
        }
        Some(route)
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn device(id: &str, virtual_input: bool, vb_cable: bool, verified_physical: bool) -> DeviceInfo {
        DeviceInfo { id: id.into(), name: id.into(), virtual_input, vb_cable, verified_physical, system_default: false }
    }
    fn inventory() -> Vec<DeviceInfo> {
        vec![device("speaker", false, false, true), device("headphones", false, false, true),
            device("cable", true, true, false), device("cable-16ch", true, true, false),
            device("other-virtual", true, false, false)]
    }
    #[test]
    fn known_cable_requires_exact_verified_hint_and_preserves_explicit_intent() {
        let mut s = Settings { source_id: "cable".into(), mode: 1, ..Settings::default() };
        let mut all = inventory();
        assert!(resolve_output(&s, &all, Some("cable")).is_err());
        s.last_physical_output_id = "speaker".into();
        assert_eq!(resolve_output(&s, &all, Some("cable")).unwrap(), "speaker");
        assert!(resolve_output(&s, &all, Some("other-virtual")).is_err());
        assert!(resolve_output(&s, &all, Some("missing")).is_err());
        all[0].verified_physical = false;
        assert!(resolve_output(&s, &all, Some("cable")).is_err());
        s.output_id = "speaker".into();
        assert_eq!(resolve_output(&s, &all, None).unwrap(), "speaker", "Explicit Unknown hardware remains usable");
        s.output_id = "disconnected".into();
        assert!(resolve_output(&s, &all, Some("headphones")).is_err());
    }
    #[test]
    fn initial_source_prefers_official_identity_and_leaves_ambiguity_visible() {
        let mut all = inventory();
        assert_eq!(initial_source(&all), None);
        all[3].system_default = true;
        assert_eq!(initial_source(&all).as_deref(), Some("cable-16ch"));
        all.retain(|d| d.id != "cable-16ch");
        assert_eq!(initial_source(&all).as_deref(), Some("cable"));
        all.retain(|d| !d.vb_cable);
        assert_eq!(initial_source(&all), None);
    }
    #[test]
    fn full_validates_the_exact_input_and_limits_automatic_to_the_standard_package() {
        let all = inventory();
        let mut s = Settings { source_id: "cable-16ch".into(), mode: 1, ..Settings::default() };
        let defaults = ["headphones".into(), "speaker".into(), "other-virtual".into()];
        let selected = resolve_source(&s, &all).unwrap();
        let plan = full_routes(&selected.id, &defaults);
        assert_eq!(plan.iter().map(|r| r.role).collect::<Vec<_>>(), [0, 1]);
        assert!(plan.iter().all(|r| r.expected_id == "cable-16ch"));
        assert!(resolve_output(&s, &all, Some("cable")).is_err());
        let mut unplugged = all.clone();
        unplugged.retain(|d| d.id != selected.id);
        assert!(resolve_source(&s, &unplugged).is_err(), "The other official input cannot replace an unplugged selection");
        s.source_id = "other-virtual".into();
        assert!(resolve_source(&s, &all).is_err());
        s.auto_route = false;
        assert_eq!(resolve_source(&s, &all).unwrap().id, "other-virtual");
    }
    #[test]
    fn windows_plan_changes_only_matching_cable_roles_and_manual_off_never_routes() {
        let mut s = Settings { source_id: "cable".into(), output_id: "speaker".into(), ..Settings::default() };
        let defaults = ["headphones".into(), "cable".into(), "other-virtual".into()];
        let routes = windows_routes(&s, &inventory(), &defaults, "speaker");
        assert_eq!(routes.len(), 1);
        assert_eq!(routes[0].role, 1);
        s.auto_route = false;
        assert!(windows_routes(&s, &inventory(), &defaults, "speaker").is_empty());
        assert_eq!(resolve_output(&s, &inventory(), None).unwrap(), "speaker");
        s.output_id.clear();
        assert!(resolve_output(&s, &inventory(), Some("cable")).is_err());
        s.output_id = "speaker".into();
        let physical = ["cable".into(), "headphones".into(), "cable".into()];
        assert!(windows_routes(&s, &inventory(), &physical, "speaker").is_empty());
        s.auto_route = true;
        assert_eq!(windows_routes(&s, &inventory(), &physical, "speaker").iter().map(|r| r.role).collect::<Vec<_>>(), [0, 2]);
        let other = ["headphones".into(), "cable-16ch".into(), "speaker".into()];
        assert!(windows_routes(&s, &inventory(), &other, "speaker").is_empty(), "An explicit externally forwarded output remains usable");
    }
    #[test]
    fn full_startup_rollback_and_successful_baseline_are_distinct() {
        let defaults = ["headphones".into(), "cable".into(), "other-virtual".into()];
        let startup = full_routes("cable", &defaults);
        assert_eq!(startup[1].original_id, "cable");
        let all = inventory();
        let committed = committed_full_routes(&startup, &all[0]);
        assert_eq!(committed[1].original_id, "speaker");
        assert_eq!(committed[0].original_id, "headphones");
        let unknown_output = device("unknown", false, false, false);
        let committed = committed_full_routes(&startup, &unknown_output);
        assert_eq!(committed.len(), 1, "Preserve the prior cable default if the render output has no physical evidence");
        assert_eq!(committed[0].original_id, "headphones");
    }

    /// Opt-in read-only evidence. No endpoints are opened and no settings,
    /// defaults, volumes or audio streams are changed.
    #[test]
    #[ignore]
    fn native_routing_inventory_evidence() {
        let directory = std::path::PathBuf::from(std::env::var_os("MAXI_ROUTE_EVIDENCE_DIR").expect("Set MAXI_ROUTE_EVIDENCE_DIR"));
        let _com = crate::core_audio::ComScope::new().unwrap();
        // Match background discovery: devices() owns its complete COM lifetime.
        let devices = std::thread::spawn(crate::core_audio::devices).join().unwrap().unwrap();
        let defaults = [0, 1, 2].map(|role| crate::core_audio::default_id(role).unwrap());
        assert!(devices.iter().any(|d| d.id == defaults[1] && d.system_default), "Fresh-thread scan must label the current multimedia default");
        let source = initial_source(&devices).unwrap_or_default();
        let hint = devices.iter().find(|d| d.verified_physical && !d.virtual_input).map(|d| d.id.clone()).unwrap_or_default();
        let decisions: Vec<_> = [0, 1].into_iter().flat_map(|mode| [false, true].into_iter().map(move |auto_route| (mode, auto_route)))
            .map(|(mode, auto_route)| {
                let s = Settings { mode, auto_route, source_id: source.clone(), last_physical_output_id: hint.clone(), ..Settings::default() };
                let resolved = (|| -> Result<_> {
                    if mode == 1 { resolve_source(&s, &devices)?; }
                    resolve_output(&s, &devices, Some(&defaults[1]))
                })();
                let plan = resolved.as_ref().map(|output| {
                    if mode == 0 { windows_routes(&s, &devices, &defaults, output) }
                    else if auto_route { full_routes(&s.source_id, &defaults) }
                    else { Vec::new() }
                }).map(|routes| routes.iter().map(|r| r.role).collect::<Vec<_>>());
                serde_json::json!({"mode": mode, "automatic": auto_route, "output": resolved.as_ref().ok(), "error": resolved.as_ref().err().map(|e| format!("{e:#}")), "planned_roles": format!("{plan:?}")})
            }).collect();
        let endpoints: Vec<_> = devices.iter().map(|d| serde_json::json!({"id":d.id,"name":d.name,"virtual":d.virtual_input,"official_vb":d.vb_cable,"verified_physical":d.verified_physical,"multimedia_default":d.system_default})).collect();
        std::fs::create_dir_all(&directory).unwrap();
        crate::settings::write_json(&directory.join("native-routing-inventory.json"), &serde_json::json!({"read_only":true,"defaults":defaults,"endpoints":endpoints,"initial_source":source,"test_hint":hint,"decisions":decisions})).unwrap();
    }
}
