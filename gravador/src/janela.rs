//! A imagem só da janela do jogo, mesmo com outra por cima. Quem copia é o Windows: nada é aberto nem lido
//! dentro do jogo. Minimizado, o jogo não desenha, e não há imagem nova.
//!
//! O caminho leve é o Windows.Graphics.Capture, que fica na placa de vídeo. Ele depende do serviço CaptureService,
//! que muitos "otimizadores" desativam; sem ele, vale o PrintWindow, em linha própria, que usa o processador.

use crate::rt::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::{Duration, Instant};
use windows::Foundation::TimeSpan;
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{ERROR_SERVICE_DISABLED, HWND, POINT, RECT};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WindowFromPoint};
use windows::core::{Interface, Result, factory};

/// Uma imagem nova do jogo.
pub enum Imagem<'a> {
    /// Na placa de vídeo, com o pedaço que é o jogo, sem a barra de título.
    Placa(&'a ID3D11Texture2D, D3D11_BOX),
    /// Na memória, em BGRA.
    Memoria(&'a [u8], (u32, u32)),
}

pub struct Janela {
    pub hwnd: isize,
    meio: Meio,
}

enum Meio {
    Placa(Placa),
    Memoria(Memoria),
}

/// Este PC está sem o serviço de captura do Windows: o caminho leve não funciona com janela nenhuma.
static SEM_SERVICO: AtomicBool = AtomicBool::new(false);

impl Janela {
    /// `mouse`: o ponteiro entra na imagem. No jogo, quem desenha o dele é o próprio jogo.
    pub fn abrir(device: &ID3D11Device, hwnd: isize, fps: u32, mouse: bool) -> Self {
        if !SEM_SERVICO.load(Relaxed) {
            match Placa::abrir(device, hwnd, fps, mouse) {
                Ok(p) => return Self { hwnd, meio: Meio::Placa(p) },
                Err(e) => {
                    log!("video: copia da janela pelo processador ({e})");
                    // Uma janela que acabou de fechar também dá erro, e a próxima merece o caminho leve.
                    SEM_SERVICO.store(e.code() == ERROR_SERVICE_DISABLED.to_hresult(), Relaxed);
                }
            }
        }
        Self { hwnd, meio: Meio::Memoria(Memoria::abrir(hwnd, fps)) }
    }

    /// Entrega a imagem mais nova, se houver.
    pub fn ler(&mut self, usar: impl FnOnce(Imagem) -> Result<()>) -> Result<bool> {
        match &mut self.meio {
            Meio::Placa(p) => p.ler(usar),
            Meio::Memoria(m) => m.ler(usar),
        }
    }
}

#[derive(Default)]
struct Quadro {
    bytes: Vec<u8>,
    tamanho: (u32, u32),
    novo: bool,
}

struct Memoria {
    quadro: Arc<Mutex<Quadro>>,
    parar: Arc<AtomicBool>,
}

impl Drop for Memoria {
    fn drop(&mut self) {
        // Sem esperar: um jogo travado seguraria a cópia, e a gravação não pode parar por isso.
        self.parar.store(true, Relaxed);
    }
}

impl Memoria {
    fn abrir(hwnd: isize, fps: u32) -> Self {
        let (quadro, parar) = (Arc::<Mutex<Quadro>>::default(), Arc::<AtomicBool>::default());
        let (q, p) = (quadro.clone(), parar.clone());
        std::thread::spawn(move || {
            let passo = Duration::from_secs(1) / fps.clamp(1, COPIAS);
            let mut folha: Option<Folha> = None;
            let mut bytes = Vec::new();
            let mut vez = Instant::now();
            while !p.load(Relaxed) {
                let mut c = RECT::default();
                let _ = unsafe { GetClientRect(HWND(hwnd as _), &mut c) };
                if c.right >= 16 && c.bottom >= 16 && !minimizada(hwnd) {
                    let t = (c.right as u32, c.bottom as u32);
                    if folha.as_ref().is_none_or(|f| f.tamanho != t) {
                        folha = Folha::nova(t);
                    }
                    if let Some(f) = folha.as_ref().filter(|f| f.copiar(hwnd)) {
                        f.passar(&mut bytes);
                        let mut q = q.lock();
                        std::mem::swap(&mut q.bytes, &mut bytes);
                        (q.tamanho, q.novo) = (t, true);
                    }
                }
                vez = (vez + passo).max(Instant::now());
                std::thread::sleep(vez.saturating_duration_since(Instant::now()).max(Duration::from_millis(1)));
            }
        });
        Self { quadro, parar }
    }

    fn ler(&mut self, usar: impl FnOnce(Imagem) -> Result<()>) -> Result<bool> {
        let mut q = self.quadro.lock();
        if !std::mem::take(&mut q.novo) {
            return Ok(false);
        }
        usar(Imagem::Memoria(&q.bytes, q.tamanho)).map(|_| true)
    }
}

/// Cópias por segundo pelo processador.
const COPIAS: u32 = 60;

/// Onde o Windows desenha a cópia da janela.
struct Folha {
    dc: HDC,
    mapa: HBITMAP,
    antes: HGDIOBJ,
    bits: *const u32,
    tamanho: (u32, u32),
}

impl Drop for Folha {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.antes);
            let _ = DeleteObject(self.mapa.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

impl Folha {
    fn nova(tamanho: (u32, u32)) -> Option<Self> {
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: tamanho.0 as i32,
                biHeight: -(tamanho.1 as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        unsafe {
            let mut bits = core::ptr::null_mut();
            let mapa = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            let dc = CreateCompatibleDC(None);
            let antes = SelectObject(dc, mapa.into());
            Some(Self { dc, mapa, antes, bits: bits as _, tamanho })
        }
    }

    fn copiar(&self, hwnd: isize) -> bool {
        // Só a parte do jogo (1), com o que a placa de vídeo desenhou (2).
        unsafe { PrintWindow(HWND(hwnd as _), self.dc, PRINT_WINDOW_FLAGS(3)).as_bool() }
    }

    fn passar(&self, para: &mut Vec<u8>) {
        let n = (self.tamanho.0 * self.tamanho.1) as usize;
        para.resize(n * 4, 0);
        let de = unsafe { std::slice::from_raw_parts(self.bits, n) };
        // O Windows deixa a transparência zerada.
        for (p, c) in para.chunks_exact_mut(4).zip(de) {
            p.copy_from_slice(&(c | 0xff00_0000).to_le_bytes());
        }
    }
}

struct Placa {
    hwnd: isize,
    aparelho: IDirect3DDevice,
    quadros: Direct3D11CaptureFramePool,
    sessao: GraphicsCaptureSession,
    tamanho: SizeInt32,
}

impl Drop for Placa {
    fn drop(&mut self) {
        let _ = self.sessao.Close();
        let _ = self.quadros.Close();
    }
}

impl Placa {
    fn abrir(device: &ID3D11Device, hwnd: isize, fps: u32, mouse: bool) -> Result<Self> {
        let formato = DirectXPixelFormat::B8G8R8A8UIntNormalized;
        let aparelho: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)? }.cast()?;
        let item: GraphicsCaptureItem = unsafe { factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?.CreateForWindow(HWND(hwnd as _))? };
        let tamanho = item.Size()?;
        let quadros = Direct3D11CaptureFramePool::CreateFreeThreaded(&aparelho, formato, 2, tamanho)?;
        let sessao = quadros.CreateCaptureSession(&item)?;
        // O que o Windows desta pessoa não tiver fica como ele decidir.
        let _ = sessao.SetIsCursorCaptureEnabled(mouse);
        if let Err(e) = sessao.SetIsBorderRequired(false) {
            log!("video: o Windows vai mostrar uma borda em volta do jogo ({e})");
        }
        let _ = sessao.SetMinUpdateInterval(TimeSpan { Duration: 5_000_000 / fps.max(1) as i64 });
        sessao.StartCapture()?;
        Ok(Self { hwnd, aparelho, quadros, sessao, tamanho })
    }

    fn ler(&mut self, usar: impl FnOnce(Imagem) -> Result<()>) -> Result<bool> {
        let mut novo = None;
        while let Ok(q) = self.quadros.TryGetNextFrame() {
            if let Some(velho) = novo.replace(q) {
                let _ = velho.Close();
            }
        }
        let Some(q) = novo else { return Ok(false) };
        let t = q.ContentSize()?;
        let mesmo = t == self.tamanho;
        // Ao minimizar, a última imagem ainda vem, mas já sem a medida do jogo: iria com a barra de título.
        let serve = mesmo && !minimizada(self.hwnd);
        if serve {
            let textura: ID3D11Texture2D = unsafe { q.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()? };
            usar(Imagem::Placa(&textura, area_do_jogo(self.hwnd, (t.Width, t.Height))))?;
        }
        q.Close()?;
        if !mesmo && t.Width > 0 && t.Height > 0 {
            self.tamanho = t;
            self.quadros.Recreate(&self.aparelho, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, t)?;
        }
        Ok(serve)
    }
}

pub fn minimizada(hwnd: isize) -> bool {
    unsafe { IsIconic(HWND(hwnd as _)).as_bool() }
}

/// A janela, sem a sombra em volta.
fn borda(hwnd: isize) -> Option<RECT> {
    let mut r = RECT::default();
    unsafe { DwmGetWindowAttribute(HWND(hwnd as _), DWMWA_EXTENDED_FRAME_BOUNDS, &mut r as *mut _ as _, size_of::<RECT>() as u32).ok()? };
    Some(r)
}

/// A janela está mesmo à mostra, com o meio da tela sendo dela? Enquanto um jogo carrega, a janela dele pode já ter o
/// tamanho certo e estar na frente, mas ainda invisível: quem aparece é o que está atrás.
pub fn a_mostra(hwnd: isize, tela: &RECT) -> bool {
    let h = HWND(hwnd as _);
    let (mut escondida, mut dela, mut do_meio) = (0u32, 0u32, 0u32);
    unsafe {
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut escondida as *mut _ as _, size_of::<u32>() as u32);
        if escondida != 0 || !IsWindowVisible(h).as_bool() || minimizada(hwnd) {
            return false;
        }
        GetWindowThreadProcessId(h, Some(&mut dela));
        let meio = POINT { x: (tela.left + tela.right) / 2, y: (tela.top + tela.bottom) / 2 };
        GetWindowThreadProcessId(WindowFromPoint(meio), Some(&mut do_meio));
    }
    dela != 0 && dela == do_meio
}

/// O jogo ocupa esta tela inteira?
pub fn cobre(hwnd: isize, tela: &RECT) -> bool {
    borda(hwnd).is_some_and(|r| r.left <= tela.left && r.top <= tela.top && r.right >= tela.right && r.bottom >= tela.bottom)
}

fn area_do_jogo(hwnd: isize, inteira: (i32, i32)) -> D3D11_BOX {
    let (mut c, mut p) = (RECT::default(), POINT::default());
    let h = HWND(hwnd as _);
    let ok = unsafe { GetClientRect(h, &mut c).is_ok() && ClientToScreen(h, &mut p).as_bool() };
    let b = borda(hwnd).unwrap_or_default();
    recortar(inteira, if ok { (p.x - b.left, p.y - b.top) } else { (0, 0) }, (c.right, c.bottom))
}

fn recortar((l, a): (i32, i32), (x, y): (i32, i32), (jl, ja): (i32, i32)) -> D3D11_BOX {
    let (x, y) = (x.clamp(0, l), y.clamp(0, a));
    let (d, b) = ((x + jl).min(l), (y + ja).min(a));
    // Sem uma medida que faça sentido, vai a janela toda.
    let (x, y, d, b) = if d - x < 16 || b - y < 16 { (0, 0, l, a) } else { (x, y, d, b) };
    D3D11_BOX { left: x as u32, top: y as u32, front: 0, right: d as u32, bottom: b as u32, back: 1 }
}

/// A imagem inteira dentro da saída, sem esticar: sobra vira faixa preta.
pub fn encaixar((l, a): (u32, u32), (sl, sa): (u32, u32)) -> RECT {
    let (l, a, sl, sa) = (l as i64, a as i64, sl as i64, sa as i64);
    let (w, h) = if l * sa >= a * sl { (sl, (a * sl / l) & !1) } else { ((l * sa / a) & !1, sa) };
    let (x, y) = (((sl - w) / 2) & !1, ((sa - h) / 2) & !1);
    RECT { left: x as i32, top: y as i32, right: (x + w) as i32, bottom: (y + h) as i32 }
}

impl Imagem<'_> {
    pub fn tamanho(&self) -> (u32, u32) {
        match self {
            Self::Placa(_, a) => (a.right - a.left, a.bottom - a.top),
            Self::Memoria(_, t) => *t,
        }
    }

    /// Para uma textura do mesmo tamanho. `subida` é a ponte da memória para a placa, sempre a mesma: com
    /// `UpdateSubresource`, o driver guardaria uma cópia por quadro.
    pub fn copiar(&self, device: &ID3D11Device, context: &ID3D11DeviceContext, para: &ID3D11Texture2D, subida: &mut Option<ID3D11Texture2D>) -> Result<()> {
        unsafe {
            match self {
                Self::Placa(de, area) => context.CopySubresourceRegion(para, 0, 0, 0, 0, *de, 0, Some(area)),
                Self::Memoria(b, (l, a)) => {
                    if subida.is_none() {
                        let mut d = D3D11_TEXTURE2D_DESC::default();
                        para.GetDesc(&mut d);
                        (d.Usage, d.BindFlags, d.CPUAccessFlags) = (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_WRITE.0 as u32);
                        device.CreateTexture2D(&d, None, Some(subida))?;
                    }
                    let ponte = subida.as_ref().unwrap();
                    let mut m = D3D11_MAPPED_SUBRESOURCE::default();
                    context.Map(ponte, 0, D3D11_MAP_WRITE, 0, Some(&mut m))?;
                    let linha = *l as usize * 4;
                    for y in 0..*a as usize {
                        std::ptr::copy_nonoverlapping(b[y * linha..][..linha].as_ptr(), (m.pData as *mut u8).add(y * m.RowPitch as usize), linha);
                    }
                    context.Unmap(ponte, 0);
                    context.CopyResource(para, ponte);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn tira_a_barra_de_titulo() {
        let v = |b: D3D11_BOX| (b.left, b.top, b.right, b.bottom);
        assert_eq!(v(recortar((1282, 752), (1, 31), (1280, 720))), (1, 31, 1281, 751));
        assert_eq!(v(recortar((1920, 1080), (0, 0), (1920, 1080))), (0, 0, 1920, 1080));
        assert_eq!(v(recortar((800, 600), (0, 0), (0, 0))), (0, 0, 800, 600));
        assert_eq!(v(recortar((800, 600), (-5, 0), (900, 600))), (0, 0, 800, 600));
    }

    #[test]
    fn cabe_sem_esticar() {
        let v = |r: RECT| (r.left, r.top, r.right, r.bottom);
        assert_eq!(v(encaixar((1280, 720), (1920, 1080))), (0, 0, 1920, 1080));
        assert_eq!(v(encaixar((1024, 768), (1920, 1080))), (240, 0, 1680, 1080));
        assert_eq!(v(encaixar((2560, 1080), (1920, 1080))), (0, 134, 1920, 944));
    }
}
