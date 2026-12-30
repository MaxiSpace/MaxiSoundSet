use crate::{audio_routing, background::CablePresence, core_audio::DeviceInfo, settings::Settings};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputIssue {
    SelectedUnavailable,
    CableDefault,
    VirtualDefault,
    DefaultUnavailable,
}

impl OutputIssue {
    pub fn text(self, english: bool) -> &'static str {
        match (self, english) {
            (Self::SelectedUnavailable, true) => "Selected output unavailable. Reconnect it or choose another output.",
            (Self::SelectedUnavailable, false) => "خروجی انتخابی در دسترس نیست. آن را دوباره وصل کن یا خروجی دیگری انتخاب کن.",
            (Self::CableDefault, true) => "Windows defaults to VB-CABLE. Choose a playback device.",
            (Self::CableDefault, false) => "خروجی پیش‌فرض ویندوز روی VB-CABLE است. یک دستگاه پخش انتخاب کن.",
            (Self::VirtualDefault, true) => "The Windows default output is virtual. Choose a playback device.",
            (Self::VirtualDefault, false) => "خروجی پیش‌فرض ویندوز مجازی است. یک دستگاه پخش انتخاب کن.",
            (Self::DefaultUnavailable, true) => "The Windows default output is unavailable. Choose a playback device.",
            (Self::DefaultUnavailable, false) => "خروجی پیش‌فرض ویندوز در دسترس نیست. یک دستگاه پخش انتخاب کن.",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InputIssue {
    SelectVirtualInput,
    SelectedUnavailable,
    SelectCableInput,
    CableInactive,
    CableAbsent,
}

impl InputIssue {
    pub fn text(self, english: bool) -> &'static str {
        match (self, english) {
            (Self::SelectVirtualInput, true) => "Choose a virtual input.",
            (Self::SelectVirtualInput, false) => "یک ورودی مجازی انتخاب کن.",
            (Self::SelectedUnavailable, true) => "Selected input unavailable. Reconnect or enable it, or choose another input.",
            (Self::SelectedUnavailable, false) => "ورودی انتخابی در دسترس نیست. آن را وصل یا فعال کن، یا ورودی دیگری انتخاب کن.",
            (Self::SelectCableInput, true) => "Choose a VB-CABLE input.",
            (Self::SelectCableInput, false) => "ورودی VB-CABLE را انتخاب کن.",
            (Self::CableInactive, true) => "Enable the VB-CABLE input in Windows Sound settings.",
            (Self::CableInactive, false) => "ورودی VB-CABLE را در تنظیمات صدای ویندوز فعال کن.",
            (Self::CableAbsent, true) => "Install VB-CABLE from Components.",
            (Self::CableAbsent, false) => "از بخش افزونه‌ها، VB-CABLE را نصب کن.",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Issues {
    pub output: Option<OutputIssue>,
    pub input: Option<InputIssue>,
}

impl Issues {
    pub fn messages(self, english: bool) -> [&'static str; 2] {
        [self.output.map_or("", |issue| issue.text(english)), self.input.map_or("", |issue| issue.text(english))]
    }
}

pub fn evaluate(config: &Settings, devices: &[DeviceInfo], cable: CablePresence) -> Issues {
    let current = devices.iter().find(|device| device.system_default);
    let output = audio_routing::resolve_output(config, devices, current.map(|device| device.id.as_str()))
        .err().map(|_| {
            if !config.output_id.is_empty() {
                OutputIssue::SelectedUnavailable
            } else if let Some(device) = current.filter(|device| device.virtual_input) {
                if device.vb_cable { OutputIssue::CableDefault } else { OutputIssue::VirtualDefault }
            } else {
                OutputIssue::DefaultUnavailable
            }
        });
    let input = if config.mode == 1 && audio_routing::resolve_source(config, devices).is_err() {
        let selection_missing = !config.source_id.is_empty()
            && !devices.iter().any(|device| device.virtual_input && device.id == config.source_id);
        Some(if config.auto_route && cable == CablePresence::Absent {
            InputIssue::CableAbsent
        } else if selection_missing {
            InputIssue::SelectedUnavailable
        } else if config.auto_route && cable == CablePresence::Inactive {
            InputIssue::CableInactive
        } else if config.auto_route {
            InputIssue::SelectCableInput
        } else {
            InputIssue::SelectVirtualInput
        })
    } else {
        None
    };
    Issues { output, input }
}
