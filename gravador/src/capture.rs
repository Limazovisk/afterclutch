// De github.com/veyzyn/bufferless (licença MIT, ver LICENCA-bufferless.txt). Alterado para o AfterClutch.
//! Video pipeline: desktop duplication -> GPU colour conversion/scaling ->
//! hardware encoder -> ring buffer. Runs on its own thread at a fixed frame
//! rate; if the screen hasn't changed we just re-encode the last frame.

use crate::prelude::*;

use alloc::sync::Arc;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, Ordering};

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
use crate::mostrar::{self, Vista};
use crate::ring::{Ring, VideoFormat};

#[derive(Clone)]
pub struct VideoConfig {
    pub monitor: usize,
    pub fps: u32,
    pub bitrate: u32,
    /// Output height, or 0 for native resolution.
    pub height: u32,
    /// Record at the desktop size and the panel's shape when a game switches
    /// the display to another mode (see `stretched_size`).
    pub keep_stretched: bool,
    /// Grava a tela inteira, com o ponteiro do mouse, e não só o jogo.
    pub desktop: bool,
    /// A webcam que entra na imagem, por cima do jogo.
    pub webcam: Option<Arc<crate::camera::Ultima>>,
}

pub struct MonitorInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
}

struct Monitor {
    adapter: IDXGIAdapter1,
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
                out.push(Monitor { adapter: adapter.clone(), output: output.cast()? });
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

/// A webcam colada em cada quadro, no lugar escolhido nos ajustes.
struct Webcam {
    fonte: Arc<crate::camera::Ultima>,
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
    ) -> Result<()> {
        let q = self.fonte.0.lock();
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
        let (e, c, d, b) = crate::camera::onde(*crate::camera::LUGAR.lock(), tamanho, saida);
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
    /// Desde quando espera a primeira cópia da janela.
    espera: Option<i64>,
    /// Última vez que a imagem do jogo estava em dia.
    em_dia: i64,
}

impl Olhar {
    /// `comeco`: a gravação está começando, e a tela com o jogo já serve. Em uma troca, ela ainda pode mostrar outra coisa.
    fn novo(tela: RECT, alvo: Option<isize>, comeco: bool) -> Self {
        let agora = clock::now();
        let ocupa = comeco && alvo.is_none() && crate::jogo::na_frente() && crate::jogo::janela().is_none_or(|j| crate::janela::cobre(j, &tela));
        Self { tela, alvo, pela_tela: false, janela: None, pronta: None, subida: None, desde: ocupa.then_some(agora - SECOND), copiada: 0, tentou: 0, espera: None, em_dia: 0 }
    }

    /// A imagem da tela pode ser usada? Só com o jogo ocupando tudo, ou se a cópia da janela não vem: antes disso,
    /// apareceria o que está em volta dele.
    fn tela_serve(&self) -> bool {
        self.desde.is_some() || self.espera.is_some_and(|e| clock::now() - e > SECOND)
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
        let frente = self.alvo.is_none() && crate::jogo::na_frente();
        self.pela_tela = false;
        let Some(hwnd) = self.alvo.or_else(crate::jogo::janela) else {
            // Jogo na frente sem janela conhecida, ou jogo fechado.
            self.espera = None;
            (self.janela, self.pronta, self.subida) = (None, None, None);
            return (false, frente);
        };
        let ocupa = frente && crate::janela::cobre(hwnd, &self.tela);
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
        self.espera = if self.pronta.is_some() { None } else { self.espera.or(Some(agora)) };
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
        // A cópia da janela ainda não chegou, ou este jogo não deixa: vale a tela, como sempre foi.
        (false, !minimizada && (frente && self.tela_serve() || agora - self.em_dia < SECOND))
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

    /// Fora do jogo, repete a última imagem dele: a área de trabalho não entra no clipe.
    fn usa_a_tela(&self) -> bool {
        match self.vista {
            Vista::Tela => true,
            Vista::Janela(_) => false,
            Vista::Jogo => crate::jogo::na_frente() && self.olhar.as_ref().is_none_or(|o| o.tela_serve() || crate::jogo::janela().is_none()),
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

/// A mesma imagem do clipe, comprimida de novo na taxa da live.
struct Transmissao {
    live: Arc<crate::live::Live>,
    fonte: Fonte,
    /// Desde quando o jogo está na frente. Só a gravação confere isso.
    na_frente: Option<i64>,
    encoder: H264Encoder,
    /// Só quando a live é menor que o clipe. Do mesmo tamanho, os dois leem a mesma textura.
    menor: Option<(Vec<ID3D11Texture2D>, Converter)>,
    /// Com um alerta à vista, a live do tamanho do clipe precisa da imagem dela: o alerta não entra no clipe.
    proprias: Vec<ID3D11Texture2D>,
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    passo: i64,
    proximo: i64,
    /// Quadros prontos à espera do codificador: o lugar no rodízio, a hora, e se a imagem é a cópia com os alertas.
    fila: std::collections::VecDeque<(usize, i64, bool)>,
}

/// Ligar o codificador da live leva mais de 100 ms. Em uma linha à parte, o clipe não perde quadros enquanto isso.
struct Preparo(std::thread::JoinHandle<Leva<Result<Transmissao>>>);

/// Os objetos da placa e do codificador aceitam qualquer linha (`SetMultithreadProtected` e COM em MTA).
struct Leva<T>(T);
unsafe impl<T> Send for Leva<T> {}

impl Preparo {
    fn comecar(
        live: &Arc<crate::live::Live>,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        placa: LUID,
        pool: &[ID3D11Texture2D],
        clipe: (u32, u32),
        fps: u32,
    ) -> Self {
        let tudo = Leva((live.clone(), device.clone(), context.clone(), pool.to_vec()));
        Self(std::thread::spawn(move || {
            let Leva((live, device, context, pool)) = { tudo };
            unsafe {
                let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
            }
            Leva(Transmissao::nova(&live, Fonte::Jogo, &device, &context, placa, &pool, clipe, fps))
        }))
    }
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
        Ok(Self { live: live.clone(), fonte, na_frente: None, encoder, menor, proprias: Vec::new(), device: device.clone(), context: context.clone(), passo: SECOND / fps_live as i64, proximo: 0, fila: Default::default() })
    }

    fn ler(&mut self) -> Result<()> {
        let (l, f) = (&self.live, self.fonte);
        self.encoder.poll(&mut |p| l.imagem(f, p), &mut |c| l.cabeca(f, c))
    }

    /// `a_vista`: o que o `Olhar` respondeu. Com a gravação em "Tela inteira" não há resposta, e só vale o jogo na
    /// frente. Na volta, espera meio segundo: a tela ainda pode mostrar o que havia antes.
    fn vigiar(&mut self, pts: i64, a_vista: Option<bool>) -> bool {
        if let Some(v) = a_vista {
            self.live.fora.store(!v, Ordering::Relaxed);
            return v;
        }
        self.na_frente = if crate::jogo::na_frente() { self.na_frente.or(Some(pts)) } else { None };
        let dentro = self.na_frente.is_some_and(|d| pts - d >= SECOND / 2);
        self.live.fora.store(!dentro, Ordering::Relaxed);
        dentro
    }

    /// `cola`: os alertas. O teste de conexão não leva nenhum.
    fn quadro(&mut self, pool: &[ID3D11Texture2D], vez: usize, pts: i64, cola: Option<&mut Cola>) -> Result<()> {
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
        let cola = cola.filter(|_| crate::fontes::a_vista());
        let copia = cola.is_some();
        let imagem = match &self.menor {
            Some((texturas, c)) => {
                c.convert(vez, vez)?;
                &texturas[vez]
            }
            None if cola.is_some() => {
                if self.proprias.is_empty() {
                    let (w, h) = self.live.tamanho;
                    self.proprias = (0..pool.len()).map(|_| do_codificador(&self.device, w, h)).collect::<Result<_>>()?;
                }
                unsafe { self.context.CopyResource(&self.proprias[vez], &pool[vez]) };
                &self.proprias[vez]
            }
            None => &pool[vez],
        };
        if let Some(c) = cola {
            c.colar(&self.device, &self.context, imagem, self.live.tamanho);
        }
        self.fila.push_back((vez, pts, copia));
        self.entregar(pool)
    }

    /// Entrega ao codificador o que ele já aceita.
    fn entregar(&mut self, pool: &[ID3D11Texture2D]) -> Result<()> {
        self.ler()?;
        while self.encoder.wants_input() {
            let Some((vez, pts, copia)) = self.fila.pop_front() else { break };
            let imagem = match &self.menor {
                Some((texturas, _)) => &texturas[vez],
                None if copia => &self.proprias[vez],
                None => &pool[vez],
            };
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
        t.quadro(&pool, vez, pts, None)?;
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
        t.quadro(&pool, vez, inicio + n * passo, Some(&mut cola))?;
        if live.volto() && !crate::previa::so_a_gravacao() {
            previa.quadro(&device, &context, &pool, (w, h), vez, &mut cola);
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
const POOL: usize = 8;
/// Quantos quadros da live podem esperar pelo codificador. Bem menos que o rodízio, para nenhum ser redesenhado antes.
const ESPERA: usize = 3;

/// Thread entry point. Restarts the session on errors until `stop` is set.
pub fn run(cfg: VideoConfig, ring: Arc<Mutex<Ring>>, stop: Arc<AtomicBool>, status: Arc<Mutex<String>>) {
    unsafe {
        let _ = windows::Win32::System::Com::CoInitializeEx(None, windows::Win32::System::Com::COINIT_MULTITHREADED);
        let _ = windows::Win32::System::Threading::SetThreadPriority(
            windows::Win32::System::Threading::GetCurrentThread(),
            windows::Win32::System::Threading::THREAD_PRIORITY_HIGHEST,
        );
    }
    let _relogio = crate::util::RelogioFino::pedir();
    while !stop.load(Ordering::Relaxed) {
        match session(&cfg, &ring, &stop, &status) {
            Ok(Session::Stopped) => break,
            // A game switched resolution: start over right away, so the
            // buffer barely misses a beat.
            Ok(Session::ModeChanged) => log!("video: display mode changed, restarting"),
            Err(e) => {
                log!("video: session ended: {e}");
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

fn criar(adapter: &IDXGIAdapter1) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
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

fn session(cfg: &VideoConfig, ring: &Mutex<Ring>, stop: &AtomicBool, status: &Mutex<String>) -> Result<Session> {
    let mut list = monitors()?;
    if list.is_empty() {
        return Err(windows::core::Error::new(E_ACCESSDENIED, "no monitors found"));
    }
    let Monitor { adapter, output } = list.swap_remove(cfg.monitor.min(list.len() - 1));
    let adapter_luid: LUID = unsafe { adapter.GetDesc1()?.AdapterLuid };

    let (device, context) = criar(&adapter)?;

    let mut dupl = Some(duplicate(&output, &device)?);
    let ddesc = unsafe { dupl.as_ref().unwrap().GetDesc() };
    let (src_w, src_h) = (ddesc.ModeDesc.Width, ddesc.ModeDesc.Height);
    let stretched = if cfg.keep_stretched { stretched_size(&output, (src_w, src_h)) } else { None };
    let (base_w, base_h) = stretched.unwrap_or((src_w, src_h));
    let (out_w, out_h) = output_size(base_w, base_h, cfg.height);
    if stretched.is_some() {
        log!("video: the screen runs at {src_w}x{src_h}, recording it stretched to {base_w}x{base_h}");
    }

    let frame = texture(
        &device,
        src_w,
        src_h,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        D3D11_BIND_RENDER_TARGET | D3D11_BIND_SHADER_RESOURCE,
    )?;
    let pool: Vec<ID3D11Texture2D> = (0..POOL)
        .map(|_| {
            texture(&device, out_w, out_h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET | D3D11_BIND_VIDEO_ENCODER)
                .or_else(|_| texture(&device, out_w, out_h, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET))
        })
        .collect::<Result<_>>()?;
    let converter =
        Converter::new(&device, &context, &[&frame], (src_w, src_h), &pool, (out_w, out_h), cfg.fps, DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709)?;
    let medidas = Medidas { tela: unsafe { output.GetDesc()? }.DesktopCoordinates, de: (src_w, src_h), pool: &pool, para: (out_w, out_h), fps: cfg.fps };
    let mut cena = Cena::nova(mostrar::atual(cfg.desktop), &device, &context, &medidas, true)?;
    let mut proxima: Option<Cena> = None;
    let mut webcam = cfg.webcam.clone().map(|fonte| Webcam { fonte, pronta: None, numero: 0 });

    // One keyframe per second: clips start at most 1s earlier than asked.
    let settings = EncoderSettings { width: out_w, height: out_h, fps: cfg.fps, bitrate: cfg.bitrate, gop: cfg.fps, firme: false };
    let mut encoder = H264Encoder::new(&device, adapter_luid, &settings)?;
    let mut live: Option<Transmissao> = None;
    let mut preparo: Option<Preparo> = None;
    let mut da_live: Option<Arc<crate::live::Live>> = None;
    let (mut previa, mut cola) = (crate::previa::Copia::default(), Cola::default());

    ring.lock().set_format(VideoFormat {
        width: out_w,
        height: out_h,
        fps: cfg.fps,
        seq_header: encoder.sequence_header().unwrap_or_default(),
    });
    log!("video: capturing {src_w}x{src_h} -> {out_w}x{out_h} @ {} fps, {} kbps", cfg.fps, cfg.bitrate / 1000);
    *status.lock() = format!("Recording {out_h}p{} with {}", cfg.fps, encoder.name);

    let timer =
        unsafe { CreateWaitableTimerExW(None, None, CREATE_WAITABLE_TIMER_HIGH_RESOLUTION, TIMER_ALL_ACCESS.0)? };
    let interval = SECOND as f64 / cfg.fps as f64;
    let start = clock::now();
    let mut tick: i64 = 0;
    let mut next_surface = 0;
    let mut have_frame = false;
    let mut dropped = 0u64;
    // A frame that was due while the encoder was busy, waiting to go in.
    let mut pending: Option<i64> = None;
    let mut last_dupl_attempt = 0i64;

    let mut on_packet = |p| ring.lock().push_video(p);
    let mut on_seq = |s| ring.lock().update_seq_header(s);

    while !stop.load(Ordering::Relaxed) {
        // A pessoa trocou o que aparece.
        let quer = mostrar::atual(cfg.desktop);
        if quer == cena.vista {
            proxima = None;
        } else if proxima.as_ref().is_none_or(|p| p.vista != quer) {
            match Cena::nova(quer, &device, &context, &medidas, false) {
                Ok(c) => proxima = Some(c),
                Err(e) => {
                    log!("video: a troca de imagem falhou: {e}");
                    proxima = None;
                    mostrar::voltar();
                }
            }
            if quer == Vista::Tela {
                // Uma tela parada só é entregue inteira a quem acabou de chegar.
                (dupl, last_dupl_attempt) = (None, 0);
            }
        }

        // 1. Grab the newest desktop image if there is one.
        if let Some(d) = dupl.as_ref() {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource = None;
            match unsafe { d.AcquireNextFrame(0, &mut info, &mut resource) } {
                Ok(()) => {
                    let mut cenas: Vec<_> = [Some(&mut cena), proxima.as_mut()].into_iter().flatten().collect();
                    if info.LastMouseUpdateTime != 0 {
                        let p = info.PointerPosition;
                        for (m, _) in cenas.iter_mut().filter_map(|c| c.mouse.as_mut()) {
                            m.lugar = p.Visible.as_bool().then_some((p.Position.x, p.Position.y));
                        }
                    }
                    if info.LastPresentTime != 0 && cenas.iter().any(|c| c.usa_a_tela()) {
                        if let Some(tex) = resource.and_then(|r| r.cast::<ID3D11Texture2D>().ok()) {
                            unsafe { context.CopyResource(&frame, &tex) };
                            have_frame = true;
                            for c in cenas {
                                c.copiada = clock::now();
                                if let Some(o) = &mut c.olhar {
                                    o.copiada = c.copiada;
                                }
                            }
                        }
                    }
                    unsafe { d.ReleaseFrame()? };
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {}
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST || e.code() == DXGI_ERROR_INVALID_CALL => {
                    // Fullscreen switch, UAC prompt, resolution change... keep
                    // encoding the last frame and try to reattach.
                    log!("video: duplication lost ({e}), reattaching");
                    dupl = None;
                }
                Err(e) => return Err(e),
            }
        } else if clock::now() - last_dupl_attempt > SECOND / 4 {
            last_dupl_attempt = clock::now();
            if let Ok(d) = duplicate(&output, &device) {
                let desc = unsafe { d.GetDesc() };
                if (desc.ModeDesc.Width, desc.ModeDesc.Height) != (src_w, src_h) {
                    // Resolution changed: start over with a fresh pipeline.
                    return Ok(Session::ModeChanged);
                }
                dupl = Some(d);
            }
        }

        // A live pode começar e terminar com a gravação andando. Um problema nela não derruba o clipe.
        let agora = crate::live::atual();
        if agora.as_ref().map(Arc::as_ptr) != da_live.as_ref().map(Arc::as_ptr) {
            live = None;
            preparo = agora.as_ref().map(|l| Preparo::comecar(l, &device, &context, adapter_luid, &pool, (out_w, out_h), cfg.fps));
            da_live = agora;
        }
        if let Some(Preparo(linha)) = preparo.take_if(|p| p.0.is_finished()) {
            live = linha.join().ok().and_then(|Leva(r)| r.inspect_err(|e| log!("live: nao comecou: {e}")).ok());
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
                mostrar::falhou(cena.vista, cfg.desktop);
            }
        }
        // Uma tela inteira pedida agora vai à live; a do ajuste, só com o jogo na frente.
        let a_vista = match cena.vista {
            Vista::Tela => (mostrar::escolhida() == Some(Vista::Tela)).then_some(true),
            _ => vista.map(|v| v.1),
        };
        let da_janela = vista.is_some_and(|v| v.0);

        // 2. Feed the encoder.
        let mut encode = |encoder: &mut H264Encoder, live: &mut Option<Transmissao>, pts: i64| -> Result<()> {
            match cena.mouse.as_ref().filter(|m| m.0.lugar.is_some()) {
                Some((m, c)) => {
                    m.desenhar(&context, &frame)?;
                    c.convert(0, next_surface)?;
                }
                None => match cena.olhar.as_ref().and_then(|o| o.pronta.as_ref()).filter(|_| da_janela) {
                    Some((_, _, c)) => c.convert(0, next_surface)?,
                    None => converter.convert(0, next_surface)?,
                },
            }
            if let Some(w) = webcam.as_mut() {
                // Um problema na webcam não pode derrubar a gravação do jogo.
                if let Err(e) = w.colar(&device, &context, &pool, (out_w, out_h), cfg.fps, next_surface) {
                    log!("video: a webcam nao entrou na imagem: {e}");
                    webcam = None;
                }
            }
            encoder.submit(&pool[next_surface], pts, interval as i64)?;
            // Antes da live, a prévia mostra o que iria ao ar; durante ela, só o que está indo.
            let gravacao = crate::previa::so_a_gravacao();
            let mut aparece = da_live.is_none() && a_vista.unwrap_or_else(crate::jogo::na_frente);
            if let Some(l) = live.as_mut() {
                let r = if l.vigiar(pts, a_vista) { l.quadro(&pool, next_surface, pts, Some(&mut cola)).map(|()| true) } else { Ok(false) };
                match r {
                    Ok(v) => aparece = v && !l.live.volto(),
                    Err(e) => {
                        log!("live: a imagem parou: {e}");
                        *live = None;
                    }
                }
            }
            // Na página do gravador, aparece o que vai para o arquivo, com ou sem live.
            if gravacao {
                aparece = vista.is_none_or(|v| v.1);
            }
            // Sem ninguém olhando, a chamada só solta o que a prévia usava.
            if aparece || !crate::previa::querem() {
                previa.quadro(&device, &context, &pool, (out_w, out_h), next_surface, &mut cola);
            }
            next_surface = (next_surface + 1) % POOL;
            Ok(())
        };
        encoder.poll(&mut on_packet, &mut on_seq)?;
        let pts = start + (tick as f64 * interval) as i64;
        if have_frame || da_janela {
            if pending.take().is_some() {
                // The encoder never got to the last one.
                dropped += 1;
                if dropped.is_power_of_two() {
                    log!("video: encoder busy, dropped {dropped} frames so far");
                }
            }
            if encoder.wants_input() {
                encode(&mut encoder, &mut live, pts)?;
            } else {
                pending = Some(pts);
            }
        }
        encoder.poll(&mut on_packet, &mut on_seq)?;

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
            if pending.is_some() {
                encoder.poll(&mut on_packet, &mut on_seq)?;
                if encoder.wants_input() {
                    encode(&mut encoder, &mut live, pending.take().unwrap())?;
                    encoder.poll(&mut on_packet, &mut on_seq)?;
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
    log!("video: loop exited, releasing encoder");
    drop(encoder);
    log!("video: encoder released");
    Ok(Session::Stopped)
}

#[cfg(test)]
mod tests {
    use super::*;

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
