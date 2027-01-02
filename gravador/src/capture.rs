// De github.com/veyzyn/bufferless (licença MIT, ver LICENCA-bufferless.txt). Alterado para o AfterClutch.
//! Video pipeline: desktop duplication -> GPU colour conversion/scaling ->
//! hardware encoder -> ring buffer. Runs on its own thread at a fixed frame
//! rate; if the screen hasn't changed we just re-encode the last frame.

use crate::prelude::*;

use alloc::sync::{Arc, Weak};
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU8, Ordering};

use crate::rt::Mutex;

use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_PREFERRED_MODE, DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS,
    QueryDisplayConfig,
};
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, LUID, RECT};
use windows::Win32::Graphics::Gdi::{DEVMODEW, ENUM_REGISTRY_SETTINGS, EnumDisplaySettingsW};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::System::Threading::{
    CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, CreateWaitableTimerExW, INFINITE, SetWaitableTimer, TIMER_ALL_ACCESS,
    WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{CURSORINFO, DI_NORMAL, DrawIconEx, GetCursorInfo, HICON};
use windows::core::{Interface, PCWSTR, Result};

use crate::clock::{self, SECOND};
use crate::fontes::Cola;
use crate::encoder::{EncoderSettings, H264Encoder};
use crate::live::Fonte;
use crate::mostrar::{self, Uso, Vista};
use crate::ring::{Ring, VideoFormat};

#[derive(Clone)]
pub struct VideoConfig {
    /// De quem é esta captura: dos clipes, da gravação ou da live.
    pub uso: Uso,
    pub monitor: usize,
    pub fps: u32,
    pub bitrate: u32,
    /// Output height, or 0 for native resolution.
    pub height: u32,
    /// Record at the desktop size and the panel's shape when a game switches
    /// the display to another mode (see `stretched_size`).
    pub keep_stretched: bool,
}

pub struct MonitorInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

struct Monitor {
    adapter: IDXGIAdapter1,
    /// A posição da tela na placa dela.
    posicao: u32,
    output: IDXGIOutput1,
}

fn monitors() -> Result<Vec<Monitor>> {
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
        let mut out = Vec::new();
        let mut a = 0;
        while let Ok(adapter) = factory.EnumAdapters1(a) {
            let mut o = 0;
            while let Ok(output) = adapter.EnumOutputs(o) {
                out.push(Monitor { adapter: adapter.clone(), posicao: o, output: output.cast()? });
                o += 1;
            }
            a += 1;
        }
        Ok(out)
    }
}

/// Monitor list for the settings UI, in the same order `VideoConfig::monitor` indexes.
pub fn list_monitors() -> Vec<MonitorInfo> {
    let Ok(list) = monitors() else { return Vec::new() };
    list.iter()
        .enumerate()
        .filter_map(|(i, m)| {
            let desc = unsafe { m.output.GetDesc().ok()? };
            let r = desc.DesktopCoordinates;
            let primary = r.left == 0 && r.top == 0;
            Some(MonitorInfo {
                name: format!("Display {}{}", i + 1, if primary { " (primary)" } else { "" }),
                width: (r.right - r.left) as u32,
                height: (r.bottom - r.top) as u32,
            })
        })
        .collect()
}

/// Tela gravada e placa de vídeo que cuida dela, para recomendar a qualidade.
pub fn pc() -> crate::qualidade::Pc {
    let mut pc = crate::qualidade::Pc::default();
    let Some(m) = monitors().ok().and_then(|l| l.into_iter().next()) else { return pc };
    unsafe {
        if let Ok(d) = m.output.GetDesc() {
            let r = d.DesktopCoordinates;
            let tela = ((r.right - r.left) as u32, (r.bottom - r.top) as u32);
            // Com um jogo em outra resolução, vale a da área de trabalho.
            (pc.largura, pc.altura) = desktop_size(&d.DeviceName).unwrap_or(tela);
        }
        if let Ok(d) = m.adapter.GetDesc1() {
            pc.placa = String::from_utf16_lossy(&d.Description).trim_end_matches('\0').trim().to_string();
            pc.memoria_mb = (d.DedicatedVideoMemory >> 20) as u32;
            pc.codificador = crate::encoder::find_encoders(d.AdapterLuid).is_ok_and(|l| !l.is_empty());
        }
    }
    pc
}

/// The size the screen's panel natively runs at, which is what a stretched
/// resolution fills. `gdi_name` is the output's device name (\\.\DISPLAY1).
fn panel_size(gdi_name: &[u16; 32]) -> Option<(u32, u32)> {
    unsafe {
        let (mut path_count, mut mode_count) = (0u32, 0u32);
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count).ok().ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .ok()
        .ok()?;
        for path in &paths[..path_count as usize] {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0 || source.viewGdiDeviceName != *gdi_name {
                continue;
            }
            let mut preferred = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
                    size: size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            if DisplayConfigGetDeviceInfo(&mut preferred.header) != 0 || preferred.width == 0 || preferred.height == 0 {
                return None;
            }
            return Some((preferred.width, preferred.height));
        }
        None
    }
}

/// The resolution set in Windows' display settings. Fullscreen games change
/// the mode only temporarily, so this stays at the desktop resolution.
fn desktop_size(gdi_name: &[u16; 32]) -> Option<(u32, u32)> {
    let mut mode = DEVMODEW { dmSize: size_of::<DEVMODEW>() as u16, ..Default::default() };
    let ok = unsafe { EnumDisplaySettingsW(PCWSTR(gdi_name.as_ptr()), ENUM_REGISTRY_SETTINGS, &mut mode) };
    (ok.as_bool() && mode.dmPelsWidth > 0 && mode.dmPelsHeight > 0).then_some((mode.dmPelsWidth, mode.dmPelsHeight))
}

/// What the screen looks like to the player while a game runs at another
/// resolution, like 1280x960 "stretched" on a 1920x1080 monitor: the desktop's
/// height with the panel's shape. Recording at this size also keeps the
/// format, and so the replay buffer, unchanged when games switch modes.
/// None when it's no different from the captured size, or for rotated screens.
fn stretched_size(output: &IDXGIOutput1, src: (u32, u32)) -> Option<(u32, u32)> {
    let name = unsafe { output.GetDesc().ok()? }.DeviceName;
    let desktop = desktop_size(&name).unwrap_or(src);
    stretch(src, desktop, panel_size(&name).unwrap_or(desktop))
}

fn stretch(src: (u32, u32), (desk_w, desk_h): (u32, u32), (panel_w, panel_h): (u32, u32)) -> Option<(u32, u32)> {
    let landscape = |w: u32, h: u32| w >= h;
    if landscape(panel_w, panel_h) != landscape(desk_w, desk_h) || landscape(src.0, src.1) != landscape(desk_w, desk_h) {
        return None;
    }
    let size = ((desk_h as u64 * panel_w as u64 / panel_h as u64) as u32, desk_h);
    (size != src).then_some(size)
}

/// NV12 needs even dimensions, and encoders like multiples of 2 at minimum.
fn even(v: u32) -> u32 {
    v & !1
}

pub fn output_size(src_w: u32, src_h: u32, target_h: u32) -> (u32, u32) {
    // H.264 na placa de vídeo vai até 4096 de largura: telas ultralargas encolhem para caber.
    let cabe = if src_w > 4096 { (src_h as u64 * 4096 / src_w as u64) as u32 } else { src_h };
    let h = if target_h == 0 { cabe } else { target_h.min(cabe) };
    if h == src_h {
        return (even(src_w), even(src_h));
    }
    let w = (src_w as u64 * h as u64 / src_h as u64) as u32;
    (even(w), even(h))
}

pub struct Converter {
    video_context: ID3D11VideoContext,
    processor: ID3D11VideoProcessor,
    input_views: Vec<ID3D11VideoProcessorInputView>,
    output_views: Vec<ID3D11VideoProcessorOutputView>,
}

impl Converter {
    pub fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        inputs: &[&ID3D11Texture2D],
        (in_w, in_h): (u32, u32),
        outputs: &[ID3D11Texture2D],
        (out_w, out_h): (u32, u32),
        fps: u32,
        cor: DXGI_COLOR_SPACE_TYPE,
    ) -> Result<Self> {
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast()?;
            let video_context: ID3D11VideoContext = context.cast()?;
            let rate = DXGI_RATIONAL { Numerator: fps, Denominator: 1 };
            let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputFrameRate: rate,
                InputWidth: in_w,
                InputHeight: in_h,
                OutputFrameRate: rate,
                OutputWidth: out_w,
                OutputHeight: out_h,
                Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&desc)?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0)?;

            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
                },
            };
            let mut input_views = Vec::new();
            for &t in inputs {
                let mut v = None;
                video_device.CreateVideoProcessorInputView(t, &enumerator, &in_desc, Some(&mut v))?;
                input_views.push(v.unwrap());
            }

            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
            };
            let mut output_views = Vec::new();
            for t in outputs {
                let mut v = None;
                video_device.CreateVideoProcessorOutputView(t, &enumerator, &out_desc, Some(&mut v))?;
                output_views.push(v.unwrap());
            }

            let src = RECT { left: 0, top: 0, right: in_w as i32, bottom: in_h as i32 };
            let dst = RECT { left: 0, top: 0, right: out_w as i32, bottom: out_h as i32 };
            video_context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            video_context.VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src));
            video_context.VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst));
            video_context.VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst));
            video_context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            if let Ok(ctx1) = video_context.cast::<ID3D11VideoContext1>() {
                ctx1.VideoProcessorSetStreamColorSpace1(&processor, 0, cor);
                ctx1.VideoProcessorSetOutputColorSpace1(&processor, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709);
            }

            Ok(Self { video_context, processor, input_views, output_views })
        }
    }

    /// A saída é uma imagem comum, e não de vídeo.
    fn em_rgb(&self) {
        if let Ok(c) = self.video_context.cast::<ID3D11VideoContext1>() {
            unsafe { c.VideoProcessorSetOutputColorSpace1(&self.processor, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709) };
        }
    }

    /// Desenha neste pedaço e pinta o resto de preto.
    fn encaixar(&self, r: &RECT) {
        unsafe { self.video_context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(r)) };
    }

    /// Desenha só neste pedaço da imagem; o resto fica como está.
    fn mirar(&self, r: &RECT) {
        unsafe {
            self.video_context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(r));
            self.video_context.VideoProcessorSetOutputTargetRect(&self.processor, true, Some(r));
        }
    }

    pub fn convert(&self, input: usize, output: usize) -> Result<()> {
        unsafe {
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(self.input_views[input].clone())),
                ..Default::default()
            };
            let r = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_views[output],
                0,
                core::slice::from_ref(&stream),
            );
            ManuallyDrop::drop(&mut stream.pInputSurface);
            r
        }
    }
}

pub fn texture(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
) -> Result<ID3D11Texture2D> {
    texture_with(device, w, h, format, bind, 0)
}

/// Uma imagem que outra conexão com a placa pode abrir.
pub fn dividida(device: &ID3D11Device, w: u32, h: u32, format: DXGI_FORMAT) -> Result<ID3D11Texture2D> {
    texture_with(device, w, h, format, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32)
}

fn texture_with(
    device: &ID3D11Device,
    w: u32,
    h: u32,
    format: DXGI_FORMAT,
    bind: D3D11_BIND_FLAG,
    misc: u32,
) -> Result<ID3D11Texture2D> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: bind.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: misc,
    };
    let mut t = None;
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut t))? };
    Ok(t.unwrap())
}

/// O ponteiro do mouse: o Windows o entrega separado da imagem. Só existe ao gravar a tela inteira.
struct Mouse {
    com_mouse: ID3D11Texture2D,
    superficie: IDXGISurface1,
    lugar: Option<(i32, i32)>,
}

impl Mouse {
    fn new(device: &ID3D11Device, w: u32, h: u32) -> Result<Self> {
        let com_mouse = texture_with(
            device,
            w,
            h,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
            D3D11_RESOURCE_MISC_GDI_COMPATIBLE.0 as u32,
        )?;
        Ok(Self { superficie: com_mouse.cast()?, com_mouse, lugar: None })
    }

    /// Copia a imagem limpa e põe o ponteiro por cima.
    fn desenhar(&self, context: &ID3D11DeviceContext, limpa: &ID3D11Texture2D) -> Result<()> {
        unsafe {
            context.CopyResource(&self.com_mouse, limpa);
            let mut c = CURSORINFO { cbSize: size_of::<CURSORINFO>() as u32, ..Default::default() };
            if let (Some((x, y)), Ok(())) = (self.lugar, GetCursorInfo(&mut c)) {
                let dc = self.superficie.GetDC(false)?;
                let _ = DrawIconEx(dc, x, y, HICON(c.hCursor.0), 0, 0, 0, None, DI_NORMAL);
                self.superficie.ReleaseDC(None)?;
            }
        }
        Ok(())
    }
}

/// A webcam colada em cada quadro, no lugar escolhido nos ajustes de quem usa esta captura.
#[derive(Default)]
struct Webcam {
    falhou: bool,
    /// Tamanho da imagem, a textura dela e quem a encolhe. Refeito se a câmera mudar de formato.
    pronta: Option<((u32, u32), ID3D11Texture2D, Converter)>,
    numero: u32,
}

impl Webcam {
    fn colar(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        pool: &[ID3D11Texture2D],
        saida: (u32, u32),
        fps: u32,
        vez: usize,
        uso: Uso,
    ) -> Result<()> {
        let q = crate::camera::ULTIMA.lock();
        // Câmera ainda abrindo ou desligada: o quadro sai só com o jogo.
        if q.numero == 0 {
            return Ok(());
        }
        let tamanho = (q.largura, q.altura);
        if self.pronta.as_ref().is_none_or(|p| p.0 != tamanho) {
            let t = texture(device, tamanho.0, tamanho.1, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)?;
            let c = Converter::new(device, context, &[&t], tamanho, pool, saida, fps, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709)?;
            self.pronta = Some((tamanho, t, c));
            self.numero = 0;
        }
        let (_, textura, converter) = self.pronta.as_ref().unwrap();
        if self.numero != q.numero {
            self.numero = q.numero;
            unsafe { context.UpdateSubresource(textura, 0, None, q.bytes.as_ptr() as _, tamanho.0, 0) };
        }
        drop(q);
        let (e, c, d, b) = crate::camera::onde(crate::camera::lugar(uso), tamanho, saida);
        converter.mirar(&RECT { left: e, top: c, right: d, bottom: b });
        converter.convert(0, vez)
    }
}

/// De onde vem a imagem do jogo. Na frente e ocupando a tela, da própria tela, que serve para todo tipo de jogo.
/// Atrás de outra janela, ou sem ocupar a tela toda, da janela dele: o jogo continua no clipe e nada mais aparece.
struct Olhar {
    tela: RECT,
    /// A janela que a pessoa escolheu mostrar. Sem ela, vale a do jogo. Dela, a tela nunca serve de reserva.
    alvo: Option<isize>,
    /// A imagem de agora é a da tela, com o jogo ocupando tudo?
    pela_tela: bool,
    janela: Option<crate::janela::Janela>,
    /// Tamanho do jogo, a última imagem dele e quem a encaixa na saída.
    pronta: Option<((u32, u32), ID3D11Texture2D, Converter)>,
    subida: Option<ID3D11Texture2D>,
    /// Desde quando a imagem da tela serve.
    desde: Option<i64>,
    /// Último quadro copiado da tela.
    copiada: i64,
    tentou: i64,
    /// Última vez que a imagem do jogo estava em dia.
    em_dia: i64,
}

impl Olhar {
    /// `comeco`: a gravação está começando, e a tela com o jogo já serve. Em uma troca, ela ainda pode mostrar outra coisa.
    fn novo(tela: RECT, alvo: Option<isize>, comeco: bool) -> Self {
        let agora = clock::now();
        let ocupa = comeco && alvo.is_none() && crate::jogo::ocupa_agora(&tela);
        Self { tela, alvo, pela_tela: false, janela: None, pronta: None, subida: None, desde: ocupa.then_some(agora - SECOND), copiada: 0, tentou: 0, em_dia: 0 }
    }

    /// A imagem da tela pode ser usada? Só com o jogo ocupando tudo. Se a cópia da janela demora, fica a última imagem
    /// do jogo: a tela mostraria o que está em volta ou atrás dele.
    fn tela_serve(&self) -> bool {
        self.desde.is_some()
    }

    /// Escolhe a imagem deste quadro. Devolve se ela vem da janela, e se o jogo está mesmo à vista.
    fn olhar(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        pool: &[ID3D11Texture2D],
        saida: (u32, u32),
        fps: u32,
    ) -> (bool, bool) {
        let agora = clock::now();
        let ocupa = self.alvo.is_none() && crate::jogo::ocupa_agora(&self.tela);
        self.pela_tela = false;
        let Some(hwnd) = self.alvo.or_else(crate::jogo::janela) else {
            // Jogo na frente sem janela conhecida, ou jogo fechado.
            (self.janela, self.pronta, self.subida) = (None, None, None);
            return (false, ocupa);
        };
        // Na volta, a tela ainda pode mostrar por um instante o que estava na frente.
        self.desde = if ocupa { self.desde.or(Some(agora)) } else { None };
        if self.desde.is_some_and(|d| agora - d >= SECOND / 2 && (self.janela.is_none() || self.copiada - d >= SECOND * 4 / 10)) {
            (self.janela, self.pronta, self.subida) = (None, None, None);
            self.em_dia = agora;
            self.pela_tela = true;
            return (false, true);
        }
        if self.janela.as_ref().is_none_or(|j| j.hwnd != hwnd) && agora - self.tentou > SECOND / 2 {
            self.tentou = agora;
            self.janela = Some(crate::janela::Janela::abrir(device, hwnd, fps, self.alvo.is_some()));
        }
        if let Some(j) = &mut self.janela {
            let (pronta, subida) = (&mut self.pronta, &mut self.subida);
            let r = j.ler(|imagem| {
                let t = imagem.tamanho();
                if pronta.as_ref().is_none_or(|p| p.0 != t) {
                    let copia = texture(device, t.0, t.1, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
                    let c = Converter::new(device, context, &[&copia], t, pool, saida, fps, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
                    c.encaixar(&crate::janela::encaixar(t, saida));
                    log!("video: copiando a janela, {}x{}", t.0, t.1);
                    *pronta = Some((t, copia, c));
                    *subida = None;
                }
                imagem.copiar(device, context, &pronta.as_ref().unwrap().1, subida)
            });
            if let Err(e) = r {
                log!("video: a janela do jogo parou: {e}");
                self.janela = None;
            }
        }
        let minimizada = crate::janela::minimizada(hwnd);
        if self.pronta.is_some() {
            if !minimizada && self.janela.is_some() {
                self.em_dia = agora;
            }
            return (true, !minimizada && agora - self.em_dia < SECOND);
        }
        // A cópia da janela ainda não chegou: a tela, se for só do jogo, ou a última imagem dele.
        (false, !minimizada && (ocupa || agora - self.em_dia < SECOND))
    }
}

/// O que está na imagem e o que isso precisa na placa. A pessoa pode trocar com tudo andando: a de antes continua
/// até a nova ter imagem.
struct Cena {
    vista: Vista,
    /// Do jogo ou da janela escolhida.
    olhar: Option<Olhar>,
    /// Da tela inteira.
    mouse: Option<(Mouse, Converter)>,
    desde: i64,
    /// Última cópia da tela, quando ela serve para esta cena.
    copiada: i64,
}

/// O tamanho da tela, as imagens que vão para o codificador e o tamanho delas.
struct Medidas<'a> {
    tela: RECT,
    de: (u32, u32),
    pool: &'a [ID3D11Texture2D],
    para: (u32, u32),
    fps: u32,
}

impl Cena {
    fn nova(vista: Vista, device: &ID3D11Device, context: &ID3D11DeviceContext, m: &Medidas, comeco: bool) -> Result<Self> {
        let (olhar, mouse) = match vista {
            Vista::Jogo => (Some(Olhar::novo(m.tela, None, comeco)), None),
            Vista::Janela(h) => (Some(Olhar::novo(m.tela, Some(h), comeco)), None),
            Vista::Tela => {
                let mouse = Mouse::new(device, m.de.0, m.de.1)?;
                let c = Converter::new(device, context, &[&mouse.com_mouse], m.de, m.pool, m.para, m.fps, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
                (None, Some((mouse, c)))
            }
        };
        Ok(Self { vista, olhar, mouse, desde: clock::now(), copiada: 0 })
    }

    /// O que esta cena precisa da tela. Fora do jogo, repete a última imagem dele: a área de trabalho não entra.
    fn precisa(&self) -> u8 {
        match self.vista {
            Vista::Tela => SEMPRE,
            Vista::Jogo if self.olhar.as_ref().is_none_or(|o| o.tela_serve() || crate::jogo::janela().is_none()) => SO_COM_O_JOGO,
            _ => NADA,
        }
    }

    /// Se a imagem vem de uma janela, e se ela está mesmo à vista. Da tela inteira não há o que conferir.
    fn olhar(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, m: &Medidas) -> Option<(bool, bool)> {
        self.olhar.as_mut().map(|o| o.olhar(device, context, m.pool, m.para, m.fps))
    }

    fn pronta(&self, vista: Option<(bool, bool)>) -> bool {
        match vista {
            None => self.copiada > self.desde,
            Some((da_janela, _)) => da_janela || self.olhar.as_ref().is_some_and(|o| o.pela_tela),
        }
    }
}

/// A imagem da live, comprimida na taxa dela.
struct Transmissao {
    live: Arc<crate::live::Live>,
    fonte: Fonte,
    encoder: H264Encoder,
    /// Só quando a captura saiu em outro tamanho.
    menor: Option<(Vec<ID3D11Texture2D>, Converter)>,
    passo: i64,
    proximo: i64,
    /// Quadros prontos à espera do codificador: o lugar no rodízio e a hora.
    fila: std::collections::VecDeque<(usize, i64)>,
}

/// Uma imagem que o codificador lê direto, quando a placa aceita.
fn do_codificador(device: &ID3D11Device, w: u32, h: u32) -> Result<ID3D11Texture2D> {
    texture(device, w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET | D3D11_BIND_VIDEO_ENCODER)
        .or_else(|_| texture(device, w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
}

impl Transmissao {
    fn nova(
        live: &Arc<crate::live::Live>,
        fonte: Fonte,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        placa: LUID,
        pool: &[ID3D11Texture2D],
        clipe: (u32, u32),
        fps: u32,
    ) -> Result<Self> {
        // Sempre igual, para a troca entre o jogo e o "Já volto" não mudar o formato da live.
        let ((w, h), fps_live) = (live.tamanho, live.fps);
        let menor = if (w, h) == clipe {
            None
        } else {
            let texturas: Vec<_> = (0..pool.len())
                .map(|_| do_codificador(device, w, h))
                .collect::<Result<_>>()?;
            let entradas: Vec<_> = pool.iter().collect();
            let c = Converter::new(device, context, &entradas, clipe, &texturas, (w, h), fps, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709)?;
            Some((texturas, c))
        };
        // Um quadro inteiro a cada dois segundos, como as plataformas pedem.
        let encoder = H264Encoder::new(device, placa, &EncoderSettings { width: w, height: h, fps: fps_live, bitrate: live.bitrate, gop: fps_live * 2, firme: true })?;
        if let Some(c) = encoder.sequence_header() {
            live.cabeca(fonte, c);
        }
        log!("live: {w}x{h} @ {fps_live} fps, {} kbps", live.bitrate / 1000);
        Ok(Self { live: live.clone(), fonte, encoder, menor, passo: SECOND / fps_live as i64, proximo: 0, fila: Default::default() })
    }

    fn ler(&mut self) -> Result<()> {
        let (l, f) = (&self.live, self.fonte);
        self.encoder.poll(&mut |p| l.imagem(f, p), &mut |c| l.cabeca(f, c))
    }

    fn quadro(&mut self, pool: &[ID3D11Texture2D], vez: usize, pts: i64) -> Result<()> {
        if pts < self.proximo - self.passo / 4 {
            return Ok(());
        }
        self.proximo = if pts - self.proximo > 4 * self.passo { pts } else { self.proximo } + self.passo;
        self.ler()?;
        if self.fonte == Fonte::Jogo {
            self.live.visto.store(clock::now(), Ordering::Relaxed);
        }
        // A placa cheia de jogo atrasa um pouco o desenho. O quadro espera a vez, e só se perde se a espera for longa.
        if self.fila.len() >= ESPERA {
            self.fila.pop_front();
            let n = self.live.perdidos.fetch_add(1, Ordering::Relaxed) + 1;
            if n.is_power_of_two() {
                log!("live: placa ocupada, {n} quadros perdidos");
            }
        }
        if let Some((_, c)) = &self.menor {
            c.convert(vez, vez)?;
        }
        self.fila.push_back((vez, pts));
        self.entregar(pool)
    }

    /// Entrega ao codificador o que ele já aceita.
    fn entregar(&mut self, pool: &[ID3D11Texture2D]) -> Result<()> {
        self.ler()?;
        while self.encoder.wants_input() {
            let Some((vez, pts)) = self.fila.pop_front() else { break };
            let imagem = self.menor.as_ref().map_or(&pool[vez], |(texturas, _)| &texturas[vez]);
            self.encoder.submit(imagem, pts, self.passo)?;
        }
        Ok(())
    }

    fn esperando(&self) -> bool {
        !self.fila.is_empty()
    }
}

/// O teste de conexão: uma imagem inventada, difícil de comprimir como um jogo, pelo mesmo caminho da live.
/// A tela da pessoa não aparece.
pub fn ensaio(live: &Arc<crate::live::Live>, parar: &AtomicBool) -> Result<()> {
    const FOLGA: u32 = 256;
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    let _relogio = crate::util::RelogioFino::pedir();
    let (device, context, placa) = dispositivo()?;
    let (w, h) = live.tamanho;
    let quadro = texture(&device, w, h, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
    let (fw, fh) = (w + FOLGA, h + FOLGA);
    let fundo = texture(&device, fw, fh, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_SHADER_RESOURCE)?;
    let mut x = 0x9e37_79b9u32;
    let mut sorte = || {
        x ^= x << 13;
        x ^= x >> 17;
        x ^= x << 5;
        x
    };
    // Blocos em tons de roxo, com textura fina por cima.
    let blocos: Vec<u32> = (0..(fw / 32 + 1) * (fh / 32 + 1)).map(|_| sorte()).collect();
    let mut pixels = Vec::with_capacity((fw * fh * 4) as usize);
    for y in 0..fh {
        for x in 0..fw {
            let (b, r) = (blocos[(y / 32 * (fw / 32 + 1) + x / 32) as usize] & 127, sorte() & 31);
            pixels.extend([(b + 60 + r) as u8, (b / 3 + r) as u8, (b / 2 + 40 + r) as u8, 255]);
        }
    }
    unsafe { context.UpdateSubresource(&fundo, 0, None, pixels.as_ptr() as _, fw * 4, 0) };
    drop(pixels);
    let pool: Vec<ID3D11Texture2D> = (0..POOL)
        .map(|_| {
            texture(&device, w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET | D3D11_BIND_VIDEO_ENCODER)
                .or_else(|_| texture(&device, w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
        })
        .collect::<Result<_>>()?;
    let cores = Converter::new(&device, &context, &[&quadro], (w, h), &pool, (w, h), 60, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
    let mut t = Transmissao::nova(live, Fonte::Jogo, &device, &context, placa, &pool, (w, h), 60)?;
    let inicio = clock::now();
    let mut tom = crate::audio::Tom::novo(inicio)?;
    let mut n = 0i64;
    while !parar.load(Ordering::Relaxed) {
        let pts = inicio + n * SECOND / 60;
        // Metade da imagem desliza, metade muda por completo a cada quadro.
        let salto = sorte();
        for (de, ate, dx, dy) in [(0, w / 2, n as u32 * 2 % FOLGA, n as u32 % FOLGA), (w / 2, w, salto % FOLGA, (salto >> 8) % FOLGA)] {
            let parte = D3D11_BOX { left: de + dx, top: dy, front: 0, right: ate + dx, bottom: h + dy, back: 1 };
            unsafe { context.CopySubresourceRegion(&quadro, 0, de, 0, 0, &fundo, 0, Some(&parte)) };
        }
        let vez = n as usize % POOL;
        cores.convert(0, vez)?;
        t.quadro(&pool, vez, pts)?;
        tom.ate(clock::now(), live)?;
        n = (n + 1).max((clock::now() - inicio) * 60 / SECOND);
        let falta = inicio + n * SECOND / 60 - clock::now();
        if falta > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(falta as u64 * 100));
        }
    }
    Ok(())
}

/// A tela "Já volto": aparece sempre que falta a imagem do jogo, até a live acabar. Enquanto o jogo está na
/// tela, nada fica aberto na placa de vídeo.
pub fn ja_volto(live: &Arc<crate::live::Live>) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
    }
    while !live.parar.load(Ordering::Relaxed) {
        if live.sumiu() {
            if let Err(e) = volto(live) {
                log!("live: o Ja volto falhou: {e}");
                crate::rt::thread::sleep_ms(1000);
            }
            crate::devolver_memoria();
        }
        crate::rt::thread::sleep_ms(20);
    }
}

fn volto(live: &Arc<crate::live::Live>) -> Result<()> {
    let _relogio = crate::util::RelogioFino::pedir();
    let (device, context, placa) = dispositivo()?;
    let (w, h) = live.tamanho;
    let arte = crate::volto::tela(w, h)?;
    let imagem = |i: &crate::volto::Imagem, uso| -> Result<ID3D11Texture2D> {
        let t = texture(&device, i.largura, i.altura, DXGI_FORMAT_B8G8R8A8_UNORM, uso)?;
        unsafe { context.UpdateSubresource(&t, 0, None, i.pixels.as_ptr() as _, i.largura * 4, 0) };
        Ok(t)
    };
    let quadro = imagem(&arte.fundo, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
    let linha = imagem(&arte.linha, D3D11_BIND_SHADER_RESOURCE)?;
    let (x, y, vao) = arte.onde;
    let grossura = arte.linha.altura;
    drop(arte);
    let pool: Vec<ID3D11Texture2D> = (0..POOL)
        .map(|_| {
            texture(&device, w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET | D3D11_BIND_VIDEO_ENCODER)
                .or_else(|_| texture(&device, w, h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
        })
        .collect::<Result<_>>()?;
    let cores = Converter::new(&device, &context, &[&quadro], (w, h), &pool, (w, h), live.fps, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
    let mut t = Transmissao::nova(live, Fonte::Volto, &device, &context, placa, &pool, (w, h), live.fps)?;
    let (inicio, passo, mut n) = (clock::now(), SECOND / live.fps as i64, 0i64);
    let (mut previa, mut cola) = (crate::previa::Copia::default(), Cola::default());
    // Fica até o jogo voltar com um quadro inteiro.
    while !live.parar.load(Ordering::Relaxed) && (live.sumiu() || live.volto()) {
        // A luz atravessa a linha a cada dois segundos e meio, saindo e chegando devagar.
        let v = (n * passo % (SECOND * 5 / 2)) as f32 / (SECOND * 5 / 2) as f32;
        let de = ((1.0 - v * v * (3.0 - 2.0 * v)) * (2 * vao) as f32) as u32;
        let parte = D3D11_BOX { left: de, top: 0, front: 0, right: de + vao, bottom: grossura, back: 1 };
        unsafe { context.CopySubresourceRegion(&quadro, 0, x, y, 0, &linha, 0, Some(&parte)) };
        let vez = n as usize % POOL;
        cores.convert(0, vez)?;
        cola.colar(&device, &context, &pool[vez], (w, h));
        t.quadro(&pool, vez, inicio + n * passo)?;
        if live.volto() {
            previa.quadro(&device, &context, &pool, (w, h), vez, Uso::Live);
        }
        n = (n + 1).max((clock::now() - inicio) / passo);
        loop {
            let falta = inicio + n * passo - clock::now();
            if falta <= 0 {
                break;
            }
            let espera = if t.esperando() { falta.min(SECOND / 1000) } else { falta };
            std::thread::sleep(std::time::Duration::from_nanos(espera as u64 * 100));
            if t.esperando() {
                t.entregar(&pool)?;
            }
        }
    }
    Ok(())
}

fn duplicate(output: &IDXGIOutput1, device: &ID3D11Device) -> Result<IDXGIOutputDuplication> {
    unsafe {
        // DuplicateOutput1 is the modern path (needs per-monitor DPI awareness);
        // fall back to the old one if it isn't available.
        if let Ok(o5) = output.cast::<IDXGIOutput5>() {
            if let Ok(d) = o5.DuplicateOutput1(device, 0, &[DXGI_FORMAT_B8G8R8A8_UNORM]) {
                return Ok(d);
            }
        }
        output.DuplicateOutput(device)
    }
}

/// Small pool of encoder input surfaces so the encoder can hold on to a few
/// frames while we keep converting new ones.
const POOL: usize = 14;
/// Quantos quadros da live podem esperar pelo codificador. Bem menos que o rodízio, para nenhum ser redesenhado antes.
const ESPERA: usize = 3;

const NADA: u8 = 0;
const SO_COM_O_JOGO: u8 = 1;
const SEMPRE: u8 = 2;

/// A cópia da tela. O Windows só entrega uma por programa, e clipes, gravação e live podem precisar dela ao mesmo
/// tempo: cada um tem a sua imagem, e quem busca um quadro novo entrega a todos.
struct Tela {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    placa: LUID,
    output: IDXGIOutput1,
    tamanho: (u32, u32),
    posicao: u32,
    copias: Mutex<Copias>,
}

struct Copias {
    dupl: Option<IDXGIOutputDuplication>,
    /// A captura da AMD, que pesa bem menos no jogo. Com ela aberta, a do Windows fica fechada: aberta, já custa FPS.
    amd: Option<crate::amd::Direta>,
    amd_falhas: u8,
    amd_tentou: i64,
    traducao: Option<Traducao>,
    tentou: i64,
    buscou: i64,
    mouse: Option<(i32, i32)>,
    leitores: Vec<Weak<Leitor>>,
    /// A tela mudou de tamanho ou a placa falhou: todos recomeçam, com outra.
    acabou: bool,
}

/// A captura da AMD entrega a imagem como o jogo a desenhou, e alguns usam outra ordem ou mais bits por cor.
struct Traducao {
    formato: DXGI_FORMAT,
    meio: ID3D11Texture2D,
    conversor: Converter,
    para: Vec<usize>,
}

/// A imagem de um dos três. Cada um diz quando a tela serve para ele.
struct Leitor {
    imagem: ID3D11Texture2D,
    tela: RECT,
    quer: AtomicU8,
    copiada: AtomicI64,
    /// Ainda não recebeu a primeira imagem.
    falta: AtomicBool,
    desde: AtomicI64,
}

/// A textura e a placa aceitam qualquer linha (`SetMultithreadProtected`), e a cópia só é usada com a trava.
unsafe impl Send for Tela {}
unsafe impl Sync for Tela {}
unsafe impl Send for Leitor {}
unsafe impl Sync for Leitor {}

static TELA: Mutex<Weak<Tela>> = Mutex::new(Weak::new());

impl Tela {
    fn pegar(monitor: usize) -> Result<Arc<Self>> {
        let mut atual = TELA.lock();
        if let Some(t) = atual.upgrade() {
            let mut c = t.copias.lock();
            if !c.acabou && unsafe { t.device.GetDeviceRemovedReason() }.is_ok() {
                drop(c);
                return Ok(t);
            }
            // A nova só abre com a antiga fechada.
            (c.dupl, c.amd, c.acabou) = (None, None, true);
        }
        let mut list = monitors()?;
        if list.is_empty() {
            return Err(windows::core::Error::new(E_ACCESSDENIED, "no monitors found"));
        }
        let Monitor { adapter, posicao, output } = list.swap_remove(monitor.min(list.len() - 1));
        let placa: LUID = unsafe { adapter.GetDesc1()?.AdapterLuid };
        let (device, context) = criar(&adapter)?;
        let dupl = duplicate(&output, &device)?;
        let m = unsafe { dupl.GetDesc() }.ModeDesc;
        let copias = Copias { dupl: Some(dupl), amd: None, amd_falhas: 0, amd_tentou: 0, traducao: None, tentou: clock::now(), buscou: 0, mouse: None, leitores: Vec::new(), acabou: false };
        let t = Arc::new(Self { device, context, placa, output, tamanho: (m.Width, m.Height), posicao, copias: Mutex::new(copias) });
        *atual = Arc::downgrade(&t);
        Ok(t)
    }

    fn entrar(&self) -> Result<Arc<Leitor>> {
        let imagem = texture(&self.device, self.tamanho.0, self.tamanho.1, DXGI_FORMAT_B8G8R8A8_UNORM, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
        let tela = unsafe { self.output.GetDesc()? }.DesktopCoordinates;
        let l = Arc::new(Leitor { imagem, tela, quer: AtomicU8::new(NADA), copiada: AtomicI64::new(0), falta: AtomicBool::new(true), desde: AtomicI64::new(clock::now()) });
        self.copias.lock().leitores.push(Arc::downgrade(&l));
        Ok(l)
    }

    /// Traz o quadro mais novo, se houver, para todos que o querem. Falso: é preciso recomeçar.
    fn buscar(&self) -> Result<bool> {
        let mut c = self.copias.lock();
        if c.acabou {
            return Ok(false);
        }
        let agora = clock::now();
        c.leitores.retain(|l| l.strong_count() > 0);
        // Com mais de um, outro acabou de buscar: a imagem já é a de agora.
        if c.leitores.len() > 1 && agora - c.buscou < SECOND / 110 {
            return Ok(true);
        }
        c.buscou = agora;
        if self.pela_amd(&mut c, agora) {
            return Ok(!c.acabou);
        }
        let Some(d) = c.dupl.clone() else {
            if agora - c.tentou > SECOND / 4 {
                c.tentou = agora;
                if let Ok(d) = duplicate(&self.output, &self.device) {
                    let m = unsafe { d.GetDesc() }.ModeDesc;
                    if (m.Width, m.Height) != self.tamanho {
                        c.acabou = true;
                        return Ok(false);
                    }
                    c.dupl = Some(d);
                }
            }
            return Ok(true);
        };
        let (mut info, mut resource) = (DXGI_OUTDUPL_FRAME_INFO::default(), None);
        match unsafe { d.AcquireNextFrame(0, &mut info, &mut resource) } {
            Ok(()) => {
                if info.LastMouseUpdateTime != 0 {
                    let p = info.PointerPosition;
                    c.mouse = p.Visible.as_bool().then_some((p.Position.x, p.Position.y));
                }
                if let Some(tex) = resource.filter(|_| info.LastPresentTime != 0).and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                    for l in c.leitores.iter().filter_map(Weak::upgrade).filter(|l| l.serve()) {
                        unsafe { self.context.CopyResource(&l.imagem, &tex) };
                        l.copiada.store(clock::now(), Ordering::Relaxed);
                        l.falta.store(false, Ordering::Relaxed);
                    }
                }
                unsafe { d.ReleaseFrame()? };
            }
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
            Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL => {
                // Fullscreen switch, UAC prompt, resolution change... keep
                // encoding the last frame and try to reattach.
                log!("video: duplication lost ({e}), reattaching");
                c.dupl = None;
            }
            Err(e) => {
                (c.dupl, c.acabou) = (None, true);
                return Err(e);
            }
        }
        // Uma tela parada só é entregue inteira a quem acabou de chegar: abre de novo, uma vez, para quem ainda espera.
        let parada = |l: &Arc<Leitor>| l.serve() && agora - l.desde.load(Ordering::Relaxed) > SECOND / 20 && l.falta.load(Ordering::Relaxed);
        if let Some(l) = c.leitores.iter().filter_map(Weak::upgrade).find(parada) {
            l.falta.store(false, Ordering::Relaxed);
            (c.dupl, c.tentou) = (None, 0);
        }
        Ok(true)
    }

    /// Manda a imagem de agora da captura para o codificador, sem cópia nem conversão por aqui. Falso: este quadro vai
    /// pelo caminho comum. Um erro é só deste caminho.
    fn direto(&self, l: &Leitor, encoder: &mut Option<Arc<crate::amd::Codificador>>, s: &EncoderSettings, pts: i64, duracao: i64) -> Result<bool> {
        let c = self.copias.lock();
        if c.acabou || (s.width, s.height) != self.tamanho || c.leitores.iter().filter(|l| l.strong_count() > 0).count() != 1 || !l.serve() {
            return Ok(false);
        }
        let Some(a) = &c.amd else { return Ok(false) };
        if encoder.as_ref().is_none_or(|e| !a.minha(e)) {
            *encoder = a.codificador(s)?;
            if encoder.is_some() {
                log!("video: da captura direto para o codificador");
            }
        }
        let Some(e) = encoder else { return Ok(false) };
        let foi = a.direto(e, pts, duracao, l.tela)?;
        if foi {
            l.copiada.store(clock::now(), Ordering::Relaxed);
        }
        Ok(foi)
    }

    /// O vídeo volta ao caminho comum a partir da última imagem que foi direto.
    fn voltar(&self, l: &Leitor) {
        if let Some(a) = &mut self.copias.lock().amd {
            let r = a.ultima(&self.device, |t| {
                unsafe { self.context.CopyResource(&l.imagem, t) };
                Ok(())
            });
            if let Err(e) = r {
                log!("video: a ultima imagem nao veio: {e}");
            }
        }
    }

    /// O jogo ocupando a tela vem pela captura da AMD. Falso: este quadro é do Windows, que também diz onde está o mouse
    /// de quem grava a tela inteira.
    fn pela_amd(&self, c: &mut Copias, agora: i64) -> bool {
        let quer = |n: u8| c.leitores.iter().filter_map(Weak::upgrade).any(|l| l.quer.load(Ordering::Relaxed) == n);
        if quer(SEMPRE) || c.amd_falhas >= 3 || !crate::amd::pode(&self.device, "captura") {
            (c.amd, c.traducao) = (None, None);
            return false;
        }
        let servem: Vec<_> = c.leitores.iter().filter_map(Weak::upgrade).filter(|l| l.serve()).collect();
        if servem.is_empty() {
            // Ninguém olha para a tela agora.
            c.dupl = None;
            return true;
        }
        if c.amd.is_none() {
            if agora - c.amd_tentou < SECOND {
                return false;
            }
            c.amd_tentou = agora;
            // Em HDR, só o Windows sabe passar a imagem para as cores de um vídeo comum.
            let hdr = self.output.cast::<IDXGIOutput6>().and_then(|o| unsafe { o.GetDesc1() }).is_ok_and(|d| d.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020);
            if hdr {
                log!("video: tela em HDR, a captura da AMD fica de fora");
                c.amd_falhas = 3;
                return false;
            }
            c.dupl = None;
            match crate::amd::Direta::abrir(&self.device, self.posicao) {
                Ok(a) => {
                    log!("video: captura da AMD aberta");
                    c.amd = Some(a);
                }
                Err(e) => {
                    log!("video: a captura da AMD nao abriu: {e}");
                    c.amd_falhas += 1;
                    return false;
                }
            }
        }
        let (mut medida, mut serve) = (self.tamanho, true);
        let traducao = &mut c.traducao;
        let r = c.amd.as_mut().unwrap().ler(&self.device, |t| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { t.GetDesc(&mut d) };
            medida = (d.Width, d.Height);
            // A imagem pode ter chegado depois de o jogo sair.
            if medida != self.tamanho || !servem.iter().all(|l| l.serve()) {
                return Ok(());
            }
            let formato = match d.Format {
                DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => None,
                DXGI_FORMAT_R8G8B8A8_UNORM | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
                DXGI_FORMAT_R10G10B10A2_UNORM => Some(DXGI_FORMAT_R10G10B10A2_UNORM),
                f => {
                    serve = false;
                    return Err(windows::core::Error::new(E_ACCESSDENIED, format!("formato {}", f.0)));
                }
            };
            if let Some(f) = formato {
                self.traduzir(traducao, f, &servem, t).inspect_err(|_| serve = false)?;
            }
            for l in &servem {
                if formato.is_none() {
                    unsafe { self.context.CopyResource(&l.imagem, t) };
                }
                l.copiada.store(clock::now(), Ordering::Relaxed);
                l.falta.store(false, Ordering::Relaxed);
            }
            Ok(())
        });
        if medida != self.tamanho {
            (c.amd, c.acabou) = (None, true);
        } else if let Err(e) = r {
            log!("video: a captura da AMD parou: {e}");
            (c.amd, c.traducao) = (None, None);
            c.amd_falhas = if serve { c.amd_falhas + 1 } else { 3 };
            return false;
        }
        true
    }

    fn traduzir(&self, atual: &mut Option<Traducao>, formato: DXGI_FORMAT, para: &[Arc<Leitor>], t: &ID3D11Texture2D) -> Result<()> {
        let quem = || para.iter().map(|l| l.imagem.as_raw() as usize);
        if atual.as_ref().is_none_or(|a| a.formato != formato || !a.para.iter().copied().eq(quem())) {
            log!("video: o jogo desenha no formato {}", formato.0);
            let meio = texture(&self.device, self.tamanho.0, self.tamanho.1, formato, D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE)?;
            let saidas: Vec<_> = para.iter().map(|l| l.imagem.clone()).collect();
            let conversor = Converter::new(&self.device, &self.context, &[&meio], self.tamanho, &saidas, self.tamanho, 60, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
            conversor.em_rgb();
            *atual = Some(Traducao { formato, meio, conversor, para: quem().collect() });
        }
        let a = atual.as_ref().unwrap();
        unsafe { self.context.CopyResource(&a.meio, t) };
        (0..para.len()).try_for_each(|i| a.conversor.convert(0, i))
    }

    fn mouse(&self) -> Option<(i32, i32)> {
        self.copias.lock().mouse
    }
}

impl Leitor {
    /// A imagem da tela serve agora? Conferido na hora de copiar: a área de trabalho nunca entra no lugar do jogo.
    fn serve(&self) -> bool {
        match self.quer.load(Ordering::Relaxed) {
            SEMPRE => true,
            SO_COM_O_JOGO => crate::jogo::ocupa(&self.tela),
            _ => false,
        }
    }

    /// A tela passou a interessar agora, e ela pode estar parada.
    fn pedir(&self) {
        self.desde.store(clock::now(), Ordering::Relaxed);
        self.falta.store(true, Ordering::Relaxed);
    }
}

/// Thread entry point. Restarts the session on errors until `stop` is set.
/// `ring`: para onde vai a imagem dos clipes e da gravação. Sem ela, só a live e a prévia recebem.
pub fn run(cfg: VideoConfig, ring: Option<Arc<Mutex<Ring>>>, stop: Arc<AtomicBool>, status: Arc<Mutex<String>>) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let _ = windows::Win32::System::Threading::SetThreadPriority(
            windows::Win32::System::Threading::GetCurrentThread(),
            windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST,
        );
    }
    let _relogio = crate::util::RelogioFino::pedir();
    while !stop.load(Ordering::Relaxed) {
        match session(&cfg, ring.as_deref(), &stop, &status) {
            Ok(Session::Stopped) => break,
            // A game switched resolution: start over right away, so the
            // buffer barely misses a beat.
            Ok(Session::ModeChanged) => log!("video: display mode changed, restarting"),
            Err(e) => {
                log!("video: session ended: {e}");
                crate::amd::parou(&e);
                *status.lock() = format!("Video error: {}", e.message());
                // Back off a bit so a persistent failure doesn't spin.
                for _ in 0..20 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    crate::rt::thread::sleep_ms(100);
                }
            }
        }
    }
}

enum Session {
    Stopped,
    ModeChanged,
}

pub fn criar(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device = None;
    let mut context = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    let device = device.unwrap();
    let context = context.unwrap();
    unsafe {
        // The encoder MFT uses this device from its own threads.
        let _ = device.cast::<ID3D11Multithread>()?.SetMultithreadProtected(true);
        // Ask for GPU priority so heavy games don't starve capture. Best effort.
        let _ = device.cast::<IDXGIDevice>()?.SetGPUThreadPriority(7);
    }
    Ok((device, context))
}

/// A placa de vídeo da tela gravada, para a câmera usar o codificador dela.
pub fn dispositivo() -> Result<(ID3D11Device, ID3D11DeviceContext, LUID)> {
    let m = monitors()?.into_iter().next().ok_or_else(|| windows::core::Error::new(E_ACCESSDENIED, "no monitors found"))?;
    let (d, c) = criar(&m.adapter)?;
    Ok((d, c, unsafe { m.adapter.GetDesc1()?.AdapterLuid }))
}

fn session(cfg: &VideoConfig, ring: Option<&Mutex<Ring>>, stop: &AtomicBool, status: &Mutex<String>) -> Result<Session> {
    let uso = cfg.uso;
    let tela = Tela::pegar(cfg.monitor)?;
    let (device, context, output) = (tela.device.clone(), tela.context.clone(), &tela.output);
    let leitor = tela.entrar()?;
    let frame = &leitor.imagem;
    let (src_w, src_h) = tela.tamanho;
    let stretched = if cfg.keep_stretched { stretched_size(output, (src_w, src_h)) } else { None };
    let (base_w, base_h) = stretched.unwrap_or((src_w, src_h));
    let (out_w, out_h) = output_size(base_w, base_h, cfg.height);
    if stretched.is_some() {
        log!("video: the screen runs at {src_w}x{src_h}, recording it stretched to {base_w}x{base_h}");
    }

    let pool: Vec<ID3D11Texture2D> = (0..POOL)
        .map(|_| {
            texture(&device, out_w, out_h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET | D3D11_BIND_VIDEO_ENCODER)
                .or_else(|_| texture(&device, out_w, out_h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
        })
        .collect::<Result<_>>()?;
    let converter =
        Converter::new(&device, &context, &[frame], (src_w, src_h), &pool, (out_w, out_h), cfg.fps, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
    let medidas = Medidas { tela: unsafe { output.GetDesc()? }.DesktopCoordinates, de: (src_w, src_h), pool: &pool, para: (out_w, out_h), fps: cfg.fps };
    let mut cena = Cena::nova(mostrar::atual(uso), &device, &context, &medidas, true)?;
    let mut proxima: Option<Cena> = None;
    let mut webcam = Webcam::default();

    // One keyframe per second: clips start at most 1s earlier than asked.
    let settings = EncoderSettings { width: out_w, height: out_h, fps: cfg.fps, bitrate: cfg.bitrate, gop: cfg.fps, firme: false };
    let mut encoder = ring.map(|_| H264Encoder::new(&device, tela.placa, &settings)).transpose()?;
    let mut live: Option<Transmissao> = None;
    let mut da_live: Option<Arc<crate::live::Live>> = None;
    let (mut previa, mut cola) = (crate::previa::Copia::default(), Cola::default());

    if let (Some(r), Some(e)) = (ring, &encoder) {
        r.lock().set_format(VideoFormat { width: out_w, height: out_h, fps: cfg.fps, seq_header: e.sequence_header().unwrap_or_default() });
        *status.lock() = format!("Recording {out_h}p{} with {}", cfg.fps, e.name);
    }
    log!("video ({}): capturing {src_w}x{src_h} -> {out_w}x{out_h} @ {} fps, {} kbps", uso.id(), cfg.fps, if encoder.is_some() { cfg.bitrate / 1000 } else { 0 });

    let timer =
        unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)? };
    let interval = SECOND as f64 / cfg.fps as f64;
    let start = clock::now();
    let mut tick: i64 = 0;
    let mut next_surface = 0;
    let mut dropped = 0u64;
    // A frame that was due while the encoder was busy, waiting to go in.
    let mut pending: Option<i64> = None;

    let mut on_packet = |p| {
        if let Some(r) = ring {
            r.lock().push_video(p);
        }
    };
    let mut on_seq = |s| {
        if let Some(r) = ring {
            r.lock().update_seq_header(s);
        }
    };

    let mut quer_direto = uso != Uso::Live && encoder.as_ref().is_some_and(H264Encoder::da_amd) && crate::amd::pode(&device, "direto");
    let mut direto: Option<Arc<crate::amd::Codificador>> = None;
    let mut indo_direto = false;
    let (mut conferido, mut outro_cabecalho) = (false, false);

    while !stop.load(Ordering::Relaxed) {
        // A pessoa trocou o que aparece.
        let quer = mostrar::atual(uso);
        if quer == cena.vista {
            proxima = None;
        } else if proxima.as_ref().is_none_or(|p| p.vista != quer) {
            match Cena::nova(quer, &device, &context, &medidas, false) {
                Ok(c) => proxima = Some(c),
                Err(e) => {
                    log!("video: a troca de imagem falhou: {e}");
                    proxima = None;
                    mostrar::voltar(uso);
                }
            }
            if quer == Vista::Tela {
                leitor.pedir();
            }
        }

        // 1. Grab the newest desktop image if there is one.
        leitor.quer.store([Some(&cena), proxima.as_ref()].into_iter().flatten().map(Cena::precisa).max().unwrap_or(NADA), Ordering::Relaxed);
        let pts = start + (tick as f64 * interval) as i64;
        let pode = quer_direto && proxima.is_none() && pending.is_none()
            && cena.olhar.as_ref().is_some_and(|o| o.pela_tela)
            && !crate::camera::na_imagem(uso)
            && !crate::previa::querem(uso);
        let foi_direto = pode && {
            if !indo_direto {
                // O que já foi entregue sai antes, para os quadros ficarem em ordem.
                let fim = clock::now() + SECOND / 20;
                while encoder.as_ref().is_some_and(|e| !e.vazio()) && clock::now() < fim {
                    encoder.as_mut().unwrap().poll(&mut on_packet, &mut on_seq)?;
                    crate::rt::thread::sleep_ms(1);
                }
                if let Some(d) = &direto {
                    d.comecar();
                }
            }
            let antes = direto.as_ref().map(Arc::as_ptr);
            let r = tela.direto(&leitor, &mut direto, &settings, pts, interval as i64);
            conferido &= direto.as_ref().map(Arc::as_ptr) == antes;
            r.unwrap_or_else(|e| {
                log!("video: o caminho direto fica desligado: {e}");
                (quer_direto, direto) = (false, None);
                false
            })
        };
        if let Some(d) = &direto {
            let fim = clock::now() + SECOND / 20;
            loop {
                d.ler(|pts, key, data| {
                    // O arquivo tem um cabeçalho só, o do codificador comum: os quadros deste precisam abrir com ele.
                    conferido |= encoder.as_ref().and_then(H264Encoder::sequence_header).is_some_and(|c| {
                        if cfg!(debug_assertions) && !conferido {
                            log!("video: cabecalho igual ao comum: {}", data.windows(c.len()).take(64).any(|x| x == c));
                        }
                        crate::mux::mesmo_cabecalho(&c, data)
                    });
                    if conferido {
                        on_packet(crate::ring::Packet { pts, key, data: data.to_vec() });
                    } else {
                        outro_cabecalho = true;
                    }
                })?;
                if foi_direto || !indo_direto || d.vazio() || clock::now() > fim {
                    break;
                }
                crate::rt::thread::sleep_ms(1);
            }
        }
        if core::mem::take(&mut outro_cabecalho) {
            log!("video: o caminho direto fica desligado: outro cabecalho");
            (direto, quer_direto) = (None, false);
        }
        if indo_direto && !foi_direto {
            encoder.as_ref().inspect(|e| e.comecar());
            tela.voltar(&leitor);
        }
        indo_direto = foi_direto;
        if !foi_direto && !tela.buscar()? {
            return Ok(Session::ModeChanged);
        }
        let copiada = leitor.copiada.load(Ordering::Relaxed);
        for c in [Some(&mut cena), proxima.as_mut()].into_iter().flatten() {
            c.copiada = copiada;
            if let Some(o) = &mut c.olhar {
                o.copiada = copiada;
            }
            if let Some((m, _)) = &mut c.mouse {
                m.lugar = tela.mouse();
            }
        }

        // A live começa e termina com a prévia dela já andando.
        let agora = crate::live::atual().filter(|_| uso == Uso::Live);
        if agora.as_ref().map(Arc::as_ptr) != da_live.as_ref().map(Arc::as_ptr) {
            live = agora.as_ref().and_then(|l| {
                let t = Transmissao::nova(l, Fonte::Jogo, &device, &context, tela.placa, &pool, (out_w, out_h), cfg.fps);
                t.inspect_err(|e| log!("live: nao comecou: {e}")).ok()
            });
            da_live = agora;
        }

        let mut vista = cena.olhar(&device, &context, &medidas);
        if let Some(p) = &mut proxima {
            let v = p.olhar(&device, &context, &medidas);
            let demorou = clock::now() - p.desde > 2 * SECOND;
            if p.pronta(v) || demorou && !matches!(p.vista, Vista::Janela(_)) {
                log!("video: trocou em {} ms", (clock::now() - p.desde) / 10_000);
                cena = proxima.take().unwrap();
                vista = v;
            } else if demorou {
                // A janela escolhida não deixa copiar ou está minimizada: fica o que estava.
                log!("video: a janela escolhida nao veio");
                mostrar::falhou(uso, cena.vista);
            }
        }
        // Da tela inteira não há o que conferir.
        let a_vista = vista.is_none_or(|v| v.1);
        let da_janela = vista.is_some_and(|v| v.0);

        // 2. Feed the encoder.
        let mut encode = |encoder: &mut Option<H264Encoder>, live: &mut Option<Transmissao>, pts: i64| -> Result<()> {
            match cena.mouse.as_ref().filter(|m| m.0.lugar.is_some()) {
                Some((m, c)) => {
                    m.desenhar(&context, frame)?;
                    c.convert(0, next_surface)?;
                }
                None => match cena.olhar.as_ref().and_then(|o| o.pronta.as_ref()).filter(|_| da_janela) {
                    Some((_, _, c)) => c.convert(0, next_surface)?,
                    None => converter.convert(0, next_surface)?,
                },
            }
            if !crate::camera::na_imagem(uso) {
                webcam = Webcam::default();
            } else if !webcam.falhou {
                // Um problema na webcam não pode derrubar a gravação do jogo.
                if let Err(e) = webcam.colar(&device, &context, &pool, (out_w, out_h), cfg.fps, next_surface, uso) {
                    log!("video: a webcam nao entrou na imagem: {e}");
                    webcam = Webcam { falhou: true, ..Default::default() };
                }
            }
            if uso == Uso::Live {
                cola.colar(&device, &context, &pool[next_surface], (out_w, out_h));
            }
            if let Some(e) = encoder {
                e.submit(&pool[next_surface], pts, interval as i64)?;
            }
            // Antes da live, a prévia mostra o que iria ao ar; durante ela, só o que está indo.
            let mut aparece = a_vista;
            if let Some(l) = live.as_mut() {
                l.live.fora.store(!a_vista, Ordering::Relaxed);
                if let Err(e) = if a_vista { l.quadro(&pool, next_surface, pts) } else { Ok(()) } {
                    log!("live: a imagem parou: {e}");
                    *live = None;
                } else {
                    aparece &= !l.live.volto();
                }
            }
            // Sem ninguém olhando, a chamada só solta o que a prévia usava.
            if aparece || !crate::previa::querem(uso) {
                previa.quadro(&device, &context, &pool, (out_w, out_h), next_surface, uso);
            }
            next_surface = (next_surface + 1) % POOL;
            Ok(())
        };
        if let Some(e) = &mut encoder {
            e.poll(&mut on_packet, &mut on_seq)?;
        }
        // Só para a prévia, metade dos quadros basta.
        if !foi_direto && (copiada > 0 || da_janela) && (encoder.is_some() || live.is_some() || tick % 2 == 0) {
            if pending.take().is_some() {
                // The encoder never got to the last one.
                dropped += 1;
                if dropped.is_power_of_two() {
                    log!("video: encoder busy, dropped {dropped} frames so far");
                }
            }
            if encoder.as_ref().is_none_or(H264Encoder::wants_input) {
                encode(&mut encoder, &mut live, pts)?;
            } else {
                pending = Some(pts);
            }
        }
        if let Some(e) = &mut encoder {
            e.poll(&mut on_packet, &mut on_seq)?;
        }

        // 3. Sleep until the next frame is due. If we fell behind (system hitch),
        // skip ahead instead of trying to catch up with a burst of frames.
        tick += 1;
        let now = clock::now();
        let behind = ((now - start) as f64 / interval) as i64;
        if behind > tick + 2 {
            tick = behind + 1;
        }
        let due = start + (tick as f64 * interval) as i64;
        loop {
            // At high frame rates the encoder often asks for the next frame
            // just after it was due, so keep checking until the next one.
            if let Some(e) = encoder.as_mut().filter(|_| pending.is_some()) {
                e.poll(&mut on_packet, &mut on_seq)?;
                if e.wants_input() {
                    encode(&mut encoder, &mut live, pending.take().unwrap())?;
                    encoder.as_mut().unwrap().poll(&mut on_packet, &mut on_seq)?;
                }
            }
            if let Some(Err(e)) = live.as_mut().filter(|l| l.esperando()).map(|l| l.entregar(&pool)) {
                log!("live: a imagem parou: {e}");
                live = None;
            }
            let wait = due - clock::now();
            if wait <= 0 {
                break;
            }
            let step = if pending.is_some() || live.as_ref().is_some_and(Transmissao::esperando) { wait.min(SECOND / 2000) } else { wait };
            unsafe {
                // Negative = relative time in 100ns units.
                SetWaitableTimer(timer, &-step, 0, None, None, false)?;
                WaitForSingleObject(timer, INFINITE);
            }
        }
    }
    unsafe {
        let _ = windows::Win32::Foundation::CloseHandle(timer);
    }
    drop(encoder);
    log!("video ({}): terminou", uso.id());
    Ok(Session::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Clipe, gravação e live leem a mesma cópia da tela, e quem chega depois também recebe a tela parada.
    #[test]
    #[ignore = "precisa de uma tela"]
    fn a_mesma_tela_serve_aos_tres() {
        let t = Tela::pegar(0).unwrap();
        assert!(Arc::ptr_eq(&t, &Tela::pegar(0).unwrap()));
        let mut v = Vec::new();
        for _ in 0..3 {
            let l = Tela::pegar(0).unwrap().entrar().unwrap();
            l.quer.store(SEMPRE, Ordering::Relaxed);
            v.push(l);
            for _ in 0..60 {
                assert!(t.buscar().unwrap());
                crate::rt::thread::sleep_ms(10);
            }
            assert!(v.iter().all(|l| l.copiada.load(Ordering::Relaxed) > 0));
        }
        v[0].quer.store(NADA, Ordering::Relaxed);
        let antes = v[0].copiada.load(Ordering::Relaxed);
        (0..20).for_each(|_| { t.buscar().unwrap(); crate::rt::thread::sleep_ms(10) });
        assert_eq!(v[0].copiada.load(Ordering::Relaxed), antes);
    }

    #[test]
    fn keeps_the_shape_and_fits_the_encoder() {
        assert_eq!(output_size(1920, 1080, 720), (1280, 720));
        assert_eq!(output_size(1920, 1080, 2160), (1920, 1080));
        assert_eq!(output_size(3440, 1440, 1080), (2580, 1080));
        assert_eq!(output_size(5120, 1440, 0), (4096, 1152));
        assert_eq!(output_size(3840, 2160, 2160), (3840, 2160));
    }

    #[test]
    fn stretches_game_resolutions_to_the_screen() {
        let hd = (1920, 1080);
        // Nothing to do at the desktop resolution.
        assert_eq!(stretch(hd, hd, hd), None);
        // A game switched a 1080p screen to 4:3: record what the player sees.
        assert_eq!(stretch((1280, 960), hd, hd), Some(hd));
        // Same shape but smaller: still recorded at the desktop size, so the
        // replay buffer survives the switch.
        assert_eq!(stretch((1280, 720), hd, hd), Some(hd));
        // The desktop itself set to stretched 4:3 on a 16:9 panel.
        assert_eq!(stretch((1280, 960), (1280, 960), hd), Some((1706, 960)));
        // Rotated screens are left alone.
        assert_eq!(stretch((1080, 1920), (1080, 1920), hd), None);
    }
}
