//! Fontes externas da live: os alertas de doação, seguidor e afins, que os sites entregam como uma página.
//! A página roda escondida, e a imagem dela é colada só na live e na prévia: o clipe não muda.
//! Sem fonte ligada, ou fora da live e da página Transmitir, nada disto é aberto.

use crate::capture;
use crate::clock::{self, SECOND};
use crate::prelude::*;
use crate::rt::{Mutex, error};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering::Relaxed};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use webview2_com::*;
use windows::Foundation::{TimeSpan, TypedEventHandler};
use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::UI::Composition::{Compositor, ContainerVisual};
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::{IDXGIDevice, IDXGIKeyedMutex, IDXGIResource};
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, IInspectable, Interface, PCWSTR, Result, w};
use windows_numerics::Vector2;

/// O nome do canal no mixer.
pub const CANAL: &str = "Alertas";
const MAXIMO: usize = 6;
/// Sem ninguém olhando a página Transmitir e fora da live, as páginas fecham depois disto.
const ESPERA: i64 = 10 * SECOND;
/// Sem imagem nova por este tempo, confere se ainda há algo à vista.
const QUIETA: i64 = SECOND * 4 / 10;
/// E por este, devolve ao Windows a memória que as páginas não estão usando.
const APARAR: i64 = SECOND * 3 / 2;

/// O que a pessoa escolheu. O link não fica aqui nem nos ajustes: ele dá acesso aos alertas dela.
#[derive(Clone, PartialEq, Debug)]
pub struct Fonte {
    pub id: u32,
    /// Canto e largura, em partes da imagem.
    pub lugar: (f32, f32, f32),
    /// Tamanho da página.
    pub pagina: (u32, u32),
}

pub fn ler(v: &Value) -> Vec<Fonte> {
    let uma = |f: &Value| {
        let n = |c: &str| f[c].as_f64().filter(|n| (0.0..=1.0).contains(n)).map(|n| n as f32);
        let lado = |c: &str| f[c].as_u64().unwrap_or(0).clamp(100, 1920) as u32;
        Some(Fonte { id: f["id"].as_u64()? as u32, lugar: (n("x")?, n("y")?, n("l")?.max(0.02)), pagina: (lado("largura"), lado("altura")) })
    };
    v.as_array().into_iter().flatten().filter(|f| f["liga"] == true).filter_map(uma).take(MAXIMO).collect()
}

// ---------- o link ----------

fn arquivo() -> PathBuf {
    crate::ajustes::pasta().join("fontes.chave")
}

fn links() -> BTreeMap<String, String> {
    std::fs::read(arquivo()).ok().and_then(|b| crate::chave::passar(&b, false)).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

fn gravar(l: &BTreeMap<String, String>) -> core::result::Result<(), &'static str> {
    let b = crate::chave::passar(&serde_json::to_vec(l).unwrap_or_default(), true).ok_or("windows")?;
    std::fs::write(arquivo(), b).map_err(|_| "disco")
}

/// O site do link, se ele serve. Sem cifra, só quando é deste próprio PC.
fn site(link: &str) -> Option<&str> {
    let (seguro, resto) = link.strip_prefix("https://").map(|r| (true, r)).or_else(|| link.strip_prefix("http://").map(|r| (false, r)))?;
    let casa = resto.split(['/', '?', '#']).next()?;
    let nome = casa.split(':').next()?;
    let daqui = nome == "localhost" || nome == "127.0.0.1";
    let bom = nome.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-') && (daqui || nome.contains('.') && !nome.starts_with('.') && !nome.ends_with('.'));
    let porta = casa[nome.len()..].strip_prefix(':').is_none_or(|p| p.parse::<u16>().is_ok());
    (bom && porta && (seguro || daqui) && link.len() <= 4096 && !link.chars().any(|c| c.is_control() || c.is_whitespace())).then_some(nome)
}

static COFRE: Mutex<()> = Mutex::new(());

/// Guarda o link e responde só com o site dele, que é o que a tela mostra.
pub fn guardar(id: u32, link: &str) -> core::result::Result<String, &'static str> {
    let link = link.trim();
    let s = site(link).ok_or("formato")?.to_string();
    let _vez = COFRE.lock();
    let mut l = links();
    l.insert(id.to_string(), link.into());
    gravar(&l)?;
    Ok(s)
}

pub fn apagar(id: u32) {
    let _vez = COFRE.lock();
    let mut l = links();
    if l.remove(&id.to_string()).is_some() {
        let _ = if l.is_empty() { std::fs::remove_file(arquivo()).map_err(|_| "disco") } else { gravar(&l) };
    }
}

// ---------- o que está valendo ----------

static ESCOLHIDAS: Mutex<Vec<Fonte>> = Mutex::new(Vec::new());
static ESTADOS: Mutex<BTreeMap<u32, &'static str>> = Mutex::new(BTreeMap::new());
static VIVAS: Mutex<Vec<Arc<Viva>>> = Mutex::new(Vec::new());
/// Quantas páginas têm algo à vista agora.
static A_VISTA: AtomicU32 = AtomicU32::new(0);
/// O processo principal das páginas: o som dos alertas é o dele. Zero: fechadas.
static PROCESSO: AtomicU32 = AtomicU32::new(0);
static ABERTA: AtomicBool = AtomicBool::new(false);
static SAIR: AtomicBool = AtomicBool::new(false);
static TENTAR: AtomicI64 = AtomicI64::new(i64::MIN);

/// Uma página aberta. A imagem mora na placa de vídeo e é lida por quem faz a live.
struct Viva {
    id: u32,
    pagina: (u32, u32),
    lugar: Mutex<(f32, f32, f32)>,
    imagem: ID3D11Texture2D,
    alca: isize,
    /// Sobe a cada imagem nova. Zero: ainda não chegou nenhuma.
    numero: AtomicU32,
    visivel: AtomicBool,
}

// A textura aceita qualquer linha; só a contagem de referências e a alça são usadas fora da linha das páginas.
unsafe impl Send for Viva {}
unsafe impl Sync for Viva {}

impl Viva {
    fn mostrar(&self, sim: bool) {
        if self.visivel.swap(sim, Relaxed) != sim {
            if sim { A_VISTA.fetch_add(1, Relaxed) } else { A_VISTA.fetch_sub(1, Relaxed) };
        }
    }
}

impl Drop for Viva {
    fn drop(&mut self) {
        self.mostrar(false);
    }
}

pub fn definir(f: Vec<Fonte>) {
    for v in VIVAS.lock().iter() {
        if let Some(n) = f.iter().find(|n| n.id == v.id) {
            *v.lugar.lock() = n.lugar;
        }
    }
    *ESCOLHIDAS.lock() = f;
}

/// O lugar de uma só, enquanto ela ainda está sendo arrastada.
pub fn mudar(id: u32, x: f32, y: f32, l: f32) {
    if let Some(v) = VIVAS.lock().iter().find(|v| v.id == id).filter(|_| [x, y, l].iter().all(|n| (0.0..=1.0).contains(n))) {
        *v.lugar.lock() = (x, y, l.max(0.02));
    }
}

/// Algum alerta está na tela agora.
pub fn a_vista() -> bool {
    A_VISTA.load(Relaxed) > 0
}

pub fn processo() -> Option<u32> {
    Some(PROCESSO.load(Relaxed)).filter(|p| *p != 0)
}

/// "abrindo", "pronta", "falhou" ou "sem_link", por fonte. Vazio com as páginas fechadas.
pub fn estados() -> Value {
    ESTADOS.lock().iter().map(|(id, e)| (id.to_string(), json!(e))).collect::<serde_json::Map<_, _>>().into()
}

fn querem() -> bool {
    !SAIR.load(Relaxed) && !ESCOLHIDAS.lock().is_empty() && (crate::ao_vivo() || crate::previa::visto_ha(crate::mostrar::Uso::Live) < ESPERA)
}

/// Uma vez por segundo, e assim que algo muda.
pub fn conferir() {
    let agora = clock::now();
    if !querem() || agora < TENTAR.load(Relaxed) || ABERTA.swap(true, Relaxed) {
        return;
    }
    std::thread::spawn(|| {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        }
        log!("fontes: abrindo");
        let r = correr();
        PROCESSO.store(0, Relaxed);
        VIVAS.lock().clear();
        ESTADOS.lock().clear();
        match r {
            Ok(()) => log!("fontes: fechadas"),
            Err(e) => {
                log!("fontes: {e}");
                let mut m = ESTADOS.lock();
                m.extend(ESCOLHIDAS.lock().iter().map(|f| (f.id, "falhou")));
                TENTAR.store(clock::now() + 15 * SECOND, Relaxed);
            }
        }
        unsafe { CoUninitialize() };
        ABERTA.store(false, Relaxed);
        crate::devolver_memoria();
    });
}

/// Ao sair do programa: fecha as páginas antes dele.
pub fn encerrar() {
    SAIR.store(true, Relaxed);
    for _ in 0..100 {
        if !ABERTA.load(Relaxed) {
            break;
        }
        crate::rt::thread::sleep_ms(20);
    }
}

// ---------- as páginas ----------

fn bombear() {
    let mut m = MSG::default();
    unsafe {
        while PeekMessageW(&mut m, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
    }
}

type Resposta<T> = Rc<RefCell<Option<Result<T>>>>;

fn esperar<T>(r: &Resposta<T>) -> Result<T> {
    let limite = clock::now() + 30 * SECOND;
    loop {
        bombear();
        if let Some(v) = r.borrow_mut().take() {
            return v;
        }
        if clock::now() > limite || SAIR.load(Relaxed) {
            return Err(error("o navegador nao respondeu"));
        }
        crate::rt::thread::sleep_ms(4);
    }
}

struct Pagina {
    fonte: Fonte,
    viva: Arc<Viva>,
    janela: HWND,
    controle: ICoreWebView2Controller,
    _raiz: ContainerVisual,
    quadros: Direct3D11CaptureFramePool,
    sessao: GraphicsCaptureSession,
    chave: IDXGIKeyedMutex,
    /// Quando chegou a última imagem, e se já foi conferido que ela ficou vazia.
    ultima: i64,
    conferida: bool,
    /// Só vai para a live depois de abrir inteira: a página de erro do navegador nunca aparece.
    pronta: bool,
    /// O que a página avisou: 1 abriu, 2 não abriu, 3 o navegador fechou, 4 está indo para outro endereço.
    aviso: Rc<Cell<u8>>,
    recarregar: i64,
}

impl Drop for Pagina {
    fn drop(&mut self) {
        self.viva.mostrar(false);
        let _ = self.sessao.Close();
        let _ = self.quadros.Close();
        unsafe {
            let _ = self.controle.Close();
            let _ = DestroyWindow(self.janela);
        }
    }
}

/// O que todas as páginas usam.
struct Casa {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    aparelho: IDirect3DDevice,
    compositor: Compositor,
    ambiente: ICoreWebView2Environment10,
    evento: HANDLE,
}

unsafe extern "system" fn janela_proc(h: HWND, m: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    unsafe { DefWindowProcW(h, m, w, l) }
}

impl Casa {
    fn nova() -> Result<Self> {
        let (device, context, _) = capture::dispositivo()?;
        unsafe {
            let aparelho = CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)?.cast()?;
            let opcoes = CoreWebView2EnvironmentOptions::default();
            // Os alertas tocam sozinhos, sem ninguém clicar na página.
            opcoes.set_additional_browser_arguments("--autoplay-policy=no-user-gesture-required".to_string());
            let r: Resposta<ICoreWebView2Environment> = Rc::default();
            let c = r.clone();
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                &HSTRING::from(crate::ajustes::pasta().join("webview-fontes").as_os_str()),
                &ICoreWebView2EnvironmentOptions::from(opcoes),
                &CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(move |e, v| {
                    *c.borrow_mut() = Some(e.and_then(|_| v.ok_or_else(|| error("sem navegador"))));
                    Ok(())
                })),
            )?;
            let ambiente = esperar(&r)?.cast()?;
            RegisterClassW(&WNDCLASSW { lpfnWndProc: Some(janela_proc), hInstance: GetModuleHandleW(None)?.into(), lpszClassName: w!("AfterClutchFontes"), ..Default::default() });
            Ok(Self { device, context, aparelho, compositor: Compositor::new()?, ambiente, evento: CreateEventW(None, false, false, None)? })
        }
    }

    fn abrir(&self, fonte: &Fonte, link: &str) -> Result<Pagina> {
        let (l, a) = fonte.pagina;
        unsafe {
            // Nunca é mostrada: só serve de dona da página.
            let janela = CreateWindowExW(WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, w!("AfterClutchFontes"), w!("Alertas do AfterClutch"), WS_POPUP, 0, 0, l as i32, a as i32, None, None, Some(GetModuleHandleW(None)?.into()), None)?;
            let r = self.montar(fonte, link, janela);
            if r.is_err() {
                let _ = DestroyWindow(janela);
            }
            r
        }
    }

    unsafe fn montar(&self, fonte: &Fonte, link: &str, janela: HWND) -> Result<Pagina> {
        let (l, a) = fonte.pagina;
        unsafe {
            let opcoes = self.ambiente.CreateCoreWebView2ControllerOptions()?;
            // Sem isto, o link ficaria no histórico, em disco e sem proteção.
            opcoes.SetIsInPrivateModeEnabled(true)?;
            let r: Resposta<ICoreWebView2CompositionController> = Rc::default();
            let c = r.clone();
            self.ambiente.CreateCoreWebView2CompositionControllerWithOptions(
                janela,
                &opcoes,
                &CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(move |e, v| {
                    *c.borrow_mut() = Some(e.and_then(|_| v.ok_or_else(|| error("sem pagina"))));
                    Ok(())
                })),
            )?;
            let composto = esperar(&r)?;
            let controle: ICoreWebView2Controller = composto.cast()?;
            let tamanho = Vector2 { X: l as f32, Y: a as f32 };
            let raiz = self.compositor.CreateContainerVisual()?;
            raiz.SetSize(tamanho)?;
            composto.SetRootVisualTarget(&raiz)?;
            controle.cast::<ICoreWebView2Controller2>()?.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR::default())?;
            let escala: ICoreWebView2Controller3 = controle.cast()?;
            escala.SetShouldDetectMonitorScaleChanges(false)?;
            escala.SetRasterizationScale(1.0)?;
            controle.SetBounds(RECT { left: 0, top: 0, right: l as i32, bottom: a as i32 })?;
            controle.SetIsVisible(true)?;

            let pagina = controle.CoreWebView2()?;
            let aviso = Rc::new(Cell::new(0u8));
            fechar_portas(&pagina, &aviso)?;

            let imagem = {
                let d = D3D11_TEXTURE2D_DESC {
                    Width: l, Height: a, MipLevels: 1, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                    BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                    CPUAccessFlags: 0, MiscFlags: D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0 as u32,
                };
                let mut t = None;
                self.device.CreateTexture2D(&d, None, Some(&mut t))?;
                t.unwrap()
            };
            let alca = imagem.cast::<IDXGIResource>()?.GetSharedHandle()?.0 as isize;
            let chave = imagem.cast()?;

            let tam = SizeInt32 { Width: l as i32, Height: a as i32 };
            let item = GraphicsCaptureItem::CreateFromVisual(&raiz)?;
            let quadros = Direct3D11CaptureFramePool::CreateFreeThreaded(&self.aparelho, DirectXPixelFormat::B8G8R8A8UIntNormalized, 2, tam)?;
            let sessao = quadros.CreateCaptureSession(&item)?;
            let _ = sessao.SetIsCursorCaptureEnabled(false);
            let _ = sessao.SetIsBorderRequired(false);
            // Até 60 por segundo, como a live.
            let _ = sessao.SetMinUpdateInterval(TimeSpan { Duration: SECOND / 66 });
            let evento = self.evento.0 as isize;
            quadros.FrameArrived(&TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| SetEvent(HANDLE(evento as _))))?;
            sessao.StartCapture()?;

            let mut processo = 0;
            pagina.BrowserProcessId(&mut processo)?;
            PROCESSO.store(processo, Relaxed);
            pagina.Navigate(&HSTRING::from(link))?;
            let viva = Arc::new(Viva { id: fonte.id, pagina: fonte.pagina, lugar: Mutex::new(fonte.lugar), imagem, alca, numero: AtomicU32::new(0), visivel: AtomicBool::new(false) });
            Ok(Pagina { fonte: fonte.clone(), viva, janela, controle, _raiz: raiz, quadros, sessao, chave, ultima: clock::now(), conferida: true, aviso, pronta: false, recarregar: i64::MAX })
        }
    }

    /// Guarda a imagem mais nova. Devolve se chegou alguma.
    fn olhar(&self, p: &mut Pagina) -> Result<bool> {
        let mut novo = None;
        while let Ok(q) = p.quadros.TryGetNextFrame() {
            if let Some(velho) = novo.replace(q) {
                let _ = velho.Close();
            }
        }
        let Some(q) = novo else { return Ok(false) };
        unsafe {
            let t: ID3D11Texture2D = q.Surface()?.cast::<IDirect3DDxgiInterfaceAccess>()?.GetInterface()?;
            // Quem lê só copia, e larga em seguida.
            if prender(&p.chave, 50) {
                self.context.CopyResource(&p.viva.imagem, &t);
                p.chave.ReleaseSync(0)?;
                self.context.Flush();
                p.viva.numero.fetch_add(1, Relaxed);
                p.viva.mostrar(p.pronta);
            }
        }
        let _ = q.Close();
        (p.ultima, p.conferida) = (clock::now(), false);
        Ok(true)
    }

    /// A página parou: se não sobrou nada desenhado, a live deixa de gastar com ela.
    fn vazia(&self, p: &Pagina) -> Result<bool> {
        let (l, a) = p.fonte.pagina;
        unsafe {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            p.viva.imagem.GetDesc(&mut d);
            (d.Usage, d.BindFlags, d.CPUAccessFlags, d.MiscFlags) = (D3D11_USAGE_STAGING, 0, D3D11_CPU_ACCESS_READ.0 as u32, 0);
            let mut ponte = None;
            self.device.CreateTexture2D(&d, None, Some(&mut ponte))?;
            let ponte = ponte.unwrap();
            if !prender(&p.chave, 50) {
                return Ok(false);
            }
            self.context.CopyResource(&ponte, &p.viva.imagem);
            p.chave.ReleaseSync(0)?;
            let mut m = D3D11_MAPPED_SUBRESOURCE::default();
            self.context.Map(&ponte, 0, D3D11_MAP_READ, 0, Some(&mut m))?;
            let vazia = (0..a as usize).all(|y| {
                core::slice::from_raw_parts((m.pData as *const u32).byte_add(y * m.RowPitch as usize), l as usize).iter().all(|p| p >> 24 <= 2)
            });
            self.context.Unmap(&ponte, 0);
            Ok(vazia)
        }
    }
}

/// A trava da imagem entre as duas linhas. O "não deu tempo" do Windows conta como sucesso, por isso a conferência exata.
fn prender(c: &IDXGIKeyedMutex, ms: u32) -> bool {
    unsafe { (Interface::vtable(c).AcquireSync)(c.as_raw(), 0, ms) == S_OK }
}

/// A página só desenha e toca som: não baixa nada, não abre janelas e não pede câmera, microfone nem avisos.
unsafe fn fechar_portas(p: &ICoreWebView2, aviso: &Rc<Cell<u8>>) -> Result<()> {
    unsafe {
        let a = p.Settings()?;
        a.SetAreDefaultScriptDialogsEnabled(false)?;
        a.SetAreDevToolsEnabled(false)?;
        a.SetAreDefaultContextMenusEnabled(false)?;
        a.SetAreHostObjectsAllowed(false)?;
        a.SetIsWebMessageEnabled(false)?;
        let mut t = 0i64;
        p.add_NewWindowRequested(
            &NewWindowRequestedEventHandler::create(Box::new(|_, e| e.map_or(Ok(()), |e| e.SetHandled(true)))),
            &mut t,
        )?;
        p.add_PermissionRequested(
            &PermissionRequestedEventHandler::create(Box::new(|_, e| e.map_or(Ok(()), |e| e.SetState(COREWEBVIEW2_PERMISSION_STATE_DENY)))),
            &mut t,
        )?;
        p.cast::<ICoreWebView2_4>()?.add_DownloadStarting(
            &DownloadStartingEventHandler::create(Box::new(|_, e| e.map_or(Ok(()), |e| e.SetCancel(true)))),
            &mut t,
        )?;
        let c = aviso.clone();
        p.add_NavigationStarting(
            &NavigationStartingEventHandler::create(Box::new(move |_, _| {
                c.set(4);
                Ok(())
            })),
            &mut t,
        )?;
        let c = aviso.clone();
        p.add_NavigationCompleted(
            &NavigationCompletedEventHandler::create(Box::new(move |_, e| {
                let mut ok = Default::default();
                if let Some(e) = e {
                    e.IsSuccess(&mut ok)?;
                }
                c.set(if ok.as_bool() { 1 } else { 2 });
                Ok(())
            })),
            &mut t,
        )?;
        let c = aviso.clone();
        p.add_ProcessFailed(
            &ProcessFailedEventHandler::create(Box::new(move |_, e| {
                let mut tipo = COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED;
                if let Some(e) = e {
                    e.ProcessFailedKind(&mut tipo)?;
                }
                // As outras partes do navegador voltam sozinhas.
                if tipo == COREWEBVIEW2_PROCESS_FAILED_KIND_BROWSER_PROCESS_EXITED {
                    c.set(3);
                } else if tipo == COREWEBVIEW2_PROCESS_FAILED_KIND_RENDER_PROCESS_EXITED {
                    c.set(2);
                }
                Ok(())
            })),
            &mut t,
        )?;
    }
    Ok(())
}

fn correr() -> Result<()> {
    let _fila = unsafe {
        CreateDispatcherQueueController(DispatcherQueueOptions {
            dwSize: size_of::<DispatcherQueueOptions>() as u32,
            threadType: DQTYPE_THREAD_CURRENT,
            apartmentType: DQTAT_COM_NONE,
        })?
    };
    let casa = Casa::nova()?;
    let mut paginas: Vec<Pagina> = Vec::new();
    let r = cuidar(&casa, &mut paginas);
    VIVAS.lock().clear();
    paginas.clear();
    unsafe {
        let _ = CloseHandle(casa.evento);
    }
    drop(casa);
    // O navegador termina de fechar com as mensagens andando.
    for _ in 0..30 {
        bombear();
        crate::rt::thread::sleep_ms(10);
    }
    r
}

fn cuidar(casa: &Casa, paginas: &mut Vec<Pagina>) -> Result<()> {
    let (mut ultima, mut aparou) = (clock::now(), false);
    let mut vale: Vec<Fonte> = Vec::new();
    while querem() {
        bombear();
        let novas = ESCOLHIDAS.lock().clone();
        if novas != vale {
            vale = novas;
            // Mudar só o lugar não recarrega a página.
            paginas.retain(|p| vale.iter().any(|f| f.id == p.fonte.id && f.pagina == p.fonte.pagina));
            let faltam: Vec<_> = vale.iter().filter(|f| !paginas.iter().any(|p| p.fonte.id == f.id)).cloned().collect();
            let guardados = if faltam.is_empty() { BTreeMap::new() } else { links() };
            ESTADOS.lock().retain(|id, _| vale.iter().any(|f| f.id == *id));
            for f in faltam {
                let Some(link) = guardados.get(&f.id.to_string()).filter(|l| site(l).is_some()) else {
                    ESTADOS.lock().insert(f.id, "sem_link");
                    continue;
                };
                ESTADOS.lock().insert(f.id, "abrindo");
                paginas.push(casa.abrir(&f, link)?);
            }
            *VIVAS.lock() = paginas.iter().map(|p| p.viva.clone()).collect();
            // O lugar pode ter mudado enquanto a página abria.
            let agora = ESCOLHIDAS.lock().clone();
            definir(agora);
            (ultima, aparou) = (clock::now(), false);
        }
        let agora = clock::now();
        for p in paginas.iter_mut() {
            let aviso = p.aviso.take();
            if aviso != 0 {
                p.pronta = aviso == 1;
                p.viva.mostrar(false);
                // O que já estiver desenhado entra na próxima conferência.
                (p.ultima, p.conferida) = (agora, false);
            }
            match aviso {
                1 => drop(ESTADOS.lock().insert(p.fonte.id, "pronta")),
                2 => {
                    ESTADOS.lock().insert(p.fonte.id, "falhou");
                    p.recarregar = agora + 10 * SECOND;
                }
                3 => return Err(error("o navegador fechou")),
                _ => {}
            }
            if agora > p.recarregar {
                p.recarregar = i64::MAX;
                unsafe { p.controle.CoreWebView2()?.Reload()? };
            }
            if casa.olhar(p)? {
                (ultima, aparou) = (agora, false);
            } else if p.pronta && !p.conferida && agora - p.ultima > QUIETA {
                p.conferida = true;
                p.viva.mostrar(!casa.vazia(p)?);
            }
        }
        if !aparou && agora - ultima > APARAR && ESTADOS.lock().values().all(|e| *e != "abrindo") {
            aparou = true;
            crate::util::aparar(&[PROCESSO.load(Relaxed)]);
        }
        unsafe { MsgWaitForMultipleObjects(Some(&[casa.evento]), false, if aparou { 250 } else { 50 }, QS_ALLINPUT) };
    }
    Ok(())
}

// ---------- a colagem ----------

/// Cola os alertas em uma imagem NV12, pela placa de vídeo. Mora na linha que faz a imagem.
#[derive(Default)]
pub struct Cola {
    pincel: Option<Pincel>,
    falhou: bool,
}

struct Pincel {
    device: ID3D11Device,
    onde: ID3D11VertexShader,
    luz: ID3D11PixelShader,
    cor: ID3D11PixelShader,
    filtro: ID3D11SamplerState,
    mistura: ID3D11BlendState,
    lugar: ID3D11Buffer,
    abertas: Vec<Aberta>,
}

/// Uma cópia própria, com versões menores: encolhida, a letra do alerta não serrilha.
struct Aberta {
    viva: Arc<Viva>,
    deles: ID3D11Texture2D,
    chave: IDXGIKeyedMutex,
    minha: ID3D11Texture2D,
    vista: ID3D11ShaderResourceView,
    numero: u32,
}

impl Cola {
    /// Um problema aqui deixa a live sem alertas, mas não a derruba.
    pub fn colar(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, alvo: &ID3D11Texture2D, tamanho: (u32, u32)) {
        if self.falhou || !a_vista() {
            return;
        }
        if let Err(e) = self.tentar(device, context, alvo, tamanho) {
            log!("fontes: nao colou: {e}");
            (self.pincel, self.falhou) = (None, true);
        }
    }

    fn tentar(&mut self, device: &ID3D11Device, context: &ID3D11DeviceContext, alvo: &ID3D11Texture2D, tamanho: (u32, u32)) -> Result<()> {
        if self.pincel.is_none() {
            self.pincel = Some(Pincel::novo(device)?);
        }
        self.pincel.as_mut().unwrap().pintar(context, alvo, tamanho)
    }
}

/// Canto e canto oposto no espaço da placa, de -1 a 1, com o de cima positivo.
fn caixa((x, y, l): (f32, f32, f32), pagina: (u32, u32), (w, h): (u32, u32)) -> [f32; 4] {
    let a = l * w as f32 / h as f32 * pagina.1 as f32 / pagina.0 as f32;
    [x * 2.0 - 1.0, 1.0 - y * 2.0, (x + l) * 2.0 - 1.0, 1.0 - (y + a) * 2.0]
}

impl Pincel {
    fn novo(device: &ID3D11Device) -> Result<Self> {
        unsafe {
            let (mut onde, mut luz, mut cor, mut filtro, mut mistura, mut lugar) = (None, None, None, None, None, None);
            device.CreateVertexShader(include_bytes!("alerta-onde.cso"), None, Some(&mut onde))?;
            device.CreatePixelShader(include_bytes!("alerta-luz.cso"), None, Some(&mut luz))?;
            device.CreatePixelShader(include_bytes!("alerta-cor.cso"), None, Some(&mut cor))?;
            device.CreateSamplerState(
                &D3D11_SAMPLER_DESC {
                    Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
                    AddressU: D3D11_TEXTURE_ADDRESS_CLAMP, AddressV: D3D11_TEXTURE_ADDRESS_CLAMP, AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
                    MaxLOD: f32::MAX, ..Default::default()
                },
                Some(&mut filtro),
            )?;
            // A cor já vem multiplicada pela transparência.
            let mut b = D3D11_BLEND_DESC::default();
            b.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
                BlendEnable: true.into(),
                SrcBlend: D3D11_BLEND_ONE, DestBlend: D3D11_BLEND_INV_SRC_ALPHA, BlendOp: D3D11_BLEND_OP_ADD,
                SrcBlendAlpha: D3D11_BLEND_ONE, DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA, BlendOpAlpha: D3D11_BLEND_OP_ADD,
                RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
            };
            device.CreateBlendState(&b, Some(&mut mistura))?;
            device.CreateBuffer(
                &D3D11_BUFFER_DESC { ByteWidth: 16, Usage: D3D11_USAGE_DEFAULT, BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32, ..Default::default() },
                None,
                Some(&mut lugar),
            )?;
            Ok(Self {
                device: device.clone(), onde: onde.unwrap(), luz: luz.unwrap(), cor: cor.unwrap(),
                filtro: filtro.unwrap(), mistura: mistura.unwrap(), lugar: lugar.unwrap(), abertas: Vec::new(),
            })
        }
    }

    fn abrir(&self, viva: &Arc<Viva>) -> Result<Aberta> {
        unsafe {
            let mut deles: Option<ID3D11Texture2D> = None;
            self.device.OpenSharedResource(HANDLE(viva.alca as _), &mut deles)?;
            let deles = deles.ok_or_else(|| error("sem a imagem do alerta"))?;
            let d = D3D11_TEXTURE2D_DESC {
                Width: viva.pagina.0, Height: viva.pagina.1, MipLevels: 0, ArraySize: 1, Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 }, Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE | D3D11_BIND_RENDER_TARGET).0 as u32,
                CPUAccessFlags: 0, MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
            };
            let (mut minha, mut vista) = (None, None);
            self.device.CreateTexture2D(&d, None, Some(&mut minha))?;
            let minha = minha.unwrap();
            self.device.CreateShaderResourceView(&minha, None, Some(&mut vista))?;
            Ok(Aberta { viva: viva.clone(), chave: deles.cast()?, deles, minha, vista: vista.unwrap(), numero: 0 })
        }
    }

    fn pintar(&mut self, context: &ID3D11DeviceContext, alvo: &ID3D11Texture2D, tamanho: (u32, u32)) -> Result<()> {
        let vivas = VIVAS.lock().clone();
        self.abertas.retain(|a| vivas.iter().any(|v| Arc::ptr_eq(v, &a.viva)));
        for v in &vivas {
            if v.visivel.load(Relaxed) && !self.abertas.iter().any(|a| Arc::ptr_eq(v, &a.viva)) {
                let a = self.abrir(v)?;
                self.abertas.push(a);
            }
        }
        unsafe {
            for a in self.abertas.iter_mut().filter(|a| a.viva.visivel.load(Relaxed)) {
                let n = a.viva.numero.load(Relaxed);
                // Ocupada, fica a imagem anterior: a live não espera pelo alerta.
                if n != a.numero && prender(&a.chave, 0) {
                    context.CopySubresourceRegion(&a.minha, 0, 0, 0, 0, &a.deles, 0, None);
                    a.chave.ReleaseSync(0)?;
                    context.GenerateMips(&a.vista);
                    a.numero = n;
                }
            }
            context.VSSetShader(&self.onde, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.lugar.clone())]));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.PSSetSamplers(0, Some(&[Some(self.filtro.clone())]));
            context.OMSetBlendState(&self.mistura, None, u32::MAX);
            for (formato, ps, d) in [(DXGI_FORMAT_R8_UNORM, &self.luz, 1), (DXGI_FORMAT_R8G8_UNORM, &self.cor, 2)] {
                let mut plano = None;
                let v = D3D11_RENDER_TARGET_VIEW_DESC { Format: formato, ViewDimension: D3D11_RTV_DIMENSION_TEXTURE2D, ..Default::default() };
                self.device.CreateRenderTargetView(alvo, Some(&v), Some(&mut plano))?;
                context.OMSetRenderTargets(Some(&[plano]), None);
                context.RSSetViewports(Some(&[D3D11_VIEWPORT { Width: (tamanho.0 / d) as f32, Height: (tamanho.1 / d) as f32, MaxDepth: 1.0, ..Default::default() }]));
                context.PSSetShader(ps, None);
                for a in self.abertas.iter().filter(|a| a.numero > 0 && a.viva.visivel.load(Relaxed)) {
                    let c = caixa(*a.viva.lugar.lock(), a.viva.pagina, tamanho);
                    context.UpdateSubresource(&self.lugar, 0, None, c.as_ptr() as _, 16, 0);
                    context.PSSetShaderResources(0, Some(&[Some(a.vista.clone())]));
                    context.Draw(4, 0);
                }
            }
            // Solta a imagem da live: o codificador e o conversor vêm em seguida.
            context.OMSetRenderTargets(None, None);
            context.PSSetShaderResources(0, Some(&[None]));
        }
        Ok(())
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn link_bom_e_ruim() {
        for (l, s) in [
            ("https://widget.livepix.gg/embed/0000-falso", "widget.livepix.gg"),
            ("https://streamelements.com/overlay/abc/def", "streamelements.com"),
            ("http://localhost:7474/alerta.html?a=1", "localhost"),
            ("http://127.0.0.1:8080", "127.0.0.1"),
        ] {
            assert_eq!(site(l), Some(s), "{l}");
        }
        for l in ["", "widget.livepix.gg/embed/1", "http://livepix.gg/x", "file:///C:/x.html", "javascript:alert(1)", "https://", "https://a b.com", "https://x@livepix.gg/", "https://semponto/", "https://a.com:porta/", "https://a.com/\n"] {
            assert!(site(l).is_none(), "{l:?}");
        }
    }

    #[test]
    fn so_as_ligadas_e_com_lugar() {
        let v = json!([
            {"id": 1, "liga": true, "x": 0.1, "y": 0, "l": 0.3, "largura": 800, "altura": 600},
            {"id": 2, "liga": false, "x": 0.1, "y": 0, "l": 0.3, "largura": 800, "altura": 600},
            {"id": 3, "liga": true, "x": 7, "y": 0, "l": 0.3},
            {"id": 4, "liga": true, "x": 0, "y": 0, "l": 1, "largura": 99999, "altura": 1},
        ]);
        let f = ler(&v);
        assert_eq!(f.iter().map(|f| f.id).collect::<Vec<_>>(), [1, 4]);
        assert_eq!((f[0].lugar, f[0].pagina, f[1].pagina), ((0.1, 0.0, 0.3), (800, 600), (1920, 100)));
        assert!(ler(&Value::Null).is_empty());
    }

    #[test]
    fn caixa_no_lugar_certo() {
        // Página 16:9 ocupando a imagem toda.
        let c = caixa((0.0, 0.0, 1.0), (1920, 1080), (1280, 720));
        assert!(c.iter().zip([-1.0, 1.0, 1.0, -1.0]).all(|(a, b)| (a - b).abs() < 1e-5), "{c:?}");
        // 800x600 com 1/4 da largura de 1920x1080: 480x360 pontos.
        let c = caixa((0.5, 0.5, 0.25), (800, 600), (1920, 1080));
        assert!(c.iter().zip([0.0, 0.0, 0.5, -2.0 / 3.0]).all(|(a, b)| (a - b).abs() < 1e-5), "{c:?}");
    }
}
