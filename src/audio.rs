//! Speaker volume for the bar's `volume` widget and the volume panel,
//! through Core Audio's `IAudioEndpointVolume` on the default output device.
//!
//! The calls are in-process and cheap, so they run on the main thread (which
//! has COM initialised). Looking up the default device is not that cheap, so
//! it is done only when Windows reports that the devices changed
//! ([`DeviceEvents`]), after any failure, and once in a while to be safe.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::Endpoints::IAudioEndpointVolume;
use windows::Win32::Media::Audio::{
    eConsole, eRender, EDataFlow, ERole, IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
    MMDeviceEnumerator, DEVICE_STATE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL, STGM_READ};
use windows_core::implement;

/// How long a looked-up default device is trusted...
const DEVICE_TTL: Duration = Duration::from_secs(60);
/// ...and without one, or without word from Windows about changes.
const RETRY_TTL: Duration = Duration::from_secs(3);
/// `PKEY_Device_FriendlyName`.
const FRIENDLY_NAME: PROPERTYKEY =
    PROPERTYKEY { fmtid: windows::core::GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0), pid: 14 };

#[derive(Clone, Debug, PartialEq)]
pub struct Volume {
    /// 0.0 - 1.0.
    pub level: f32,
    pub muted: bool,
    /// The output device, e.g. "Speakers (Realtek(R) Audio)".
    pub device: String,
}

struct Endpoint {
    volume: IAudioEndpointVolume,
    device: String,
}

/// The default output device, as last looked up.
struct Lookup {
    endpoint: Option<Endpoint>,
    at: Instant,
}

/// The connection to Core Audio, kept open for its notifications.
struct Audio {
    enumerator: IMMDeviceEnumerator,
    /// Registered while it is `Some`.
    events: Option<IMMNotificationClient>,
}

thread_local! {
    static AUDIO: RefCell<Option<Audio>> = const { RefCell::new(None) };
    static LOOKUP: RefCell<Option<Lookup>> = const { RefCell::new(None) };
}

/// The audio devices changed since the last lookup.
static CHANGED: AtomicBool = AtomicBool::new(false);

/// Called by Windows on its own threads: only takes a note.
#[implement(IMMNotificationClient)]
struct DeviceEvents;

impl IMMNotificationClient_Impl for DeviceEvents_Impl {
    fn OnDeviceStateChanged(&self, _: &PCWSTR, _: DEVICE_STATE) -> windows_core::Result<()> {
        CHANGED.store(true, Ordering::Release);
        Ok(())
    }

    fn OnDeviceAdded(&self, _: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDeviceRemoved(&self, _: &PCWSTR) -> windows_core::Result<()> {
        Ok(())
    }

    fn OnDefaultDeviceChanged(&self, _: EDataFlow, _: ERole, _: &PCWSTR) -> windows_core::Result<()> {
        CHANGED.store(true, Ordering::Release);
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _: &PCWSTR, _: &PROPERTYKEY) -> windows_core::Result<()> {
        Ok(())
    }
}

impl Audio {
    fn open() -> windows_core::Result<Audio> {
        unsafe {
            let enumerator: IMMDeviceEnumerator = CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let events: IMMNotificationClient = DeviceEvents.into();
            let registered = enumerator.RegisterEndpointNotificationCallback(&events);
            if let Err(e) = &registered {
                warn!("audio: Windows does not report device changes: {e}");
            }
            Ok(Audio { enumerator, events: registered.is_ok().then_some(events) })
        }
    }
}

/// Stops the notifications and releases the devices (see
/// [`crate::gfx::shutdown`]).
pub fn shutdown() {
    LOOKUP.with(|l| l.borrow_mut().take());
    if let Some(Audio { enumerator, events: Some(events) }) = AUDIO.with(|a| a.borrow_mut().take()) {
        let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&events) };
    }
}

fn look_up() -> Lookup {
    // Before looking, so that a change meanwhile is not missed.
    CHANGED.store(false, Ordering::Release);
    let endpoint = AUDIO.with(|audio| {
        let mut audio = audio.borrow_mut();
        if audio.is_none() {
            *audio = Audio::open().ok();
        }
        default_endpoint(&audio.as_ref()?.enumerator)
    });
    Lookup { endpoint, at: Instant::now() }
}

impl Lookup {
    fn is_stale(&self) -> bool {
        let reported = AUDIO.with(|a| a.borrow().as_ref().is_some_and(|a| a.events.is_some()));
        let ttl = if reported && self.endpoint.is_some() { DEVICE_TTL } else { RETRY_TTL };
        CHANGED.load(Ordering::Acquire) || self.at.elapsed() >= ttl
    }
}

fn default_endpoint(enumerator: &IMMDeviceEnumerator) -> Option<Endpoint> {
    unsafe {
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eConsole).ok()?;
        let volume: IAudioEndpointVolume = device.Activate(CLSCTX_ALL, None).ok()?;
        let name = device
            .OpenPropertyStore(STGM_READ)
            .and_then(|store| store.GetValue(&FRIENDLY_NAME))
            .and_then(|value| PropVariantToStringAlloc(&value))
            .map(|s: PWSTR| {
                let text = s.to_string().unwrap_or_default();
                CoTaskMemFree(Some(s.0 as _));
                text
            })
            .unwrap_or_default();
        Some(Endpoint { volume, device: name })
    }
}

/// Runs `f` with the default output device's volume control.
fn with_endpoint<R>(f: impl Fn(&Endpoint) -> windows::core::Result<R>) -> Option<R> {
    LOOKUP.with(|cell| {
        let mut cell = cell.borrow_mut();
        if cell.as_ref().is_none_or(Lookup::is_stale) {
            *cell = Some(look_up());
        }
        match f(cell.as_ref()?.endpoint.as_ref()?) {
            Ok(r) => Some(r),
            Err(_) => {
                // The device went away: look it up again and retry once.
                *cell = Some(look_up());
                f(cell.as_ref()?.endpoint.as_ref()?).ok()
            }
        }
    })
}

/// The default output device's volume, or `None` without one.
pub fn get() -> Option<Volume> {
    with_endpoint(|e| unsafe {
        Ok(Volume {
            level: e.volume.GetMasterVolumeLevelScalar()?,
            muted: e.volume.GetMute()?.as_bool(),
            device: e.device.clone(),
        })
    })
}

pub fn set_level(level: f32) {
    let level = level.clamp(0.0, 1.0);
    with_endpoint(|e| unsafe {
        e.volume.SetMasterVolumeLevelScalar(level, std::ptr::null())?;
        // Raising the volume unmutes, like Windows' own slider.
        if level > 0.0 {
            e.volume.SetMute(false, std::ptr::null())?;
        }
        Ok(())
    });
}

/// Changes the volume by `delta` (e.g. +0.02), rounding to whole percents.
pub fn change(delta: f32) {
    if let Some(v) = get() {
        set_level(((v.level + delta) * 100.0).round() / 100.0);
    }
}

pub fn toggle_mute() {
    with_endpoint(|e| unsafe {
        let muted = e.volume.GetMute()?.as_bool();
        e.volume.SetMute(!muted, std::ptr::null())
    });
}
