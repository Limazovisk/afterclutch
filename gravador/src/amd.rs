//! A captura de tela e o codificador das placas AMD, pelo AMF, que vem com o driver. A captura ("AMD Direct Capture") não
//! entra no jogo e, ao contrário da cópia de tela do Windows, não tira dele o caminho direto até o monitor. Em um jogo de
//! teste a 208 FPS, o programa inteiro tirava 11 FPS pelo caminho comum e tira 4,6 por aqui. Sem placa AMD, nada disto é carregado.
//!
//! Só as funções usadas aqui são declaradas; a posição de cada uma na tabela vem de `AMF/amf/public/include` (MIT).

use crate::prelude::*;

use core::ffi::c_void;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use alloc::sync::Arc;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, HMODULE};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DRIVER_INTERNAL_ERROR, IDXGIAdapter1, IDXGIDevice, IDXGIKeyedMutex,
    IDXGIResource,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Threading::{CreateEventW, GetCurrentThread, SetEvent, SetThreadPriority, THREAD_PRIORITY_HIGHEST, WaitForSingleObject};
use windows::core::{Error, Interface, PCWSTR, Result, s, w};

use crate::clock::{self, SECOND};
use crate::rt::Mutex;

const AMD: u32 = 0x1002;
/// A primeira versão com esta captura: 1.4.24.
const VERSAO: u64 = (1 << 48) | (4 << 32) | (24 << 16);
const DX11_1: i32 = 111;
const REPETIR: i32 = 24;
const CHEIO: i32 = 25;
/// Os nomes do AMF para uma imagem e para um pacote pronto.
const SUPERFICIE: [u8; 16] = [0xe3, 0xdb, 0x75, 0x30, 0x18, 0x87, 0xfa, 0x4c, 0x86, 0xfb, 0x21, 0x14, 0xc0, 0xa5, 0xa4, 0x51];
const PACOTE: [u8; 16] = [0x48, 0x72, 0x4b, 0xb0, 0xf0, 0xb6, 0x21, 0x43, 0xb6, 0x91, 0xba, 0xa4, 0x74, 0x0f, 0x9f, 0xcb];

#[repr(C)]
#[derive(Clone, Copy)]
struct Valor {
    tipo: i32,
    dados: [u64; 2],
}

/// Um objeto do AMF: começa com o endereço da tabela de funções dele.
struct Objeto(*mut *const *const c_void);

impl Objeto {
    /// A função de número `n` da tabela. `F` tem de ser o tipo dela.
    unsafe fn f<F: Copy>(&self, n: usize) -> F {
        unsafe { core::mem::transmute_copy(&*(*self.0).add(n)) }
    }

    /// A função de número `n`, quando ela só recebe o objeto.
    unsafe fn simples<R>(&self, n: usize) -> R {
        unsafe { self.f::<unsafe extern "system" fn(*mut c_void) -> R>(n)(self.0 as _) }
    }

    /// O mesmo objeto visto como imagem ou como pacote.
    unsafe fn como(&self, tipo: &[u8; 16]) -> Result<Objeto> {
        let mut p = core::ptr::null_mut();
        certo(unsafe { self.f::<unsafe extern "system" fn(*mut c_void, *const u8, *mut *mut c_void) -> i32>(2)(self.0 as _, tipo.as_ptr(), &mut p) }, "tipo")?;
        Ok(Objeto(p as _))
    }

    /// O que a captura ou o codificador tem pronto.
    unsafe fn pronto(&self) -> Result<Option<Objeto>> {
        let mut p = core::ptr::null_mut();
        let r = unsafe { self.f::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(23)(self.0 as _, &mut p) };
        let veio = (!p.is_null()).then(|| Objeto(p as _));
        if veio.is_none() && r == REPETIR {
            return Ok(None);
        }
        certo(r, "leitura").map(|_| veio)
    }

    unsafe fn ajustar(&self, nome: PCWSTR, v: Valor) -> Result<()> {
        certo(unsafe { self.f::<unsafe extern "system" fn(*mut c_void, PCWSTR, Valor) -> i32>(3)(self.0 as _, nome, v) }, "ajuste")
    }

    unsafe fn propriedade(&self, nome: PCWSTR) -> Result<Valor> {
        let mut v = Valor { tipo: 0, dados: [0; 2] };
        certo(unsafe { self.f::<unsafe extern "system" fn(*mut c_void, PCWSTR, *mut Valor) -> i32>(4)(self.0 as _, nome, &mut v) }, "valor")?;
        Ok(v)
    }

    /// Os dados de um pacote.
    unsafe fn bytes(&self) -> &[u8] {
        unsafe { core::slice::from_raw_parts(self.simples::<*const u8>(25), self.simples::<usize>(24)) }
    }
}

impl Drop for Objeto {
    fn drop(&mut self) {
        unsafe { self.simples::<i32>(1) };
    }
}

fn certo(r: i32, onde: &str) -> Result<()> {
    if r == 0 { Ok(()) } else { Err(Error::new(E_FAIL, format!("AMF, {onde}: {r}"))) }
}

fn inteiro(v: i64) -> Valor {
    Valor { tipo: 2, dados: [v as u64, 0] }
}

fn sim_ou_nao(v: bool) -> Valor {
    Valor { tipo: 1, dados: [v as u64, 0] }
}

fn par(tipo: i32, a: u32, b: u32) -> Valor {
    Valor { tipo, dados: [a as u64 | (b as u64) << 32, 0] }
}

/// Uma parte do AMF (a captura ou o codificador) ligada à nossa placa.
struct Parte {
    parte: Objeto,
    contexto: Objeto,
}

/// O AMF aceita ser usado de qualquer linha, e cada parte só é usada por uma de cada vez.
unsafe impl Send for Parte {}

impl Drop for Parte {
    fn drop(&mut self) {
        unsafe {
            self.parte.simples::<i32>(19);
            self.contexto.simples::<i32>(13);
        }
    }
}

impl Parte {
    fn nova(device: &ID3D11Device, nome: PCWSTR) -> Result<Self> {
        unsafe {
            // Fica carregada até o programa fechar.
            let dll: HMODULE = LoadLibraryExW(w!("amfrt64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let inicio = GetProcAddress(dll, s!("AMFInit")).ok_or_else(Error::from_thread)?;
            let inicio: unsafe extern "C" fn(u64, *mut *mut c_void) -> i32 = core::mem::transmute(inicio);
            let mut p = core::ptr::null_mut();
            certo(inicio(VERSAO, &mut p), "inicio")?;
            // A fábrica é do próprio AMF: não é devolvida.
            let fabrica = ManuallyDrop::new(Objeto(p as _));
            certo(fabrica.f::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(0)(fabrica.0 as _, &mut p), "contexto")?;
            let contexto = Objeto(p as _);
            certo(contexto.f::<unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> i32>(18)(contexto.0 as _, device.as_raw(), DX11_1), "placa")?;
            let criar = fabrica.f::<unsafe extern "system" fn(*mut c_void, *mut c_void, PCWSTR, *mut *mut c_void) -> i32>(1);
            certo(criar(fabrica.0 as _, contexto.0 as _, nome, &mut p), "parte")?;
            Ok(Self { parte: Objeto(p as _), contexto })
        }
    }

    fn abrir(&self, formato: i32, largura: u32, altura: u32) -> Result<()> {
        let f = unsafe { self.parte.f::<unsafe extern "system" fn(*mut c_void, i32, i32, i32) -> i32>(17) };
        certo(unsafe { f(self.parte.0 as _, formato, largura as i32, altura as i32) }, "abertura")?;
        USOU.store(true, Ordering::Relaxed);
        Ok(())
    }
}

/// Algo do AMF já foi aberto nesta vez.
static USOU: AtomicBool = AtomicBool::new(false);
/// 0: ainda não se sabe. 1: pode. 2: não pode.
static PODE: AtomicU8 = AtomicU8::new(0);

/// Qual programa é este: a data dele, que muda a cada versão. Uma versão nova tenta de novo.
fn este() -> String {
    let data = std::env::current_exe().and_then(std::fs::metadata).and_then(|m| m.modified()).ok();
    data.and_then(|d| d.duration_since(std::time::UNIX_EPOCH).ok()).map_or_else(String::new, |d| d.as_secs().to_string())
}

/// Guarda que a placa falhou com isto ligado, e em qual programa.
fn aviso() -> std::path::PathBuf {
    crate::pasta_dados().join("sem-amd")
}

/// Esta placa é AMD e nunca falhou com isto ligado?
pub fn pode(device: &ID3D11Device, parte: &str) -> bool {
    let amd = unsafe { device.cast::<IDXGIDevice>().and_then(|d| d.GetAdapter()).and_then(|a| a.GetDesc()) }.is_ok_and(|d| d.VendorId == AMD);
    if !amd || cfg!(debug_assertions) && std::env::var("CORTA_SEM_AMD").is_ok_and(|x| x == parte) {
        return false;
    }
    if PODE.load(Ordering::Relaxed) == 0 {
        let falhou = std::fs::read_to_string(aviso()).is_ok_and(|v| v.trim() == este());
        PODE.store(1 + falhou as u8, Ordering::Relaxed);
    }
    PODE.load(Ordering::Relaxed) == 1
}

/// A gravação parou com este erro. Se foi a placa que reiniciou, daqui em diante vale só o caminho do Windows:
/// pode não ter sido culpa disto, mas uma segunda vez no meio do jogo não compensa.
pub fn parou(e: &Error) {
    let placa = [DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_ERROR_DEVICE_HUNG, DXGI_ERROR_DRIVER_INTERNAL_ERROR];
    if placa.contains(&e.code()) && USOU.load(Ordering::Relaxed) && PODE.swap(2, Ordering::Relaxed) != 2 {
        log!("video: a placa reiniciou; a captura da AMD fica desligada");
        let _ = std::fs::write(aviso(), este());
    }
}

struct Captura(Parte);

impl Captura {
    /// `monitor` é a posição da tela na placa.
    fn abrir(device: &ID3D11Device, monitor: u32) -> Result<Self> {
        let p = Parte::nova(device, w!("AMFDisplayCapture"))?;
        unsafe {
            p.parte.ajustar(w!("MonitorIndex"), inteiro(monitor as i64))?;
            p.parte.ajustar(w!("FrameRate"), par(7, 60, 1))?;
            // A imagem de agora, na hora em que pedimos: o ritmo é o da gravação.
            p.parte.ajustar(w!("CaptureMode"), inteiro(2))?;
            // Uma cópia só nossa. Sem isto, a imagem fica presa com o monitor: o jogo de teste perdeu 31% do FPS.
            p.parte.ajustar(w!("DuplicateOutput"), sim_ou_nao(true))?;
        }
        p.abrir(0, 0, 0)?;
        Ok(Self(p))
    }

    /// Mostra a imagem de agora. Com a placa lotada, espera até uns 15 ms por ela.
    fn ler(&mut self, usar: impl FnOnce(&ID3D11Texture2D) -> Result<()>) -> Result<bool> {
        unsafe {
            let Some(dado) = self.0.parte.pronto()? else { return Ok(false) };
            let imagem = dado.como(&SUPERFICIE)?;
            // O plano é da imagem, e a textura é do plano: nenhum dos dois é devolvido aqui.
            let plano = imagem.f::<unsafe extern "system" fn(*mut c_void, usize) -> *mut c_void>(25)(imagem.0 as _, 0);
            if plano.is_null() {
                return Err(Error::new(E_FAIL, "AMF: imagem vazia"));
            }
            let textura = ManuallyDrop::new(Objeto(plano as _)).simples::<*mut c_void>(4);
            usar(ID3D11Texture2D::from_raw_borrowed(&textura).ok_or_else(|| Error::new(E_FAIL, "AMF: imagem sem textura"))?)?;
            Ok(true)
        }
    }
}

/// Uma imagem que as duas conexões com a placa enxergam. A trava dela põe os trabalhos na ordem certa.
struct Dividida {
    textura: ID3D11Texture2D,
    trava: IDXGIKeyedMutex,
}

impl Dividida {
    fn de(textura: ID3D11Texture2D) -> Result<Self> {
        Ok(Self { trava: textura.cast()?, textura })
    }

    fn usar(&self, f: impl FnOnce(&ID3D11Texture2D)) -> Result<()> {
        unsafe {
            // Passar do tempo volta como sucesso, com outro número: daí o pedido direto.
            let r = (self.trava.vtable().AcquireSync)(self.trava.as_raw(), 0, 50);
            if r.0 != 0 {
                return Err(Error::new(E_FAIL, format!("imagem presa: {:x}", r.0)));
            }
            f(&self.textura);
            self.trava.ReleaseSync(0)
        }
    }
}

/// Uma é a mais nova, outra pode estar sendo lida, e a terceira recebe a próxima.
const DIVIDIDAS: usize = 3;

#[derive(Default)]
struct Mural {
    /// Endereços das imagens, para abrir na outra conexão. Mudam junto com a medida ou o formato.
    enderecos: [isize; DIVIDIDAS],
    troca: u32,
    nova: usize,
    lendo: Option<usize>,
    numero: u64,
    /// Quando a mais nova foi pedida à placa.
    quando: i64,
    erro: Option<Error>,
}

struct Comum {
    mural: Mutex<Mural>,
    parar: AtomicBool,
    pedido: Sinal,
    chegou: Sinal,
}

struct Sinal(HANDLE);
unsafe impl Send for Sinal {}
unsafe impl Sync for Sinal {}

impl Sinal {
    fn novo() -> Result<Self> {
        Ok(Self(unsafe { CreateEventW(None, false, false, None)? }))
    }

    fn dar(&self) {
        let _ = unsafe { SetEvent(self.0) };
    }

    fn esperar(&self, ms: u32) {
        unsafe { WaitForSingleObject(self.0, ms) };
    }
}

impl Drop for Sinal {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// A captura em uma linha e uma conexão com a placa só dela: o que ela espera não segura quem converte e comprime.
pub struct Direta {
    comum: Arc<Comum>,
    linha: Option<std::thread::JoinHandle<()>>,
    abertas: Vec<Dividida>,
    troca: u32,
    visto: u64,
}

impl Drop for Direta {
    fn drop(&mut self) {
        self.comum.parar.store(true, Ordering::Relaxed);
        self.comum.pedido.dar();
        if let Some(l) = self.linha.take() {
            let _ = l.join();
        }
    }
}

/// As imagens vivem na linha da captura; cada conexão só é usada por uma linha de cada vez.
unsafe impl Send for Direta {}

impl Direta {
    pub fn abrir(device: &ID3D11Device, monitor: u32) -> Result<Self> {
        let placa: IDXGIAdapter1 = unsafe { device.cast::<IDXGIDevice>()?.GetAdapter()? }.cast()?;
        let (device, context) = crate::capture::criar(&placa)?;
        let comum = Arc::new(Comum { mural: Mutex::default(), parar: AtomicBool::new(false), pedido: Sinal::novo()?, chegou: Sinal::novo()? });
        let captura = Captura::abrir(&device, monitor)?;
        let c = comum.clone();
        let linha = std::thread::spawn(move || {
            unsafe {
                let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
            }
            if let Err(e) = capturar(&c, captura, &device, &context) {
                c.mural.lock().erro = Some(e);
                c.chegou.dar();
            }
        });
        Ok(Self { comum, linha: Some(linha), abertas: vec![], troca: 0, visto: 0 })
    }

    /// Mostra a imagem mais nova e pede a próxima. Falso: nenhuma nova ainda.
    pub fn ler(&mut self, device: &ID3D11Device, usar: impl FnOnce(&ID3D11Texture2D) -> Result<()>) -> Result<bool> {
        self.comum.pedido.dar();
        if self.comum.mural.lock().numero == self.visto {
            // Com folga na placa, a de agora chega antes disto.
            self.comum.chegou.esperar(4);
        }
        let (vez, enderecos) = {
            let mut m = self.comum.mural.lock();
            if let Some(e) = m.erro.take() {
                return Err(e);
            }
            if m.numero == self.visto {
                return Ok(false);
            }
            self.visto = m.numero;
            // Parada desde a última vez que alguém quis a tela: pode mostrar o que entrou na frente do jogo.
            if clock::now() - m.quando > SECOND / 10 {
                return Ok(false);
            }
            m.lendo = Some(m.nova);
            (m.nova, (m.troca != self.troca).then_some((m.troca, m.enderecos)))
        };
        let r = (|| {
            if let Some((troca, e)) = enderecos {
                self.abertas.clear();
                for h in e {
                    let mut t: Option<ID3D11Texture2D> = None;
                    unsafe { device.OpenSharedResource(HANDLE(h as _), &mut t)? };
                    self.abertas.push(Dividida::de(t.unwrap())?);
                }
                self.troca = troca;
            }
            let mut r = Ok(());
            self.abertas[vez].usar(|t| r = usar(t))?;
            r
        })();
        self.comum.mural.lock().lendo = None;
        r.map(|_| true)
    }
}

fn capturar(c: &Comum, mut captura: Captura, device: &ID3D11Device, context: &ID3D11DeviceContext) -> Result<()> {
    let mut imagens: Vec<Dividida> = vec![];
    let mut feita = (0, 0, DXGI_FORMAT::default());
    while !c.parar.load(Ordering::Relaxed) {
        c.pedido.esperar(1000);
        if c.parar.load(Ordering::Relaxed) {
            break;
        }
        let quando = clock::now();
        captura.ler(|t| {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            unsafe { t.GetDesc(&mut d) };
            let trocou = feita != (d.Width, d.Height, d.Format);
            if trocou {
                imagens.clear();
                for _ in 0..DIVIDIDAS {
                    imagens.push(Dividida::de(crate::capture::dividida(device, d.Width, d.Height, d.Format)?)?);
                }
                feita = (d.Width, d.Height, d.Format);
            }
            let livre = {
                let m = c.mural.lock();
                (0..DIVIDIDAS).find(|&i| trocou || i != m.nova && Some(i) != m.lendo).unwrap_or(0)
            };
            imagens[livre].usar(|i| unsafe { context.CopyResource(i, t) })?;
            let mut m = c.mural.lock();
            if trocou {
                for (e, i) in m.enderecos.iter_mut().zip(&imagens) {
                    *e = unsafe { i.textura.cast::<IDXGIResource>()?.GetSharedHandle()? }.0 as isize;
                }
                m.troca += 1;
            }
            m.nova = livre;
            m.numero += 1;
            m.quando = quando;
            Ok(())
        })?;
        c.chegou.dar();
    }
    Ok(())
}

/// Quantos quadros podem estar no codificador: bem menos que o rodízio de imagens, para nenhuma ser redesenhada antes.
const DENTRO: u32 = 10;

pub struct Codificador {
    p: Parte,
    dentro: u32,
}

impl Codificador {
    pub fn abrir(device: &ID3D11Device, s: &crate::encoder::EncoderSettings) -> Result<Self> {
        let p = Parte::nova(device, w!("AMFVideoEncoderVCE_AVC"))?;
        unsafe {
            let a = |nome, v| p.parte.ajustar(nome, v);
            a(w!("Usage"), inteiro(0))?;
            a(w!("Profile"), inteiro(100))?;
            a(w!("QualityPreset"), inteiro(0))?;
            a(w!("FrameSize"), par(5, s.width, s.height))?;
            a(w!("FrameRate"), par(7, s.fps, 1))?;
            a(w!("RateControlMethod"), inteiro(1))?;
            a(w!("TargetBitrate"), inteiro(s.bitrate as i64))?;
            a(w!("PeakBitrate"), inteiro(s.bitrate as i64))?;
            a(w!("IDRPeriod"), inteiro(s.gop as i64))?;
            a(w!("HeaderInsertionSpacing"), inteiro(s.gop as i64))?;
            a(w!("BPicturesPattern"), inteiro(0))?;
            // BT.709, faixa de vídeo: o que o conversor entrega.
            for n in [w!("InColorProfile"), w!("OutColorProfile"), w!("InColorTransferChar"), w!("InColorPrimaries"), w!("OutColorTransferChar"), w!("OutColorPrimaries")] {
                a(n, inteiro(1))?;
            }
            a(w!("FullRangeColor"), sim_ou_nao(false))?;
        }
        p.abrir(1, s.width, s.height)?;
        Ok(Self { p, dentro: 0 })
    }

    pub fn cabe(&self) -> bool {
        self.dentro < DENTRO
    }

    /// Entrega um quadro. Falso: o codificador estava cheio, e ele ficou de fora.
    pub fn enviar(&mut self, textura: &ID3D11Texture2D, pts: i64, duracao: i64) -> Result<bool> {
        unsafe {
            let c = &self.p.contexto;
            let mut p = core::ptr::null_mut();
            let f = c.f::<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void, *mut c_void) -> i32>(49);
            certo(f(c.0 as _, textura.as_raw(), &mut p, core::ptr::null_mut()), "imagem")?;
            let imagem = Objeto(p as _);
            imagem.f::<unsafe extern "system" fn(*mut c_void, i64)>(19)(imagem.0 as _, pts);
            imagem.f::<unsafe extern "system" fn(*mut c_void, i64)>(21)(imagem.0 as _, duracao);
            match self.p.parte.f::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(22)(self.p.parte.0 as _, imagem.0 as _) {
                CHEIO => return Ok(false),
                r => certo(r, "envio")?,
            }
        }
        self.dentro += 1;
        Ok(true)
    }

    /// Entrega o que ficou pronto: o momento, se começa um trecho, e os dados.
    pub fn ler(&mut self, mut usar: impl FnMut(i64, bool, &[u8])) -> Result<()> {
        unsafe {
            while let Some(dado) = self.p.parte.pronto()? {
                let b = dado.como(&PACOTE)?;
                self.dentro = self.dentro.saturating_sub(1);
                let inteiro = b.propriedade(w!("OutputDataType")).is_ok_and(|v| v.dados[0] as i64 == 0);
                usar(b.simples::<i64>(20), inteiro, b.bytes());
            }
        }
        Ok(())
    }

    /// O cabeçalho do vídeo (SPS e PPS).
    pub fn cabecalho(&self) -> Option<Vec<u8>> {
        unsafe {
            let v = self.p.parte.propriedade(w!("ExtraData")).ok().filter(|v| v.tipo == 12 && v.dados[0] != 0)?;
            Some(Objeto(v.dados[0] as *mut c_void as _).como(&PACOTE).ok()?.bytes().to_vec())
        }
    }
}
