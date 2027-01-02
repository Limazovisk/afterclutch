// De github.com/veyzyn/bufferless (licença MIT, ver LICENCA-bufferless.txt). Alterado para o AfterClutch.
//! Audio pipeline: WASAPI system loopback, an optional microphone and
//! per-app loopback streams (Windows 10 2004 and later), mixed on the shared clock and encoded
//! to AAC-LC. Every WASAPI packet carries a QPC timestamp, which is what keeps
//! audio in sync with video.
//!
//! Track 1 is always the mix of system audio and mic, so clips sound right in
//! any player. With separate tracks on, system audio and mic each get their own
//! track too, followed by one track per configured app.

use crate::prelude::*;

use alloc::collections::VecDeque;
use alloc::sync::Arc;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, Ordering};

use crate::rt::{Mutex, OnceLock};

use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::Media::Audio::*;
use windows::Win32::Media::KernelStreaming::{SPEAKER_FRONT_LEFT, SPEAKER_FRONT_RIGHT, WAVE_FORMAT_EXTENSIBLE};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
use windows::Win32::System::Com::*;
use windows::Win32::System::Threading::CreateEventW;
use windows::core::{HSTRING, Interface, Result};

use crate::clock::{self, SECOND};
use crate::mostrar::Uso;
use crate::mux::{taxa_do_som, AUDIO_CHANNELS, AUDIO_RATE};
use crate::ring::{Packet, Ring};

const CH: usize = AUDIO_CHANNELS as usize;
const FRAME: usize = 1024; // AAC frame size in samples per channel
/// How far behind real time the mixer runs, so late device packets still make it in.
const MIX_DELAY: i64 = AUDIO_RATE as i64 / 10;
/// Timestamp discrepancy we tolerate before resyncing a source (10ms).
const RESYNC: i64 = AUDIO_RATE as i64 / 100;

/// An extra track with the audio of some apps, matched by exe name.
#[derive(Clone, PartialEq, Debug)]
pub struct AppTrack {
    pub name: String,
    /// Lowercase exe file names.
    pub exes: Vec<String>,
}

impl AppTrack {
    /// "Discord: discord.exe, other.exe", or just "discord.exe" (named after
    /// the exe). ".exe" is optional.
    pub fn parse(line: &str) -> Option<Self> {
        let (name, list) = line.split_once(':').unwrap_or(("", line));
        let exes: Vec<String> = list
            .split(',')
            .map(|e| e.trim().to_lowercase())
            .filter(|e| !e.is_empty())
            .map(|e| if e.ends_with(".exe") { e } else { e + ".exe" })
            .collect();
        let first = list.split(',').map(str::trim).find(|e| !e.is_empty())?;
        let name = match name.trim() {
            "" => crate::rt::path::file_stem(first).to_string(),
            n => n.to_string(),
        };
        Some(Self { name, exes })
    }
}

#[derive(Clone, PartialEq, Debug)]
pub struct AudioConfig {
    /// De quem é o som: dos clipes, da gravação ou da live.
    pub uso: Uso,
    pub system: bool,
    /// Output endpoint id, or empty for the default output.
    pub system_device: String,
    pub mic: bool,
    /// Endpoint id, or empty for the default microphone.
    pub mic_device: String,
    pub mic_volume: f32,
    /// Tecla e modificadores que abrem o microfone. Nenhuma: sempre aberto.
    pub mic_key: Option<(u32, u32)>,
    /// Outros microfones, como (endpoint, nome). Cada um tem a faixa dele.
    pub mics: Vec<(String, String)>,
    /// Give each source its own track after the mix.
    pub separate: bool,
    pub apps: Vec<AppTrack>,
    /// Jogos que ficam sem som.
    pub jogos_fora: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum TrackKind {
    Mix,
    System,
    Mic,
    OutroMic(usize),
    App(usize),
}

impl AudioConfig {
    fn tracks(&self) -> Vec<TrackKind> {
        let apps = if self.separate && app_capture_supported() { self.apps.len() } else { 0 };
        let mut tracks = Vec::new();
        if self.system || self.mic || !self.mics.is_empty() || apps > 0 {
            tracks.push(TrackKind::Mix);
        }
        if self.separate {
            if self.system {
                tracks.push(TrackKind::System);
            }
            if self.mic {
                tracks.push(TrackKind::Mic);
            }
            tracks.extend((0..self.mics.len()).map(TrackKind::OutroMic));
            tracks.extend((0..apps).map(TrackKind::App));
        }
        tracks
    }

    /// Track names, in the order they appear in clips. Empty = no audio.
    pub fn track_names(&self) -> Vec<String> {
        let tracks = self.tracks();
        tracks
            .iter()
            .map(|t| match t {
                TrackKind::Mix if tracks.len() == 1 => "Tudo".to_string(),
                TrackKind::Mix => "Tudo".to_string(),
                TrackKind::System => "PC inteiro".to_string(),
                TrackKind::Mic => "Microfone".to_string(),
                TrackKind::OutroMic(i) => self.mics[*i].1.clone(),
                TrackKind::App(i) => self.apps[*i].name.clone(),
            })
            .collect()
    }

    /// Whether a source is heard on a track. The mix has every
    /// chosen source; apps are left out only when the whole PC is already in.
    fn feeds(&self, track: TrackKind, source: Kind) -> bool {
        match (track, source) {
            (TrackKind::Mix, Kind::System | Kind::Mic | Kind::OutroMic(_)) => true,
            (TrackKind::Mix, Kind::App { .. }) => !self.system,
            (TrackKind::System, Kind::System) | (TrackKind::Mic, Kind::Mic) => true,
            (TrackKind::OutroMic(t), Kind::OutroMic(i)) => t == i,
            (TrackKind::App(t), Kind::App { track, .. }) => t == track,
            _ => false,
        }
    }
}

fn windows() -> u32 {
    static BUILD: OnceLock<u32> = OnceLock::new();
    *BUILD.get_or_init(crate::util::windows_build)
}

/// O som de um programa só. A Microsoft documenta a partir da compilação 20348, mas ele já existe no Windows 10 2004
/// (19041), e é desde ali que o OBS usa. Exigir a 20348 deixava todo clipe do Windows 10 sem o som do jogo.
pub fn app_capture_supported() -> bool {
    windows() >= 19041
}

/// No Windows 10, o som de um programa é aberto como no OBS: com evento e sem conversão pelo Windows.
/// No teste, `CORTA_SOM10` usa esse caminho no Windows 11.
fn som_do_windows_10() -> bool {
    windows() < 20348 || cfg!(debug_assertions) && std::env::var_os("CORTA_SOM10").is_some()
}

/// O evento que o Windows sinaliza quando chega som. Só precisa existir enquanto a captura existir: quem lê é o relógio do mixer.
struct Evento(HANDLE);

impl Evento {
    fn novo() -> Result<Self> {
        unsafe { CreateEventW(None, false, false, None).map(Self) }
    }
}

impl Drop for Evento {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

fn enumerator() -> Result<IMMDeviceEnumerator> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
}

fn device_id(d: &IMMDevice) -> String {
    unsafe {
        d.GetId()
            .map(|p| {
                let s = p.to_string().unwrap_or_default();
                CoTaskMemFree(Some(p.0 as _));
                s
            })
            .unwrap_or_default()
    }
}

fn list_devices(flow: EDataFlow) -> Vec<DeviceInfo> {
    let mut out = Vec::new();
    unsafe {
        let Ok(e) = enumerator() else { return out };
        let Ok(list) = e.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(d) = list.Item(i) else { continue };
            let name = d
                .OpenPropertyStore(STGM_READ)
                .and_then(|s| s.GetValue(&PKEY_Device_FriendlyName))
                .map(|v| v.to_string())
                .unwrap_or_else(|_| "Unknown device".into());
            out.push(DeviceInfo { id: device_id(&d), name });
        }
    }
    out
}

/// Microphones for the settings UI.
pub fn list_microphones() -> Vec<DeviceInfo> {
    list_devices(eCapture)
}

/// Speakers, headphones and virtual outputs for the settings UI.
pub fn list_outputs() -> Vec<DeviceInfo> {
    list_devices(eRender)
}

/// Exe names of the apps currently playing (or set up to play) audio on any
/// output, for the settings UI's app picker.
pub fn apps_with_audio() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    unsafe {
        let Ok(e) = enumerator() else { return out };
        let Ok(list) = e.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) else { return out };
        for i in 0..list.GetCount().unwrap_or(0) {
            let Ok(manager) = list.Item(i).and_then(|d| d.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)) else {
                continue;
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else { continue };
            for j in 0..sessions.GetCount().unwrap_or(0) {
                let Ok(session) = sessions.GetSession(j).and_then(|s| s.cast::<IAudioSessionControl2>()) else {
                    continue;
                };
                let pid = session.GetProcessId().unwrap_or(0);
                if pid == 0 || session.IsSystemSoundsSession() == windows::Win32::Foundation::S_OK {
                    continue;
                }
                let Some(exe) = crate::util::process_path(pid) else { continue };
                let exe = crate::rt::path::file_name(&exe).to_string();
                if !exe.eq_ignore_ascii_case("afterclutch.exe")
                    && !out.iter().any(|o| o.eq_ignore_ascii_case(&exe))
                {
                    out.push(exe);
                }
            }
        }
    }
    out.sort_by_key(|e| e.to_lowercase());
    out
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Kind {
    System,
    Mic,
    /// Um de `AudioConfig::mics`.
    OutroMic(usize),
    /// One app's process tree, for app track `track`.
    App { track: usize, pid: u32 },
    /// As páginas de alerta. Só existe na live: o clipe não leva este som.
    Alertas { pid: u32 },
}

impl Kind {
    fn voz(self) -> bool {
        matches!(self, Kind::Mic | Kind::OutroMic(_))
    }

    fn describe(self) -> String {
        match self {
            Kind::System => "system audio".into(),
            Kind::Mic => "microphone".into(),
            Kind::OutroMic(i) => format!("microphone {}", i + 2),
            Kind::App { pid, .. } => format!("app audio (pid {pid})"),
            Kind::Alertas { pid } => format!("alertas (pid {pid})"),
        }
    }
}

struct Source {
    kind: Kind,
    /// Device we opened, to notice when the default device changes. Empty for
    /// app streams.
    device: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    gain: f32,
    /// Volume com que ela está saindo no mixer. Nenhum: assume o escolhido, sem subida.
    nivel: Option<f32>,
    /// Quanto o microfone por tecla está aberto.
    aberto: f32,
    /// Interleaved stereo samples; `fifo[0]` is frame number `start`.
    fifo: VecDeque<f32>,
    start: i64,
    /// This source's samples for the frame being mixed.
    block: Vec<f32>,
    /// The device went away; drop this source and reopen it.
    lost: bool,
    /// Fecha depois do `client`, que é parado no Drop.
    _evento: Option<Evento>,
}

/// Ask WASAPI to hand us 48k stereo float whatever the device runs at.
/// Com `evento`, abre do jeito do Windows 10 (ver `som_do_windows_10`).
fn start_client(client: &IAudioClient, loopback: bool, evento: Option<&Evento>) -> Result<IAudioCaptureClient> {
    let format = WAVEFORMATEXTENSIBLE {
        Format: WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_EXTENSIBLE as u16,
            nChannels: CH as u16,
            nSamplesPerSec: AUDIO_RATE,
            nAvgBytesPerSec: AUDIO_RATE * 4 * CH as u32,
            nBlockAlign: 4 * CH as u16,
            wBitsPerSample: 32,
            cbSize: (size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()) as u16,
        },
        Samples: WAVEFORMATEXTENSIBLE_0 { wValidBitsPerSample: 32 },
        dwChannelMask: SPEAKER_FRONT_LEFT | SPEAKER_FRONT_RIGHT,
        SubFormat: KSDATAFORMAT_SUBTYPE_IEEE_FLOAT,
    };
    let (mut flags, espera) = match evento {
        Some(_) => (AUDCLNT_STREAMFLAGS_EVENTCALLBACK, SECOND / 2),
        None => (AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, SECOND / 5),
    };
    if loopback {
        flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
    }
    unsafe {
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            flags,
            espera,
            0,
            &format as *const _ as *const WAVEFORMATEX,
            None,
        )?;
        let capture: IAudioCaptureClient = client.GetService()?;
        if let Some(e) = evento {
            client.SetEventHandle(e.0)?;
        }
        client.Start()?;
        Ok(capture)
    }
}

impl Source {
    fn open(kind: Kind, cfg: &AudioConfig) -> Result<Self> {
        let (client, device) = match kind {
            Kind::System | Kind::Mic | Kind::OutroMic(_) => unsafe {
                let e = enumerator()?;
                let device = match kind {
                    Kind::System if cfg.system_device.is_empty() => e.GetDefaultAudioEndpoint(eRender, eConsole)?,
                    Kind::System => e.GetDevice(&HSTRING::from(&cfg.system_device))?,
                    Kind::OutroMic(i) => e.GetDevice(&HSTRING::from(&cfg.mics[i].0))?,
                    _ if cfg.mic_device.is_empty() => e.GetDefaultAudioEndpoint(eCapture, eConsole)?,
                    _ => e.GetDevice(&HSTRING::from(&cfg.mic_device))?,
                };
                (device.Activate::<IAudioClient>(CLSCTX_ALL, None)?, device_id(&device))
            },
            Kind::App { pid, .. } | Kind::Alertas { pid } => (process_loopback::activate(pid)?, String::new()),
        };
        let evento = (matches!(kind, Kind::App { .. } | Kind::Alertas { .. }) && som_do_windows_10()).then(Evento::novo).transpose()?;
        let capture = start_client(&client, !kind.voz(), evento.as_ref())?;
        Ok(Self {
            kind,
            device,
            client,
            capture,
            gain: if kind == Kind::Mic { cfg.mic_volume } else { 1.0 },
            nivel: None,
            aberto: 0.0,
            fifo: VecDeque::new(),
            start: 0,
            block: vec![0.0; FRAME * CH],
            lost: false,
            _evento: evento,
        })
    }

    fn end(&self) -> i64 {
        self.start + (self.fifo.len() / CH) as i64
    }

    /// Drain everything WASAPI has for us into the fifo, placed on the timeline.
    fn read(&mut self, origin: i64) -> Result<()> {
        unsafe {
            while self.capture.GetNextPacketSize()? > 0 {
                let mut data = core::ptr::null_mut();
                let mut frames = 0u32;
                let mut flags = 0u32;
                let mut qpc = 0u64;
                self.capture.GetBuffer(&mut data, &mut frames, &mut flags, None, Some(&mut qpc))?;
                let at = if qpc != 0 { qpc as i64 } else { clock::now() };
                let idx = ((at - origin) as i128 * AUDIO_RATE as i128 / SECOND as i128) as i64;

                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0;
                let samples: &[f32] = if silent || data.is_null() {
                    &[]
                } else {
                    core::slice::from_raw_parts(data as *const f32, frames as usize * CH)
                };

                let mut skip = 0usize;
                if self.fifo.is_empty() {
                    self.start = idx;
                } else {
                    let gap = idx - self.end();
                    if gap > RESYNC {
                        self.fifo.extend(core::iter::repeat_n(0.0, gap as usize * CH));
                    } else if gap < -RESYNC {
                        // Overlap: drop the part of this packet we already have.
                        skip = ((-gap) as usize).min(frames as usize);
                    }
                    // Otherwise it's jitter: append contiguously.
                }
                for f in skip..frames as usize {
                    for c in 0..CH {
                        let s = samples.get(f * CH + c).copied().unwrap_or(0.0);
                        self.fifo.push_back(s * self.gain);
                    }
                }
                self.capture.ReleaseBuffer(frames)?;
            }
        }
        Ok(())
    }

    /// Move frames [pos, pos + FRAME) into `block` (silence where there are none).
    fn take_block(&mut self, pos: i64) {
        self.block.fill(0.0);
        let n = FRAME as i64;
        // Throw away anything that arrived too late to be mixed.
        if self.start < pos {
            let stale = ((pos - self.start) as usize * CH).min(self.fifo.len());
            self.fifo.drain(..stale);
            self.start = pos;
        }
        let offset = self.start - pos;
        if offset >= n {
            return;
        }
        let take = ((n - offset) as usize * CH).min(self.fifo.len());
        for (i, s) in self.fifo.drain(..take).enumerate() {
            self.block[offset as usize * CH + i] = s;
        }
        self.start += (take / CH) as i64;
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}

/// Process loopback clients are only handed out asynchronously, through a
/// completion callback. This is a minimal hand-written COM object for it that
/// just signals an event.
mod process_loopback {
    use core::ffi::c_void;
    use core::mem::ManuallyDrop;
    use core::sync::atomic::{AtomicU32, Ordering};

    use windows::Win32::Foundation::{CloseHandle, E_NOINTERFACE, HANDLE, S_OK, WAIT_OBJECT_0};
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::IAgileObject;
    use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
    use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};
    use windows::Win32::System::Variant::VT_BLOB;
    use windows::core::{GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, Result};

    #[repr(C)]
    struct Handler {
        vtable: *const IActivateAudioInterfaceCompletionHandler_Vtbl,
        refs: AtomicU32,
        done: HANDLE,
    }

    static VTABLE: IActivateAudioInterfaceCompletionHandler_Vtbl = IActivateAudioInterfaceCompletionHandler_Vtbl {
        base__: IUnknown_Vtbl { QueryInterface: query_interface, AddRef: add_ref, Release: release },
        ActivateCompleted: activate_completed,
    };

    unsafe extern "system" fn query_interface(this: *mut c_void, iid: *const GUID, out: *mut *mut c_void) -> HRESULT {
        unsafe {
            let iid = &*iid;
            // Agile: the callback arrives on a worker thread.
            if *iid == IUnknown::IID || *iid == IActivateAudioInterfaceCompletionHandler::IID || *iid == IAgileObject::IID
            {
                add_ref(this);
                *out = this;
                S_OK
            } else {
                *out = core::ptr::null_mut();
                E_NOINTERFACE
            }
        }
    }

    unsafe extern "system" fn add_ref(this: *mut c_void) -> u32 {
        unsafe { (*(this as *const Handler)).refs.fetch_add(1, Ordering::Relaxed) + 1 }
    }

    unsafe extern "system" fn release(this: *mut c_void) -> u32 {
        unsafe {
            let left = (*(this as *const Handler)).refs.fetch_sub(1, Ordering::AcqRel) - 1;
            if left == 0 {
                let handler = alloc::boxed::Box::from_raw(this as *mut Handler);
                let _ = CloseHandle(handler.done);
            }
            left
        }
    }

    unsafe extern "system" fn activate_completed(this: *mut c_void, _operation: *mut c_void) -> HRESULT {
        unsafe {
            let _ = SetEvent((*(this as *const Handler)).done);
        }
        S_OK
    }

    /// An audio client capturing everything `pid` and its child processes play.
    pub fn activate(pid: u32) -> Result<IAudioClient> {
        unsafe {
            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE,
                    },
                },
            };
            // Never dropped: PROPVARIANT's Drop would hand the blob, which
            // lives on this stack, to CoTaskMemFree.
            let mut prop = ManuallyDrop::new(PROPVARIANT::default());
            let value = &mut prop.Anonymous.Anonymous;
            value.vt = VT_BLOB;
            value.Anonymous.blob.cbSize = size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
            value.Anonymous.blob.pBlobData = &mut params as *mut _ as *mut u8;

            // The handler owns the event, so a late callback never signals a
            // closed handle.
            let done = CreateEventW(None, true, false, None)?;
            let raw = alloc::boxed::Box::into_raw(alloc::boxed::Box::new(Handler {
                vtable: &VTABLE,
                refs: AtomicU32::new(1),
                done,
            }));
            let handler = IActivateAudioInterfaceCompletionHandler::from_raw(raw as *mut c_void);
            let operation = ActivateAudioInterfaceAsync(
                VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                &IAudioClient::IID,
                Some(&*prop),
                &handler,
            )?;
            if WaitForSingleObject(done, 2000) != WAIT_OBJECT_0 {
                return Err(crate::rt::error("process loopback activation timed out"));
            }
            let mut result = S_OK;
            let mut client = None;
            operation.GetActivateResult(&mut result, &mut client)?;
            result.ok()?;
            client.ok_or_else(|| crate::rt::error("no audio client"))?.cast()
        }
    }
}

/// O máximo que a Twitch aceita. Serve também para Kick e YouTube.
pub const SOM_DA_LIVE: u32 = 160_000;

/// Um tom baixo e contínuo, para o teste de conexão.
pub struct Tom {
    aac: AacEncoder,
    origem: i64,
    pos: i64,
}

impl Tom {
    pub fn novo(origem: i64) -> Result<Self> {
        Ok(Self { aac: AacEncoder::new(SOM_DA_LIVE)?, origem, pos: 0 })
    }

    pub fn ate(&mut self, agora: i64, live: &crate::live::Live) -> Result<()> {
        while self.origem + (self.pos + FRAME as i64) * SECOND / AUDIO_RATE as i64 <= agora {
            let onda = |n: i64| ((n as f64 * 440.0 * std::f64::consts::TAU / AUDIO_RATE as f64).sin() * 900.0) as i16;
            let pcm: Vec<i16> = (self.pos..self.pos + FRAME as i64).flat_map(|n| [onda(n); CH]).collect();
            self.aac.encode(&pcm, self.origem + self.pos * SECOND / AUDIO_RATE as i64, &mut |p| live.som(p))?;
            self.pos += FRAME as i64;
        }
        Ok(())
    }
}

/// Um pacote de silêncio, para completar a faixa de som da live.
pub fn silencio() -> Result<Vec<u8>> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_FULL)?;
    }
    let mut aac = AacEncoder::new(SOM_DA_LIVE)?;
    let mut ultimo = Vec::new();
    for n in 0..8 {
        aac.encode(&[0; FRAME * CH], n * FRAME as i64 * SECOND / AUDIO_RATE as i64, &mut |p| ultimo = p.data)?;
    }
    Ok(ultimo)
}

/// O canal do mixer de um som.
fn canal(cfg: &AudioConfig, k: Kind) -> &str {
    match k {
        Kind::Alertas { .. } => crate::fontes::CANAL,
        Kind::System => "PC inteiro",
        Kind::Mic => "Microfone",
        Kind::OutroMic(i) => &cfg.mics[i].1,
        Kind::App { track, .. } => &cfg.apps[track].name,
    }
}

/// Os testes conferem o som sem tocar nada: com `CORTA_TOM`, cada programa e cada microfone vira um tom feito aqui dentro.
fn tom_de_teste(s: &mut Source, pos: i64) {
    let hz = match s.kind {
        Kind::App { track, .. } => 500.0 * (track + 1) as f64,
        Kind::Alertas { .. } => 3500.0,
        Kind::Mic => 4100.0,
        Kind::OutroMic(i) => 4200.0 + 300.0 * i as f64,
        _ => return,
    };
    for (i, q) in s.block.chunks_exact_mut(CH).enumerate() {
        q.fill(0.1 * ((pos + i as i64) as f64 * hz * core::f64::consts::TAU / AUDIO_RATE as f64).sin() as f32);
    }
}

fn em_inteiros(pcm: &mut [i16], mix: &[f32]) {
    for (o, &m) in pcm.iter_mut().zip(mix) {
        *o = (m.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
    }
}

/// O volume do mixer: chega ao valor novo em uma rampa curta, sem estalo.
fn volume(bloco: &mut [f32], nivel: &mut f32, alvo: f32) {
    let passo = 1.0 / (AUDIO_RATE as f32 * 0.008);
    for quadro in bloco.chunks_exact_mut(CH) {
        *nivel += (alvo - *nivel).clamp(-passo, passo);
        quadro.iter_mut().for_each(|s| *s *= *nivel);
    }
}

struct AacEncoder {
    mft: IMFTransform,
    output_size: u32,
}

impl AacEncoder {
    fn new(bitrate: u32) -> Result<Self> {
        unsafe {
            let mft: IMFTransform = CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)?;

            let input = MFCreateMediaType()?;
            input.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            input.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_PCM)?;
            input.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            input.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            input.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CH as u32)?;
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, 2 * CH as u32)?;
            input.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AUDIO_RATE * 2 * CH as u32)?;

            let output = MFCreateMediaType()?;
            output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
            output.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC)?;
            output.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
            output.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, AUDIO_RATE)?;
            output.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CH as u32)?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, bitrate / 8)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?; // raw AAC frames

            mft.SetInputType(0, &input, 0)?;
            mft.SetOutputType(0, &output, 0)?;
            let output_size = mft.GetOutputStreamInfo(0)?.cbSize.max(4096);
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            mft.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
            Ok(Self { mft, output_size })
        }
    }

    fn encode(&mut self, pcm: &[i16], pts: i64, on_packet: &mut impl FnMut(Packet)) -> Result<()> {
        unsafe {
            let bytes = pcm.len() * 2;
            let buffer = MFCreateMemoryBuffer(bytes as u32)?;
            let mut ptr = core::ptr::null_mut();
            buffer.Lock(&mut ptr, None, None)?;
            core::ptr::copy_nonoverlapping(pcm.as_ptr() as *const u8, ptr, bytes);
            buffer.Unlock()?;
            buffer.SetCurrentLength(bytes as u32)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts)?;
            sample.SetSampleDuration((pcm.len() / CH) as i64 * SECOND / AUDIO_RATE as i64)?;
            self.mft.ProcessInput(0, &sample, 0)?;

            loop {
                let out_sample = MFCreateSample()?;
                out_sample.AddBuffer(&MFCreateMemoryBuffer(self.output_size)?)?;
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(out_sample)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let r = self.mft.ProcessOutput(0, &mut out, &mut status);
                let sample = ManuallyDrop::take(&mut out[0].pSample);
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match r {
                    Ok(()) => {}
                    Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                    Err(e) => return Err(e),
                }
                let Some(sample) = sample else { continue };
                let pts = sample.GetSampleTime()?;
                let buffer = sample.ConvertToContiguousBuffer()?;
                let mut ptr = core::ptr::null_mut();
                let mut len = 0u32;
                buffer.Lock(&mut ptr, None, Some(&mut len))?;
                let data = core::slice::from_raw_parts(ptr, len as usize).to_vec();
                buffer.Unlock()?;
                if !data.is_empty() {
                    on_packet(Packet { pts, key: true, data });
                }
            }
        }
    }
}

/// `ring`: para onde vão as faixas dos clipes e da gravação. Sem ela, só a live e as barras do mixer.
pub fn run(cfg: AudioConfig, ring: Option<Arc<Mutex<Ring>>>, stop: Arc<AtomicBool>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    // The audio timeline survives session restarts: after an error we fill the
    // downtime with silence instead of leaving a hole that breaks A/V sync.
    let origin = clock::now();
    let mut pos: i64 = 0;
    while !stop.load(Ordering::Relaxed) {
        match session(&cfg, ring.as_deref(), &stop, origin, &mut pos) {
            Ok(()) => break,
            Err(e) => {
                log!("audio: session ended: {e}");
                for _ in 0..10 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    crate::rt::thread::sleep_ms(100);
                }
            }
        }
    }
}

pub fn mic_padrao() -> Option<String> {
    default_device(Kind::Mic)
}

fn default_device(kind: Kind) -> Option<String> {
    let flow = if kind == Kind::Mic { eCapture } else { eRender };
    unsafe { enumerator().ok()?.GetDefaultAudioEndpoint(flow, eConsole).ok().map(|d| device_id(&d)) }
}

/// Keeps the set of open sources in line with the config: reopens devices
/// that went away or stopped being the default, and follows apps as they
/// start and exit.
struct Sources {
    list: Vec<Source>,
    /// Sources that failed to open, so each failure is only logged once.
    failed: Vec<Kind>,
}

impl Sources {
    fn open(&mut self, kind: Kind, cfg: &AudioConfig) {
        match Source::open(kind, cfg) {
            Ok(s) => {
                log!("audio: opened {} {}", kind.describe(), if let Kind::App { track, .. } = kind { cfg.apps[track].name.as_str() } else { "" });
                self.failed.retain(|&k| k != kind);
                self.list.push(s);
            }
            Err(e) => {
                if !self.failed.contains(&kind) {
                    log!("audio: couldn't open {}: {e}", kind.describe());
                    self.failed.push(kind);
                }
            }
        }
    }

    fn update_devices(&mut self, cfg: &AudioConfig) {
        for (kind, enabled, chosen) in
            [(Kind::System, cfg.system, &cfg.system_device), (Kind::Mic, cfg.mic, &cfg.mic_device)]
        {
            if !enabled {
                continue;
            }
            let current = self.list.iter().position(|s| s.kind == kind);
            let stale = match current {
                None => true,
                Some(i) => {
                    let s = &self.list[i];
                    // Follow default device changes (e.g. switching to headphones).
                    s.lost || (chosen.is_empty() && default_device(kind).is_some_and(|d| d != s.device))
                }
            };
            if stale {
                if let Some(i) = current {
                    log!("audio: {} changed, reopening", kind.describe());
                    self.list.remove(i);
                }
                self.open(kind, cfg);
            }
        }
    }

    /// Os outros microfones. O que já é o principal não entra de novo: a voz sairia dobrada.
    fn update_mics(&mut self, cfg: &AudioConfig) {
        let principal = self.list.iter().find(|s| s.kind == Kind::Mic).map(|s| s.device.clone());
        self.list.retain(|s| !matches!(s.kind, Kind::OutroMic(_)) || !s.lost && Some(&s.device) != principal.as_ref());
        for (i, (id, _)) in cfg.mics.iter().enumerate() {
            let kind = Kind::OutroMic(i);
            if Some(id) != principal.as_ref() && !self.list.iter().any(|s| s.kind == kind) {
                self.open(kind, cfg);
            }
        }
    }

    /// O som das páginas de alerta. Só vai para a live.
    fn update_alertas(&mut self, cfg: &AudioConfig) {
        let quero = crate::fontes::processo().map(|pid| Kind::Alertas { pid });
        let meu = |k: Kind| matches!(k, Kind::Alertas { .. });
        self.list.retain(|s| !meu(s.kind) || !s.lost && Some(s.kind) == quero);
        self.failed.retain(|k| !meu(*k) || Some(*k) == quero);
        if let Some(k) = quero.filter(|k| !self.failed.contains(k) && !self.list.iter().any(|s| s.kind == *k)) {
            self.open(k, cfg);
        }
    }

    fn update_apps(&mut self, cfg: &AudioConfig, tracks: &[TrackKind]) {
        let processes = crate::util::processes();
        for &t in tracks {
            let TrackKind::App(track) = t else { continue };
            // Na faixa do jogo entram também os reconhecidos depois do começo e a janela escolhida para aparecer.
            let exes = &if cfg.apps[track].name == "Jogo" {
                // Menos os que têm faixa própria e os que ficam sem som.
                let sai = |e: &String| {
                    crate::util::combina(&cfg.jogos_fora, e) || cfg.apps.iter().any(|a| a.name != "Jogo" && crate::util::combina(&a.exes, e))
                };
                crate::jogo::todos().into_iter().chain(crate::mostrar::com_som(cfg.uso)).filter(|e| !sai(e)).collect()
            } else {
                cfg.apps[track].exes.clone()
            };
            // One stream per process tree: skip processes started by another
            // instance of the same app (browsers and Discord run dozens).
            let matching: Vec<&crate::util::Process> =
                processes.iter().filter(|p| crate::util::combina(exes, &p.exe)).collect();
            let roots: Vec<u32> = matching
                .iter()
                .filter(|p| !crate::util::tem_ancestral(&processes, p, exes))
                .map(|p| p.pid)
                .collect();
            self.list.retain(|s| match s.kind {
                Kind::App { track: t, pid } if t == track => !s.lost && roots.contains(&pid),
                _ => true,
            });
            self.failed.retain(|k| !matches!(k, Kind::App { track: t, pid } if *t == track && !roots.contains(pid)));
            for pid in roots {
                let kind = Kind::App { track, pid };
                if !self.list.iter().any(|s| s.kind == kind) && !self.failed.contains(&kind) {
                    self.open(kind, cfg);
                }
            }
        }
    }
}

fn session(
    cfg: &AudioConfig,
    ring: Option<&Mutex<Ring>>,
    stop: &AtomicBool,
    origin: i64,
    pos: &mut i64,
) -> Result<()> {
    let tracks = cfg.tracks();
    let mut encoders = (0..tracks.len()).filter(|_| ring.is_some()).map(|i| AacEncoder::new(taxa_do_som(i))).collect::<Result<Vec<_>>>()?;
    // Os clipes saem sempre no volume normal.
    let mesa = crate::mixer::de(cfg.uso);
    // A live começa e termina com a prévia dela já andando.
    let mut da_live: Option<(Arc<crate::live::Live>, AacEncoder)> = None;
    let tom = cfg!(debug_assertions) && std::env::var_os("CORTA_TOM").is_some();
    // No teste, `CORTA_VOZ` faz o som dos programas contar como voz, sem gravar o microfone de ninguém.
    let tudo_e_voz = cfg!(debug_assertions) && std::env::var_os("CORTA_VOZ").is_some();
    let mut sources = Sources { list: Vec::new(), failed: Vec::new() };
    sources.update_devices(cfg);
    sources.update_mics(cfg);
    sources.update_apps(cfg, &tracks);
    log!("audio ({}): {} track(s), {} source(s), Windows {}{}", cfg.uso.id(), tracks.len(), sources.list.len(), windows(), if som_do_windows_10() { ", som por evento" } else { "" });

    let mut mix = vec![0f32; FRAME * CH];
    let mut pcm = vec![0i16; FRAME * CH];
    let mut portao = cfg.mic_key.map(crate::portao::Portao::novo);
    let mut last_device_check = clock::now();
    let mut last_app_check = clock::now();
    let mut troca = crate::mostrar::vez(cfg.uso);

    while !stop.load(Ordering::Relaxed) {
        for s in sources.list.iter_mut() {
            if let Err(e) = s.read(origin) {
                if e.code() == AUDCLNT_E_DEVICE_INVALIDATED {
                    log!("audio: {} went away", s.kind.describe());
                    s.lost = true;
                } else {
                    return Err(e);
                }
            }
        }

        let now = clock::now();
        if now - last_device_check > SECOND {
            last_device_check = now;
            sources.update_devices(cfg);
            sources.update_mics(cfg);
        }
        let agora_e = crate::mostrar::vez(cfg.uso);
        if now - last_app_check > 2 * SECOND || troca != agora_e {
            (last_app_check, troca) = (now, agora_e);
            sources.update_apps(cfg, &tracks);
        }

        let agora = (now - origin) as i128 * AUDIO_RATE as i128 / SECOND as i128;
        if let Some(p) = &mut portao {
            p.olhar(agora as i64);
        }
        let live = crate::live::atual().filter(|_| cfg.uso == Uso::Live);
        if live.as_ref().map(Arc::as_ptr) != da_live.as_ref().map(|(l, _)| Arc::as_ptr(l)) {
            da_live = live.map(|l| AacEncoder::new(SOM_DA_LIVE).map(|e| (l, e))).transpose()?;
            sources.list.iter_mut().for_each(|s| s.nivel = None);
        }
        if cfg.uso == Uso::Live && app_capture_supported() {
            sources.update_alertas(cfg);
        }
        let target = agora - MIX_DELAY as i128;
        while *pos + FRAME as i64 <= target as i64 {
            let medindo = mesa.filter(|m| m.medindo());
            let mudo = da_live.as_ref().is_some_and(|(l, _)| l.mudo.load(Ordering::Relaxed));
            for s in sources.list.iter_mut() {
                s.take_block(*pos);
                if tom {
                    tom_de_teste(s, *pos);
                }
                if let (true, Some(p)) = (s.kind.voz(), &mut portao) {
                    p.aplicar(*pos, &mut s.block, CH, &mut s.aberto);
                }
                let Some(mesa) = mesa else { continue };
                let canal = canal(cfg, s.kind);
                let alvo = if mudo && (s.kind.voz() || tudo_e_voz) { 0.0 } else { mesa.ganho(canal) };
                volume(&mut s.block, s.nivel.get_or_insert(alvo), alvo);
                if let Some(m) = medindo {
                    m.medir(canal, &s.block);
                }
            }
            let pts = origin + *pos * SECOND / AUDIO_RATE as i64;
            let somar = |mix: &mut [f32], entra: &dyn Fn(Kind) -> bool| {
                mix.fill(0.0);
                for s in sources.list.iter().filter(|s| entra(s.kind)) {
                    mix.iter_mut().zip(&s.block).for_each(|(m, b)| *m += b);
                }
            };
            if let Some(ring) = ring {
                for (i, (&track, encoder)) in tracks.iter().zip(encoders.iter_mut()).enumerate() {
                    somar(&mut mix, &|k| cfg.feeds(track, k));
                    em_inteiros(&mut pcm, &mix);
                    encoder.encode(&pcm, pts, &mut |p| ring.lock().push_audio(i, p))?;
                }
            }
            if da_live.is_some() || medindo.is_some() {
                somar(&mut mix, &|k| matches!(k, Kind::Alertas { .. }) || tracks.first().is_some_and(|&t| cfg.feeds(t, k)));
                if let Some(m) = medindo {
                    m.medir("", &mix);
                }
                if let Some((l, e)) = da_live.as_mut() {
                    em_inteiros(&mut pcm, &mix);
                    e.encode(&pcm, pts, &mut |p| l.som(p))?;
                }
            }
            *pos += FRAME as i64;
        }
        crate::rt::thread::sleep_ms(10);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs an audio device, so it's opt-in:
    /// `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn activates_process_loopback() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        }
        for _ in 0..3 {
            let client = process_loopback::activate(std::process::id()).unwrap();
            start_client(&client, true, None).unwrap();
            let (client, evento) = (process_loopback::activate(std::process::id()).unwrap(), Evento::novo().unwrap());
            start_client(&client, true, Some(&evento)).unwrap();
            unsafe { client.Stop().unwrap() };
        }
    }

    /// O som deste processo, pelo caminho do Windows 11 e pelo do Windows 10. O tom sai a -80 dB e 18 kHz: ninguém ouve.
    /// `cargo test -- --ignored ouve_um_programa`.
    #[test]
    #[ignore]
    fn ouve_um_programa() {
        let cfg = crate::ajustes::Ajustes::de(&serde_json::json!({})).som(Uso::Clipe);
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let saida: IAudioClient = enumerator().unwrap().GetDefaultAudioEndpoint(eRender, eConsole).unwrap().Activate(CLSCTX_ALL, None).unwrap();
            let f = WAVEFORMATEX { wFormatTag: 3, nChannels: 2, nSamplesPerSec: AUDIO_RATE, nAvgBytesPerSec: AUDIO_RATE * 8, nBlockAlign: 8, wBitsPerSample: 32, cbSize: 0 };
            saida.Initialize(AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, 6 * SECOND, 0, &f, None).unwrap();
            let toca: IAudioRenderClient = saida.GetService().unwrap();
            let n = saida.GetBufferSize().unwrap();
            let b = core::slice::from_raw_parts_mut(toca.GetBuffer(n).unwrap() as *mut f32, n as usize * 2);
            for (i, q) in b.chunks_exact_mut(2).enumerate() {
                q.fill(1e-4 * (i as f64 * 18000.0 * core::f64::consts::TAU / AUDIO_RATE as f64).sin() as f32);
            }
            toca.ReleaseBuffer(n, 0).unwrap();
            saida.Start().unwrap();
            for evento in [false, true] {
                if evento { std::env::set_var("CORTA_SOM10", "1") } else { std::env::remove_var("CORTA_SOM10") }
                let mut s = Source::open(Kind::App { track: 0, pid: std::process::id() }, &cfg).unwrap();
                assert_eq!(s._evento.is_some(), evento);
                let origem = clock::now();
                while clock::now() - origem < 2 * SECOND {
                    s.read(origem).unwrap();
                    crate::rt::thread::sleep_ms(10);
                }
                let agora = ((clock::now() - origem) as i128 * AUDIO_RATE as i128 / SECOND as i128) as i64;
                let pico = s.fifo.iter().fold(0f32, |m, x| m.max(x.abs()));
                let mudos = s.fifo.iter().skip(AUDIO_RATE as usize / 2).filter(|x| **x == 0.0).count();
                println!("evento {evento}: {} quadros, pico {pico:.6}, atraso {} ms, amostras zeradas {mudos}", s.fifo.len() / CH, (agora - s.end()) * 1000 / AUDIO_RATE as i64);
                assert!(pico > 5e-5 && pico < 2e-4);
                assert!(s.fifo.len() / CH > AUDIO_RATE as usize * 3 / 2);
                assert!((agora - s.end()).abs() < MIX_DELAY);
            }
            saida.Stop().unwrap();
        }
    }

    #[test]
    fn volume_muda_sem_estalo() {
        let (mut nivel, mut b) = (1.0, vec![1.0f32; FRAME * CH]);
        volume(&mut b, &mut nivel, 0.0);
        assert!(b[0] > 0.99 && b[FRAME * CH - 1] == 0.0 && nivel == 0.0);
        assert!(b.chunks(CH).zip(b.chunks(CH).skip(1)).all(|(x, y)| (x[0] - y[0]).abs() < 0.01));
        let mut b = vec![1.0f32; FRAME * CH];
        volume(&mut b, &mut nivel, 1.5);
        assert!(b[0] < 0.01 && b[FRAME * CH - 1] == 1.5 && nivel == 1.5);
        assert!(!silencio().unwrap().is_empty());
    }

    #[test]
    fn parses_app_tracks() {
        let t = AppTrack::parse("Browser: Chrome.exe, firefox ,").unwrap();
        assert_eq!(t.name, "Browser");
        assert_eq!(t.exes, vec!["chrome.exe", "firefox.exe"]);
        let t = AppTrack::parse(" Discord.exe ").unwrap();
        assert_eq!((t.name.as_str(), t.exes.as_slice()), ("Discord", &["discord.exe".to_string()][..]));
        assert!(AppTrack::parse("Nothing:").is_none());
        assert!(AppTrack::parse("  ").is_none());
    }
}
