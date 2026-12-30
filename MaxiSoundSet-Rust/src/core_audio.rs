use anyhow::{Context, Result};
mod identity;
#[cfg(test)]
mod route_probe;
#[cfg(test)]
static READ_ONLY_AUDIO: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static TEST_FREQUENCY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

#[cfg(test)]
pub(crate) fn test_signal_enabled() -> bool {
    READ_ONLY_AUDIO.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
pub(crate) fn test_signal(samples: &mut Vec<f32>, rate: usize, channels: usize, sent: &mut usize) -> bool {
    let hz = TEST_FREQUENCY.load(std::sync::atomic::Ordering::SeqCst);
    if hz == 0 || *sent >= rate / 5 {
        return false;
    }
    let end = (*sent + rate / 200).min(rate / 5);
    samples.clear();
    for i in *sent..end {
        let edge = i.min(rate / 5 - i - 1).min(240) as f32 / 240.0;
        let v = 0.012 * edge * (std::f32::consts::TAU * hz as f32 * i as f32 / rate as f32).sin();
        samples.extend(std::iter::repeat_n(v, channels));
    }
    *sent = end;
    true
}

#[cfg(test)]
fn reject_host_write() -> Result<()> {
    anyhow::ensure!(
        !READ_ONLY_AUDIO.load(std::sync::atomic::Ordering::SeqCst),
        "Host audio write blocked"
    );
    Ok(())
}
use identity::{inventory, RenderMap};
pub(crate) use identity::{preserve_history, unique_id};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    ptr,
};
use windows::{
    core::{IUnknown, IUnknown_Vtbl, Interface, GUID, HRESULT, PCWSTR, PWSTR},
    Win32::{
        Foundation::{ERROR_NOT_FOUND, PROPERTYKEY},
        Media::Audio::{
            eMultimedia, eRender, ERole,
            Endpoints::{IAudioEndpointVolume, IAudioMeterInformation},
            IAudioCaptureClient, IAudioClient, IAudioRenderClient, IMMDevice, IMMDeviceEnumerator,
            IMMEndpoint, ISimpleAudioVolume, MMDeviceEnumerator, AUDCLNT_SHAREMODE_SHARED,
            DEVICE_STATE_ACTIVE, DEVICE_STATE_DISABLED, DEVICE_STATE_NOTPRESENT,
            DEVICE_STATE_UNPLUGGED, WAVEFORMATEX,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
            StructuredStorage::PropVariantClear, CLSCTX_ALL, COINIT_APARTMENTTHREADED, STGM_READ,
        },
        System::Variant::VT_LPWSTR,
    },
};

pub struct ComScope(bool);
impl ComScope {
    pub fn new() -> Result<Self> {
        let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        if hr.0 == 0x80010106u32 as i32 {
            return Ok(Self(false));
        }
        hr.ok().context("COM initialization failed")?;
        Ok(Self(true))
    }
}
impl Drop for ComScope {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}
pub fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}
fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
        .context("Opening the Windows audio endpoint enumerator")
}
pub fn device(id: &str) -> Result<IMMDevice> {
    let device = lookup_device(id)?
        .with_context(|| format!("Playback endpoint {id:?} was not found (GetDevice)"))?;
    anyhow::ensure!(
        endpoint_id(&device)? == id,
        "GetDevice resolved a different endpoint for {id:?}"
    );
    Ok(device)
}
fn endpoint_id(device: &IMMDevice) -> Result<String> {
    let id: PWSTR = unsafe { device.GetId() }.context("Reading the Windows endpoint ID")?;
    anyhow::ensure!(!id.0.is_null(), "Windows returned a null endpoint ID");
    let result = unsafe { id.to_string() };
    unsafe {
        CoTaskMemFree(Some(id.0.cast()));
    }
    let id = result.context("Decoding the Windows endpoint ID")?;
    anyhow::ensure!(valid_id(&id), "Windows returned an empty endpoint ID");
    Ok(id)
}
fn lookup_device(id: &str) -> Result<Option<IMMDevice>> {
    anyhow::ensure!(valid_id(id), "Invalid endpoint ID");
    let enumerator = enumerator()?;
    let wide_id = wide(id);
    match unsafe { enumerator.GetDevice(PCWSTR(wide_id.as_ptr())) } {
        Ok(device) => Ok(Some(device)),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
        Err(error) => Err(error).with_context(|| format!("GetDevice failed for {id:?}")),
    }
}
pub fn default_output_id(role: i32) -> Result<Option<String>> {
    let _com = ComScope::new()?;
    let enumerator = enumerator()?;
    match unsafe { enumerator.GetDefaultAudioEndpoint(eRender, ERole(role)) } {
        Ok(device) => endpoint_id(&device).map(Some),
        Err(error) if error.code() == ERROR_NOT_FOUND.to_hresult() => Ok(None),
        Err(error) => Err(error).with_context(|| format!("Reading Windows playback role {role}")),
    }
}
pub fn default_id(role: i32) -> Result<String> {
    default_output_id(role)?
        .with_context(|| format!("Windows playback role {role} has no default endpoint"))
}

// PKEY_AudioEndpoint_StableId from mmdeviceapi.h. The installed Rust Windows
// bindings predate this property. Windows 11 24H2 can resolve it via GetDevice.
const AUDIO_ENDPOINT_STABLE_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0x1da5d803_d492_4edd_8c23_e0c0ffee7f0e),
    pid: 12,
};

fn stable_id(device: &IMMDevice) -> Result<Option<String>> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }
        .context("Opening endpoint properties for Stable ID")?;
    let mut value = unsafe { store.GetValue(&AUDIO_ENDPOINT_STABLE_ID) }
        .context("Reading the endpoint Stable ID property")?;
    let result = unsafe {
        let fields = &*value.Anonymous.Anonymous;
        if fields.vt == VT_LPWSTR && !fields.Anonymous.pwszVal.0.is_null() {
            fields.Anonymous.pwszVal.to_string().map(Some)
        } else {
            Ok(None)
        }
    };
    unsafe { PropVariantClear(&mut value) }?;
    Ok(result?.filter(|id| valid_id(id)))
}

pub fn endpoint_stable_id(id: &str) -> Result<Option<String>> {
    let _com = ComScope::new()?;
    let Some(device) = lookup_device(id)? else {
        return Ok(None);
    };
    let endpoint: IMMEndpoint = device.cast()?;
    if endpoint_id(&device)? != id || unsafe { endpoint.GetDataFlow()? } != eRender {
        return Ok(None);
    }
    stable_id(&device)
}

pub fn resolve_stable_id(id: &str) -> Result<Option<String>> {
    if !valid_id(id) {
        return Ok(None);
    }
    let _com = ComScope::new()?;
    let Some(device) = lookup_device(id)? else {
        return Ok(None);
    };
    let endpoint: IMMEndpoint = device.cast()?;
    if unsafe { endpoint.GetDataFlow()? } != eRender
        || unsafe { device.GetState()? } != DEVICE_STATE_ACTIVE
    {
        return Ok(None);
    }
    if stable_id(&device)?.as_deref() != Some(id) {
        return Ok(None);
    }
    endpoint_id(&device).map(Some)
}

#[derive(Clone, Debug)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
    pub virtual_input: bool,
    pub vb_cable: bool,
    pub verified_physical: bool,
    pub system_default: bool,
}
impl DeviceInfo {
    pub(crate) fn from_endpoint(endpoint: crate::cable_evidence::Endpoint) -> Self {
        let vb_cable = crate::cable_evidence::is_vb_cable_interface(&endpoint.interface);
        let name = endpoint.name.to_ascii_lowercase();
        let verified_physical =
            endpoint.hardware == crate::cable_evidence::Hardware::Physical && !vb_cable;
        Self {
            id: endpoint.id,
            name: endpoint.name,
            vb_cable,
            verified_physical,
            system_default: false,
            virtual_input: vb_cable
                || name.contains("cable")
                || name.contains("voicemeeter")
                || name.contains("virtual audio"),
        }
    }
}
pub fn devices() -> Result<Vec<DeviceInfo>> {
    let _com = ComScope::new()?;
    let inventory = crate::cable_evidence::native_active_hardware_inventory()?;
    // A returned row is positive evidence even when an unrelated endpoint
    // could not be classified. Enumeration API failures still propagate.
    let current = default_id(1).ok();
    Ok(inventory
        .endpoints
        .into_iter()
        .filter(|e| e.active)
        .map(DeviceInfo::from_endpoint)
        .map(|mut d| {
            d.system_default = current.as_deref() == Some(d.id.as_str());
            d
        })
        .collect())
}

pub struct Endpoint {
    pub id: String,
    pub volume: IAudioEndpointVolume,
    pub meter: IAudioMeterInformation,
}
const CONTEXT_GUID: GUID = GUID::from_u128(0x260591ea_56af_4ab1_bcb5_81434160fd04);
impl Endpoint {
    pub fn new(id: &str) -> Result<Self> {
        Self::from_device(id, device(id)?)
    }
    fn from_device(id: &str, d: IMMDevice) -> Result<Self> {
        Ok(Self {
            id: id.into(),
            volume: unsafe { d.Activate(CLSCTX_ALL, None)? },
            meter: unsafe { d.Activate(CLSCTX_ALL, None)? },
        })
    }
    pub fn scalar(&self) -> Result<f32> {
        Ok(unsafe { self.volume.GetMasterVolumeLevelScalar()? })
    }
    pub fn set_scalar(&self, v: f32) -> Result<()> {
        #[cfg(test)]
        reject_host_write()?;
        unsafe {
            self.volume
                .SetMasterVolumeLevelScalar(v.clamp(0.0, 1.0), &CONTEXT_GUID)?;
        }
        Ok(())
    }
    pub fn db(&self) -> Result<f32> {
        Ok(unsafe { self.volume.GetMasterVolumeLevel()? })
    }
    pub fn muted(&self) -> Result<bool> {
        Ok(unsafe { self.volume.GetMute()?.as_bool() })
    }
    pub fn peak(&self) -> Result<f32> {
        Ok(unsafe { self.meter.GetPeakValue()? })
    }
    pub fn range(&self) -> Result<(f32, f32, f32)> {
        let (mut min, mut max, mut step) = (0., 0., 0.);
        unsafe {
            self.volume.GetVolumeRange(&mut min, &mut max, &mut step)?;
        }
        Ok((min, max, step))
    }
}

windows::core::define_interface!(
    PolicyConfig,
    PolicyConfigVtbl,
    0xf8679f50_850a_41cf_9c72_430f290290c8
);
#[repr(C)]
pub struct PolicyConfigVtbl {
    pub base__: IUnknown_Vtbl,
    pub reserved: [usize; 10],
    pub set_default_endpoint:
        unsafe extern "system" fn(*mut std::ffi::c_void, PCWSTR, i32) -> HRESULT,
    pub set_visibility: usize,
}
pub fn set_default(id: &str, role: i32) -> Result<()> {
    #[cfg(test)]
    reject_host_write()?;
    let class = GUID::from_u128(0x870af99c_171d_4f9e_af0d_e63df40c2bc9);
    let unknown: IUnknown = unsafe { CoCreateInstance(&class, None, CLSCTX_ALL)? };
    let policy: PolicyConfig = unknown.cast()?;
    let id = wide(id);
    unsafe {
        (policy.vtable().set_default_endpoint)(policy.as_raw(), PCWSTR(id.as_ptr()), role).ok()?;
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteRestore {
    pub role: i32,
    pub original_id: String,
    pub expected_id: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VolumeValue {
    Scalar(f32),
    Decibels(f32),
}
impl VolumeValue {
    fn valid(self) -> bool {
        match self {
            Self::Scalar(value) => (0.0..=1.0).contains(&value),
            Self::Decibels(value) => value.is_finite(),
        }
    }
    fn matches(self, expected: Self) -> bool {
        match (self, expected) {
            (Self::Scalar(left), Self::Scalar(right)) => (left - right).abs() <= 0.00005,
            (Self::Decibels(left), Self::Decibels(right)) => (left - right).abs() <= 0.001,
            _ => false,
        }
    }
    fn read(self, volume: &IAudioEndpointVolume) -> Result<Self> {
        let value = unsafe {
            match self {
                Self::Scalar(_) => Self::Scalar(volume.GetMasterVolumeLevelScalar()?),
                Self::Decibels(_) => Self::Decibels(volume.GetMasterVolumeLevel()?),
            }
        };
        anyhow::ensure!(value.valid(), "Windows returned an invalid endpoint volume");
        Ok(value)
    }
    fn write(self, volume: &IAudioEndpointVolume) -> Result<()> {
        #[cfg(test)]
        reject_host_write()?;
        unsafe {
            match self {
                Self::Scalar(value) => volume.SetMasterVolumeLevelScalar(value, &CONTEXT_GUID)?,
                Self::Decibels(value) => volume.SetMasterVolumeLevel(value, &CONTEXT_GUID)?,
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VolumeWrite {
    previous: Option<VolumeValue>,
    requested: VolumeValue,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteWrite {
    role: i32,
    before: [String; 3],
    destination: String,
    startup: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecoveryState {
    #[serde(default, skip_serializing_if = "RenderMap::is_empty")]
    pub(crate) render: RenderMap,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) bindings: std::collections::BTreeMap<String, String>,
    pub volume_id: String,
    pub original_scalar: f32,
    pub source_id: String,
    pub original_defaults: Vec<String>,
    #[serde(default, deserialize_with = "read_routes")]
    pub routes: Vec<RouteRestore>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_write: Option<VolumeWrite>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volume_roles: Vec<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route_write: Option<RouteWrite>,
    #[serde(
        default,
        deserialize_with = "read_schema_version",
        skip_serializing_if = "Option::is_none"
    )]
    pub schema_version: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub legacy_volume: bool,
}

fn read_routes<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<Vec<RouteRestore>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged, deny_unknown_fields)]
    enum Routes {
        Old(Vec<RouteRestore>),
        Current { render: Vec<RouteRestore> },
    }
    Ok(match Routes::deserialize(d)? {
        Routes::Old(rows) | Routes::Current { render: rows } => rows,
    })
}

fn is_false(value: &bool) -> bool {
    !value
}

fn read_schema_version<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<u32>, D::Error> {
    u32::deserialize(deserializer).map(Some)
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty() && !id.contains('\0')
}

fn validate_routes(routes: &[RouteRestore]) -> Result<()> {
    let mut seen = [false; 3];
    for route in routes {
        anyhow::ensure!(
            (0..3).contains(&route.role),
            "Invalid audio role {} in recovery",
            route.role
        );
        anyhow::ensure!(
            !seen[route.role as usize],
            "Duplicate audio role {} in recovery",
            route.role
        );
        seen[route.role as usize] = true;
        anyhow::ensure!(
            valid_id(&route.original_id) && valid_id(&route.expected_id),
            "Invalid endpoint ID for recovery role {}",
            route.role
        );
    }
    Ok(())
}

fn read_defaults(read: &mut impl FnMut(i32) -> Result<Option<String>>) -> Result<[String; 3]> {
    let mut defaults = [String::new(), String::new(), String::new()];
    for (role, id) in defaults.iter_mut().enumerate() {
        *id = read(role as i32)?
            .with_context(|| format!("Windows playback role {role} has no default endpoint"))?;
    }
    Ok(defaults)
}

enum OutputState {
    Missing,
    Inactive(&'static str),
    Active(IMMDevice),
}

fn output_state(id: &str) -> Result<OutputState> {
    let Some(device) = lookup_device(id)? else {
        return Ok(OutputState::Missing);
    };
    anyhow::ensure!(
        endpoint_id(&device)? == id,
        "GetDevice resolved a different endpoint for {id:?}"
    );
    let endpoint: IMMEndpoint = device
        .cast()
        .context("Reading the recovery endpoint direction")?;
    anyhow::ensure!(
        unsafe { endpoint.GetDataFlow()? } == eRender,
        "Recovery endpoint {id:?} is not a playback endpoint"
    );
    let state = unsafe { device.GetState() }
        .with_context(|| format!("Reading the state of endpoint {id:?}"))?;
    match state {
        DEVICE_STATE_ACTIVE => Ok(OutputState::Active(device)),
        DEVICE_STATE_DISABLED => Ok(OutputState::Inactive("disabled")),
        DEVICE_STATE_NOTPRESENT => Ok(OutputState::Inactive("not present")),
        DEVICE_STATE_UNPLUGGED => Ok(OutputState::Inactive("unplugged")),
        _ => anyhow::bail!("Unknown state {:?} for playback endpoint {id:?}", state.0),
    }
}

fn active_output(id: &str) -> Result<()> {
    match output_state(id)? {
        OutputState::Active(_) => Ok(()),
        OutputState::Missing => {
            anyhow::bail!("Previous playback endpoint {id:?} was not found (GetDevice)")
        }
        OutputState::Inactive(state) => anyhow::bail!("Playback endpoint {id:?} is {state}"),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VolumeOutcome {
    Missing,
    AlreadyOriginal,
    ChangedExternally,
    Restored,
}
impl RecoveryState {
    pub fn save(&self, data: &Path) -> Result<()> {
        let mut value = serde_json::to_value(self.compatibility_marker()?)?;
        if self.schema_version == Some(2) {
            // Released readers expect a vector and ignore unknown version fields.
            let routes = value["routes"].take();
            value["routes"] = serde_json::json!({"render":routes});
        }
        anyhow::ensure!(
            serde_json::to_vec_pretty(&value)?.len() <= 64 * 1024,
            "Recovery marker too large"
        );
        // A running session may outlive the version of the file it loaded.
        // Never replace a marker this reader can no longer understand.
        validated_recovery_state(data)?;
        crate::settings::write_json(&data.join("recovery.json"), &value)
    }

    fn validate(&self) -> Result<()> {
        anyhow::ensure!(
            matches!(self.schema_version, None | Some(1 | 2)),
            "Unsupported audio recovery schema"
        );
        self.check_render()?;
        anyhow::ensure!(
            (0.0..=1.0).contains(&self.original_scalar),
            "Invalid original recovery volume"
        );
        anyhow::ensure!(
            self.volume_id.is_empty() || valid_id(&self.volume_id),
            "Invalid recovery volume endpoint"
        );
        anyhow::ensure!(
            self.source_id.is_empty() == self.original_defaults.is_empty()
                && (self.original_defaults.is_empty() || self.original_defaults.len() == 3)
                && (self.source_id.is_empty() || valid_id(&self.source_id))
                && self.original_defaults.iter().all(|id| valid_id(id)),
            "Invalid legacy audio recovery routes"
        );
        validate_routes(&self.routes)?;
        if !self.routes.is_empty() && !self.source_id.is_empty() {
            let (source, defaults) = compatibility_routes(&self.routes)
                .context("Legacy fields cannot represent recovery route targets")?;
            anyhow::ensure!(
                self.source_id == source && self.original_defaults == defaults,
                "Recovery route entries conflict with the legacy fields"
            );
        }
        anyhow::ensure!(
            self.schema_version.is_some()
                || (self.volume_write.is_none()
                    && !self.legacy_volume
                    && self.route_write.is_none()
                    && self.volume_roles.is_empty()),
            "Audio recovery extension has no schema"
        );
        anyhow::ensure!(
            self.schema_version.is_none()
                || self.volume_id.is_empty()
                    == (self.volume_write.is_none() && !self.legacy_volume),
            "Invalid volume ownership in recovery"
        );
        anyhow::ensure!(
            !(self.legacy_volume && self.volume_write.is_some()),
            "Conflicting volume ownership in recovery"
        );
        let mut seen_roles = [false; 3];
        for &role in &self.volume_roles {
            anyhow::ensure!(
                !self.volume_id.is_empty() && (0..3).contains(&role) && !seen_roles[role as usize],
                "Invalid role in volume recovery"
            );
            seen_roles[role as usize] = true;
        }
        if let Some(attempt) = self.volume_write {
            anyhow::ensure!(
                attempt.requested.valid() && attempt.previous.is_none_or(VolumeValue::valid),
                "Invalid checked recovery volume"
            );
        }
        if let Some(attempt) = &self.route_write {
            anyhow::ensure!(
                (0..3).contains(&attempt.role)
                    && valid_id(&attempt.destination)
                    && attempt.before.iter().all(|id| valid_id(id))
                    && attempt.before[attempt.role as usize] != attempt.destination,
                "Invalid pending playback role change"
            );
            if attempt.startup {
                anyhow::ensure!(
                    self.routes
                        .iter()
                        .all(|route| route.expected_id == attempt.destination),
                    "Pending playback role change has a different target"
                );
            } else {
                anyhow::ensure!(
                    self.routes.iter().any(|route| route.role == attempt.role
                        && self.bound(&route.expected_id) == attempt.before[attempt.role as usize]
                        && self.bound(&route.original_id) == attempt.destination),
                    "Pending playback change has no matching recovery role"
                );
            }
        }
        Ok(())
    }

    fn compatibility_marker(&self) -> Result<Self> {
        self.validate()?;
        let mut marker = self.clone();
        if !self.routes.is_empty() {
            (marker.source_id, marker.original_defaults) =
                compatibility_routes(&self.routes).unwrap_or_default();
        }
        Ok(marker)
    }

    fn normalize(&mut self) {
        if self.routes.is_empty() {
            self.routes = self
                .original_defaults
                .iter()
                .enumerate()
                .map(|(role, id)| RouteRestore {
                    role: role as i32,
                    original_id: id.clone(),
                    expected_id: self.source_id.clone(),
                })
                .collect();
        }
        self.source_id.clear();
        self.original_defaults.clear();
        self.routes
            .retain(|route| route.original_id != route.expected_id);
    }

    pub fn pending_roles(&self) -> Vec<i32> {
        (0..3)
            .filter(|role| {
                self.routes.iter().any(|route| route.role == *role)
                    || self
                        .route_write
                        .as_ref()
                        .is_some_and(|attempt| attempt.role == *role)
            })
            .collect()
    }

    fn forget_volume(&mut self) {
        self.volume_id.clear();
        self.volume_write = None;
        self.volume_roles.clear();
        self.legacy_volume = false;
    }

    fn add_schema(&mut self) {
        if self.schema_version.is_none() {
            self.legacy_volume = !self.volume_id.is_empty();
            self.schema_version = Some(1);
        }
    }

    fn restore_volume(&self) -> Result<VolumeOutcome> {
        let device = match output_state(&self.volume_id)? {
            OutputState::Missing => return Ok(VolumeOutcome::Missing),
            OutputState::Inactive(state) => {
                anyhow::bail!("Endpoint {:?} is {state}", self.volume_id)
            }
            OutputState::Active(device) => device,
        };
        let volume: IAudioEndpointVolume = unsafe { device.Activate(CLSCTX_ALL, None) }
            .with_context(|| format!("Opening volume control for {:?}", self.volume_id))?;
        let original = VolumeValue::Scalar(self.original_scalar);
        let read = |value: VolumeValue| value.read(&volume);
        let original_now = || Ok(original.matches(read(original)?));
        checked_volume_restore(
            original_now,
            || {
                if let Some(attempt) = self.volume_write {
                    if read(attempt.requested)?.matches(attempt.requested) {
                        return Ok(true);
                    }
                    if let Some(previous) = attempt.previous {
                        return Ok(read(previous)?.matches(previous));
                    }
                    return Ok(false);
                }
                // Legacy markers contain an original value but no expected value.
                Ok(true)
            },
            || {
                original
                    .write(&volume)
                    .with_context(|| format!("Writing volume for {:?}", self.volume_id))
            },
        )
    }

    fn restore(&mut self, data: &Path, choice: Option<RecoveryChoice>) -> Result<()> {
        validated_recovery_state(data)?;
        let _com = ComScope::new()?;
        self.restore_with(
            RouteContext::native(choice),
            |state| state.restore_volume(),
            default_output_id,
            set_default,
            active_output,
            |roles| {
                let devices = devices()?;
                for role in roles {
                    let id = default_id(role)?;
                    anyhow::ensure!(
                        devices
                            .iter()
                            .any(|device| device.id == id && device.verified_physical),
                        "Windows playback role {role} needs an active physical output"
                    );
                    active_output(&id)
                        .with_context(|| format!("Rechecking physical playback role {role}"))?;
                }
                Ok(())
            },
            |state| state.save(data),
        )?;
        Self::remove_completed_marker(data)
    }

    fn remove_completed_marker(data: &Path) -> Result<()> {
        let Some(current) = validated_recovery_state(data)? else { return Ok(()) };
        anyhow::ensure!(
            current.routes.is_empty() && current.route_write.is_none()
                && current.volume_id.is_empty() && current.volume_write.is_none(),
            "Audio recovery still has pending work on disk"
        );
        match fs::remove_file(data.join("recovery.json")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result.context("Removing the completed audio recovery marker"),
        }
    }

    fn restore_with(
        &mut self,
        context: RouteContext,
        restore_volume: impl FnOnce(&Self) -> Result<VolumeOutcome>,
        mut read: impl FnMut(i32) -> Result<Option<String>>,
        mut write: impl FnMut(&str, i32) -> Result<()>,
        mut ensure_active: impl FnMut(&str) -> Result<()>,
        verify_physical_defaults: impl FnOnce(Vec<i32>) -> Result<()>,
        mut save: impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        self.validate()?;
        self.normalize();
        let mut failures = Vec::new();
        let mut missing_volume = false;
        if !self.volume_id.is_empty() {
            match restore_volume(self) {
                Ok(VolumeOutcome::Missing) => missing_volume = true,
                Ok(outcome) => {
                    log::info!("Volume recovery endpoint {:?}: {outcome:?}", self.volume_id);
                    self.forget_volume();
                    // Even if persisting this step fails, another attempt reads
                    // the live value before considering a write.
                    if let Err(error) = save(self) {
                        failures.push(format!("Recording volume recovery progress: {error:#}"));
                    }
                }
                Err(error) => failures.push(format!("Volume recovery: {error:#}")),
            }
        }

        if !self.volume_id.is_empty() {
            self.add_schema();
            self.remember_volume_roles();
            if missing_volume && !self.volume_roles.contains(&eMultimedia.0) {
                self.volume_roles.push(eMultimedia.0);
            }
        }
        if self.route_write.is_some() {
            if let Err(error) = self.finish_route_write(&context, &mut read, &mut save) {
                failures.push(format!("Pending playback role change: {error:#}"));
            }
        }
        if self.route_write.is_none() {
            let mut attempted: Vec<RouteRestore> = Vec::new();
            while let Some(route) = self
                .routes
                .iter()
                .find(|route| !attempted.contains(route))
                .cloned()
            {
                if attempted.len() == 9 {
                    failures.push("Windows playback roles continued to change together".into());
                    break;
                }
                attempted.push(route.clone());
                if let Err(error) = self.restore_route(
                    &context,
                    &route,
                    &mut read,
                    &mut write,
                    &mut ensure_active,
                    &mut save,
                ) {
                    failures.push(format!("Playback role {}: {error:#}", route.role));
                    if self.route_write.is_some() {
                        break;
                    }
                }
            }
            if failures.is_empty() && !self.routes.is_empty() {
                failures.push(format!(
                    "Windows playback roles need another recovery attempt: {:?}",
                    self.pending_roles()
                ));
            }
        }

        if missing_volume {
            if failures.is_empty() {
                match verify_physical_defaults(self.volume_roles.clone()) {
                    Ok(()) => {
                        log::info!("Windows has usable physical playback; previous volume endpoint {:?} was not found (GetDevice)", self.volume_id);
                        self.forget_volume();
                        save(self).context("Recording verified Windows playback")?;
                    }
                    Err(error) => failures.push(format!(
                        "Previous volume endpoint {:?} was not found (GetDevice): {error:#}",
                        self.volume_id
                    )),
                }
            } else {
                failures.push(format!(
                    "Previous volume endpoint {:?} was not found (GetDevice)",
                    self.volume_id
                ));
            }
        }
        anyhow::ensure!(failures.is_empty(), "{}", failures.join("; "));
        Ok(())
    }

    fn restore_route(
        &mut self,
        context: &RouteContext,
        route: &RouteRestore,
        read: &mut impl FnMut(i32) -> Result<Option<String>>,
        write: &mut impl FnMut(&str, i32) -> Result<()>,
        ensure_active: &mut impl FnMut(&str) -> Result<()>,
        save: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        let current = read(route.role)?.with_context(|| {
            format!(
                "Windows playback role {} has no default endpoint",
                route.role
            )
        })?;
        let live = (context.observe)()?;
        let mut destination = route.original_id.clone();
        let mut expected = route.expected_id.clone();
        let mut replacement = None;
        if let Some(live) = &live {
            expected = self
                .resolve(&route.expected_id, live)
                .context("Temporary route ownership uncertain")?;
            (context.verify)(&route.expected_id, &expected, live)?;
        }
        if current != expected {
            if let Some(live) = &live {
                anyhow::ensure!(
                    live.contains_key(&current) && read(route.role)?.as_deref() == Some(&current),
                    "Playback ownership changed while checking the endpoint"
                );
                (context.verify)(&current, &current, live)?;
            }
            log::info!(
                "Preserving external playback change for role {}",
                route.role
            );
            return self.update(save, |state| {
                state.routes.retain(|item| item.role != route.role)
            });
        }
        if let Some(live) = &live {
            let resolved = self.resolve(&route.original_id, live).and_then(|id| {
                (context.verify)(&route.original_id, &id, live)?;
                Ok(id)
            });
            destination = match resolved {
                Ok(id) => id,
                Err(error) => {
                    let Some(choice) = context.choice.as_ref().filter(|c| c.routes.contains(route))
                    else {
                        return Err(error);
                    };
                    context.check_choice(choice, live)?;
                    replacement = Some(choice);
                    choice.id.clone()
                }
            };
        }
        anyhow::ensure!(
            destination != expected,
            "Recovery destination is the temporary endpoint"
        );
        ensure_active(&destination)?;
        let before = read_defaults(read)?;
        anyhow::ensure!(
            before[route.role as usize] == expected,
            "Playback ownership changed during recovery"
        );
        if let Some(live) = &live {
            self.capture(live, before.iter().chain([&destination]));
            self.bindings.clear();
            for other in &self.routes {
                let id = self
                    .resolve(&other.expected_id, live)
                    .context("Adjacent playback ownership uncertain")?;
                if id != other.expected_id {
                    (context.verify)(&other.expected_id, &id, live)?;
                    self.bindings.insert(other.expected_id.clone(), id);
                }
            }
            if destination != route.original_id {
                self.bindings
                    .insert(route.original_id.clone(), destination.clone());
            }
        }
        let attempt = RouteWrite {
            role: route.role,
            before,
            destination,
            startup: false,
        };
        self.prepare_route_write(&attempt, read, |state, id| {
            if let Some(choice) = replacement {
                let fresh = (context.observe)()?.context("Missing recovery inventory")?;
                context.check_choice(choice, &fresh)?;
                // Replacement consent only covers an unresolved original.
                if let Ok(original) = state.resolve(&route.original_id, &fresh) {
                    if original != id && (context.verify)(&route.original_id, &original, &fresh).is_ok() {
                        anyhow::bail!("Original playback output returned during recovery");
                    }
                }
                anyhow::ensure!(
                    state.resolve(&route.expected_id, &fresh)? == expected,
                    "Temporary playback endpoint changed"
                );
                (context.verify)(&route.expected_id, &expected, &fresh)?;
            }
            ensure_active(id)
        }, save)?;
        let result = write(&attempt.destination, attempt.role).with_context(|| {
            format!(
                "Setting playback role {} to {:?}",
                attempt.role, attempt.destination
            )
        });
        self.finish_route_write(context, read, save)?;
        result?;
        anyhow::ensure!(
            self.routes
                .iter()
                .all(|item| item.role != route.role || item.expected_id != route.expected_id),
            "Windows still has the temporary route for playback role {}",
            route.role
        );
        log::info!(
            "Playback role {} restored (selected replacement={})",
            route.role, replacement.is_some()
        );
        Ok(())
    }

    fn prepare_route_write(
        &mut self,
        attempt: &RouteWrite,
        read: &mut impl FnMut(i32) -> Result<Option<String>>,
        revalidate: impl FnOnce(&Self, &str) -> Result<()>,
        save: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        anyhow::ensure!(
            read_defaults(read)? == attempt.before,
            "Windows playback defaults changed before preparing role {}",
            attempt.role
        );
        self.update(save, |state| {
            state.add_schema();
            state.route_write = Some(attempt.clone());
        })?;
        // The destination can disappear during the durable save while all
        // three defaults still match. Keep the ownership check last.
        let recheck = revalidate(self, &attempt.destination).and_then(|()| {
            anyhow::ensure!(
                read_defaults(read)? == attempt.before,
                "Windows playback defaults changed before writing role {}",
                attempt.role
            );
            Ok(())
        });
        if let Err(error) = recheck {
            // The setter definitely did not run. Preserve that knowledge even
            // if removing the staged attempt from disk fails.
            self.route_write = None;
            self.bindings.clear();
            save(self)?;
            return Err(error);
        }
        Ok(())
    }

    fn finish_route_write(
        &mut self,
        context: &RouteContext,
        read: &mut impl FnMut(i32) -> Result<Option<String>>,
        save: &mut impl FnMut(&Self) -> Result<()>,
    ) -> Result<()> {
        let attempt = self
            .route_write
            .clone()
            .context("No pending playback role change")?;
        let mut observed = read_defaults(read)?;
        // After a crash the setter may have completed under an older endpoint ID.
        // Reconcile all coupled roles against the journal's raw destination.
        if observed
            .iter()
            .enumerate()
            .any(|(i, id)| id != &attempt.before[i] && id != &attempt.destination)
        {
            if let Some(live) = (context.observe)()? {
                let dest = self.resolve(&attempt.destination, &live)?;
                (context.verify)(&attempt.destination, &dest, &live)?;
                anyhow::ensure!(
                    read_defaults(read)? == observed,
                    "Playback changed during journal reconciliation"
                );
                for id in &mut observed {
                    if *id == dest {
                        id.clone_from(&attempt.destination);
                    }
                }
            }
        }
        let target = attempt.role as usize;
        self.update(save, |state| {
            state.route_write = None;
            if !attempt.startup && observed[target] == attempt.destination {
                state.routes.retain(|route| route.role as usize != target);
            }
            for (role, previous) in attempt.before.iter().enumerate() {
                if (!attempt.startup && role == target)
                    || previous == &attempt.destination
                    || observed[role] != attempt.destination
                {
                    continue;
                }
                // The observed side effect is exactly the last requested
                // endpoint. Existing ownership survives when it still held
                // immediately before that write, otherwise use the snapshot.
                let mut original = previous.clone();
                if let Some(index) = state
                    .routes
                    .iter()
                    .position(|route| route.role as usize == role)
                {
                    let existing = state.routes.remove(index);
                    if state.bound(&existing.expected_id) == previous {
                        original = existing.original_id;
                    }
                }
                if state.bound(&original) != attempt.destination {
                    state.routes.push(RouteRestore {
                        role: role as i32,
                        original_id: original,
                        expected_id: attempt.destination.clone(),
                    });
                }
                if role != target {
                    log::warn!("Setting playback role {target} also changed role {role}");
                }
            }
            state.bindings.clear();
            if !state.volume_id.is_empty() {
                state.remember_volume_roles();
            }
        })
    }

    fn update(
        &mut self,
        save: &mut impl FnMut(&Self) -> Result<()>,
        change: impl FnOnce(&mut Self),
    ) -> Result<()> {
        let mut next = self.clone();
        change(&mut next);
        save(&next)?;
        *self = next;
        Ok(())
    }
}

fn compatibility_routes(routes: &[RouteRestore]) -> Option<(String, Vec<String>)> {
    let expected = routes.first()?.expected_id.clone();
    if routes.iter().any(|route| route.expected_id != expected) {
        return None;
    }
    let mut defaults = vec![expected.clone(); 3];
    for route in routes {
        defaults[route.role as usize] = route.original_id.clone();
    }
    Some((expected, defaults))
}

fn checked_volume_restore(
    original_now: impl Fn() -> Result<bool>,
    owned_now: impl Fn() -> Result<bool>,
    restore: impl FnOnce() -> Result<()>,
) -> Result<VolumeOutcome> {
    if original_now()? {
        return Ok(VolumeOutcome::AlreadyOriginal);
    }
    if !owned_now()? {
        return Ok(VolumeOutcome::ChangedExternally);
    }
    restore()?;
    anyhow::ensure!(
        original_now()?,
        "Windows did not confirm the original endpoint volume"
    );
    Ok(VolumeOutcome::Restored)
}

pub fn validated_recovery_state(data: &Path) -> Result<Option<RecoveryState>> {
    use crate::cable_evidence::{self, Recovery};
    match cable_evidence::recovery(data) {
        Recovery::Clear => return Ok(None),
        Recovery::Pending => {}
        Recovery::Invalid => anyhow::bail!("Invalid audio recovery file"),
        Recovery::Unknown => anyhow::bail!("Audio recovery file could not be read"),
    }
    let bytes = fs::read(data.join("recovery.json")).context("Reading the audio recovery file")?;
    let value = crate::settings::checked_json(&bytes).context("Reading audio recovery fields")?;
    let mut state = RecoveryState::deserialize(&value).context("Decoding the audio recovery file")?;
    anyhow::ensure!(
        value["routes"].is_object() == (state.schema_version == Some(2)),
        "Recovery routes do not match schema"
    );
    state.validate()?;
    state.normalize();
    Ok(Some(state))
}

pub fn recover(data: &Path) -> Result<bool> {
    // Exit and pre-Run retries can bypass the initialization job.
    preserve_history(data)?;
    recover_choice(data, None)
}

#[derive(Clone, Debug)]
pub struct RecoveryChoice {
    pub routes: Vec<RouteRestore>,
    pub id: String,
    pub stable: Option<String>,
}

struct RouteContext {
    observe: Box<dyn Fn() -> Result<Option<RenderMap>>>,
    verify: fn(&str, &str, &RenderMap) -> Result<()>,
    verify_choice_id: fn(&str, &str) -> Result<()>,
    choice: Option<RecoveryChoice>,
}
impl RouteContext {
    fn check_choice(&self, choice: &RecoveryChoice, live: &RenderMap) -> Result<()> {
        anyhow::ensure!(
            live.get(&choice.id).is_some_and(|row| row.playback()),
            "Selected recovery output is unavailable"
        );
        // A manual selection authorizes this exact endpoint only. Never follow
        // its stable ID to a different endpoint without a fresh selection.
        if let Some(stable) = &choice.stable {
            let matches = live.iter().filter(|(_, row)| row.stable.as_ref() == Some(stable));
            anyhow::ensure!(
                unique_id(matches.map(|(id, _)| id.as_str())) == Some(choice.id.as_str()),
                "Selected recovery output changed or became ambiguous"
            );
            (self.verify_choice_id)(stable, &choice.id)?;
        }
        Ok(())
    }

    fn native(choice: Option<RecoveryChoice>) -> Self {
        Self {
            observe: Box::new(|| inventory().map(Some)),
            verify: identity::verify_mapping,
            verify_choice_id: |stable, id| {
                anyhow::ensure!(
                    resolve_stable_id(stable)?.as_deref() == Some(id),
                    "Selected recovery output could not be verified"
                );
                Ok(())
            },
            choice,
        }
    }
}
#[cfg(test)]
impl Default for RouteContext {
    fn default() -> Self {
        Self {
            observe: Box::new(|| Ok(None)),
            verify: |_, _, _| Ok(()),
            verify_choice_id: |_, _| Ok(()),
            choice: None,
        }
    }
}

pub fn recover_choice(data: &Path, choice: Option<RecoveryChoice>) -> Result<bool> {
    let Some(mut state) = validated_recovery_state(data)? else {
        return Ok(false);
    };
    anyhow::ensure!(
        state.schema_version == Some(2) || (state.routes.is_empty() && state.route_write.is_none()),
        "Playback history has not been preserved"
    );
    if let Some(c) = &choice {
        anyhow::ensure!(
            state.route_write.is_none() && state.routes == c.routes,
            "Pending roles changed"
        );
    }
    state.restore(data, choice)?;
    log::info!("Audio recovery marker cleared");
    Ok(true)
}

pub struct RecoveryGuard {
    pub state: RecoveryState,
    data: PathBuf,
    pub(crate) restored: bool,
    volume_id: String,
    volume_baseline: f32,
    last_volume: Option<VolumeValue>,
}
impl RecoveryGuard {
    pub fn new(mut state: RecoveryState, data: &Path) -> Result<Self> {
        anyhow::ensure!(
            validated_recovery_state(data)?.is_none(),
            "Previous audio recovery is pending"
        );
        state.validate()?;
        let volume_id = std::mem::take(&mut state.volume_id);
        let volume_baseline = state.original_scalar;
        state.forget_volume();
        state.schema_version = Some(1);
        state.save(data)?;
        Ok(Self {
            state,
            data: data.into(),
            restored: false,
            volume_id,
            volume_baseline,
            last_volume: None,
        })
    }

    pub fn replace_routes(&mut self, routes: Vec<RouteRestore>) -> Result<()> {
        validate_routes(&routes)?;
        if !routes.is_empty() {
            self.state.capture(
                &inventory()?,
                routes.iter().flat_map(|r| [&r.original_id, &r.expected_id]),
            );
        }
        let routes: Vec<_> = routes
            .into_iter()
            .filter(|route| route.original_id != route.expected_id)
            .collect();
        self.state
            .update(&mut |state| state.save(&self.data), |state| {
                state.routes = routes;
                if !state.volume_id.is_empty() {
                    state.remember_volume_roles();
                }
            })
    }

    pub fn route_roles(&mut self, routes: Vec<RouteRestore>, defaults: &[String; 3]) -> Result<()> {
        self.state.capture(
            &inventory()?,
            defaults.iter().chain(routes.iter().map(|r| &r.expected_id)),
        );
        self.route_roles_with(
            routes,
            defaults,
            default_output_id,
            set_default,
            active_output,
            |state, data| state.save(data),
        )
    }

    fn route_roles_with(
        &mut self,
        routes: Vec<RouteRestore>,
        defaults: &[String; 3],
        mut read: impl FnMut(i32) -> Result<Option<String>>,
        mut write: impl FnMut(&str, i32) -> Result<()>,
        mut ensure_active: impl FnMut(&str) -> Result<()>,
        mut save: impl FnMut(&RecoveryState, &Path) -> Result<()>,
    ) -> Result<()> {
        validate_routes(&routes)?;
        anyhow::ensure!(
            routes.first().is_none_or(|first| routes
                .iter()
                .all(|route| route.expected_id == first.expected_id)),
            "Playback route setup needs one expected endpoint"
        );
        anyhow::ensure!(
            self.state.routes.is_empty() && self.state.route_write.is_none(),
            "Playback route already prepared"
        );
        anyhow::ensure!(
            routes
                .iter()
                .all(|route| route.original_id == defaults[route.role as usize]),
            "Playback role plan differs from the Windows snapshot"
        );
        let mut expected = defaults.clone();
        let mut persist = |state: &RecoveryState| save(state, &self.data);
        for route in &routes {
            let role = route.role as usize;
            if expected[role] == route.expected_id {
                continue;
            }
            ensure_active(&route.expected_id)?;
            let attempt = RouteWrite {
                role: route.role,
                before: expected.clone(),
                destination: route.expected_id.clone(),
                startup: true,
            };
            self.state.prepare_route_write(
                &attempt,
                &mut read,
                |_, id| ensure_active(id),
                &mut persist,
            )?;
            let result = write(&route.expected_id, route.role);
            self.state
                .finish_route_write(&RouteContext::native(None), &mut read, &mut persist)?;
            result.with_context(|| format!("Setting Windows playback role {}", route.role))?;
            let observed = read_defaults(&mut read)?;
            anyhow::ensure!(
                observed[role] == route.expected_id,
                "Windows did not confirm playback role {}",
                route.role
            );
            for adjacent in 0..3 {
                if observed[adjacent] == expected[adjacent] {
                    continue;
                }
                anyhow::ensure!(
                    routes.iter().any(|item| item.role as usize == adjacent
                        && item.expected_id == observed[adjacent])
                        && self
                            .state
                            .routes
                            .iter()
                            .any(|item| item.role as usize == adjacent),
                    "Setting playback role {} also changed unexpected role {adjacent}",
                    route.role
                );
            }
            expected = observed;
        }
        anyhow::ensure!(
            read_defaults(&mut read)? == expected,
            "Windows playback defaults changed during route setup"
        );
        // Include roles that started on the chosen cable, so the caller can
        // commit its verified fallback for those roles after startup.
        self.state.routes = routes;
        Ok(())
    }

    pub fn set_scalar(&mut self, endpoint: &Endpoint, value: f32) -> Result<()> {
        self.set_volume(endpoint, VolumeValue::Scalar(value))
    }

    pub fn set_db(&mut self, endpoint: &Endpoint, value: f32) -> Result<()> {
        self.set_volume(endpoint, VolumeValue::Decibels(value))
    }

    fn set_volume(&mut self, endpoint: &Endpoint, requested: VolumeValue) -> Result<()> {
        anyhow::ensure!(
            endpoint.id == self.volume_id,
            "Volume endpoint differs from the recovery endpoint"
        );
        self.set_volume_with(
            requested,
            |value| value.read(&endpoint.volume),
            |value| {
                value
                    .write(&endpoint.volume)
                    .with_context(|| format!("Setting volume on {:?}", endpoint.id))
            },
            |state, data| state.save(data),
        )
    }

    fn set_volume_with(
        &mut self,
        requested: VolumeValue,
        mut read: impl FnMut(VolumeValue) -> Result<VolumeValue>,
        mut write: impl FnMut(VolumeValue) -> Result<()>,
        mut save: impl FnMut(&RecoveryState, &Path) -> Result<()>,
    ) -> Result<()> {
        anyhow::ensure!(
            requested.valid() && valid_id(&self.volume_id),
            "Invalid endpoint volume change"
        );
        let expected = self
            .last_volume
            .unwrap_or(VolumeValue::Scalar(self.volume_baseline));
        if !read(expected)?.matches(expected) {
            self.state.forget_volume();
            save(&self.state, &self.data)?;
            anyhow::bail!("Endpoint volume changed outside of Maxi SoundSet");
        }
        if read(requested)?.matches(requested) {
            return Ok(());
        }

        let before = self.state.clone();
        self.state
            .update(&mut |state| save(state, &self.data), |state| {
                state.volume_id.clone_from(&self.volume_id);
                state.volume_write = Some(VolumeWrite {
                    previous: self.last_volume,
                    requested,
                });
                state.remember_volume_roles();
            })?;
        let observed = read(expected);
        if !observed.as_ref().is_ok_and(|value| value.matches(expected)) {
            self.state = before;
            if observed.is_ok() {
                self.state.forget_volume();
            }
            save(&self.state, &self.data)?;
            observed?;
            anyhow::bail!("Endpoint volume changed before Maxi SoundSet could write it");
        }
        write(requested)?;
        let confirmed = read(requested)?;
        anyhow::ensure!(
            confirmed.matches(requested),
            "Windows did not confirm the requested endpoint volume"
        );
        self.last_volume = Some(confirmed);
        // The previous value only covers a crash before the setter took effect.
        // Once confirmed, keep ownership of the new value alone.
        if confirmed.matches(VolumeValue::Scalar(self.volume_baseline)) {
            self.state.forget_volume();
        } else {
            self.state.volume_write = Some(VolumeWrite {
                previous: None,
                requested: confirmed,
            });
        }
        save(&self.state, &self.data)?;
        Ok(())
    }

    pub fn restore(&mut self) -> Result<()> {
        self.state.restore(&self.data, None)?;
        self.restored = true;
        Ok(())
    }
}
impl Drop for RecoveryGuard {
    fn drop(&mut self) {
        if !self.restored {
            if let Err(e) = self.restore() {
                log::error!("Audio restoration incomplete: {e:#}");
            }
        }
    }
}

impl RecoveryState {
    fn remember_volume_roles(&mut self) {
        for route in self
            .routes
            .iter()
            .filter(|route| route.original_id == self.volume_id)
        {
            if !self.volume_roles.contains(&route.role) {
                self.volume_roles.push(route.role);
            }
        }
    }
}

pub struct MixFormat {
    raw: *mut WAVEFORMATEX,
    pub rate: usize,
    pub channels: usize,
    pub bits: usize,
    pub float: bool,
    pub mask: u32,
}
impl MixFormat {
    fn new(client: &IAudioClient) -> Result<Self> {
        let raw = unsafe { client.GetMixFormat()? };
        let mut result = Self {
            raw,
            rate: 0,
            channels: 0,
            bits: 0,
            float: false,
            mask: 0,
        };
        unsafe {
            result.rate = (*raw).nSamplesPerSec as usize;
            result.channels = (*raw).nChannels as usize;
            result.bits = (*raw).wBitsPerSample as usize;
            let tag = (*raw).wFormatTag;
            let cb = (*raw).cbSize;
            let p = raw.cast::<u8>();
            if tag == 0xfffe {
                anyhow::ensure!(cb >= 22, "Malformed extensible audio format");
                let sub = ptr::read_unaligned(p.add(24).cast::<GUID>());
                result.mask = ptr::read_unaligned(p.add(20).cast::<u32>());
                result.float = sub == GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
                anyhow::ensure!(
                    result.float || sub == GUID::from_u128(0x00000001_0000_0010_8000_00aa00389b71),
                    "Unsupported audio subtype"
                );
            } else {
                result.float = tag == 3;
                anyhow::ensure!(tag == 1 || tag == 3, "Unsupported audio format");
                result.mask = match result.channels {
                    1 => 4,
                    2 => 3,
                    _ => 0,
                };
            }
        }
        anyhow::ensure!(
            (8000..=384000).contains(&result.rate) && (1..=8).contains(&result.channels),
            "Unsupported audio layout ({} Hz, {} channels). Supported: 8000–384000 Hz and 1–8 channels",
            result.rate, result.channels
        );
        anyhow::ensure!(
            (result.float && result.bits == 32)
                || (!result.float && [16, 24, 32].contains(&result.bits)),
            "Unsupported audio bit depth"
        );
        Ok(result)
    }
    fn float_format(&self) -> [u32; 10] {
        let mut output = [0u32; 10];
        let p = output.as_mut_ptr().cast::<u8>();
        unsafe {
            ptr::write_unaligned(p.cast::<u16>(), 0xfffe);
            ptr::write_unaligned(p.add(2).cast::<u16>(), self.channels as u16);
            ptr::write_unaligned(p.add(4).cast::<u32>(), self.rate as u32);
            ptr::write_unaligned(
                p.add(8).cast::<u32>(),
                (self.rate * self.channels * 4) as u32,
            );
            ptr::write_unaligned(p.add(12).cast::<u16>(), (self.channels * 4) as u16);
            ptr::write_unaligned(p.add(14).cast::<u16>(), 32);
            ptr::write_unaligned(p.add(16).cast::<u16>(), 22);
            ptr::write_unaligned(p.add(18).cast::<u16>(), 32);
            ptr::write_unaligned(p.add(20).cast::<u32>(), self.mask);
            ptr::write_unaligned(
                p.add(24).cast::<GUID>(),
                GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71),
            );
        }
        output
    }
    unsafe fn decode(&self, data: *const u8, output: &mut [f32]) {
        for (i, s) in output.iter_mut().enumerate() {
            let p = data.add(i * self.bits / 8);
            *s = if self.float {
                ptr::read_unaligned(p.cast::<f32>())
            } else if self.bits == 16 {
                ptr::read_unaligned(p.cast::<i16>()) as f32 / 32768.0
            } else if self.bits == 24 {
                let n = (*p as i32) | (*p.add(1) as i32) << 8 | (*p.add(2) as i32) << 16;
                ((n << 8) >> 8) as f32 / 8388608.0
            } else {
                (ptr::read_unaligned(p.cast::<i32>()) as f64 / 2147483648.0) as f32
            };
        }
    }
}
impl Drop for MixFormat {
    fn drop(&mut self) {
        unsafe {
            CoTaskMemFree(Some(self.raw.cast()));
        }
    }
}

pub struct CaptureStream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    pub format: MixFormat,
    started: bool,
}
impl CaptureStream {
    pub fn new(id: &str) -> Result<Self> {
        let client: IAudioClient = unsafe { device(id)?.Activate(CLSCTX_ALL, None)? };
        let format = MixFormat::new(&client)?;
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0x20000,
                1000000,
                0,
                format.raw,
                None,
            )?;
        }
        let capture: IAudioCaptureClient = unsafe { client.GetService()? };
        Ok(Self {
            client,
            capture,
            format,
            started: false,
        })
    }
    pub fn start(&mut self) -> Result<()> {
        unsafe {
            self.client.Start()?;
        }
        self.started = true;
        Ok(())
    }
    pub fn next_packet(&self) -> Result<usize> {
        Ok(unsafe { self.capture.GetNextPacketSize()? } as usize)
    }
    pub fn read(&self, output: &mut Vec<f32>) -> Result<usize> {
        let (mut data, mut frames, mut flags) = (ptr::null_mut(), 0, 0);
        unsafe {
            self.capture
                .GetBuffer(&mut data, &mut frames, &mut flags, None, None)?;
        }
        struct Packet<'a>(&'a IAudioCaptureClient, u32);
        impl Drop for Packet<'_> {
            fn drop(&mut self) {
                unsafe {
                    let _ = self.0.ReleaseBuffer(self.1);
                }
            }
        }
        let _release = Packet(&self.capture, frames);
        output.resize(frames as usize * self.format.channels, 0.0);
        if flags & 2 != 0 {
            output.fill(0.0);
        } else if frames > 0 {
            anyhow::ensure!(!data.is_null(), "Missing audio packet data");
            unsafe {
                self.format.decode(data, output);
            }
        }
        Ok(frames as usize)
    }
}
impl Drop for CaptureStream {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }
}

pub struct RenderStream {
    client: IAudioClient,
    render: IAudioRenderClient,
    pub frames: usize,
    channels: usize,
    started: bool,
}
impl RenderStream {
    pub fn new(id: &str, format: &MixFormat) -> Result<Self> {
        let client: IAudioClient = unsafe { device(id)?.Activate(CLSCTX_ALL, None)? };
        let raw = format.float_format();
        let session_id = GUID::from_u128(0xa828fc36_90c6_4baa_b58d_83546c8a7321);
        #[cfg(test)]
        let session_id = if READ_ONLY_AUDIO.load(std::sync::atomic::Ordering::SeqCst) {
            unsafe { windows::Win32::System::Com::CoCreateGuid()? }
        } else { session_id };
        unsafe {
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0x88080000,
                500000,
                0,
                raw.as_ptr().cast(),
                Some(&session_id),
            )?;
        }
        // Dedicated non-persistent session avoids a second volume-mixer attenuation.
        let session: ISimpleAudioVolume = unsafe { client.GetService()? };
        #[cfg(test)]
        let read_only = READ_ONLY_AUDIO.load(std::sync::atomic::Ordering::SeqCst);
        #[cfg(not(test))]
        let read_only = false;
        if read_only {
            anyhow::ensure!(
                unsafe { session.GetMasterVolume()? } == 1.0 && !unsafe { session.GetMute()? }.as_bool(),
                "Unexpected test session state"
            );
        } else {
            unsafe {
                session.SetMasterVolume(1.0, &CONTEXT_GUID)?;
                session.SetMute(false, &CONTEXT_GUID)?;
            }
        }
        let render = unsafe { client.GetService()? };
        let frames = unsafe { client.GetBufferSize()? } as usize;
        Ok(Self {
            client,
            render,
            frames,
            channels: format.channels,
            started: false,
        })
    }
    pub fn start(&mut self) -> Result<()> {
        unsafe {
            let _p = self.render.GetBuffer(self.frames as u32)?;
            self.render.ReleaseBuffer(self.frames as u32, 2)?;
            self.client.Start()?;
        }
        self.started = true;
        Ok(())
    }
    pub fn available(&self) -> Result<usize> {
        Ok(self
            .frames
            .saturating_sub(unsafe { self.client.GetCurrentPadding()? } as usize))
    }
    pub fn write(&self, samples: &[f32]) -> Result<()> {
        anyhow::ensure!(
            samples.len() % self.channels == 0,
            "Unaligned render packet"
        );
        let frames = (samples.len() / self.channels) as u32;
        if frames == 0 {
            return Ok(());
        }
        unsafe {
            let p = self.render.GetBuffer(frames)?;
            ptr::copy_nonoverlapping(samples.as_ptr().cast::<u8>(), p, samples.len() * 4);
            self.render.ReleaseBuffer(frames, 0)?;
        }
        Ok(())
    }
}
impl Drop for RenderStream {
    fn drop(&mut self) {
        if self.started {
            unsafe {
                let _ = self.client.Stop();
            }
        }
    }
}

pub fn diagnose() -> Result<String> {
    let _com = ComScope::new()?;
    let mut report = format!(
        "Maxi Sound Set {} / Rust - read-only audio diagnostics\n",
        env!("CARGO_PKG_VERSION")
    );
    for d in devices()? {
        report += &format!(
            "{} | {} | {}\n",
            if d.virtual_input { "VIRTUAL" } else { "OUTPUT" },
            d.name,
            d.id
        );
    }
    let id = default_id(eMultimedia.0)?;
    let ep = Endpoint::new(&id)?;
    let original = ep.scalar()?;
    report += &format!(
        "Default: {id}\nVolume: {original}, {} dB, mute={}\n",
        ep.db()?,
        ep.muted()?
    );
    let mut capture = CaptureStream::new(&id)?;
    capture.start()?;
    let renderer = RenderStream::new(&id, &capture.format)?;
    report += &format!("PASS WASAPI loopback initialized and started: {} Hz, {} channels.\nPASS float renderer initialized: {} frames. No audio emitted.\n", capture.format.rate, capture.format.channels, renderer.frames);
    anyhow::ensure!(
        (ep.scalar()? - original).abs() < 0.001,
        "Diagnostic changed volume"
    );
    Ok(report)
}

#[cfg(test)]
mod cable_identity_tests {
    use super::*;
    #[test]
    fn cable_identity_survives_rename_and_id_change_without_claiming_other_virtual_devices() {
        let endpoint = |id: &str, name: &str, interface: &str| crate::cable_evidence::Endpoint {
            id: id.into(),
            name: name.into(),
            interface: interface.into(),
            active: true,
            hardware: crate::cable_evidence::Hardware::Unknown,
        };
        for (id, name) in [
            ("old-id", "ورودی صدا"),
            ("new-id", "CABLE In 16ch"),
            ("new-id", "Renamed input"),
        ] {
            let device = DeviceInfo::from_endpoint(endpoint(id, name, "VB-Audio Virtual Cable"));
            assert!(device.vb_cable && device.virtual_input);
            assert_eq!(device.id, id);
        }
        let other = DeviceInfo::from_endpoint(endpoint(
            "other",
            "Voicemeeter Input",
            "VB-Audio Voicemeeter",
        ));
        assert!(other.virtual_input && !other.vb_cable);
        let physical = DeviceInfo::from_endpoint(endpoint("physical", "Speakers", "USB Audio"));
        assert!(!physical.virtual_input && !physical.vb_cable);
    }
    #[test]
    fn legacy_software_outputs_preserve_manual_intent_without_becoming_physical_fallbacks() {
        use crate::{
            audio_routing,
            cable_evidence::{Endpoint, Hardware},
            settings::Settings,
        };
        for hardware in [Hardware::Software, Hardware::Unknown] {
            let cable = DeviceInfo::from_endpoint(Endpoint {
                id: "cable".into(),
                name: "Renamed input".into(),
                interface: "VB-Audio Virtual Cable".into(),
                active: true,
                hardware,
            });
            assert!(cable.virtual_input && cable.vb_cable);
            assert!(!cable.verified_physical);
            for name in [
                "FxSound Speakers",
                "7.1 Surround Sound",
                "Steam Streaming Speakers",
            ] {
                let output = DeviceInfo::from_endpoint(Endpoint {
                    id: "saved-output".into(),
                    name: name.into(),
                    interface: name.into(),
                    active: true,
                    hardware,
                });
                assert!(
                    !output.virtual_input && !output.vb_cable,
                    "Legacy playback output: {name}"
                );
                assert!(
                    !output.verified_physical,
                    "Software/unknown hardware must not be learned as physical"
                );
                let devices = vec![cable.clone(), output];
                let mut settings = Settings {
                    source_id: "cable".into(),
                    output_id: "saved-output".into(),
                    last_physical_output_id: "saved-output".into(),
                    auto_route: false,
                    mode: 1,
                    ..Settings::default()
                };
                let resolved =
                    audio_routing::resolve_output(&settings, &devices, Some("external-forwarder"))
                        .unwrap();
                assert_eq!(resolved, "saved-output");
                let defaults = std::array::from_fn(|_| "external-forwarder".into());
                assert!(
                    audio_routing::windows_routes(&settings, &devices, &defaults, &resolved)
                        .is_empty()
                );
                settings.output_id.clear();
                settings.auto_route = true;
                assert!(
                    audio_routing::resolve_output(&settings, &devices, Some("cable")).is_err(),
                    "Remembering a legacy output ID must not turn it into a physical fallback"
                );
            }
        }
    }
}

#[cfg(test)]
mod routing_recovery_tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    fn route(role: i32, original: &str, expected: &str) -> RouteRestore {
        RouteRestore {
            role,
            original_id: original.into(),
            expected_id: expected.into(),
        }
    }

    fn guard() -> RecoveryGuard {
        RecoveryGuard {
            state: RecoveryState {
                schema_version: Some(1),
                original_scalar: 0.4,
                ..Default::default()
            },
            data: PathBuf::new(),
            restored: true,
            volume_id: "speaker".into(),
            volume_baseline: 0.4,
            last_volume: None,
        }
    }

    fn read_role(roles: &RefCell<[String; 3]>, role: i32) -> Result<Option<String>> {
        Ok(Some(roles.borrow()[role as usize].clone()))
    }

    #[test]
    #[ignore = "Read-only Windows inventory, simulated setter"]
    fn rec_id_native_read_only() -> Result<()> {
        let _com = ComScope::new()?;
        let before = read_defaults(&mut default_output_id)?;
        let live = inventory()?;
        let output = live
            .iter()
            .find(|(_, row)| row.playback())
            .context("No playback endpoint")?
            .0;
        let cable = live
            .iter()
            .find(|(_, row)| row.cable())
            .context("No identified VB-CABLE endpoint")?
            .0;
        let mut state = RecoveryState {
            routes: vec![route(1, output, cable)],
            ..Default::default()
        };
        state.capture(&live, [output, cable].into_iter());
        let roles = RefCell::new([before[0].clone(), cable.clone(), before[2].clone()]);
        state.restore_with(
            RouteContext::native(None),
            |_| panic!(),
            |r| read_role(&roles, r),
            |id, r| {
                roles.borrow_mut()[r as usize] = id.into();
                Ok(())
            },
            active_output,
            |_| panic!(),
            |s| s.validate(),
        )?;
        assert!(roles.borrow()[1] == *output);
        anyhow::ensure!(
            before == read_defaults(&mut default_output_id)?,
            "Windows defaults changed"
        );
        Ok(())
    }

    #[test]
    #[ignore = "Read-only Windows inventory, simulated replacement"]
    fn rec_id_05_native_choice_read_only() -> Result<()> {
        let _com = ComScope::new()?;
        let before = read_defaults(&mut default_output_id)?;
        let live = inventory()?;
        let (output, device) = live.iter().find(|(_, d)| d.playback()).context("No playback")?;
        let cable = live.iter().find(|(_, d)| d.cable()).context("No cable")?.0;
        let mut state = RecoveryState {
            schema_version: Some(2),
            routes: vec![route(1, "missing-fixture", cable)],
            ..Default::default()
        };
        let stable = device.stable.as_ref().filter(|s| {
            live.values().filter(|d| d.stable.as_ref() == Some(*s)).count() == 1
                && resolve_stable_id(s).ok().flatten().as_ref() == Some(output)
        }).cloned();
        eprintln!("Verified stable identity available: {}", stable.is_some());
        let choice = RecoveryChoice {
            routes: state.routes.clone(),
            id: output.clone(),
            stable,
        };
        let roles = RefCell::new([before[0].clone(), cable.clone(), before[2].clone()]);
        state.restore_with(
            RouteContext::native(Some(choice)),
            |_| panic!(),
            |r| read_role(&roles, r),
            |id, role| {
                assert!(role == 1 && id == output);
                roles.borrow_mut()[1] = id.into();
                Ok(())
            },
            active_output,
            |_| panic!(),
            |s| s.validate(),
        )?;
        assert!(roles.borrow()[1] == *output && state.pending_roles().is_empty());
        anyhow::ensure!(before == read_defaults(&mut default_output_id)?, "Defaults changed");
        Ok(())
    }

    #[test]
    fn rel_rec_02_legacy_pairs_survive_migration_and_later_preference_changes() -> Result<()> {
        let data = std::env::temp_dir().join(format!("legacy-pairs-{}", std::process::id()));
        fs::create_dir(&data)?;
        let prefs = data.join("settings.json");
        let marker = data.join("recovery.json");
        // Synthetic examples of the two released layouts, without host IDs.
        let old_103 = r#"{"volume_id":"A","original_scalar":0.38,"source_id":"C","original_defaults":["A","A","C"]}"#;
        let old_104 = r#"{"volume_id":"","original_scalar":0.0,"source_id":"C","original_defaults":["C","A","C"],"routes":[{"role":1,"original_id":"A","expected_id":"C"}]}"#;
        for (raw, selected, roles) in [(old_103, "", vec![0, 1]), (old_104, "A", vec![1])] {
            let original = serde_json::json!({
                "mode":1, "target":122, "output_id":selected, "source_id":"mic",
                "output_stable_id": if selected.is_empty() { None } else { Some("stable-A") },
                "auto_route":false, "startup":false, "startup_active":true,
                "profile":7, "eq_bands":[1,2,-3,4,0,0,0,0,0,0], "extra":{"note":"keep"}
            });
            fs::write(&prefs, serde_json::to_vec(&original)?)?;
            preserve_history(&data)?;
            assert!(!marker.exists());
            fs::write(&marker, raw)?;
            preserve_history(&data)?;
            let migrated = fs::read(&marker)?;
            let mut s = crate::settings::Settings::load(&data)?;
            assert_eq!(s.output_id, selected);
            assert_eq!(s.source_id, "mic");
            assert_eq!((s.mode, s.target, s.profile), (1, 122, 7));
            assert!(!s.startup && s.startup_active && !s.auto_route);
            assert_eq!(s.eq_bands[2], -3.);
            s.output_id = "B".into();
            s.output_stable_id = Some("stable-B".into());
            s.save(&data)?;
            preserve_history(&data)?;
            assert_eq!(fs::read(&marker)?, migrated);
            let pending = validated_recovery_state(&data)?.unwrap();
            assert_eq!(pending.schema_version, Some(2));
            assert_eq!(pending.pending_roles(), roles);
            assert!(pending.routes.iter().all(|r| r.original_id == "A" && r.expected_id == "C"));
            if selected.is_empty() {
                assert!(pending.render.is_empty());
                assert_eq!(pending.volume_id, "A");
                assert_eq!(pending.original_scalar, 0.38);
            } else {
                assert_eq!(pending.render["A"].stable.as_deref(), Some("stable-A"));
            }
            assert_eq!(crate::settings::checked_json(&fs::read(&prefs)?)?["extra"], original["extra"]);
            fs::remove_file(&marker)?;
        }
        fs::remove_file(prefs)?;
        fs::remove_dir(data)?;
        Ok(())
    }

    #[test]
    fn rel_rec_02_unknown_or_damaged_records_are_untouched() -> Result<()> {
        let data = std::env::temp_dir().join(format!("unknown-data-{}", std::process::id()));
        fs::create_dir(&data)?;
        let marker = data.join("recovery.json");
        let prefs = data.join("settings.json");
        let old = r#"{"volume_id":"","original_scalar":0,"source_id":"C","original_defaults":["A","C","C"]}"#;
        fs::write(&marker, old)?;
        assert!(RecoveryState::remove_completed_marker(&data).is_err());
        assert_eq!(fs::read(&marker)?, old.as_bytes());
        fs::write(&prefs, r#"{"schema_version":99,"output_id":"A","output_stable_id":"bad"}"#)?;
        assert!(preserve_history(&data).is_err());
        assert_eq!(fs::read(&marker)?, old.as_bytes());
        fs::remove_file(prefs)?;
        for extension in [
            r#""schema_version":99"#,
            r#""future_action":true"#,
            r#""schema_version":2,"routes":{"render":[]},"bindings":{"A":"B","A":"D"}"#,
            r#""schema_version":2,"routes":{"render":[]},"render":{"A":{"kind":"Playback","stable":"s","from_saved_output":false},"A":{"kind":"Playback","stable":"t","from_saved_output":false}}"#,
            r#""routes":[{"role":1,"original_id":"A","expected_id":"C","future":1}]"#,
            r#""routes":["#,
        ] {
            let raw = format!(r#"{{"volume_id":"","original_scalar":0,"source_id":"","original_defaults":[],{extension}}}"#);
            fs::write(&marker, &raw)?;
            assert!(preserve_history(&data).is_err(), "{extension}");
            assert!(RecoveryState::default().save(&data).is_err(), "{extension}");
            assert!(RecoveryState::default().restore(&data, None).is_err(), "{extension}");
            assert!(RecoveryState::remove_completed_marker(&data).is_err());
            assert_eq!(fs::read(&marker)?, raw.as_bytes());
        }
        fs::remove_file(marker)?;
        fs::remove_dir(data)?;
        Ok(())
    }

    #[test]
    fn rec_id_12_exit_blocks_when_historical_preferences_are_unreadable() {
        let data = std::env::temp_dir().join(format!("history-{}", std::process::id()));
        fs::create_dir_all(&data).unwrap();
        let marker = data.join("recovery.json");
        let settings = data.join("settings.json");
        RecoveryState {
            routes: vec![route(0, "A", "C"), route(1, "A", "C")],
            ..Default::default()
        }
        .save(&data)
        .unwrap();
        let bytes = fs::read(&marker).unwrap();
        fs::write(&settings, b"{").unwrap();
        assert!(recover(&data).is_err());
        assert_eq!(fs::read(&marker).unwrap(), bytes);
        fs::write(&settings, br#"{"output_id":"A","output_stable_id":"s"}"#).unwrap();
        preserve_history(&data).unwrap();
        let state = validated_recovery_state(&data).unwrap().unwrap();
        assert_eq!(state.render["A"].stable.as_deref(), Some("s"));
        let bad = String::from_utf8(bytes).unwrap().replacen(
            '{',
            r#"{"schema_version":99,"schema_version":1,"#,
            1,
        );
        fs::write(&marker, &bad).unwrap();
        assert!(preserve_history(&data).is_err());
        assert_eq!(fs::read_to_string(&marker).unwrap(), bad);
        fs::remove_file(marker).unwrap();
        fs::remove_file(settings).unwrap();
        fs::remove_dir(data).unwrap();
    }

    #[test]
    fn rec_id_12_migration_freezes_history_and_blocks_old_reader() {
        #[derive(Deserialize)]
        struct OldReader {
            #[serde(rename = "routes")]
            _routes: Vec<RouteRestore>,
        }
        let data = std::env::temp_dir().join(format!("migration-{}", std::process::id()));
        fs::create_dir_all(&data).unwrap();
        let mut settings = crate::settings::Settings {
            output_id: "A".into(),
            output_stable_id: Some("S".into()),
            ..Default::default()
        };
        for version in [None, Some(1)] {
            let mut state = RecoveryState {
                schema_version: version,
                routes: vec![route(1, "A", "C")],
                ..Default::default()
            };
            settings.output_id = "A".into();
            state.migrate(&settings);
            settings.output_id = "B".into();
            state.migrate(&settings);
            state.save(&data).unwrap();
            let bytes = fs::read(data.join("recovery.json")).unwrap();
            assert!(serde_json::from_slice::<OldReader>(&bytes).is_err());
            let recovered = validated_recovery_state(&data).unwrap().unwrap();
            assert_eq!(recovered.routes, [route(1, "A", "C")]);
            assert_eq!(recovered.render["A"].stable.as_deref(), Some("S"));
            assert!(!recovered.render.contains_key("B"));
        }
        fs::remove_file(data.join("recovery.json")).unwrap();
        fs::remove_dir(data).unwrap();
    }

    #[test]
    fn rec_id_02_legacy_replay() {
        let mut preference = String::from("A");
        let mut stable = Some(String::from("S"));
        let b = DeviceInfo {
            id: "B".into(),
            name: "Speaker".into(),
            virtual_input: false,
            vb_cable: false,
            verified_physical: true,
            system_default: false,
        };
        let evidence = std::collections::HashMap::from([("B".into(), "S".into())]);
        let roles = RefCell::new(["C".into(), "C".into(), "calls".into()]);
        for version in [None, Some(1)] {
            *roles.borrow_mut() = ["C".into(), "C".into(), "calls".into()];
            preference.clone_from(&"A".to_string());
            let marker = RecoveryState {
                schema_version: version,
                source_id: "C".into(),
                original_defaults: vec!["A".into(), "A".into(), "C".into()],
                ..Default::default()
            };
            let mut state: RecoveryState =
                serde_json::from_slice(&serde_json::to_vec(&marker).unwrap()).unwrap();
            state.validate().unwrap();
            state.normalize();
            assert_eq!(state.pending_roles(), [0, 1]);
            state.migrate(&crate::settings::Settings {
                output_id: preference.clone(),
                output_stable_id: stable.clone(),
                ..Default::default()
            });
            let live = RenderMap::from([
                (
                    "B".into(),
                    identity::RenderIdentity::observed(&b, stable.clone()),
                ),
                (
                    "C".into(),
                    identity::RenderIdentity::observed(
                        &DeviceInfo {
                            id: "C".into(),
                            name: "CABLE Input".into(),
                            virtual_input: true,
                            vb_cable: true,
                            ..b.clone()
                        },
                        None,
                    ),
                ),
            ]);
            crate::refresh_endpoint_preference(
                &mut preference,
                &mut stable,
                &evidence,
                std::iter::once(&b),
            );
            assert_eq!(preference, "B");
            let result = state.restore_with(
                RouteContext {
                    observe: Box::new(move || Ok(Some(live.clone()))),
                    ..Default::default()
                },
                |_| panic!("no volume obligation"),
                |r| read_role(&roles, r),
                |id, r| {
                    roles.borrow_mut()[r as usize] = id.into();
                    Ok(())
                },
                |id| {
                    anyhow::ensure!(id == "B", "GetDevice failed for {id}");
                    Ok(())
                },
                |_| panic!(),
                |s| s.validate(),
            );
            assert!(
                result.is_ok(),
                "selection={preference}, roles={roles:?}, {result:?}"
            );
            assert_eq!(*roles.borrow(), ["B", "B", "calls"]);
        }
    }

    #[test]
    fn rec_id_07_and_10_reconcile_renamed_cable_after_interrupted_start() {
        let mut state = RecoveryState {
            schema_version: Some(2),
            route_write: Some(RouteWrite {
                role: 0,
                before: ["A".into(), "A".into(), "calls".into()],
                destination: "C".into(),
                startup: true,
            }),
            ..Default::default()
        };
        state.render.insert("C".into(), row("CABLE Input", "wire"));
        let roles = RefCell::new(["D".into(), "D".into(), "calls".into()]);
        let mut live = RenderMap::from([
            ("D".into(), row("CABLE In 16ch", "wire")),
            ("A".into(), row("speaker", "")),
            ("calls".into(), row("phone", "")),
        ]);
        assert!(replay(&mut state, &roles, live.clone(), None).is_err());
        assert!(state.route_write.is_some());
        live.insert("D".into(), row("CABLE Input", "wire"));
        replay(&mut state, &roles, live, None).unwrap();
        assert_eq!(*roles.borrow(), ["A", "A", "calls"]);
        assert!(state.pending_roles().is_empty());
    }

    fn row(name: &str, stable: &str) -> identity::RenderIdentity {
        let vb_cable = name.starts_with("CABLE");
        identity::RenderIdentity::observed(
            &DeviceInfo {
                id: "fixture".into(),
                name: name.into(),
                virtual_input: vb_cable,
                vb_cable,
                verified_physical: !vb_cable,
                system_default: false,
            },
            (!stable.is_empty()).then(|| stable.into()),
        )
    }

    fn replay(
        state: &mut RecoveryState,
        roles: &RefCell<[String; 3]>,
        live: RenderMap,
        choice: Option<RecoveryChoice>,
    ) -> Result<()> {
        state.restore_with(
            RouteContext {
                observe: Box::new(move || Ok(Some(live.clone()))),
                choice,
                ..Default::default()
            },
            |_| panic!("Unexpected volume write"),
            |r| read_role(roles, r),
            |id, r| {
                roles.borrow_mut()[r as usize] = id.into();
                Ok(())
            },
            |_| Ok(()),
            |_| panic!(),
            |s| s.validate(),
        )
    }

    #[test]
    #[ignore = "Read-only native inventory with simulated role writes"]
    fn rec_id_05_logon_inventory_without_stable_id() -> Result<()> {
        let _com = ComScope::new()?;
        let before = read_defaults(&mut default_output_id)?;
        let mut live = inventory()?;
        let id = &before[1];
        let output = live.get(id).context("No current multimedia endpoint")?;
        assert!(output.playback());
        let stable = endpoint_stable_id(id);
        println!("active={} stable_present={} stable_absent={} stable_read_error={}",
            live.len(), live.values().filter(|row| row.stable.is_some()).count(),
            matches!(stable, Ok(None)), stable.is_err());
        for endpoint in live.values_mut() {
            endpoint.stable = None;
        }
        live.insert("fixture-cable".into(), row("CABLE Input", ""));
        let roles = RefCell::new([before[0].clone(), "fixture-cable".into(), before[2].clone()]);
        let mut state = RecoveryState {
            schema_version: Some(2),
            routes: vec![route(1, id, "fixture-cable")],
            ..Default::default()
        };
        replay(&mut state, &roles, live.clone(), None)?;
        assert_eq!(*roles.borrow(), before);
        println!("Exact endpoint restored");
        roles.borrow_mut()[1] = "fixture-cable".into();
        state.routes = vec![route(1, "missing-output", "fixture-cable")];
        assert!(replay(&mut state, &roles, live.clone(), None).is_err());
        assert_eq!(roles.borrow()[1], "fixture-cable");
        assert_eq!(state.pending_roles(), [1]);
        let choice = RecoveryChoice { routes: state.routes.clone(), id: id.clone(), stable: None };
        replay(&mut state, &roles, live, Some(choice))?;
        assert_eq!(*roles.borrow(), before);
        assert!(state.pending_roles().is_empty());
        assert_eq!(before, read_defaults(&mut default_output_id)?);
        println!("Unresolved endpoint retained until explicit selection; host roles unchanged");
        Ok(())
    }

    #[test]
    fn aud_rec_08_new_run_cannot_replace_pending_route_or_volume() -> Result<()> {
        let data = std::env::temp_dir().join(format!("pending-run-{}", std::process::id()));
        fs::create_dir(&data)?;
        let file = data.join("recovery.json");
        for (pending_route, pending_volume) in [(true, false), (false, true), (true, true)] {
            let mut pending = RecoveryState::default();
            if pending_route {
                pending.routes.push(route(1, "A", "C"));
            }
            if pending_volume {
                pending.volume_id = "A".into();
                pending.original_scalar = 0.38;
            }
            pending.save(&data)?;
            let before = fs::read(&file)?;
            let existing = validated_recovery_state(&data)?.unwrap();
            assert_eq!(!existing.routes.is_empty(), pending_route);
            assert_eq!(!existing.volume_id.is_empty(), pending_volume);
            assert!(RecoveryGuard::new(RecoveryState::default(), &data).is_err());
            assert_eq!(fs::read(&file)?, before);
        }
        fs::remove_file(file)?;
        fs::remove_dir(data)?;
        Ok(())
    }

    #[test]
    fn rec_id_03_04_exact_return_after_destination_goes_inactive_during_save() {
        let mut state = RecoveryState {
            schema_version: Some(2),
            routes: vec![route(0, "A", "C"), route(1, "A", "C")],
            ..Default::default()
        };
        let roles = RefCell::new(["C".into(), "C".into(), "calls".into()]);
        let active = Cell::new(true);
        let mut writes = Vec::new();
        let mut saved = None;
        let mut attempt = |state: &mut RecoveryState, disconnect: bool| {
            let mut live = RenderMap::from([
                ("C".into(), row("CABLE Input", "")),
                ("calls".into(), row("Headset", "")),
                ("twin".into(), row("Speaker", "")),
            ]);
            if active.get() {
                live.insert("A".into(), row("Speaker", ""));
            }
            let result = state.restore_with(
                RouteContext {
                    observe: Box::new(move || Ok(Some(live.clone()))),
                    ..Default::default()
                },
                |_| panic!("Unexpected volume recovery"),
                |r| read_role(&roles, r),
                |id, r| {
                    assert!(active.get(), "Setter called for inactive destination");
                    writes.push((r, id.to_owned()));
                    roles.borrow_mut()[r as usize] = id.into();
                    Ok(())
                },
                |id| {
                    assert_eq!(id, "A");
                    anyhow::ensure!(active.get(), "Destination went inactive");
                    Ok(())
                },
                |_| panic!("Unexpected volume fallback"),
                |s| {
                    s.validate()?;
                    saved = Some(s.clone());
                    if disconnect && s.route_write.as_ref().is_some_and(|w| w.role == 1) {
                        active.set(false);
                    }
                    Ok(())
                },
            );
            if let Some(snapshot) = saved.take() {
                *state = snapshot;
            }
            result
        };
        assert!(attempt(&mut state, true).is_err());
        assert_eq!(*roles.borrow(), ["A", "C", "calls"]);
        assert!(state.route_write.is_none());
        assert_eq!(state.pending_roles(), [1]);
        assert!(attempt(&mut state, false).is_err());
        assert_eq!(state.pending_roles(), [1]);
        active.set(true);
        attempt(&mut state, false).unwrap();
        assert!(state.pending_roles().is_empty());
        assert_eq!(*roles.borrow(), ["A", "A", "calls"]);
        assert_eq!(writes, [(0, "A".to_owned()), (1, "A".to_owned())]);
    }

    #[test]
    fn rec_id_04_10_restart_after_failed_cancellation_save() -> Result<()> {
        let data = std::env::temp_dir().join(format!("cancel-route-{}", std::process::id()));
        fs::create_dir(&data)?;
        let mut state = RecoveryState {
            schema_version: Some(2),
            routes: vec![route(1, "A", "C")],
            ..Default::default()
        };
        let roles = RefCell::new(["other".into(), "C".into(), "calls".into()]);
        let active = Cell::new(true);
        let err = state.restore_with(
            RouteContext::default(),
            |_| panic!("Unexpected volume recovery"),
            |r| read_role(&roles, r),
            |_, _| panic!("Destination disappeared"),
            |_| {
                anyhow::ensure!(active.get(), "Inactive");
                Ok(())
            },
            |_| panic!(),
            |s| {
                anyhow::ensure!(s.route_write.is_some(), "Injected cancellation save failure");
                s.save(&data)?;
                active.set(false);
                Ok(())
            },
        ).unwrap_err();
        assert!(format!("{err:#}").contains("Injected cancellation save failure"));
        assert!(state.route_write.is_none());
        let mut retry = validated_recovery_state(&data)?.unwrap();
        assert!(retry.route_write.is_some());
        let mut live = RenderMap::from([("C".into(), row("CABLE Input", ""))]);
        assert!(replay(&mut retry, &roles, live.clone(), None).is_err());
        assert!(retry.route_write.is_none());
        assert_eq!(retry.pending_roles(), [1]);
        assert_eq!(*roles.borrow(), ["other", "C", "calls"]);
        live.insert("A".into(), row("Speaker", ""));
        replay(&mut retry, &roles, live, None)?;
        assert_eq!(*roles.borrow(), ["other", "A", "calls"]);
        assert!(retry.pending_roles().is_empty());
        fs::remove_file(data.join("recovery.json"))?;
        fs::remove_dir(data)?;
        Ok(())
    }

    #[test]
    fn rec_id_04_startup_skips_cable_lost_while_staging() {
        let defaults = ["speaker".into(), "media".into(), "calls".into()];
        let active = Cell::new(true);
        let mut staged = Vec::new();
        let result = guard().route_roles_with(
            vec![route(0, "speaker", "cable")],
            &defaults,
            |r| Ok(Some(defaults[r as usize].clone())),
            |_, _| panic!("Setter called for inactive cable"),
            |_| {
                anyhow::ensure!(active.get(), "Cable went inactive");
                Ok(())
            },
            |state, _| {
                staged.push(state.route_write.is_some());
                active.set(false);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(staged, [true, false]);
    }

    #[test]
    fn rec_id_04_05_06_09_ambiguous_retry_and_explicit_replacement() {
        let mut state = RecoveryState {
            schema_version: Some(2),
            routes: vec![route(0, "A", "C"), route(1, "A", "C")],
            ..Default::default()
        };
        let roles = RefCell::new(["user".into(), "C".into(), "calls".into()]);
        let mut live = RenderMap::from([
            ("C".into(), row("CABLE Input", "")),
            ("user".into(), row("phone", "")),
            ("B".into(), row("speaker", "s")),
            ("twin".into(), row("speaker", "s")),
        ]);
        assert!(replay(&mut state, &roles, live.clone(), None).is_err());
        assert_eq!(state.pending_roles(), [1]);
        state.render.insert("A".into(), row("speaker", "s"));
        assert!(replay(&mut state, &roles, live.clone(), None).is_err());
        let mut exact = state.clone();
        let choice = RecoveryChoice {
            routes: state.routes.clone(),
            id: "B".into(),
            stable: None,
        };
        replay(&mut state, &roles, live.clone(), Some(choice)).unwrap();
        assert_eq!(*roles.borrow(), ["user", "B", "calls"]);
        roles.borrow_mut()[1] = "C".into();
        live.insert("A".into(), row("speaker", ""));
        replay(&mut exact, &roles, live, None).unwrap();
        assert_eq!(*roles.borrow(), ["user", "A", "calls"]);
    }

    #[test]
    fn rec_id_05_06_09_expired_choice_preserves_external_role_and_requires_fresh_target() {
        for stale in [None, Some(row("Speaker", "changed")), Some(row("Speaker", "")),
                      Some(row("CABLE Input", "selected")), Some(row("Speaker", "selected"))] {
            let mut state = RecoveryState {
                schema_version: Some(2),
                routes: vec![route(0, "A", "C"), route(1, "A", "C")],
                ..Default::default()
            };
            let choice = RecoveryChoice {
                routes: state.routes.clone(),
                id: "B".into(),
                stable: Some("selected".into()),
            };
            let roles = RefCell::new(["user".into(), "C".into(), "calls".into()]);
            let mut live = RenderMap::from([
                ("C".into(), row("CABLE Input", "")),
                ("user".into(), row("Headset", "")),
                ("twin".into(), row("Speaker", "selected")),
            ]);
            if let Some(device) = stale {
                live.insert("B".into(), device);
            }
            assert!(replay(&mut state, &roles, live.clone(), Some(choice)).is_err());
            assert_eq!(*roles.borrow(), ["user", "C", "calls"]);
            assert_eq!(state.pending_roles(), [1]);
            assert!(state.route_write.is_none());
            live.insert("B".into(), row("Speaker", "new"));
            let fresh = RecoveryChoice {
                routes: state.routes.clone(),
                id: "B".into(),
                stable: Some("new".into()),
            };
            replay(&mut state, &roles, live, Some(fresh)).unwrap();
            assert_eq!(*roles.borrow(), ["user", "B", "calls"]);
            assert!(state.pending_roles().is_empty());
        }
    }

    #[test]
    fn rec_id_09_rechecks_selected_device_and_role_after_save() {
        for (change_role, original_returns) in [(false, false), (true, false), (false, true)] {
            let mut state = RecoveryState {
                schema_version: Some(2),
                routes: vec![route(1, "A", "C")],
                ..Default::default()
            };
            let roles = RefCell::new(["other".into(), "C".into(), "calls".into()]);
            let staged = std::rc::Rc::new(Cell::new(false));
            let observed = staged.clone();
            let context = RouteContext {
                choice: Some(RecoveryChoice {
                    routes: state.routes.clone(),
                    id: "B".into(),
                    stable: None,
                }),
                observe: Box::new(move || {
                    let name = if observed.get() && !change_role && !original_returns { "CABLE Input" } else { "Speaker" };
                    let mut live = RenderMap::from([
                        ("B".into(), row(name, "")),
                        ("C".into(), row("CABLE Input", "")),
                    ]);
                    if observed.get() && original_returns {
                        live.insert("A".into(), row("Original", ""));
                    }
                    Ok(Some(live))
                }),
                ..Default::default()
            };
            let result = state.restore_with(
                context,
                |_| panic!("Unexpected volume change"),
                |r| read_role(&roles, r),
                |_, _| panic!("Expired selection reached setter"),
                |_| Ok(()),
                |_| panic!(),
                |s| {
                    staged.set(s.route_write.is_some());
                    if change_role && staged.get() {
                        roles.borrow_mut()[1] = "user".into();
                    }
                    s.validate()
                },
            );
            assert!(result.is_err());
            assert!(!staged.get());
            assert_eq!(state.pending_roles(), [1]);
            assert_eq!(roles.borrow()[1], if change_role { "user" } else { "C" });
            if original_returns {
                let live = RenderMap::from([
                    ("A".into(), row("Original", "")),
                    ("C".into(), row("CABLE Input", "")),
                ]);
                replay(&mut state, &roles, live, None).unwrap();
                assert_eq!(*roles.borrow(), ["other", "A", "calls"]);
            }
        }
    }

    #[test]
    fn rec_id_07_unknown_adjacent_owner_and_mid_scan_change_block_writes() {
        let mut state = RecoveryState {
            schema_version: Some(2),
            routes: vec![route(0, "A", "C"), route(1, "A", "unknown")],
            ..Default::default()
        };
        let live = RenderMap::from([
            ("C".into(), row("CABLE Input", "")),
            ("A".into(), row("speaker", "")),
        ]);
        let roles = RefCell::new(["C".into(), "D".into(), "calls".into()]);
        assert!(replay(&mut state, &roles, live.clone(), None).is_err());
        assert_eq!(state.pending_roles(), [0, 1]);
        assert_eq!(*roles.borrow(), ["C", "D", "calls"]);
        state.routes.pop();
        roles.borrow_mut()[0] = "stale".into();
        assert!(replay(&mut state, &roles, live, None).is_err());
        assert_eq!(state.pending_roles(), [0]);
    }

    #[test]
    fn rec_id_11_route_rebind_never_migrates_volume() {
        let mut state = RecoveryState {
            volume_id: "A".into(),
            original_scalar: 0.38,
            routes: vec![route(1, "A", "C")],
            ..Default::default()
        };
        state.migrate(&crate::settings::Settings {
            output_id: "A".into(),
            output_stable_id: Some("s".into()),
            ..Default::default()
        });
        let roles = RefCell::new(["other".into(), "C".into(), "calls".into()]);
        let live = RenderMap::from([
            ("C".into(), row("CABLE Input", "")),
            ("B".into(), row("speaker", "s")),
        ]);
        let mut saved = None;
        let result = state.restore_with(
            RouteContext {
                observe: Box::new(move || Ok(Some(live.clone()))),
                ..Default::default()
            },
            |state| {
                assert_eq!(state.volume_id, "A");
                anyhow::bail!("Inactive A")
            },
            |r| read_role(&roles, r),
            |id, r| {
                roles.borrow_mut()[r as usize] = id.into();
                Ok(())
            },
            |_| Ok(()),
            |_| panic!("Inactive volume stays pending"),
            |s| {
                s.validate()?;
                saved = Some(s.clone());
                Ok(())
            },
        );
        assert!(result.is_err());
        let saved = saved.unwrap();
        assert!(saved.routes.is_empty());
        assert_eq!(*roles.borrow(), ["other", "B", "calls"]);
        assert_eq!(saved.volume_id, "A");
        assert_eq!(saved.original_scalar, 0.38);
        assert_eq!(saved.volume_roles, [1]);
    }

    #[test]
    fn rec_id_10_post_write_save_failure_retries_without_repeating_setter() {
        let mut state = RecoveryState {
            schema_version: Some(2),
            routes: vec![route(1, "A", "C")],
            ..Default::default()
        };
        let roles = RefCell::new(["other".into(), "C".into(), "calls".into()]);
        let mut saved = None;
        assert!(state
            .restore_with(
                RouteContext::default(),
                |_| panic!(),
                |r| read_role(&roles, r),
                |id, r| {
                    roles.borrow_mut()[r as usize] = id.into();
                    Ok(())
                },
                |_| Ok(()),
                |_| panic!(),
                |s| {
                    anyhow::ensure!(saved.is_none(), "Injected failure");
                    saved = Some(s.clone());
                    Ok(())
                }
            )
            .is_err());
        let mut retry = saved.unwrap();
        retry
            .restore_with(
                RouteContext::default(),
                |_| panic!(),
                |r| read_role(&roles, r),
                |_, _| panic!("repeated setter"),
                |_| Ok(()),
                |_| panic!(),
                |s| s.validate(),
            )
            .unwrap();
        assert!(retry.pending_roles().is_empty());
    }

    #[test]
    fn coupled_startup_role_changes_are_durable_and_restore_only_owned_roles() {
        let original = ["console".into(), "media".into(), "headset".into()];
        let roles = RefCell::new(original.clone());
        let durable = RefCell::new(RecoveryState::default());
        let mut guard = guard();
        assert!(guard
            .route_roles_with(
                vec![route(0, "console", "cable"), route(1, "media", "cable")],
                &original,
                |role| read_role(&roles, role),
                |id, role| {
                    assert_eq!(durable.borrow().route_write.as_ref().unwrap().role, role);
                    *roles.borrow_mut() = [id.into(), "media".into(), id.into()];
                    Ok(())
                },
                |_| Ok(()),
                |state, _| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                },
            )
            .is_err());
        assert_eq!(durable.borrow().pending_roles(), [0, 2]);
        roles.borrow_mut()[2] = "other-headset".into();
        let mut state = durable.borrow().clone();
        state
            .restore_with(
                RouteContext::default(),
                |_| panic!("No volume change"),
                |role| read_role(&roles, role),
                |id, role| {
                    roles.borrow_mut()[role as usize] = id.into();
                    Ok(())
                },
                |_| Ok(()),
                |_| panic!("No missing endpoint"),
                |state| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(*roles.borrow(), ["console", "media", "other-headset"]);
        assert!(durable.borrow().routes.is_empty());
    }

    #[test]
    fn startup_does_not_set_a_route_if_save_or_snapshot_recheck_fails() {
        let original = ["console".into(), "media".into(), "headset".into()];
        let routes = vec![route(0, "console", "cable")];
        assert!(guard()
            .route_roles_with(
                routes.clone(),
                &original,
                |role| Ok(Some(original[role as usize].clone())),
                |_, _| panic!("Unrecorded route"),
                |_| Ok(()),
                |_, _| anyhow::bail!("Disk failure"),
            )
            .is_err());
        let reads = Cell::new(0);
        assert!(guard()
            .route_roles_with(
                routes,
                &original,
                |role| {
                    reads.set(reads.get() + 1);
                    Ok(Some(if reads.get() > 3 {
                        "other".into()
                    } else {
                        original[role as usize].clone()
                    }))
                },
                |_, _| panic!("User changed the default"),
                |_| Ok(()),
                |_, _| Ok(()),
            )
            .is_err());
    }

    #[test]
    fn coupled_planned_routes_are_verified_without_a_second_write() {
        let original = ["console".into(), "media".into(), "headset".into()];
        let roles = RefCell::new(original.clone());
        let setters = Cell::new(0);
        let mut guard = guard();
        guard
            .route_roles_with(
                vec![route(0, "console", "cable"), route(1, "media", "cable")],
                &original,
                |role| read_role(&roles, role),
                |id, _| {
                    setters.set(setters.get() + 1);
                    *roles.borrow_mut() = [id.into(), id.into(), "headset".into()];
                    Ok(())
                },
                |_| Ok(()),
                |_, _| Ok(()),
            )
            .unwrap();
        assert_eq!(setters.get(), 1);
        assert_eq!(guard.state.pending_roles(), [0, 1]);
    }

    #[test]
    fn a_second_coupled_restore_is_journaled_before_it_moves_another_role() {
        let mut state = RecoveryState {
            routes: vec![route(0, "console", "cable")],
            ..Default::default()
        };
        let durable = RefCell::new(state.clone());
        let roles = RefCell::new(["cable".into(), "media".into(), "headset".into()]);
        let setters = RefCell::new(Vec::new());
        state
            .restore_with(
                RouteContext::default(),
                |_| panic!("No volume change"),
                |role| read_role(&roles, role),
                |id, role| {
                    let marker = durable.borrow();
                    let pending = marker.route_write.as_ref().unwrap();
                    assert_eq!(pending.role, role);
                    assert_eq!(pending.destination, id);
                    assert_eq!(pending.before, *roles.borrow());
                    let mut roles = roles.borrow_mut();
                    roles[role as usize] = id.into();
                    if role < 2 {
                        roles[role as usize + 1] = id.into();
                    }
                    setters.borrow_mut().push(role);
                    Ok(())
                },
                |_| Ok(()),
                |_| panic!("No missing endpoint"),
                |state| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(*setters.borrow(), [0, 1, 2]);
        assert_eq!(*roles.borrow(), ["console", "media", "headset"]);
        assert!(durable.borrow().pending_roles().is_empty());
    }

    #[test]
    fn inactive_volume_preserves_only_its_own_obligation_and_affected_roles() {
        let mut state = RecoveryState {
            volume_id: "speaker".into(),
            original_scalar: 0.4,
            routes: vec![route(0, "speaker", "cable")],
            ..Default::default()
        };
        let durable = RefCell::new(state.clone());
        assert!(state
            .restore_with(
                RouteContext::default(),
                |_| anyhow::bail!("Endpoint speaker is unplugged"),
                |_| Ok(Some("replacement".into())),
                |_, _| panic!("Third-party route must remain"),
                |_| panic!("No route write"),
                |_| panic!("Inactive volume must stay pending"),
                |state| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                },
            )
            .is_err());
        assert_eq!(durable.borrow().volume_id, "speaker");
        assert_eq!(durable.borrow().volume_roles, [0]);
        assert!(durable.borrow().legacy_volume);
        assert!(durable.borrow().routes.is_empty());

        let mut pending = durable.borrow().clone();
        assert!(pending
            .restore_with(
                RouteContext::default(),
                |_| Ok(VolumeOutcome::Missing),
                |_| panic!("Completed routes are gone"),
                |_, _| panic!("Must not choose a replacement"),
                |_| panic!("Must not choose a replacement"),
                |roles| {
                    assert_eq!(roles, [0, eMultimedia.0]);
                    anyhow::bail!("At least one role is not physical")
                },
                |_| Ok(()),
            )
            .is_err());
        pending
            .restore_with(
                RouteContext::default(),
                |_| Ok(VolumeOutcome::Missing),
                |_| panic!("No pending default reassignment"),
                |_, _| panic!("Missing volume never writes to replacement"),
                |_| panic!("Must not choose a replacement"),
                |roles| {
                    assert_eq!(roles, [0, eMultimedia.0]);
                    Ok(())
                },
                |state| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                },
            )
            .unwrap();
        assert!(durable.borrow().volume_id.is_empty());
    }

    #[test]
    fn successful_volume_restore_does_not_replay_when_a_route_remains_pending() {
        let mut state = RecoveryState {
            volume_id: "speaker".into(),
            original_scalar: 0.4,
            routes: vec![route(0, "speaker", "cable")],
            ..Default::default()
        };
        let durable = RefCell::new(state.clone());
        let result = state.restore_with(
            RouteContext::default(),
            |_| Ok(VolumeOutcome::Restored),
            |_| Ok(Some("cable".into())),
            |_, _| panic!("Inactive original"),
            |_| anyhow::bail!("Previous endpoint is disabled"),
            |_| panic!("Volume was restored"),
            |state| {
                *durable.borrow_mut() = state.clone();
                Ok(())
            },
        );
        assert!(format!("{:#}", result.unwrap_err()).contains("Playback role 0"));
        assert!(durable.borrow().volume_id.is_empty());
        assert_eq!(durable.borrow().pending_roles(), [0]);
    }

    #[test]
    fn no_default_and_volume_service_failure_retain_recovery_for_retry() {
        let mut state = RecoveryState {
            volume_id: "speaker".into(),
            original_scalar: 0.4,
            routes: vec![route(0, "speaker", "cable")],
            ..Default::default()
        };
        let error = state
            .restore_with(
                RouteContext::default(),
                |_| anyhow::bail!("GetDevice: audio service is unavailable"),
                |_| Ok(None),
                |_, _| panic!("Role has no current owner"),
                |_| panic!("Role has no current owner"),
                |_| panic!("Lookup failed for a reason other than not found"),
                |_| panic!("Neither obligation was resolved"),
            )
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("service is unavailable"));
        assert!(message.contains("no default endpoint"));
        assert_eq!(state.volume_id, "speaker");
        assert_eq!(state.pending_roles(), [0]);
    }

    #[test]
    fn guarded_volume_stages_ownership_before_writing_and_skips_external_changes() {
        let volume = Cell::new(VolumeValue::Scalar(0.4));
        let value = VolumeValue::Scalar(0.8);
        let durable = RefCell::new(RecoveryState::default());
        let mut guard = guard();
        guard
            .set_volume_with(
                value,
                |_| Ok(volume.get()),
                |requested| {
                    let saved = durable.borrow();
                    assert_eq!(saved.volume_id, "speaker");
                    assert_eq!(saved.volume_write.unwrap().requested, requested);
                    volume.set(requested);
                    Ok(())
                },
                |state, _| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                },
            )
            .unwrap();

        guard
            .set_volume_with(
                value,
                |_| Ok(volume.get()),
                |_| panic!("Redundant audio setter"),
                |_, _| panic!("Redundant durability write"),
            )
            .unwrap();

        volume.set(VolumeValue::Scalar(0.7));
        assert!(guard
            .set_volume_with(
                VolumeValue::Scalar(0.5),
                |_| Ok(volume.get()),
                |_| panic!("External change"),
                |state, _| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                }
            )
            .is_err());
        assert!(durable.borrow().volume_id.is_empty());
    }

    #[test]
    fn previous_confirmed_volume_survives_an_unfinished_next_write() {
        let volume = Cell::new(VolumeValue::Scalar(0.4));
        let mut guard = guard();
        let initial = VolumeValue::Scalar(0.8);
        guard
            .set_volume_with(
                initial,
                |_| Ok(volume.get()),
                |value| {
                    volume.set(value);
                    Ok(())
                },
                |_, _| Ok(()),
            )
            .unwrap();
        let next = VolumeValue::Scalar(0.9);
        assert!(guard
            .set_volume_with(
                next,
                |_| Ok(volume.get()),
                |_| anyhow::bail!("Setter failed"),
                |_, _| Ok(())
            )
            .is_err());
        let attempt = guard.state.volume_write.unwrap();
        assert_eq!(attempt.previous, Some(initial));
        assert_eq!(attempt.requested, next);
        assert_eq!(volume.get(), initial);
        let original = VolumeValue::Scalar(0.4);
        assert_eq!(
            checked_volume_restore(
                || Ok(volume.get().matches(original)),
                || Ok(volume.get().matches(attempt.requested)
                    || volume.get().matches(attempt.previous.unwrap())),
                || {
                    volume.set(original);
                    Ok(())
                },
            )
            .unwrap(),
            VolumeOutcome::Restored
        );
        volume.set(VolumeValue::Scalar(0.72));
        assert_eq!(
            checked_volume_restore(|| Ok(false), || Ok(false), || panic!("External adjustment"))
                .unwrap(),
            VolumeOutcome::ChangedExternally
        );
    }

    #[test]
    fn divergent_scalar_readback_is_not_claimed_for_recovery() {
        let original = VolumeValue::Scalar(0.4);
        let requested = VolumeValue::Scalar(0.63);
        let divergent = VolumeValue::Scalar(0.625);
        let volume = Cell::new(original);
        let durable = RefCell::new(RecoveryState::default());
        let mut guard = guard();
        let error = guard
            .set_volume_with(
                requested,
                |_| Ok(volume.get()),
                |_| {
                    volume.set(divergent);
                    Ok(())
                },
                |state, _| {
                    *durable.borrow_mut() = state.clone();
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(error.to_string().contains("did not confirm"));
        assert_eq!(guard.last_volume, None);

        let mut pending = durable.into_inner();
        let attempt = pending.volume_write.unwrap();
        assert_eq!(attempt.requested, requested);
        assert_eq!(attempt.previous, None);
        assert_eq!(pending.volume_id, "speaker");
        pending
            .restore_with(
                RouteContext::default(),
                |_| {
                    checked_volume_restore(
                        || Ok(volume.get().matches(original)),
                        || Ok(volume.get().matches(attempt.requested)),
                        || panic!("Divergent readback does not prove ownership"),
                    )
                },
                |_| panic!("No playback roles were changed"),
                |_, _| panic!("No playback roles were changed"),
                |_| panic!("No playback roles were changed"),
                |_| panic!("The endpoint is still active"),
                |_| Ok(()),
            )
            .unwrap();
        assert_eq!(volume.get(), divergent);
        assert!(pending.volume_id.is_empty());
    }

    #[test]
    fn successful_volume_write_releases_previous_value_ownership() {
        let volume = Cell::new(VolumeValue::Scalar(0.4));
        let mut guard = guard();
        let durable = RefCell::new(RecoveryState::default());
        for requested in [VolumeValue::Scalar(0.75), VolumeValue::Scalar(0.9)] {
            guard
                .set_volume_with(
                    requested,
                    |_| Ok(volume.get()),
                    |value| {
                        volume.set(value);
                        Ok(())
                    },
                    |state, _| {
                        *durable.borrow_mut() = state.clone();
                        Ok(())
                    },
                )
                .unwrap();
        }
        let attempt = durable.borrow().volume_write.unwrap();
        assert_eq!(attempt.previous, None);
        volume.set(VolumeValue::Scalar(0.75));
        assert_eq!(
            checked_volume_restore(
                || Ok(false),
                || Ok(volume.get().matches(attempt.requested)),
                || panic!("Prior volume was independently restored by the user")
            )
            .unwrap(),
            VolumeOutcome::ChangedExternally
        );
    }

    #[test]
    fn old_and_new_formats_validate_before_any_audio_mutation() {
        let old = r#"{"volume_id":"speaker","original_scalar":0.5,"source_id":"cable","original_defaults":["console","multimedia","communications"]}"#;
        let mut legacy: RecoveryState = serde_json::from_str(old).unwrap();
        legacy.validate().unwrap();
        legacy.normalize();
        assert_eq!(legacy.pending_roles(), [0, 1, 2]);
        let invalid_legacy = old.replace(
            r#""console","multimedia","communications""#,
            r#""console","""#,
        );
        assert!(serde_json::from_str::<RecoveryState>(&invalid_legacy)
            .unwrap()
            .validate()
            .is_err());

        let mut state = RecoveryState {
            schema_version: Some(1),
            routes: vec![route(1, "speaker", "cable"), route(1, "headset", "cable")],
            ..Default::default()
        };
        assert!(state
            .restore_with(
                RouteContext::default(),
                |_| panic!("Validate routes first"),
                |_| panic!("Validate routes first"),
                |_, _| panic!("Validate routes first"),
                |_| panic!("Validate routes first"),
                |_| panic!("Validate routes first"),
                |_| panic!("Do not rewrite malformed data"),
            )
            .is_err());
        state.routes.pop();
        state.schema_version = Some(99);
        assert!(state.validate().is_err());
        let unknown_schema =
            old.strip_suffix('}').unwrap().to_owned() + ",\"schema_version\":null}";
        assert!(serde_json::from_str::<RecoveryState>(&unknown_schema).is_err());
    }

    #[test]
    fn accepts_104_marker_with_explicit_route_and_legacy_mirrors() {
        // Field layout emitted by the 1.0.4 compatibility writer, with
        // synthetic IDs. That writer pads untouched roles with the destination.
        let bytes = br#"{
  "volume_id": "speaker",
  "original_scalar": 0.56,
  "source_id": "cable",
  "original_defaults": ["cable", "speaker", "cable"],
  "routes": [{"role": 1, "original_id": "speaker", "expected_id": "cable"}]
}"#;
        let directory = std::env::temp_dir().join(format!(
            "maxi-104-recovery-marker-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        fs::create_dir_all(&directory).unwrap();
        let marker = directory.join("recovery.json");
        fs::write(&marker, bytes).unwrap();
        let result = validated_recovery_state(&directory);
        assert_eq!(fs::read(&marker).unwrap(), bytes.as_slice());
        fs::remove_file(&marker).unwrap();
        fs::remove_dir(&directory).unwrap();

        let state = result.unwrap().unwrap();
        assert_eq!(state.routes, [route(1, "speaker", "cable")]);
        assert_eq!(state.pending_roles(), [1]);
        assert_eq!(
            (state.volume_id.as_str(), state.original_scalar),
            ("speaker", 0.56)
        );
        assert!(state.volume_write.is_none());
        assert!(state.schema_version.is_none());
    }

    #[test]
    fn marker_preserves_legacy_reader_fields_and_known_route_ownership() {
        #[derive(Deserialize)]
        struct ReleasedRecovery {
            volume_id: String,
            original_scalar: f32,
            source_id: String,
            original_defaults: Vec<String>,
            routes: Vec<RouteRestore>,
        }
        let state = RecoveryState {
            volume_id: "speaker".into(),
            original_scalar: 0.4,
            schema_version: Some(1),
            volume_write: Some(VolumeWrite {
                previous: None,
                requested: VolumeValue::Scalar(1.0),
            }),
            routes: vec![route(1, "speaker", "cable")],
            ..Default::default()
        };
        let bytes = serde_json::to_vec(&state.compatibility_marker().unwrap()).unwrap();
        let old: ReleasedRecovery = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            (old.volume_id.as_str(), old.original_scalar),
            ("speaker", 0.4)
        );
        assert_eq!(old.source_id, "cable");
        assert_eq!(old.original_defaults, ["cable", "speaker", "cable"]);
        assert_eq!(old.routes, state.routes);
        let mut new: RecoveryState = serde_json::from_slice(&bytes).unwrap();
        new.validate().unwrap();
        new.normalize();
        assert_eq!(new.pending_roles(), [1]);
        assert_eq!(new.volume_write, state.volume_write);
    }
}
