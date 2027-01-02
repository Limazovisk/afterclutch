//! A captura de tela e o codificador das placas AMD, pelo AMF, que vem com o driver. A captura ("AMD Direct Capture") não
//! entra no jogo e, ao contrário da cópia de tela do Windows, não tira dele o caminho direto até o monitor. Em um jogo de
//! teste a 208 FPS, o programa inteiro tirava 11 FPS pelo caminho comum, 4,9 por aqui e tira 2,6 com a imagem indo da captura
//! direto para o codificador. Sem placa AMD, nada disto é carregado.
//!
//! Só as funções usadas aqui são declaradas; a posição de cada uma na tabela vem de `AMF/amf/public/include` (MIT).

use crate::prelude::*;

use core::ffi::c_void;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use alloc::sync::Arc;
use windows::Win32::Foundation::{CloseHandle, E_FAIL, HANDLE, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM};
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

    /// Mais um dono do mesmo objeto.
    fn outra(&self) -> Objeto {
        unsafe { self.simples::<i32>(0) };
        Objeto(self.0)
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
    contexto: Arc<Contexto>,
}

/// A ligação do AMF com a placa. A captura e o codificador podem dividir uma.
struct Contexto(Objeto);

unsafe impl Send for Contexto {}
unsafe impl Sync for Contexto {}

impl Drop for Contexto {
    fn drop(&mut self) {
        unsafe { self.0.simples::<i32>(13) };
    }
}

/// O AMF aceita ser usado de qualquer linha, e cada parte só é usada por uma de cada vez.
unsafe impl Send for Parte {}

impl Drop for Parte {
    fn drop(&mut self) {
        unsafe { self.parte.simples::<i32>(19) };
    }
}

impl Parte {
    /// `contexto`: o de outra parte, ligado a esta mesma placa.
    fn nova(device: &ID3D11Device, nome: PCWSTR, contexto: Option<Arc<Contexto>>) -> Result<Self> {
        unsafe {
            // Fica carregada até o programa fechar.
            let dll: HMODULE = LoadLibraryExW(w!("amfrt64.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32)?;
            let inicio = GetProcAddress(dll, s!("AMFInit")).ok_or_else(Error::from_thread)?;
            let inicio: unsafe extern "C" fn(u64, *mut *mut c_void) -> i32 = core::mem::transmute(inicio);
            let mut p = core::ptr::null_mut();
            certo(inicio(VERSAO, &mut p), "inicio")?;
            // A fábrica é do próprio AMF: não é devolvida.
            let fabrica = ManuallyDrop::new(Objeto(p as _));
            let contexto = match contexto {
                Some(c) => c,
                None => {
                    certo(fabrica.f::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(0)(fabrica.0 as _, &mut p), "contexto")?;
                    let c = Contexto(Objeto(p as _));
                    certo(c.0.f::<unsafe extern "system" fn(*mut c_void, *mut c_void, i32) -> i32>(18)(c.0.0 as _, device.as_raw(), DX11_1), "placa")?;
                    Arc::new(c)
                }
            };
            let criar = fabrica.f::<unsafe extern "system" fn(*mut c_void, *mut c_void, PCWSTR, *mut *mut c_void) -> i32>(1);
            certo(criar(fabrica.0 as _, contexto.0.0 as _, nome, &mut p), "parte")?;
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
        let p = Parte::nova(device, w!("AMFDisplayCapture"), None)?;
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
    fn ler(&mut self, usar: impl FnOnce(&Objeto, &ID3D11Texture2D) -> Result<()>) -> Result<bool> {
        unsafe {
            let Some(dado) = self.0.parte.pronto()? else { return Ok(false) };
            let imagem = dado.como(&SUPERFICIE)?;
            // O plano é da imagem, e a textura é do plano: nenhum dos dois é devolvido aqui.
            let plano = imagem.f::<unsafe extern "system" fn(*mut c_void, usize) -> *mut c_void>(25)(imagem.0 as _, 0);
            if plano.is_null() {
                return Err(Error::new(E_FAIL, "AMF: imagem vazia"));
            }
            let textura = ManuallyDrop::new(Objeto(plano as _)).simples::<*mut c_void>(4);
            usar(&imagem, ID3D11Texture2D::from_raw_borrowed(&textura).ok_or_else(|| Error::new(E_FAIL, "AMF: imagem sem textura"))?)?;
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

struct Pedido {
    para: Arc<Codificador>,
    pts: i64,
    duracao: i64,
    tela: RECT,
}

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
    formato: DXGI_FORMAT,
    /// Quadros que vão da captura para o codificador, sem passar por mais ninguém.
    diretos: Vec<Pedido>,
    /// Alguém quer a última imagem que foi direto.
    quer_ultima: bool,
    /// O codificador recusou a imagem da captura, que segue inteira.
    recusa: Option<Error>,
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
    device: ID3D11Device,
    contexto: Arc<Contexto>,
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
        let (contexto, dele) = (captura.0.contexto.clone(), device.clone());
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
        Ok(Self { comum, linha: Some(linha), abertas: vec![], troca: 0, visto: 0, device: dele, contexto })
    }

    /// Um codificador que recebe a imagem como ela sai da captura. Só quando ela já vem no formato que ele lê.
    pub fn codificador(&self, s: &crate::encoder::EncoderSettings) -> Result<Option<Arc<Codificador>>> {
        if self.comum.mural.lock().formato != DXGI_FORMAT_B8G8R8A8_UNORM {
            return Ok(None);
        }
        let c = Codificador::novo(&self.device, s, Some(self.contexto.clone()))?;
        // Sem isto no próprio codificador, a conversão seria feita na parte da placa que o jogo usa.
        if !c.converte() {
            return Err(Error::new(E_FAIL, "o codificador desta placa nao converte as cores"));
        }
        Ok(Some(Arc::new(c)))
    }

    /// Este codificador ainda é o desta captura? Ela pode ter sido aberta de novo.
    pub fn minha(&self, c: &Codificador) -> bool {
        Arc::ptr_eq(&self.contexto, &c.p.contexto)
    }

    /// Pede um quadro, que vai da captura para este codificador enquanto o jogo ocupar a tela. Um erro da captura em si
    /// aparece na próxima leitura comum.
    pub fn direto(&self, para: &Arc<Codificador>, pts: i64, duracao: i64, tela: RECT) -> Result<bool> {
        let mut m = self.comum.mural.lock();
        if let Some(e) = m.recusa.take() {
            return Err(e);
        }
        if m.erro.is_some() {
            return Ok(false);
        }
        m.diretos.push(Pedido { para: para.clone(), pts, duracao, tela });
        drop(m);
        self.comum.pedido.dar();
        Ok(true)
    }

    /// A última imagem que foi direto, para o vídeo continuar dela por outro caminho.
    pub fn ultima(&mut self, device: &ID3D11Device, usar: impl FnOnce(&ID3D11Texture2D) -> Result<()>) -> Result<bool> {
        self.comum.mural.lock().quer_ultima = true;
        self.comum.pedido.dar();
        for _ in 0..20 {
            self.comum.chegou.esperar(5);
            if !self.comum.mural.lock().quer_ultima {
                break;
            }
        }
        self.pegar(device, usar)
    }

    /// Mostra a imagem mais nova e pede a próxima. Falso: nenhuma nova ainda.
    pub fn ler(&mut self, device: &ID3D11Device, usar: impl FnOnce(&ID3D11Texture2D) -> Result<()>) -> Result<bool> {
        self.comum.pedido.dar();
        if self.comum.mural.lock().numero == self.visto {
            // Com folga na placa, a de agora chega antes disto.
            self.comum.chegou.esperar(4);
        }
        self.pegar(device, usar)
    }

    fn pegar(&mut self, device: &ID3D11Device, usar: impl FnOnce(&ID3D11Texture2D) -> Result<()>) -> Result<bool> {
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
    // A última imagem que foi direto para um codificador.
    let mut ultima: Option<(Objeto, ID3D11Texture2D)> = None;
    while !c.parar.load(Ordering::Relaxed) {
        c.pedido.esperar(1000);
        if c.parar.load(Ordering::Relaxed) {
            break;
        }
        let quando = clock::now();
        let (diretos, quer_ultima) = {
            let mut m = c.mural.lock();
            (core::mem::take(&mut m.diretos), m.quer_ultima)
        };
        if !diretos.is_empty() {
            captura.ler(|imagem, t| {
                // O jogo pode ter saído enquanto a placa copiava: vale a imagem de antes, e nunca o que entrou na frente.
                let nova = diretos.iter().all(|d| crate::jogo::ocupa(&d.tela));
                if nova {
                    ultima = Some((imagem.outra(), t.clone()));
                }
                let Some((imagem, t)) = &ultima else { return Ok(()) };
                for (i, d) in diretos.iter().enumerate() {
                    // A hora fica guardada na imagem: a que se repete vai em outra, sobre a mesma textura.
                    let r = match (d.para.cabe(), nova && i == 0) {
                        _ if cfg!(debug_assertions) && std::env::var("CORTA_SEM_AMD").is_ok_and(|x| x == "recusa") => Err(Error::new(E_FAIL, "recusa de teste")),
                        (false, _) => Ok(false),
                        (_, true) => d.para.entregar(imagem, d.pts, d.duracao),
                        _ => d.para.enviar(t, d.pts, d.duracao),
                    };
                    match r {
                        Ok(true) => {}
                        Ok(false) => log!("encoder: full, a frame was left out"),
                        Err(e) => c.mural.lock().recusa = Some(e),
                    }
                }
                Ok(())
            })?;
            if !quer_ultima {
                continue;
            }
        }
        let mut publicar = |t: &ID3D11Texture2D| {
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
            (m.nova, m.formato) = (livre, d.Format);
            m.numero += 1;
            m.quando = quando;
            Ok(())
        };
        if quer_ultima {
            if let Some((_, t)) = ultima.take() {
                publicar(&t)?;
            }
            c.mural.lock().quer_ultima = false;
        } else {
            ultima = None;
            captura.ler(|_, t| publicar(t))?;
        }
        c.chegou.dar();
    }
    Ok(())
}

/// Quantos quadros podem estar no codificador: bem menos que o rodízio de imagens, para nenhuma ser redesenhada antes.
const DENTRO: u32 = 10;

pub struct Codificador {
    p: Parte,
    dentro: AtomicU32,
    /// O próximo quadro começa um trecho: o vídeo vinha de outro codificador.
    comecar: AtomicBool,
}

/// Uma linha entrega os quadros e outra recebe o que ficou pronto, como o AMF permite.
unsafe impl Sync for Codificador {}

impl Codificador {
    pub fn abrir(device: &ID3D11Device, s: &crate::encoder::EncoderSettings) -> Result<Self> {
        Self::novo(device, s, None)
    }

    /// `da_captura`: recebe as cores da tela, e o próprio codificador as converte.
    fn novo(device: &ID3D11Device, s: &crate::encoder::EncoderSettings, da_captura: Option<Arc<Contexto>>) -> Result<Self> {
        let rgb = da_captura.is_some();
        let p = Parte::nova(device, w!("AMFVideoEncoderVCE_AVC"), da_captura)?;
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
            if rgb {
                a(w!("InColorProfile"), inteiro(7))?;
                a(w!("InputFullRangeColor"), sim_ou_nao(true))?;
            }
        }
        p.abrir(if rgb { 3 } else { 1 }, s.width, s.height)?;
        Ok(Self { p, dentro: AtomicU32::new(0), comecar: AtomicBool::new(false) })
    }

    pub fn cabe(&self) -> bool {
        self.dentro.load(Ordering::Relaxed) < DENTRO
    }

    /// Entrega um quadro. Falso: o codificador estava cheio, e ele ficou de fora.
    pub fn enviar(&self, textura: &ID3D11Texture2D, pts: i64, duracao: i64) -> Result<bool> {
        unsafe {
            let c = &self.p.contexto.0;
            let mut p = core::ptr::null_mut();
            let f = c.f::<unsafe extern "system" fn(*mut c_void, *mut c_void, *mut *mut c_void, *mut c_void) -> i32>(49);
            certo(f(c.0 as _, textura.as_raw(), &mut p, core::ptr::null_mut()), "imagem")?;
            self.entregar(&Objeto(p as _), pts, duracao)
        }
    }

    fn entregar(&self, imagem: &Objeto, pts: i64, duracao: i64) -> Result<bool> {
        unsafe {
            if self.comecar.swap(false, Ordering::Relaxed) {
                imagem.ajustar(w!("ForcePictureType"), inteiro(2))?;
            }
            imagem.f::<unsafe extern "system" fn(*mut c_void, i64)>(19)(imagem.0 as _, pts);
            imagem.f::<unsafe extern "system" fn(*mut c_void, i64)>(21)(imagem.0 as _, duracao);
            match self.p.parte.f::<unsafe extern "system" fn(*mut c_void, *mut c_void) -> i32>(22)(self.p.parte.0 as _, imagem.0 as _) {
                CHEIO => return Ok(false),
                r => certo(r, "envio")?,
            }
        }
        self.dentro.fetch_add(1, Ordering::Relaxed);
        Ok(true)
    }

    /// O próprio codificador passa as cores da tela para as do vídeo?
    fn converte(&self) -> bool {
        unsafe {
            let mut p = core::ptr::null_mut();
            let r = self.p.parte.f::<unsafe extern "system" fn(*mut c_void, *mut *mut c_void) -> i32>(26)(self.p.parte.0 as _, &mut p);
            r == 0 && !p.is_null() && Objeto(p as _).propriedade(w!("ColorConversion")).is_ok_and(|v| v.tipo == 2 && v.dados[0] == 0)
        }
    }

    pub fn comecar(&self) {
        self.comecar.store(true, Ordering::Relaxed);
    }

    pub fn vazio(&self) -> bool {
        self.dentro.load(Ordering::Relaxed) == 0
    }

    /// Entrega o que ficou pronto: o momento, se começa um trecho, e os dados.
    pub fn ler(&self, mut usar: impl FnMut(i64, bool, &[u8])) -> Result<()> {
        unsafe {
            while let Some(dado) = self.p.parte.pronto()? {
                let b = dado.como(&PACOTE)?;
                let _ = self.dentro.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1));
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
