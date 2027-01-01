//! A prévia da gravação e a da live: a mesma imagem que vai para o codificador delas, encolhida pela placa de
//! vídeo. Só existe enquanto a página de uma ou da outra pede. Um segundo sem pedido e tudo é solto. Guarda só a
//! imagem mais nova, então ela nunca acumula nem atrasa a live.

use crate::capture::{Converter, output_size, texture};
use crate::clock::{self, SECOND};
use crate::prelude::*;
use crate::mostrar::Uso;
use crate::rt::Mutex;
use std::sync::atomic::{AtomicI64, AtomicU8, Ordering::Relaxed};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::Result;

const ALTURA: u32 = 360;
/// Uns 30 por segundo. Um pouco menos que o intervalo, para não pular um quadro a mais por variação do relógio.
const PASSO: i64 = SECOND / 34;

static PEDIDO: AtomicI64 = AtomicI64::new(i64::MIN / 2);
/// De quem é a página que está pedindo.
static DE: AtomicU8 = AtomicU8::new(Uso::Live as u8);

/// Quando foi feita, e a imagem: largura e altura (u16) e os pontos em NV12, que a própria tela sabe desenhar.
/// Vazia: a tela já buscou.
static PRONTA: Mutex<Option<(i64, Vec<u8>)>> = Mutex::new(None);

/// Alguma das duas páginas está olhando?
pub fn alguem() -> bool {
    clock::now() - PEDIDO.load(Relaxed) < SECOND
}

pub fn querem(u: Uso) -> bool {
    DE.load(Relaxed) == u as u8 && alguem()
}

/// Há quanto tempo a página olhou pela última vez.
pub fn visto_ha(u: Uso) -> i64 {
    if DE.load(Relaxed) == u as u8 { clock::now() - PEDIDO.load(Relaxed) } else { i64::MAX }
}

/// Espera a próxima imagem. Nada, se o que foi escolhido não está aparecendo.
pub fn buscar(u: Uso) -> Option<Vec<u8>> {
    let chegou = !querem(u);
    if DE.swap(u as u8, Relaxed) != u as u8 {
        *PRONTA.lock() = None;
    }
    PEDIDO.store(clock::now(), Relaxed);
    if chegou {
        // Quem faz a imagem começa agora, e não na próxima volta de um segundo.
        crate::reler();
    }
    for _ in 0..50 {
        let agora = clock::now();
        PEDIDO.store(agora, Relaxed);
        // Uma que ficou da última visita à página não serve.
        if let Some((_, b)) = PRONTA.lock().take().filter(|p| agora - p.0 < SECOND / 2) {
            return Some(b);
        }
        std::thread::sleep(std::time::Duration::from_millis(6));
    }
    None
}

/// Mora na linha que faz a imagem: a da captura ou a do "Já volto".
#[derive(Default)]
pub struct Copia {
    pronta: Option<Pronta>,
    falhou: bool,
}

struct Pronta {
    tamanho: (u32, u32),
    converter: Converter,
    pequena: ID3D11Texture2D,
    /// De onde o processador consegue ler.
    ponte: ID3D11Texture2D,
    /// Há uma imagem a caminho da ponte.
    vindo: bool,
    proximo: i64,
}

impl Copia {
    pub fn quadro(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, pool: &[ID3D11Texture2D], tamanho: (u32, u32), vez: usize, u: Uso) {
        if !querem(u) {
            self.pronta = None;
            return;
        }
        if self.falhou {
            return;
        }
        // Um problema aqui não pode chegar na live nem no clipe.
        if let Err(e) = self.copiar(device, context, pool, tamanho, vez) {
            log!("previa: {e}");
            (self.pronta, self.falhou) = (None, true);
        }
    }

    fn copiar(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, pool: &[ID3D11Texture2D], tamanho: (u32, u32), vez: usize) -> Result<()> {
        if self.pronta.is_none() {
            self.pronta = Some(Pronta::nova(device, context, pool, tamanho)?);
        }
        let p = self.pronta.as_mut().unwrap();
        if p.vindo {
            p.ler(context)?;
        }
        let agora = clock::now();
        if p.vindo || agora < p.proximo {
            return Ok(());
        }
        p.converter.convert(vez, 0)?;
        unsafe {
            context.CopyResource(&p.ponte, &p.pequena);
            // Sem isto, a cópia pode ficar parada até a próxima ordem para a placa.
            context.Flush();
        }
        (p.vindo, p.proximo) = (true, agora + PASSO);
        Ok(())
    }
}

impl Pronta {
    fn nova(device: &ID3D11Device, context: &ID3D11DeviceContext, pool: &[ID3D11Texture2D], de: (u32, u32)) -> Result<Self> {
        let tamanho = output_size(de.0, de.1, ALTURA);
        let pequena = texture(device, tamanho.0, tamanho.1, DXGI_FORMAT_NV12, D3D11_BIND_RENDER_TARGET)?;
        let entradas: Vec<_> = pool.iter().collect();
        let converter =
            Converter::new(device, context, &entradas, de, core::slice::from_ref(&pequena), tamanho, 30, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709)?;
        let mut d = D3D11_TEXTURE2D_DESC::default();
        let mut ponte = None;
        unsafe {
            pequena.GetDesc(&mut d);
            (d.Usage, d.BindFlags, d.CPUAccessFlags) = (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32);
            device.CreateTexture2D(&d, None, Some(&mut ponte))?;
        }
        Ok(Self { tamanho, converter, pequena, ponte: ponte.unwrap(), vindo: false, proximo: 0 })
    }

    /// Se a placa ainda não terminou, fica para o próximo quadro: a live não espera pela prévia.
    fn ler(&mut self, context: &ID3D11DeviceContext) -> Result<()> {
        let (l, a) = (self.tamanho.0 as usize, self.tamanho.1 as usize);
        let mut m = D3D11_MAPPED_SUBRESOURCE::default();
        match unsafe { context.Map(&self.ponte, 0, D3D11_MAP_READ, D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, Some(&mut m)) } {
            Err(e) if e.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_WAS_STILL_DRAWING => return Ok(()),
            r => r?,
        }
        let mut b = Vec::with_capacity(4 + l * a * 3 / 2);
        b.extend_from_slice(&(l as u16).to_le_bytes());
        b.extend_from_slice(&(a as u16).to_le_bytes());
        for y in 0..a * 3 / 2 {
            b.extend_from_slice(unsafe { core::slice::from_raw_parts((m.pData as *const u8).add(y * m.RowPitch as usize), l) });
        }
        unsafe { context.Unmap(&self.ponte, 0) };
        self.vindo = false;
        *PRONTA.lock() = Some((clock::now(), b));
        Ok(())
    }
}
