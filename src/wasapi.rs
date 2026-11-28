//! WASAPI plumbing: endpoint enumeration, a shared-mode render stream and a
//! loopback capture stream, both reporting their own device-frame position and
//! QPC timestamp so the two can be compared across devices.
//!
//! Only what the probe needs is wrapped here; it is deliberately independent of
//! any mixer application.
use std::time::{Duration, Instant};

use windows::core::{GUID, PROPVARIANT};
use windows::core::Interface;
use windows::Win32::Media::Audio::{
    eCapture, eRender, EDataFlow, IAudioCaptureClient, IAudioClient, IAudioClient3, IAudioClock,
    IAudioRenderClient, IMMDevice, IMMDeviceCollection, IMMDeviceEnumerator, MMDeviceEnumerator,
    AUDCLNT_SHAREMODE_EXCLUSIVE, AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};
use windows::Win32::UI::Shell::PropertiesSystem::PROPERTYKEY;

/// 100-nanosecond units, the unit WASAPI uses for QPC.
pub const UNITS_PER_SECOND: u64 = 10_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SampleKind {
    F32,
    I32,
    I16,
}

pub struct DeviceInfo {
    pub device: IMMDevice,
    pub name: String,
    pub id: String,
}

impl DeviceInfo {
    pub fn matches(&self, needle: &str) -> bool {
        let needle = needle.to_ascii_lowercase();
        self.name.to_ascii_lowercase().contains(&needle)
            || self.id.to_ascii_lowercase().contains(&needle)
    }
}

/// Turn a WASAPI failure into something actionable. The numeric HRESULTs are
/// unhelpful, and three of them are common enough to name here.
pub fn explain(context: &str, err: windows::core::Error) -> String {
    let code = err.code().0 as u32;
    let hint = match code {
        0x8889_0003 => " (wrong endpoint type: --record must be a render device)",
        0x8889_0004 => " (the device was removed or its format changed - retry)",
        0x8889_0008 => " (unsupported format - the device's mix format changed)",
        0x8889_000a => {
            " (device in use: another app holds it exclusively. Point the mixer's output at a virtual cable and record that cable's loopback, or switch the device to shared mode)"
        }
        _ => "",
    };
    format!("{context}: {err}{hint}")
}

pub fn init_com() -> Result<(), String> {
    unsafe {
        CoInitializeEx(None, COINIT_MULTITHREADED)
            .ok()
            .map_err(|e| format!("CoInitializeEx: {e}"))
    }
}

fn enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe {
        CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| format!("device enumerator: {e}"))
    }
}

pub fn list_render_devices() -> Result<Vec<DeviceInfo>, String> {
    list_devices(eRender, "render")
}

pub fn list_capture_devices() -> Result<Vec<DeviceInfo>, String> {
    list_devices(eCapture, "capture")
}

fn list_devices(flow: EDataFlow, label: &str) -> Result<Vec<DeviceInfo>, String> {
    let enumerator = enumerator()?;
    let collection: IMMDeviceCollection = unsafe {
        enumerator
            .EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE)
            .map_err(|e| format!("enumerate {label} devices: {e}"))?
    };
    let count = unsafe { collection.GetCount().map_err(|e| e.to_string())? };
    let mut out = Vec::new();
    for index in 0..count {
        let device = unsafe { collection.Item(index).map_err(|e| e.to_string())? };
        let name = unsafe { friendly_name(&device) }.unwrap_or_else(|| format!("(unnamed device {index})"));
        let id = unsafe {
            device
                .GetId()
                .map(|id| id.to_string().unwrap_or_default())
                .unwrap_or_default()
        };
        out.push(DeviceInfo { device, name, id });
    }
    Ok(out)
}

unsafe fn friendly_name(device: &IMMDevice) -> Option<String> {
    const FRIENDLY_NAME: PROPERTYKEY = PROPERTYKEY {
        fmtid: GUID::from_u128(0xa45c254e_df1c_4efd_8020_67d146a850e0),
        pid: 14,
    };
    let store = device.OpenPropertyStore(STGM_READ).ok()?;
    let mut value: PROPVARIANT = store.GetValue(&FRIENDLY_NAME).ok()?;
    let name = value.to_string();
    let _ = PropVariantClear(&mut value);
    Some(name)
}

/// Shared-mode engine periods for an endpoint, in frames.
///
/// This is the buffering the Windows audio engine itself imposes before the
/// driver sees audio (render) or after it produces it (capture). A device that
/// advertises 1.33 ms periods runs its shared-mode stream eight times as often
/// as one that advertises 10 ms, which is worth tens of milliseconds end to
/// end. `IAudioClient3` reports the range on Windows 10 1703+; older systems
/// only expose the device period in 100 ns units.
#[derive(Clone, Copy, Default)]
pub struct Periods {
    pub rate: u32,
    pub default_frames: u32,
    pub fundamental_frames: u32,
    pub min_frames: u32,
    pub max_frames: u32,
    pub device_default_hns: i64,
    pub device_min_hns: i64,
    pub via_client3: bool,
}

impl Periods {
    pub fn describe(&self) -> String {
        let ms = |frames: u32| frames as f64 / self.rate.max(1) as f64 * 1000.0;
        if self.via_client3 {
            format!(
                "default {:.2} ms ({} fr), min {:.2} ms ({} fr), fundamental {} fr, max {:.2} ms ({} fr)",
                ms(self.default_frames),
                self.default_frames,
                ms(self.min_frames),
                self.min_frames,
                self.fundamental_frames,
                ms(self.max_frames),
                self.max_frames
            )
        } else {
            format!(
                "no IAudioClient3; device period default {:.2} ms, min {:.2} ms",
                self.device_default_hns as f64 / 10_000.0,
                self.device_min_hns as f64 / 10_000.0
            )
        }
    }
}

pub fn engine_periods(device: &IMMDevice) -> Result<Periods, String> {
    unsafe {
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| explain("activate endpoint for periods", e))?;
        let raw = client
            .GetMixFormat()
            .map_err(|e| format!("mix format: {e}"))?;
        let mix = read_format(raw)?;
        let mut out = Periods {
            rate: mix.format.rate,
            ..Periods::default()
        };
        let mut device_default = 0i64;
        let mut device_min = 0i64;
        if client
            .GetDevicePeriod(Some(&mut device_default), Some(&mut device_min))
            .is_ok()
        {
            out.device_default_hns = device_default;
            out.device_min_hns = device_min;
        }
        if let Ok(client3) = client.cast::<IAudioClient3>() {
            let (mut default, mut fundamental, mut min, mut max) = (0u32, 0u32, 0u32, 0u32);
            if client3
                .GetSharedModeEnginePeriod(
                    mix.as_ptr(),
                    &mut default,
                    &mut fundamental,
                    &mut min,
                    &mut max,
                )
                .is_ok()
            {
                out.via_client3 = true;
                out.default_frames = default;
                out.fundamental_frames = fundamental;
                out.min_frames = min;
                out.max_frames = max;
            }
        }
        Ok(out)
    }
}

/// One attempt at initialising a capture client, so a compatibility problem in
/// another app can be reproduced without guessing: which init modes does this
/// endpoint accept?
/// Mix format plus which PCM/float formats this endpoint accepts in shared mode.
///
/// A client that offers only one format (16-bit PCM, 44.1 kHz, ...) fails
/// silently when the device refuses it, which is another way a device can "not
/// work" in a DAW even though it enumerates and opens fine elsewhere.
pub fn format_report(device: &IMMDevice) -> Result<Vec<(String, String)>, String> {
    unsafe {
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| explain("activate", e))?;
        let mut out: Vec<(String, String)> = Vec::new();
        let raw = client
            .GetMixFormat()
            .map_err(|e| format!("mix format: {e}"))?;
        let mix = read_format(raw)?;
        out.push((
            "mix format".to_string(),
            format!(
                "{} Hz, {} ch, {:?}",
                mix.format.rate, mix.format.channels, mix.format.kind
            ),
        ));
        if let Ok(id) = device.GetId() {
            out.push(("endpoint id".to_string(), id.to_string().unwrap_or_default()));
        }
        for (tag, bits, label) in [
            (1u16, 16u16, "PCM 16-bit"),
            (1, 24, "PCM 24-bit"),
            (1, 32, "PCM 32-bit"),
            (3, 32, "float 32-bit"),
        ] {
            for rate in [48_000u32, 44_100] {
                let fmt = WAVEFORMATEX {
                    wFormatTag: tag,
                    nChannels: 2,
                    nSamplesPerSec: rate,
                    nAvgBytesPerSec: rate * 2 * (bits as u32 / 8),
                    nBlockAlign: 2 * bits / 8,
                    wBitsPerSample: bits,
                    cbSize: 0,
                };
                let mut closest: *mut WAVEFORMATEX = std::ptr::null_mut();
                let hr = client.IsFormatSupported(
                    AUDCLNT_SHAREMODE_SHARED,
                    &fmt,
                    Some(&mut closest),
                );
                if !closest.is_null() {
                    CoTaskMemFree(Some(closest as *const _));
                }
                out.push((
                    format!("{label} @ {rate} Hz"),
                    if hr.is_ok() {
                        "OK".to_string()
                    } else {
                        format!("0x{:08X}", hr.0 as u32)
                    },
                ));
            }
        }
        Ok(out)
    }
}

pub fn init_attempts(device: &IMMDevice) -> Result<Vec<(String, Result<(), String>)>, String> {
    unsafe {
        let mut out: Vec<(String, Result<(), String>)> = Vec::new();
        out.push((
            "shared, default period".to_string(),
            init_once(device, "shared", 0, None),
        ));
        for ms in [5i64, 2] {
            out.push((
                format!("shared, {ms} ms request"),
                init_once(device, "shared", ms * 10_000, None),
            ));
        }
        out.push((
            "exclusive, 10 ms".to_string(),
            init_once(device, "exclusive", 10 * 10_000, None),
        ));
        if let Ok(client) = device.Activate::<IAudioClient3>(CLSCTX_ALL, None) {
            if let Ok(raw) = client.GetMixFormat() {
                if let Ok(mix) = read_format(raw) {
                    let (mut d, mut f, mut lo, mut hi) = (0u32, 0u32, 0u32, 0u32);
                    if client
                        .GetSharedModeEnginePeriod(mix.as_ptr(), &mut d, &mut f, &mut lo, &mut hi)
                        .is_ok()
                    {
                        out.push((
                            format!(
                                "engine periods: default {d} fr, fundamental {f} fr, min {lo} fr, max {hi} fr"
                            ),
                            Ok(()),
                        ));
                    }
                }
            }
        }
        for frames in [128u32, 256, 480] {
            out.push((
                format!("shared-init, {frames} frames"),
                init_once(device, "shared", 0, Some(frames)),
            ));
        }
        Ok(out)
    }
}

unsafe fn init_once(
    device: &IMMDevice,
    kind: &str,
    duration: i64,
    period: Option<u32>,
) -> Result<(), String> {
    let client: IAudioClient = device
        .Activate(CLSCTX_ALL, None)
        .map_err(|e| explain("activate", e))?;
    let raw = client
        .GetMixFormat()
        .map_err(|e| format!("mix format: {e}"))?;
    let mix = read_format(raw)?;
    if let Some(frames) = period {
        let client3: IAudioClient3 = client
            .cast()
            .map_err(|e| format!("IAudioClient3: {e}"))?;
        client3
            .InitializeSharedAudioStream(0, frames, mix.as_ptr(), None)
            .map_err(|e| explain(&format!("shared-init {frames} fr"), e))?;
        return Ok(());
    }
    let mode = if kind == "exclusive" {
        AUDCLNT_SHAREMODE_EXCLUSIVE
    } else {
        AUDCLNT_SHAREMODE_SHARED
    };
    client
        .Initialize(mode, 0, duration, 0, mix.as_ptr(), None)
        .map_err(|e| explain(kind, e))?;
    Ok(())
}

pub fn find_device(devices: &[DeviceInfo], needle: &str) -> Result<usize, String> {
    // A plain number is the index printed by --list.
    if let Ok(index) = needle.trim().parse::<usize>() {
        if index < devices.len() {
            return Ok(index);
        }
        return Err(format!(
            "endpoint #{index} does not exist; --list shows 0..{}",
            devices.len().saturating_sub(1)
        ));
    }
    let hits: Vec<usize> = devices
        .iter()
        .enumerate()
        .filter(|(_, device)| device.matches(needle))
        .map(|(index, _)| index)
        .collect();
    match hits.len() {
        1 => Ok(hits[0]),
        0 => Err(format!("no endpoint matches \"{needle}\" (try --list)")),
        _ => {
            let mut names = String::new();
            for &index in &hits {
                names.push_str(&format!("\n  {:>2}  {}", index, devices[index].name));
            }
            Err(format!(
                "\"{needle}\" matches {} endpoints. Use a longer name, or the number from --list:{names}",
                hits.len()
            ))
        }
    }
}

/// The mix format, copied out of COM memory so the pointer handed to COM can be
/// freed immediately - but the copy has to outlive `Initialize`, which reads it.
pub struct Format {
    pub rate: u32,
    pub channels: u16,
    pub kind: SampleKind,
}

pub struct MixFormat {
    pub format: Format,
    bytes: Vec<u8>,
}

impl MixFormat {
    fn as_ptr(&self) -> *const WAVEFORMATEX {
        self.bytes.as_ptr() as *const WAVEFORMATEX
    }
}

unsafe fn read_format(raw: *mut WAVEFORMATEX) -> Result<MixFormat, String> {
    if raw.is_null() {
        return Err("device returned no mix format".to_string());
    }
    let base = &*raw;
    // 18 bytes of WAVEFORMATEX plus whatever cbSize says follows it.
    let total = 18 + base.cbSize as usize;
    let bytes = std::slice::from_raw_parts(raw as *const u8, total).to_vec();
    let mut kind = if base.wBitsPerSample == 32 {
        SampleKind::F32
    } else if base.wBitsPerSample == 16 {
        SampleKind::I16
    } else {
        SampleKind::I32
    };
    // WAVEFORMATEXTENSIBLE names the real sample type in SubFormat.
    if base.cbSize >= 22 {
        let ext = raw as *const windows::Win32::Media::Audio::WAVEFORMATEXTENSIBLE;
        let sub = (*ext).SubFormat;
        // Only the low 16 bits of the GUID's Data1 identify the subformat.
        kind = match sub.data1 {
            0x0000_0003 => SampleKind::F32, // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
            0x0000_0001 => SampleKind::I16, // KSDATAFORMAT_SUBTYPE_PCM
            _ => kind,
        };
    }
    let format = Format {
        rate: base.nSamplesPerSec,
        channels: base.nChannels,
        kind,
    };
    CoTaskMemFree(Some(raw as *const _));
    Ok(MixFormat { format, bytes })
}

pub struct RenderStream {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    pub format: Format,
    pub buffer_frames: u32,
    /// When `start()` was called: sample frame 0 is played from here.
    pub started: Option<Instant>,
    /// The clock's own tick rate (frames per second), which is not always the
    /// mix format's sample rate.
    pub clock_frequency: u64,
    /// (device frame position, QPC in 100 ns units)
    pub clock_samples: Vec<(u64, u64)>,
}

impl RenderStream {
    pub fn open(device: &IMMDevice) -> Result<Self, String> {
        unsafe {
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| explain("activate render endpoint", e))?;
            let raw = client
                .GetMixFormat()
                .map_err(|e| format!("render mix format: {e}"))?;
            let mix = read_format(raw)?;
            let format = Format {
                rate: mix.format.rate,
                channels: mix.format.channels,
                kind: mix.format.kind,
            };
            // 200 ms of buffer: plenty for a 2 ms pump loop, and shared mode
            // will clamp it to its engine period if it wants less.
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    0,
                    10 * 10_000,
                    0,
                    mix.as_ptr(),
                    None,
                )
                .map_err(|e| explain("initialise render stream", e))?;
            let buffer_frames = client
                .GetBufferSize()
                .map_err(|e| format!("render buffer size: {e}"))?;
            let render: IAudioRenderClient = client
                .GetService()
                .map_err(|e| format!("render client: {e}"))?;
            let clock: IAudioClock = client.GetService().map_err(|e| format!("audio clock: {e}"))?;
            let clock_frequency = clock
                .GetFrequency()
                .map_err(|e| format!("clock frequency: {e}"))?;
            Ok(Self {
                client,
                render,
                clock,
                format,
                buffer_frames,
                clock_frequency: clock_frequency.max(1),
                clock_samples: Vec::new(),
                started: None,
            })
        }
    }

    /// Start playback and remember when frame 0 began, which is the reference
    /// for every chirp's play time.
    pub fn start(&mut self) -> Result<(), String> {
        unsafe {
            self.client
                .Start()
                .map_err(|e| format!("start render: {e}"))?;
        }
        self.started = Some(Instant::now());
        Ok(())
    }

    /// Wall-clock time at which sample frame `frame` is played.
    pub fn instant_of_frame(&self, frame: u64) -> Option<Instant> {
        let started = self.started?;
        Some(started + Duration::from_secs_f64(frame as f64 / self.format.rate.max(1) as f64))
    }

    pub fn stop(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }

    /// Frames the engine can take right now without blocking.
    pub fn writable(&self) -> Result<u32, String> {
        unsafe {
            let padding = self
                .client
                .GetCurrentPadding()
                .map_err(|e| format!("padding: {e}"))?;
            Ok(self.buffer_frames.saturating_sub(padding))
        }
    }

    /// Write `frames` of mono material, duplicated across the device channels.
    pub fn write_mono(&self, samples: &[f32]) -> Result<(), String> {
        let frames = samples.len();
        if frames == 0 {
            return Ok(());
        }
        unsafe {
            let data = self
                .render
                .GetBuffer(frames as u32)
                .map_err(|e| format!("render buffer: {e}"))?;
            write_interleaved(data, samples, &self.format);
            self.render
                .ReleaseBuffer(frames as u32, 0)
                .map_err(|e| format!("release render buffer: {e}"))?;
        }
        Ok(())
    }

    /// Sample the device clock: (frames played, QPC when that position was
    /// current). The mapping is linear, so a chirp's play time is extrapolated
    /// from the nearest sample.
    pub fn sample_clock(&mut self) -> Result<(), String> {
        unsafe {
            let mut position = 0u64;
            let mut qpc = 0u64;
            self.clock
                .GetPosition(&mut position, Some(&mut qpc))
                .map_err(|e| format!("clock position: {e}"))?;
            self.clock_samples.push((position, qpc));
        }
        Ok(())
    }

    /// QPC (100 ns units) at which device sample frame `frame` is played.
    ///
    /// `IAudioClock::GetPosition` counts *clock ticks*, whose rate is
    /// `clock_frequency` (typically 8x the sample rate), so the requested frame
    /// is converted into that domain before extrapolating.
    pub fn qpc_of_frame(&self, frame: u64) -> Option<u64> {
        let rate = self.format.rate.max(1) as f64;
        let frequency = self.clock_frequency.max(1) as f64;
        let target = frame as f64 * frequency / rate;
        let (position, qpc) = self.clock_samples.iter().min_by(|(a, _), (b, _)| {
            (*a as f64 - target)
                .abs()
                .partial_cmp(&(*b as f64 - target).abs())
                .unwrap_or(std::cmp::Ordering::Equal)
        })?;
        let delta_units = (target - *position as f64) / frequency * UNITS_PER_SECOND as f64;
        Some((*qpc as f64 + delta_units).max(0.0) as u64)
    }
}

pub struct CaptureStream {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    pub format: Format,
    /// Mono material in capture order.
    pub samples: Vec<f32>,
    /// Where each packet went in `samples`, and when it arrived.
    pub packets: Vec<Packet>,
}

#[derive(Debug)]
pub struct Packet {
    pub start: usize,
    pub frames: usize,
    pub at: Instant,
    /// QPC (100 ns) of this packet's first frame, straight from WASAPI.
    pub qpc: u64,
}

impl CaptureStream {
    pub fn open(device: &IMMDevice, loopback: bool) -> Result<Self, String> {
        unsafe {
            let client: IAudioClient = device
                .Activate(CLSCTX_ALL, None)
                .map_err(|e| explain(if loopback { "activate loopback endpoint" } else { "activate capture endpoint" }, e))?;
            let raw = client
                .GetMixFormat()
                .map_err(|e| format!("capture mix format: {e}"))?;
            let mix = read_format(raw)?;
            let format = Format {
                rate: mix.format.rate,
                channels: mix.format.channels,
                kind: mix.format.kind,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    if loopback {
                        AUDCLNT_STREAMFLAGS_LOOPBACK
                    } else {
                        0
                    },
                    20 * 10_000,
                    0,
                    mix.as_ptr(),
                    None,
                )
                .map_err(|e| explain(if loopback { "initialise loopback stream" } else { "initialise capture stream" }, e))?;
            let capture: IAudioCaptureClient = client
                .GetService()
                .map_err(|e| format!("capture client: {e}"))?;
            Ok(Self {
                client,
                capture,
                format,
                samples: Vec::new(),
                packets: Vec::new(),
            })
        }
    }

    pub fn start(&self) -> Result<(), String> {
        unsafe { self.client.Start().map_err(|e| format!("start capture: {e}")) }
    }

    pub fn stop(&self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }

    /// Drain everything the endpoint has ready.
    pub fn pump(&mut self) -> Result<(), String> {
        loop {
            let available = unsafe {
                self.capture
                    .GetNextPacketSize()
                    .map_err(|e| format!("packet size: {e}"))?
            };
            if available == 0 {
                return Ok(());
            }
            let mut data: *mut u8 = std::ptr::null_mut();
            let mut frames = 0u32;
            let mut flags = 0u32;
            let mut position = 0u64;
            let mut qpc = 0u64;
            unsafe {
                self.capture
                    .GetBuffer(&mut data, &mut frames, &mut flags, Some(&mut position), Some(&mut qpc))
                    .map_err(|e| format!("capture buffer: {e}"))?;
            }
            let start = self.samples.len();
            let silent = flags & 0x2 != 0; // AUDCLNT_BUFFERFLAGS_SILENT
            if silent || data.is_null() {
                self.samples.resize(start + frames as usize, 0.0);
            } else {
                unsafe {
                    read_interleaved(data, frames as usize, &self.format, &mut self.samples);
                }
            }
            self.packets.push(Packet {
                start,
                frames: frames as usize,
                at: Instant::now(),
                qpc,
            });
            unsafe {
                self.capture
                    .ReleaseBuffer(frames)
                    .map_err(|e| format!("release capture buffer: {e}"))?;
            }
        }
    }

    /// QPC (100 ns units) of capture sample `index`.
    ///
    /// WASAPI stamps every packet with the QPC of its first frame, so this is
    /// the audio's own timeline rather than when our pump loop happened to read
    /// it - the difference is the 1-2 ms jitter the arrival time used to add.
    pub fn qpc_of_index(&self, index: usize) -> Option<u64> {
        let rate = self.format.rate.max(1) as f64;
        let packet = self
            .packets
            .iter()
            .rev()
            .find(|packet| packet.start <= index && index < packet.start + packet.frames)?;
        let offset = (index - packet.start) as f64;
        Some((packet.qpc as f64 + offset / rate * UNITS_PER_SECOND as f64) as u64)
    }

    /// Wall-clock time at which capture sample `index` was rendered by the
    /// endpoint. The packet's arrival is the end of that packet, so the answer
    /// backs off by however many samples follow `index` inside it.
    pub fn instant_of_index(&self, index: usize) -> Option<Instant> {
        let rate = self.format.rate.max(1) as f64;
        let packet = self
            .packets
            .iter()
            .rev()
            .find(|packet| packet.start <= index && index < packet.start + packet.frames)?;
        let tail = (packet.start + packet.frames - index) as f64;
        Some(packet.at - Duration::from_secs_f64(tail / rate))
    }
}

unsafe fn write_interleaved(data: *mut u8, samples: &[f32], format: &Format) {
    let channels = format.channels.max(1) as usize;
    match format.kind {
        SampleKind::F32 => {
            let out = std::slice::from_raw_parts_mut(data as *mut f32, samples.len() * channels);
            for (frame, sample) in samples.iter().enumerate() {
                for channel in 0..channels {
                    out[frame * channels + channel] = *sample;
                }
            }
        }
        SampleKind::I32 => {
            let out = std::slice::from_raw_parts_mut(data as *mut i32, samples.len() * channels);
            for (frame, sample) in samples.iter().enumerate() {
                let value = (sample.clamp(-1.0, 1.0) * 2_147_483_647.0) as i32;
                for channel in 0..channels {
                    out[frame * channels + channel] = value;
                }
            }
        }
        SampleKind::I16 => {
            let out = std::slice::from_raw_parts_mut(data as *mut i16, samples.len() * channels);
            for (frame, sample) in samples.iter().enumerate() {
                let value = (sample.clamp(-1.0, 1.0) * 32_767.0) as i16;
                for channel in 0..channels {
                    out[frame * channels + channel] = value;
                }
            }
        }
    }
}

unsafe fn read_interleaved(data: *mut u8, frames: usize, format: &Format, out: &mut Vec<f32>) {
    let channels = format.channels.max(1) as usize;
    let wanted = frames * channels;
    match format.kind {
        SampleKind::F32 => {
            let input = std::slice::from_raw_parts(data as *const f32, wanted);
            push_mono(input, channels, frames, out, |v| v);
        }
        SampleKind::I32 => {
            let input = std::slice::from_raw_parts(data as *const i32, wanted);
            push_mono(input, channels, frames, out, |v| {
                v as f32 / 2_147_483_648.0
            });
        }
        SampleKind::I16 => {
            let input = std::slice::from_raw_parts(data as *const i16, wanted);
            push_mono(input, channels, frames, out, |v| v as f32 / 32_768.0);
        }
    }
}

fn push_mono<T: Copy>(
    input: &[T],
    channels: usize,
    frames: usize,
    out: &mut Vec<f32>,
    convert: impl Fn(T) -> f32,
) {
    out.reserve(frames);
    for frame in 0..frames {
        let mut sum = 0.0f32;
        for channel in 0..channels {
            sum += convert(input[frame * channels + channel]);
        }
        out.push(sum / channels as f32);
    }
}
