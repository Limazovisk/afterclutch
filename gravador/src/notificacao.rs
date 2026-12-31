//! Notificação no canto superior direito da tela do jogo, por alguns segundos. É uma janela comum do
//! Windows por cima de tudo: não entra no jogo, não rouba o foco, não recebe cliques e fica de fora da
//! captura, então nunca aparece nos clipes. O desenho usa só o processador, para não disputar a placa.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PCWSTR, Result, w};

const GEIST: &[u8] = include_bytes!("../../ui/fonte/Geist.woff2");

// Medidas em pontos; a escala do Windows entra depois.
const LARGURA: f32 = 296.0;
const ALTURA: f32 = 68.0;
const SOMBRA: f32 = 18.0;
const MARGEM: f32 = 24.0;
const CORRIDA: f32 = 36.0;

const ENTRA: f32 = 0.28;
const FICA: f32 = 3.0;
const SAI: f32 = 0.22;

const PAINEL: u32 = 0x181620;
const CARTAO: u32 = 0x25232d;
const BORDA: u32 = 0x34323e;
pub const TEXTO: u32 = 0xf1f5f9;
pub const SUAVE: u32 = 0xa5a2b2;
pub const ROXO_CLARO: u32 = 0xa566ff;
pub const ROXO_ESCURO: u32 = 0x611fd8;
const CORAL: u32 = 0xff6b6b;
pub const MARFIM: u32 = 0xf5f3ee;

/// A mais nova tira a anterior da tela.
static VEZ: AtomicU32 = AtomicU32::new(0);

pub fn mostrar(titulo: &str, detalhe: &str, ok: bool) {
    let vez = VEZ.fetch_add(1, Ordering::Relaxed) + 1;
    let (titulo, detalhe) = (titulo.to_string(), detalhe.to_string());
    std::thread::spawn(move || {
        if let Err(e) = unsafe { rodar(&titulo, &detalhe, ok, vez) } {
            log!("notificacao: {e}");
        }
        // O desenho do texto deixa alguns MB parados.
        crate::devolver_memoria();
    });
}

pub fn cor(c: u32, a: f32) -> D2D1_COLOR_F {
    let p = |d: u32| ((c >> d) & 255) as f32 / 255.0;
    D2D1_COLOR_F { r: p(16), g: p(8), b: p(0), a }
}

/// Desacelera até parar.
fn chega(t: f32) -> f32 {
    1.0 - (1.0 - t.clamp(0.0, 1.0)).powi(4)
}

struct Desenho {
    alvo: ID2D1DCRenderTarget,
    titulo: IDWriteTextLayout,
    detalhe: IDWriteTextLayout,
    ok: bool,
    dc: HDC,
    mapa: HBITMAP,
    #[cfg_attr(not(test), allow(dead_code))]
    bits: *mut u8,
    tamanho: SIZE,
}

impl Drop for Desenho {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.dc);
            let _ = DeleteObject(self.mapa.into());
        }
    }
}

/// A Geist que já vem no programa, sem instalar nada no Windows.
pub unsafe fn geist(dw: &IDWriteFactory5) -> Result<IDWriteFontCollection> {
    unsafe {
        let aberta = dw.UnpackFontFile(DWRITE_CONTAINER_TYPE_WOFF2, GEIST.as_ptr() as _, GEIST.len() as u32)?;
        let n = aberta.GetFileSize()?;
        let (mut dados, mut contexto) = (core::ptr::null_mut(), core::ptr::null_mut());
        aberta.ReadFileFragment(&mut dados, 0, n, &mut contexto)?;
        let memoria = dw.CreateInMemoryFontFileLoader()?;
        dw.RegisterFontFileLoader(&memoria)?;
        let arquivo = memoria.CreateInMemoryFontFileReference(dw, dados, n as u32, None);
        aberta.ReleaseFileFragment(contexto);
        let monta = dw.CreateFontSetBuilder()?;
        monta.AddFontFile(&arquivo?)?;
        dw.CreateFontCollectionFromFontSet(&monta.CreateFontSet()?)?.cast()
    }
}

impl Desenho {
    unsafe fn novo(titulo: &str, detalhe: &str, ok: bool, dpi: u32) -> Result<Self> {
        unsafe {
            let px = |v: f32| (v * dpi as f32 / 96.0).round() as i32;
            let tamanho = SIZE { cx: px(LARGURA + 2.0 * SOMBRA), cy: px(ALTURA + 2.0 * SOMBRA) };
            let dw: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED)?;
            let colecao = geist(&dw).inspect_err(|e| log!("notificacao: sem a Geist ({e})")).ok();
            let familia = if colecao.is_some() { w!("Geist") } else { w!("Segoe UI") };
            let texto = |t: &str, tam: f32, peso: DWRITE_FONT_WEIGHT| -> Result<IDWriteTextLayout> {
                let f = dw.CreateTextFormat(
                    familia, colecao.as_ref(), peso, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, tam, w!("pt-BR"),
                )?;
                f.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                let corte = DWRITE_TRIMMING { granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER, ..Default::default() };
                f.SetTrimming(&corte, &dw.CreateEllipsisTrimmingSign(&f)?)?;
                dw.CreateTextLayout(&HSTRING::from(t), &f, LARGURA - 84.0, 24.0)
            };
            let titulo = texto(titulo, 15.0, DWRITE_FONT_WEIGHT_SEMI_BOLD)?;
            let detalhe = texto(detalhe, 12.5, DWRITE_FONT_WEIGHT_NORMAL)?;

            let fabrica: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let alvo = fabrica.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
                r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
                pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED },
                dpiX: dpi as f32,
                dpiY: dpi as f32,
                ..Default::default()
            })?;
            alvo.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: tamanho.cx,
                    biHeight: -tamanho.cy,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = core::ptr::null_mut();
            let mapa = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
            let dc = CreateCompatibleDC(None);
            SelectObject(dc, mapa.into());
            alvo.BindDC(dc, &RECT { left: 0, top: 0, right: tamanho.cx, bottom: tamanho.cy })?;
            Ok(Self { alvo, titulo, detalhe, ok, dc, mapa, bits: bits as _, tamanho })
        }
    }

    /// `corte`: 0 com a fita inteira separada, 1 com as duas partes no lugar, como no ícone.
    unsafe fn pintar(&self, corte: f32) -> Result<()> {
        unsafe {
            let a = &self.alvo;
            let caixa = |x: f32, y: f32, l: f32, h: f32, r: f32| D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F { left: SOMBRA + x, top: SOMBRA + y, right: SOMBRA + x + l, bottom: SOMBRA + y + h },
                radiusX: r,
                radiusY: r,
            };
            let tinta = |c: u32, alfa: f32| a.CreateSolidColorBrush(&cor(c, alfa), None);
            a.BeginDraw();
            a.Clear(None);
            // Sombra macia, um pouco para baixo.
            let preto = tinta(0, 0.022)?;
            for i in 0..14 {
                let d = i as f32;
                a.FillRoundedRectangle(&caixa(-d, 3.0 - d, LARGURA + 2.0 * d, ALTURA + 2.0 * d, 14.0 + d), &preto);
            }
            a.FillRoundedRectangle(&caixa(0.0, 0.0, LARGURA, ALTURA, 14.0), &tinta(PAINEL, 1.0)?);
            a.DrawRoundedRectangle(&caixa(0.5, 0.5, LARGURA - 1.0, ALTURA - 1.0, 13.5), &tinta(BORDA, 1.0)?, 1.0, None);

            // O ícone do programa: a fita com o meio retirado.
            a.FillRoundedRectangle(&caixa(12.0, 12.0, 44.0, 44.0, 11.0), &tinta(CARTAO, 1.0)?);
            // Mesmo degradê do ícone, de canto a canto em cada metade.
            let (de, ate) = if self.ok { (ROXO_CLARO, ROXO_ESCURO) } else { (CORAL, CORAL) };
            let cores = [D2D1_GRADIENT_STOP { position: 0.0, color: cor(de, 1.0) }, D2D1_GRADIENT_STOP { position: 1.0, color: cor(ate, 1.0) }];
            let cores = a.CreateGradientStopCollection(&cores, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP)?;
            let metade = |x: f32| -> Result<()> {
                let c = caixa(x, 26.0, 11.5, 16.0, 2.6);
                let canto = |x: f32, y: f32| windows_numerics::Vector2 { X: x, Y: y };
                let linha = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: canto(c.rect.left, c.rect.top), endPoint: canto(c.rect.right, c.rect.bottom) };
                a.FillRoundedRectangle(&c, &a.CreateLinearGradientBrush(&linha, None, &cores)?);
                Ok(())
            };
            let junto = 4.0 * (1.0 - corte);
            metade(17.5 + junto)?;
            metade(39.0 - junto)?;
            let meia = 12.5 * corte;
            if meia > 0.5 {
                a.FillRoundedRectangle(&caixa(33.2, 34.0 - meia, 1.6, 2.0 * meia, 0.8), &tinta(MARFIM, 1.0)?);
            }

            let ponto = |x: f32, y: f32| windows_numerics::Vector2 { X: SOMBRA + x, Y: SOMBRA + y };
            a.DrawTextLayout(ponto(70.0, 14.5), &self.titulo, &tinta(TEXTO, 1.0)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
            a.DrawTextLayout(ponto(70.0, 35.5), &self.detalhe, &tinta(SUAVE, 1.0)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
            a.EndDraw(None, None)
        }
    }
}

unsafe fn rodar(titulo: &str, detalhe: &str, ok: bool, vez: u32) -> Result<()> {
    unsafe {
        extern "system" fn proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
            unsafe { DefWindowProcW(h, m, w, l) }
        }
        let modulo = GetModuleHandleW(PCWSTR::null())?;
        let nome = w!("AfterClutchNotificacao");
        RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(proc), hInstance: modulo.into(), lpszClassName: nome, ..Default::default() });

        // Na tela onde está o jogo.
        let tela = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let _ = GetMonitorInfoW(tela, &mut info);
        let (mut dpi, mut _y) = (96, 96);
        let _ = GetDpiForMonitor(tela, MDT_EFFECTIVE_DPI, &mut dpi, &mut _y);
        let px = |v: f32| (v * dpi as f32 / 96.0).round() as i32;

        let d = Desenho::novo(titulo, detalhe, ok, dpi)?;
        let x = info.rcMonitor.right - px(MARGEM - SOMBRA) - d.tamanho.cx;
        let y = info.rcMonitor.top + px(MARGEM - SOMBRA);
        let janela = CreateWindowExW(
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_TOPMOST | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
            nome, w!("Clipe salvo"), WS_POPUP, x, y, d.tamanho.cx, d.tamanho.cy, None, None, Some(modulo.into()), None,
        )?;
        // No teste, dá para deixar aparecer na captura e conferir o desenho no próprio clipe.
        if !cfg!(debug_assertions) || std::env::var_os("CORTA_AVISO_NO_CLIPE").is_none() {
            if let Err(e) = SetWindowDisplayAffinity(janela, WDA_EXCLUDEFROMCAPTURE) {
                // Melhor sem notificação do que com ela dentro do próximo clipe.
                let _ = DestroyWindow(janela);
                return Err(e);
            }
        }
        let por = |desvio: i32, alfa: f32| {
            let mistura = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8, BlendFlags: 0, SourceConstantAlpha: (alfa * 255.0) as u8, AlphaFormat: AC_SRC_ALPHA as u8,
            };
            UpdateLayeredWindow(
                janela, None, Some(&POINT { x: x + desvio, y }), Some(&d.tamanho), Some(d.dc), Some(&POINT::default()),
                COLORREF(0), Some(&mistura), ULW_ALPHA,
            )
        };
        d.pintar(0.0)?;
        por(px(CORRIDA), 0.0)?;
        let _ = ShowWindow(janela, SW_SHOWNOACTIVATE);

        let inicio = Instant::now();
        let mut parada = false;
        let r = loop {
            let mut m = MSG::default();
            while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&m);
            }
            let t = inicio.elapsed().as_secs_f32();
            if t > ENTRA + FICA + SAI || VEZ.load(Ordering::Relaxed) != vez {
                break Ok(());
            }
            let corte = chega((t - 0.16) / 0.34);
            let passo = if t < ENTRA + 0.3 {
                let e = chega(t / ENTRA);
                d.pintar(corte).and_then(|_| por(px(CORRIDA * (1.0 - e)), e))
            } else if t < ENTRA + FICA {
                // Parada, não redesenha nada: custo zero para o jogo.
                if parada { Ok(()) } else { parada = true; d.pintar(1.0).and_then(|_| por(0, 1.0)) }
            } else {
                let s = ((t - ENTRA - FICA) / SAI).clamp(0.0, 1.0);
                por(px(CORRIDA * 0.5 * s * s), 1.0 - s)
            };
            if passo.is_err() {
                break passo;
            }
            std::thread::sleep(Duration::from_millis(if parada && t < ENTRA + FICA - 0.06 { 40 } else { 12 }));
        };
        let _ = DestroyWindow(janela);
        r
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    /// Grava os desenhos em BGRA para conferir a olho: `CORTA_DESENHO=pasta cargo test desenha`.
    #[test]
    fn desenha_sem_erro() {
        for (nome, titulo, detalhe, ok, dpi) in [
            ("certo-100", "Clipe salvo", "RedM · últimos 2 min", true, 96),
            ("certo-200", "Clipe salvo", "RedM · últimos 2 min", true, 192),
            ("longo-200", "Clipe salvo", "Um jogo com um nome realmente muito comprido · 45 s", true, 192),
            ("pasta-200", "Clipe salvo", "Em Vídeos: a pasta escolhida falhou", true, 192),
            ("salvando-200", "Salvando o clipe", "Counter-Strike 2 · 29 min 59 s", true, 192),
            ("erro-200", "O clipe não foi salvo", "Ainda não há nada gravado", false, 192),
        ] {
            unsafe {
                let d = Desenho::novo(titulo, detalhe, ok, dpi).unwrap();
                d.pintar(1.0).unwrap();
                let n = (d.tamanho.cx * d.tamanho.cy * 4) as usize;
                let b = std::slice::from_raw_parts(d.bits, n);
                assert!(b.chunks(4).filter(|p| p[3] == 255).count() > n / 8);
                if let Some(p) = std::env::var_os("CORTA_DESENHO") {
                    std::fs::write(std::path::Path::new(&p).join(format!("{nome}-{}x{}.bgra", d.tamanho.cx, d.tamanho.cy)), b).unwrap();
                }
            }
        }
    }
}
