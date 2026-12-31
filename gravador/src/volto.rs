//! A tela "Já volto" da live, com a identidade do programa. É desenhada uma vez, pelo processador; durante a
//! live, só a luz da linha anda.

use crate::notificacao::{MARFIM, ROXO_CLARO, ROXO_ESCURO, SUAVE, TEXTO, cor, geist};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct2D::Common::*;
use windows::Win32::Graphics::Direct2D::*;
use windows::Win32::Graphics::DirectWrite::*;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::*;
use windows::core::{HSTRING, Result, w};
use windows_numerics::Vector2;

/// Uma imagem em BGRA.
pub struct Imagem {
    pub pixels: Vec<u8>,
    pub largura: u32,
    pub altura: u32,
}

/// O fundo com o texto e a linha, que tem três vezes a largura do espaço dela: a luz fica no meio.
pub struct Tela {
    pub fundo: Imagem,
    pub linha: Imagem,
    /// Canto do espaço da linha no fundo, e a largura dele.
    pub onde: (u32, u32, u32),
}

fn desenhar(largura: u32, altura: u32, base: impl Fn(&mut [u8]), f: impl FnOnce(&ID2D1DCRenderTarget) -> Result<()>) -> Result<Imagem> {
    unsafe {
        let fabrica: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
        let alvo = fabrica.CreateDCRenderTarget(&D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT { format: DXGI_FORMAT_B8G8R8A8_UNORM, alphaMode: D2D1_ALPHA_MODE_IGNORE },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        })?;
        alvo.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: largura as i32,
                biHeight: -(altura as i32),
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = core::ptr::null_mut();
        let mapa = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let dc = CreateCompatibleDC(None);
        let antes = SelectObject(dc, mapa.into());
        let r = (|| -> Result<Vec<u8>> {
            base(core::slice::from_raw_parts_mut(bits as *mut u8, (largura * altura * 4) as usize));
            alvo.BindDC(dc, &RECT { left: 0, top: 0, right: largura as i32, bottom: altura as i32 })?;
            alvo.BeginDraw();
            let r = f(&alvo);
            alvo.EndDraw(None, None)?;
            r?;
            Ok(core::slice::from_raw_parts(bits as *const u8, (largura * altura * 4) as usize).to_vec())
        })();
        SelectObject(dc, antes);
        let _ = DeleteDC(dc);
        let _ = DeleteObject(mapa.into());
        Ok(Imagem { pixels: r?, largura, altura })
    }
}

fn degrade(a: &ID2D1DCRenderTarget, pontos: &[(f32, u32, f32)]) -> Result<ID2D1GradientStopCollection> {
    let p: Vec<_> = pontos.iter().map(|&(onde, c, alfa)| D2D1_GRADIENT_STOP { position: onde, color: cor(c, alfa) }).collect();
    unsafe { a.CreateGradientStopCollection(&p, D2D1_GAMMA_2_2, D2D1_EXTEND_MODE_CLAMP) }
}

const FUNDO: u32 = 0x121018;

pub fn tela(largura: u32, altura: u32) -> Result<Tela> {
    // Medidas para 1080 de altura.
    let e = altura as f32 / 1080.0;
    let (l, h) = (largura as f32, altura as f32);
    let p = |x: f32, y: f32| Vector2 { X: x, Y: y };
    let caixa = |x: f32, y: f32, l: f32, h: f32| D2D_RECT_F { left: x, top: y, right: x + l, bottom: y + h };
    // Duas luzes roxas largas, atrás do texto e no canto de baixo. O grão de um tom desfaz os anéis do degradê.
    let luzes = |b: &mut [u8]| {
        let canal = |c: u32, d: u32| ((c >> d) & 255) as f32;
        let mut x = 0x9e37_79b9u32;
        for (i, px) in b.chunks_exact_mut(4).enumerate() {
            let (cx, cy) = ((i as u32 % largura) as f32 / l, (i as u32 / largura) as f32 / h);
            let luz: f32 = [(0.5, 0.44, 0.30, 0.34), (0.94, 1.06, 0.24, 0.26)]
                .iter()
                .map(|&(x, y, raio, forca)| {
                    let (dx, dy) = ((cx - x) / raio, (cy - y) / raio * h / l * 1.5);
                    forca * (-(dx * dx + dy * dy)).exp()
                })
                .sum();
            for (c, d) in px.iter_mut().zip([0, 8, 16]) {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                let grao = (x & 0xffff) as f32 / 65536.0 + (x >> 16) as f32 / 65536.0 - 0.5;
                *c = (canal(FUNDO, d) + (canal(ROXO_ESCURO, d) - canal(FUNDO, d)) * luz + grao) as u8;
            }
        }
    };
    let fundo = desenhar(largura, altura, luzes, |a| unsafe {
        // A marca: a fita com o meio retirado.
        let roxo = degrade(a, &[(0.0, ROXO_CLARO, 1.0), (1.0, ROXO_ESCURO, 1.0)])?;
        let (mx, my) = (l / 2.0, h * 0.335);
        for lado in [-1.0, 1.0] {
            let r = caixa(mx + lado * 37.0 * e - 25.0 * e, my - 35.0 * e, 50.0 * e, 70.0 * e);
            let d = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: p(r.left, r.top), endPoint: p(r.right, r.bottom) };
            a.FillRoundedRectangle(&D2D1_ROUNDED_RECT { rect: r, radiusX: 11.0 * e, radiusY: 11.0 * e }, &a.CreateLinearGradientBrush(&d, None, &roxo)?);
        }
        let corte = D2D1_ROUNDED_RECT { rect: caixa(mx - 3.5 * e, my - 55.0 * e, 7.0 * e, 110.0 * e), radiusX: 3.5 * e, radiusY: 3.5 * e };
        a.FillRoundedRectangle(&corte, &a.CreateSolidColorBrush(&cor(MARFIM, 1.0), None)?);

        let dw: IDWriteFactory5 = DWriteCreateFactory(DWRITE_FACTORY_TYPE_ISOLATED)?;
        let colecao = geist(&dw).ok();
        let familia = if colecao.is_some() { w!("Geist") } else { w!("Segoe UI") };
        for (texto, tamanho, peso, y, c) in [
            ("Já volto", 148.0, DWRITE_FONT_WEIGHT_BOLD, 0.405, TEXTO),
            ("A live continua em instantes", 38.0, DWRITE_FONT_WEIGHT_NORMAL, 0.578, SUAVE),
        ] {
            let f = dw.CreateTextFormat(familia, colecao.as_ref(), peso, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_STRETCH_NORMAL, tamanho * e, w!("pt-BR"))?;
            f.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER)?;
            let t = dw.CreateTextLayout(&HSTRING::from(texto), &f, l, 220.0 * e)?;
            a.DrawTextLayout(p(0.0, h * y), &t, &a.CreateSolidColorBrush(&cor(c, 1.0), None)?, D2D1_DRAW_TEXT_OPTIONS_NONE);
        }
        Ok(())
    })?;

    let par = |v: f32| (v.round() as u32).max(2) & !1;
    let (vao, grossura) = (par(360.0 * e), par(6.0 * e));
    let onde = ((largura - vao) / 2, par(h * 0.69), vao);
    let linha = desenhar(vao * 3, grossura, |_| {}, |a| unsafe {
        a.Clear(Some(&cor(0x2c2638, 1.0)));
        let v = vao as f32;
        let d = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES { startPoint: p(v, 0.0), endPoint: p(2.0 * v, 0.0) };
        let g = degrade(a, &[(0.0, ROXO_CLARO, 0.0), (0.5, ROXO_CLARO, 1.0), (1.0, ROXO_CLARO, 0.0)])?;
        a.FillRectangle(&caixa(v, 0.0, v, grossura as f32), &a.CreateLinearGradientBrush(&d, None, &g)?);
        Ok(())
    })?;
    Ok(Tela { fundo, linha, onde })
}

#[cfg(test)]
mod testes {
    use super::*;

    /// `CORTA_DESENHO=pasta cargo test desenha` guarda a imagem para conferir a olho.
    #[test]
    fn desenha_o_ja_volto() {
        for (l, a) in [(1920, 1080), (1280, 720), (2580, 1080)] {
            let t = tela(l, a).unwrap();
            assert_eq!(t.fundo.pixels.len(), (l * a * 4) as usize);
            assert!(t.onde.0 + t.onde.2 <= l && t.onde.1 + t.linha.altura <= a && t.linha.largura == t.onde.2 * 3);
            // O texto claro está lá.
            assert!(t.fundo.pixels.chunks(4).filter(|p| p[..3].iter().all(|c| *c > 220)).count() > 2000);
            if let Some(p) = std::env::var_os("CORTA_DESENHO") {
                std::fs::write(std::path::Path::new(&p).join(format!("volto-{l}x{a}.bgra")), &t.fundo.pixels).unwrap();
            }
        }
    }
}
