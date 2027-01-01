//! A gravação do AfterClutch: cuida do ícone perto do relógio, guarda os últimos segundos do jogo
//! já comprimidos e salva um MP4 quando a tecla é apertada. Roda em uma linha própria, com ou sem
//! a janela do programa aberta.

extern crate alloc;

/// Registro curto em `gravador.log`, recomeçado a cada abertura.
#[macro_export]
macro_rules! log {
    ($($t:tt)*) => { $crate::anotar(&format!($($t)*)) };
}

mod ajustes;
#[allow(dead_code)]
mod audio;
mod camera;
mod chave;
#[allow(dead_code)]
mod capture;
mod clock;
mod deposito;
mod encoder;
mod fontes;
mod gravacao;
mod janela;
mod jogo;
mod live;
mod mixer;
mod mostrar;
#[allow(dead_code)]
mod mux;
mod notificacao;
mod portao;
pub mod pastas;
#[allow(unused_imports)]
mod prelude;
mod previa;
#[allow(dead_code)]
mod ring;
mod qualidade;
mod rt;
mod rtmp;
mod tls;
mod util;
mod volto;

use ajustes::{Ajustes, MAXIMO};
use capture::VideoConfig;
use ring::Ring;
use rt::Mutex;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Once, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_FULL, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{PCWSTR, w};

const ICONE: &[u8] = include_bytes!("../../ui/icone-64.rgba");
const WM_BANDEJA: u32 = WM_APP + 1;
const TECLA: i32 = 1;
const TECLA_MUDO: i32 = 2;
const TECLA_GRAVAR: i32 = 3;
/// Começar (1) ou parar (0) o gravador, ou o contrário do que está (2).
const WM_GRAVAR: u32 = WM_APP + 2;

/// Com menos que isto livre no disco dos arquivos temporários, o trecho guardado para de crescer.
const DISCO_MINIMO: u64 = 1_000_000_000;
/// E, com isto livre, volta a crescer.
const DISCO_FOLGA: u64 = 3_000_000_000;
/// O que ainda se guarda com o disco cheio ou com defeito, quando tudo pode ficar na memória.
const TETO_SEM_DISCO: usize = 300_000_000;
/// Segundos até esquecer uma imagem escolhida que não está em uso.
const LARGADA: u32 = 300;
/// Clipe que demora a ser escrito: avisa na hora que a tecla funcionou.
const DEMORADO: u32 = 300;

/// O que o usuário pediu no ícone perto do relógio.
pub enum Pedido {
    Abrir,
    Fechar,
}

static AVISAR: OnceLock<Box<dyn Fn(Pedido) + Send + Sync>> = OnceLock::new();
static ESTADO: Mutex<Value> = Mutex::new(Value::Null);
static LIGADO: AtomicBool = AtomicBool::new(false);
static JANELA: AtomicIsize = AtomicIsize::new(0);
static LINHA: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
/// Preso enquanto um clipe é escrito: fechar o programa espera por ele.
static SALVANDO: Mutex<()> = Mutex::new(());
/// Segundos até devolver memória ao Windows; zero quando não há o que devolver.
static DEVOLVER: AtomicU32 = AtomicU32::new(0);
/// O mesmo, para o navegador da janela.
static APARAR: AtomicU32 = AtomicU32::new(0);

pub fn anotar(t: &str) {
    static ARQUIVO: OnceLock<Mutex<Option<std::fs::File>>> = OnceLock::new();
    let f = ARQUIVO.get_or_init(|| {
        let _ = std::fs::create_dir_all(ajustes::pasta());
        Mutex::new(std::fs::File::create(ajustes::pasta().join("gravador.log")).ok())
    });
    if let Some(f) = f.lock().as_mut() {
        let _ = writeln!(f, "{} {t}", util::agora());
    }
}

/// Captura de imagem e de som rodando. Ao sair de uso, para as duas e espera terminarem.
struct Gravacao {
    parar: Arc<AtomicBool>,
    linhas: Vec<JoinHandle<()>>,
    estado: Arc<Mutex<String>>,
    /// "ok" ou o motivo de a câmera não estar gravando. Vazio sem câmera.
    camera: Arc<Mutex<String>>,
}

impl Gravacao {
    fn iniciar(a: &Ajustes, anel: &Arc<Mutex<Ring>>) -> Self {
        let som = a.som(jogo::todos());
        let faixas = som.track_names();
        {
            let mut r = anel.lock();
            r.set_keep(a.segundos);
            r.set_audio_tracks(faixas.clone());
        }
        let parar = Arc::new(AtomicBool::new(false));
        let estado = Arc::new(Mutex::new(String::new()));
        // A webcam entra na imagem ou, no modo separado, vira uma faixa à parte.
        *camera::LUGAR.lock() = a.camera_lugar;
        let webcam = (a.camera && a.camera_dentro).then(Arc::<camera::Ultima>::default);
        let (height, fps, mbps) = capture::pc().resolver(a.altura, a.fps, a.mbps);
        let video = VideoConfig { monitor: 0, fps, bitrate: mbps * 1_000_000, height, keep_stretched: true, desktop: a.tela, webcam: webcam.clone() };
        let mut linhas = Vec::new();
        preparar();
        let (r, p, e) = (anel.clone(), parar.clone(), estado.clone());
        linhas.push(std::thread::spawn(move || capture::run(video, r, p, e)));
        // Sem nenhum som escolhido, a live ainda pode levar o dos alertas.
        if !faixas.is_empty() || !a.fontes.is_empty() {
            let (r, p) = (anel.clone(), parar.clone());
            linhas.push(std::thread::spawn(move || audio::run(som, r, p)));
        }
        let camera = Arc::new(Mutex::new(String::new()));
        if a.camera {
            let (id, p, c) = (a.camera_id.clone(), parar.clone(), camera.clone());
            let r = webcam.map_or_else(|| camera::Destino::Faixa(anel.clone()), camera::Destino::Imagem);
            linhas.push(std::thread::spawn(move || camera::run(id, r, p, c)));
        }
        Self { parar, linhas, estado, camera }
    }
}

impl Drop for Gravacao {
    fn drop(&mut self) {
        self.parar.store(true, Ordering::Relaxed);
        // O driver da placa às vezes trava ao desligar o codificador: não espera para sempre.
        let limite = Instant::now() + Duration::from_secs(3);
        for l in self.linhas.drain(..) {
            while !l.is_finished() && Instant::now() < limite {
                std::thread::sleep(Duration::from_millis(5));
            }
            if l.is_finished() {
                let _ = l.join();
            } else {
                log!("o codificador nao desligou; seguindo sem ele");
            }
        }
    }
}

struct App {
    ajustes: Ajustes,
    lido: Option<SystemTime>,
    anel: Arc<Mutex<Ring>>,
    gravacao: Option<Gravacao>,
    /// Nome e executável.
    jogo: Option<(String, String)>,
    tecla_ok: bool,
    /// A tecla de silenciar a live que está ocupada agora.
    mudo: Option<(u32, u32)>,
    ultimo: Arc<Mutex<String>>,
    /// O gravador, só enquanto grava. `quer`: a pessoa mandou gravar e ainda não mandou parar.
    gravador: Option<gravacao::Gravador>,
    quer: bool,
    /// A tecla de gravar que está ocupada agora.
    gravar: Option<(u32, u32)>,
    /// Segundos com uma imagem escolhida que ninguém está usando.
    a_toa: u32,
    voltas: u32,
}

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });

fn mudou() -> Option<SystemTime> {
    std::fs::metadata(ajustes::pasta().join("gravador.json")).and_then(|m| m.modified()).ok()
}

impl App {
    fn aplicar(&mut self, janela: HWND, novos: Ajustes) {
        jogo::definir(novos.lista_de_jogos(), novos.ignorados.clone(), novos.automatico);
        util::abrir_com_windows(novos.com_windows);
        unsafe {
            let _ = UnregisterHotKey(Some(janela), TECLA);
            let m = HOT_KEY_MODIFIERS(novos.modificadores) | MOD_NOREPEAT;
            self.tecla_ok = !novos.ligado || RegisterHotKey(Some(janela), TECLA, m, novos.tecla).is_ok();
        }
        LIGADO.store(novos.ligado, Ordering::Relaxed);
        mixer::LIVE.definir(novos.sons_na_live.clone());
        mixer::GRAVACAO.definir(novos.sons_na_gravacao.clone());
        fontes::definir(novos.fontes.clone());
        // Desligar a gravação para tudo.
        self.quer &= novos.ligado || !self.ajustes.ligado;
        self.ajustes = novos;
        // Recomeça com as escolhas novas; o que estava guardado era das antigas.
        self.parar_captura();
    }

    fn parar_captura(&mut self) {
        self.gravacao = None;
        // O gravador ainda pega o fim do que estava guardado.
        if let Some(g) = &self.gravador {
            g.acabou();
        }
        self.anel.lock().clear();
    }

    /// O nome que vai no arquivo: o do jogo, o da janela escolhida ou "Tela".
    fn nome(&self) -> String {
        match mostrar::atual(self.ajustes.tela) {
            mostrar::Vista::Janela(_) => mostrar::programa().map_or("Janela".into(), |e| maiuscula(rt::path::file_stem(&e))),
            // Com o jogo atrás de outra janela, a imagem é da tela.
            mostrar::Vista::Tela if !jogo::na_frente() => "Tela".into(),
            _ => self.jogo.as_ref().map_or("Clipe", |j| &j.0).into(),
        }
    }

    fn mandar_gravar(&mut self, janela: HWND, como: usize) {
        let quer = como == 1 || como == 2 && !self.quer;
        if quer && !(self.ajustes.tela || mostrar::sem_jogo() || jogo::aberto().is_some()) {
            gravacao::avisar("Abra o jogo, ou escolha a tela ou uma janela para gravar.");
            return notificacao::mostrar("Nada para gravar ainda", "Abra o jogo ou escolha o que mostrar", false);
        }
        self.quer = quer;
        gravacao::avisar("");
        self.passo(janela);
    }

    /// Liga e desliga o gravador conforme o pedido e a captura.
    fn cuidar_do_gravador(&mut self) {
        if self.gravador.as_ref().is_some_and(|g| g.terminou()) {
            let g = self.gravador.take().unwrap();
            // Parou sozinho: disco cheio ou defeito. Um recomeço da captura só abre outro arquivo.
            self.quer &= g.pediram();
        }
        match (&self.gravador, self.quer, &self.gravacao) {
            (None, true, Some(_)) => {
                let (pasta, nome) = (pastas::gravacoes(&json!({"pasta": self.ajustes.pasta})), self.nome());
                notificacao::mostrar("Gravando", &nome, true);
                util::tocar_aviso(true);
                self.gravador = Some(gravacao::Gravador::comecar(&self.anel, nome, pasta, self.ajustes.camera && !self.ajustes.camera_dentro, &self.ultimo));
            }
            (Some(g), false, _) => g.parar(),
            _ => {}
        }
        gravacao::QUER.store(self.quer, Ordering::Relaxed);
    }

    /// A imagem escolhida na hora vale enquanto serve para alguma coisa: depois, volta ao ajuste.
    fn cuidar_da_escolha(&mut self) {
        mostrar::conferir();
        let usando = self.quer || self.gravador.is_some() || ao_vivo();
        if usando {
            self.a_toa = u32::MAX;
        } else if mostrar::escolhida().is_none() || previa::querem() && self.a_toa != u32::MAX {
            self.a_toa = 0;
        } else if self.a_toa >= LARGADA {
            self.a_toa = 0;
            mostrar::voltar();
        } else {
            self.a_toa += 1;
        }
    }

    /// Uma vez por segundo: ajustes novos, jogo aberto ou fechado, e o estado para a tela.
    fn passo(&mut self, janela: HWND) {
        let gravava = self.gravacao.is_some();
        self.cuidar_da_escolha();
        self.conferir(janela);
        self.cuidar_do_gravador();
        let gravar = (self.ajustes.gravar_atalho && (self.ajustes.ligado || self.quer)).then_some((self.ajustes.gravar_modificadores, self.ajustes.gravar_tecla));
        if gravar != self.gravar {
            self.gravar = gravar;
            unsafe {
                let _ = UnregisterHotKey(Some(janela), TECLA_GRAVAR);
                let ok = gravar.is_none_or(|(m, t)| RegisterHotKey(Some(janela), TECLA_GRAVAR, HOT_KEY_MODIFIERS(m) | MOD_NOREPEAT, t).is_ok());
                GRAVAR_OK.store(ok, Ordering::Relaxed);
            }
        }
        // Só durante a live a tecla deixa de funcionar nos outros programas.
        let mudo = ao_vivo().then_some((self.ajustes.mudo_modificadores, self.ajustes.mudo_tecla));
        if mudo != self.mudo {
            self.mudo = mudo;
            unsafe {
                let _ = UnregisterHotKey(Some(janela), TECLA_MUDO);
                if let Some((m, t)) = mudo {
                    MUDO_OK.store(RegisterHotKey(Some(janela), TECLA_MUDO, HOT_KEY_MODIFIERS(m) | MOD_NOREPEAT, t).is_ok(), Ordering::Relaxed);
                }
            }
        }
        if self.gravacao.is_some() != gravava {
            devolver_memoria();
        }
        fontes::conferir();
        let chegou = |c: &AtomicU32| c.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)) == Ok(1);
        if chegou(&APARAR) {
            // Com a prévia da live à vista, a janela está em uso mesmo atrás de outro programa: confere logo mais.
            if previa::querem() {
                aparar_janela(5);
            } else if util::aparar_janela() {
                aparar_janela(60);
            }
        }
        // Quem estiver nesta conta chega a zero uma vez só.
        if chegou(&DEVOLVER) {
            util::devolver_memoria();
        }
        let (guardados, bytes, apertado) = {
            let mut r = self.anel.lock();
            if self.gravacao.is_some() {
                cuidar_do_disco(&mut r);
            }
            (r.seconds().min(self.ajustes.segundos), r.bytes() / 1_000_000, r.teto() > 0)
        };
        *ESTADO.lock() = json!({
            "jogo": self.jogo.as_ref().map(|j| &j.0), "exe": self.jogo.as_ref().map(|j| &j.1),
            "tela": self.ajustes.tela, "gravando": self.gravacao.is_some(), "guardados": guardados, "disco": bytes,
            "disco_cheio": apertado, "tecla_ok": self.tecla_ok, "ultimo": *self.ultimo.lock(),
            "camera": self.gravacao.as_ref().map(|g| g.camera.lock().clone()).filter(|t| !t.is_empty()),
            "erro": self.gravacao.as_ref().map(|g| g.estado.lock().clone()).filter(|t| t.starts_with("Video error")),
        });
    }

    fn conferir(&mut self, janela: HWND) {
        let agora = mudou();
        if agora != self.lido {
            self.lido = agora;
            let novos = Ajustes::ler();
            if novos != self.ajustes {
                if self.ajustes.continua_gravando(&novos) {
                    *camera::LUGAR.lock() = novos.camera_lugar;
                    mixer::LIVE.definir(novos.sons_na_live.clone());
                    mixer::GRAVACAO.definir(novos.sons_na_gravacao.clone());
                    fontes::definir(novos.fontes.clone());
                    self.anel.lock().set_keep(novos.segundos);
                    self.ajustes = novos;
                } else {
                    self.aplicar(janela, novos);
                }
            }
        }
        // Com a gravação desligada, o gravador ainda funciona: a captura roda só enquanto ele grava.
        if !self.ajustes.ligado && !self.quer {
            self.jogo = None;
            // A próxima volta já procura o jogo.
            self.voltas = 0;
            if self.gravacao.is_some() && self.gravador.as_ref().is_none_or(|g| g.terminou()) {
                self.parar_captura();
            }
            return;
        }
        if self.voltas % 2 == 0 {
            jogo::reavaliar();
        }
        let frente = jogo::na_frente();
        if self.voltas % 2 == 0 || (frente && self.jogo.is_none()) {
            self.jogo = jogo::aberto();
        }
        self.voltas = self.voltas.wrapping_add(1);
        let sem_jogo = self.ajustes.tela || mostrar::sem_jogo();
        let gravar = self.jogo.is_some() || sem_jogo;
        // O jogo fechou: a gravação dele termina junto.
        self.quer &= gravar;
        if gravar && self.gravacao.is_none() && (frente || sem_jogo || jogo::janela().is_some()) {
            log!("jogo {:?}, tela {}: comecando", self.jogo, self.ajustes.tela);
            self.gravacao = Some(Gravacao::iniciar(&self.ajustes, &self.anel));
        } else if !gravar && self.gravacao.is_some() {
            log!("parando");
            self.parar_captura();
        }
    }

    fn salvar(&self) {
        let (anel, ultimo, segundos) = (self.anel.clone(), self.ultimo.clone(), self.ajustes.segundos);
        let jogo = self.nome();
        let nome = format!("{jogo} {}", util::agora());
        let guardados = anel.lock().seconds().min(segundos);
        let (escolhida, _) = pastas::escolhidas(&json!({"pasta": self.ajustes.pasta}));
        if guardados >= DEMORADO {
            notificacao::mostrar("Salvando o clipe", &format!("{jogo} · {}", duracao(guardados)), true);
        }
        // Em outra linha: a tecla responde na hora e a gravação não para.
        std::thread::spawn(move || {
            let _salvando = SALVANDO.lock();
            let arquivo = format!("{nome}.mp4");
            let mut r = salvar_clipe(&anel, segundos, &escolhida.join(&arquivo));
            // A pasta escolhida pode estar em um disco desligado ou cheio: melhor em outro lugar do que perder.
            let trocou = r.is_err() && escolhida != pastas::padrao() && anel.lock().seconds() > 0;
            if let (true, Err(e)) = (trocou, &r) {
                log!("a pasta escolhida falhou: {e}");
                r = salvar_clipe(&anel, segundos, &pastas::padrao().join(&arquivo));
            }
            util::tocar_aviso(r.is_ok());
            match r {
                Ok(t) => {
                    let detalhe = if trocou { "Em Vídeos: a pasta escolhida falhou".into() } else { format!("{jogo} · {}", duracao(guardados)) };
                    notificacao::mostrar("Clipe salvo", &detalhe, true);
                    log!("clipe salvo: {nome} ({t} bytes)");
                    *ultimo.lock() = nome;
                }
                Err(e) => {
                    notificacao::mostrar("O clipe não foi salvo", &maiuscula(&e), false);
                    log!("nao salvei: {e}");
                }
            }
        });
    }
}

/// "45 s", "2 min" ou "1 min 30 s".
fn duracao(s: u32) -> String {
    match (s / 60, s % 60) {
        (0, s) => format!("{s} s"),
        (m, 0) => format!("{m} min"),
        (m, s) => format!("{m} min {s} s"),
    }
}

fn maiuscula(t: &str) -> String {
    let mut c = t.chars();
    c.next().map_or_else(String::new, |p| p.to_uppercase().chain(c).collect())
}

/// O trecho guardado pode passar de vários GB: nunca enche o disco nem vai parar inteiro na memória.
fn cuidar_do_disco(r: &mut Ring) {
    let livre = pastas::livre(&ajustes::pasta()).unwrap_or(0);
    let falhou = deposito::FALHOU.load(Ordering::Relaxed);
    let teto = match r.teto() {
        _ if falhou => TETO_SEM_DISCO,
        0 if livre < DISCO_MINIMO => r.bytes().max(TETO_SEM_DISCO),
        t if t > 0 && livre > DISCO_FOLGA => 0,
        t => t,
    };
    if teto != r.teto() {
        log!("disco: {} MB livres, limite do trecho {} MB", livre / 1_000_000, teto / 1_000_000);
        r.set_teto(teto);
    }
}

fn salvar_clipe(anel: &Mutex<Ring>, segundos: u32, destino: &Path) -> Result<u64, String> {
    let clipe = anel.lock().snapshot(segundos).ok_or("ainda não há nada gravado")?;
    let pasta = destino.parent().ok_or("pasta inválida")?;
    std::fs::create_dir_all(pasta).map_err(|e| e.to_string())?;
    let parcial = destino.with_extension("parcial");
    let r = mux::write_mp4(&parcial.to_string_lossy(), &clipe)
        .map_err(|e| match e.code().0 as u32 {
            0x8007_0070 => "o disco está cheio".into(),
            _ => e.message(),
        })
        .and_then(|t| {
            // Nunca grava por cima: dois clipes no mesmo segundo ganham nomes diferentes.
            let mut final_ = destino.to_path_buf();
            let base = destino.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            let mut n = 2;
            while final_.exists() {
                final_ = pasta.join(format!("{base} ({n}).mp4"));
                n += 1;
            }
            std::fs::rename(&parcial, &final_).map(|_| t).map_err(|e| e.to_string())
        });
    if r.is_err() {
        let _ = std::fs::remove_file(&parcial);
    }
    r
}

fn icone() -> HICON {
    unsafe {
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 64,
                biHeight: -64,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(cor) = CreateDIBSection(None, &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else { return HICON::default() };
        let destino = std::slice::from_raw_parts_mut(bits as *mut u8, 64 * 64 * 4);
        for (d, s) in destino.chunks_exact_mut(4).zip(ICONE.chunks_exact(4)) {
            d.copy_from_slice(&[s[2], s[1], s[0], s[3]]);
        }
        let mascara = CreateBitmap(64, 64, 1, 1, None);
        let info = ICONINFO { fIcon: true.into(), hbmMask: mascara, hbmColor: cor, ..Default::default() };
        let i = CreateIconIndirect(&info).unwrap_or_default();
        let _ = DeleteObject(cor.into());
        let _ = DeleteObject(mascara.into());
        i
    }
}

fn bandeja(janela: HWND, acao: NOTIFY_ICON_MESSAGE) {
    let mut d = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: janela,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_BANDEJA,
        ..Default::default()
    };
    if acao == NIM_ADD {
        d.hIcon = icone();
    }
    let dica: Vec<u16> = "AfterClutch".encode_utf16().collect();
    d.szTip[..dica.len()].copy_from_slice(&dica);
    unsafe {
        let _ = Shell_NotifyIconW(acao, &d);
    }
}

fn avisar(p: Pedido) {
    if let Some(f) = AVISAR.get() {
        f(p);
    }
}

/// Conta, uma vez só, que fechar a janela não para a gravação.
pub fn avisar_que_continua() {
    let marca = ajustes::pasta().join("avisou-que-continua");
    let janela = HWND(JANELA.load(Ordering::Relaxed) as _);
    if marca.exists() || janela.is_invalid() || std::fs::write(&marca, "").is_err() {
        return;
    }
    let mut d = NOTIFYICONDATAW {
        cbSize: size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: janela,
        uID: 1,
        uFlags: NIF_INFO,
        dwInfoFlags: NIIF_NONE | NIIF_NOSOUND,
        ..Default::default()
    };
    let por = |de: &str, em: &mut [u16]| em.iter_mut().zip(de.encode_utf16()).for_each(|(a, b)| *a = b);
    por("O AfterClutch continua gravando", &mut d.szInfoTitle);
    por("Ele fica aqui, perto do relógio. Para fechar de vez, clique com o botão direito no ícone.", &mut d.szInfo);
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &d) };
}

fn menu(janela: HWND) {
    unsafe {
        let Ok(m) = CreatePopupMenu() else { return };
        let _ = AppendMenuW(m, MF_STRING, 1, w!("Abrir o AfterClutch"));
        let _ = AppendMenuW(m, MF_STRING, 2, if ao_vivo() { w!("Encerrar a live e fechar o AfterClutch") } else if gravando() { w!("Parar a gravação e fechar o AfterClutch") } else { w!("Fechar o AfterClutch") });
        let mut p = POINT::default();
        let _ = GetCursorPos(&mut p);
        let _ = SetForegroundWindow(janela);
        let escolha = TrackPopupMenu(m, TPM_RETURNCMD | TPM_NONOTIFY, p.x, p.y, None, janela, None);
        let _ = DestroyMenu(m);
        match escolha.0 {
            1 => avisar(Pedido::Abrir),
            2 => avisar(Pedido::Fechar),
            _ => {}
        }
    }
}

fn com_app(f: impl FnOnce(&mut App)) {
    APP.with(|a| {
        // Se a janela já está no meio de outra mensagem, esta volta é pulada.
        if let Ok(mut a) = a.try_borrow_mut() {
            if let Some(a) = a.as_mut() {
                f(a);
            }
        }
    });
}

extern "system" fn janela_proc(h: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_TIMER => com_app(|a| a.passo(h)),
        WM_HOTKEY if wp.0 as i32 == TECLA_MUDO => silenciar(None),
        WM_HOTKEY if wp.0 as i32 == TECLA_GRAVAR => com_app(|a| a.mandar_gravar(h, 2)),
        WM_HOTKEY => com_app(|a| a.salvar()),
        WM_GRAVAR => com_app(|a| a.mandar_gravar(h, wp.0)),
        WM_BANDEJA => match lp.0 as u32 {
            WM_LBUTTONUP => avisar(Pedido::Abrir),
            WM_RBUTTONUP => menu(h),
            _ => {}
        },
        WM_DESTROY => {
            bandeja(h, NIM_DELETE);
            // Uma gravação em andamento é terminada antes de sair.
            if let Some(mut a) = APP.with(|a| a.borrow_mut().take()) {
                a.parar_captura();
            }
            unsafe { PostQuitMessage(0) };
        }
        _ => return unsafe { DefWindowProcW(h, msg, wp, lp) },
    }
    LRESULT(0)
}

/// `--listar`: microfones, programas com som e o PC, para a tela de ajustes. Roda em um processo à
/// parte, que termina logo: consultar a placa de vídeo deixaria o driver dela ocupando memória.
pub fn listar() {
    preparar();
    let mics: Vec<_> = audio::list_microphones().into_iter().map(|m| json!({"id": m.id, "nome": m.name})).collect();
    let pc = capture::pc();
    let (altura, fps) = pc.recomendado();
    println!("{}", json!({
        "microfones": mics, "programas": audio::apps_with_audio(),
        "pc": {"placa": pc.placa, "memoria": pc.memoria_mb, "largura": pc.largura, "altura": pc.altura,
               "codificador": pc.codificador, "rec_altura": altura, "rec_fps": fps},
    }));
}

/// `--listar-cameras`: só quando a pessoa abre os ajustes da câmera.
pub fn listar_cameras() {
    preparar();
    let c: Vec<_> = camera::listar().into_iter().map(|c| json!({"id": c.id, "nome": c.nome})).collect();
    println!("{}", json!(c));
}

/// A imagem ao vivo da webcam para a tela de ajustes, mais nova que a número `visto`. Com a webcam
/// desligada nos ajustes, a câmera não é aberta por aqui também.
pub fn previa_da_camera(visto: u32) -> Result<Arc<Vec<u8>>, &'static str> {
    let a = Ajustes::ler();
    if a.camera { camera::previa(&a.camera_id, visto) } else { Err("") }
}

/// A imagem que está indo para a live ou, antes dela, a que iria. Nada, se o jogo não está aparecendo.
/// `gravacao`: a do gravador, sem os alertas.
pub fn previa_da_live(gravacao: bool) -> Option<Vec<u8>> {
    previa::buscar(gravacao)
}

/// Começa ou para o gravador. Responde em seguida por `estado_da_gravacao`.
pub fn gravar(sim: bool) {
    let j = HWND(JANELA.load(Ordering::Relaxed) as _);
    if !j.is_invalid() {
        let _ = unsafe { PostMessageW(Some(j), WM_GRAVAR, WPARAM(sim as usize), LPARAM(0)) };
    }
}

/// Uma gravação em andamento ou ainda terminando o arquivo.
pub fn gravando() -> bool {
    gravacao::QUER.load(Ordering::Relaxed) || gravacao::em_andamento()
}

pub fn estado_da_gravacao() -> Value {
    let mut v = gravacao::estado();
    v["tecla_ok"] = json!(GRAVAR_OK.load(Ordering::Relaxed));
    v
}

static GRAVAR_OK: AtomicBool = AtomicBool::new(true);

pub use gravacao::aberta as sendo_gravado;
pub use mostrar::{estado as o_que_aparece, janelas, nao_veio as janela_nao_veio};

/// O que aparece na gravação, na live e nos clipes, a partir de agora: "jogo", "tela", "janela" ou, vazio, o ajuste.
pub fn trocar_imagem(qual: &str, id: isize) -> bool {
    let ok = if qual.is_empty() { mostrar::voltar(); true } else { mostrar::escolher(qual, id) };
    reler();
    ok
}

pub use live::Plataforma;
fn mesa(gravacao: bool) -> &'static mixer::Mesa {
    if gravacao { &mixer::GRAVACAO } else { &mixer::LIVE }
}

/// O volume de um som na gravação ou na live.
pub fn mudar_volume(gravacao: bool, nome: &str, v: &Value) {
    mesa(gravacao).mudar(nome, v);
}

pub fn niveis(gravacao: bool) -> Value {
    mesa(gravacao).niveis()
}
pub use chave::{apagar as apagar_chave, existe as tem_chave, guardar as guardar_chave};

/// Ajustes, chave e registros ficam aqui.
pub fn pasta_dados() -> std::path::PathBuf {
    ajustes::pasta()
}

/// A última live, para a tela saber como ela terminou.
static LIVE: Mutex<Option<Arc<live::Live>>> = Mutex::new(None);
static MUDO_OK: AtomicBool = AtomicBool::new(true);

/// Operado por script (`CORTA_FORA`), o programa só fala com o servidor deste PC: um teste nunca põe um canal no ar.
fn destino(p: Plataforma, ensaio: bool) -> Option<live::Destino> {
    if cfg!(debug_assertions) && std::env::var_os("CORTA_FORA").is_some() {
        return live::de_mentira(p);
    }
    live::de_mentira(p).or_else(|| p.destino(&chave::ler(p)?, ensaio))
}

/// Começa a live em um canal ou mais. No ensaio, que só a Twitch tem, ela recebe tudo, mas o canal não aparece ao vivo.
/// No erro, diz o motivo e de qual canal ele é.
pub fn entrar_ao_vivo(canais: &[Plataforma], altura: u32, kbps: u32, ensaio: bool) -> Result<(), (&'static str, Plataforma)> {
    let Some(&primeiro) = canais.first() else { return Err(("sem_chave", Plataforma::Twitch)) };
    let mut ultima = LIVE.lock();
    if ENSAIANDO.load(Ordering::Relaxed) || ao_vivo() {
        return Err(("ocupada", primeiro));
    }
    if let Some(&p) = canais.iter().find(|p| ensaio && **p != Plataforma::Twitch) {
        return Err(("sem_ensaio", p));
    }
    let d = canais.iter().map(|&p| Ok((p, destino(p, ensaio).ok_or(("sem_chave", p))?))).collect::<Result<Vec<_>, _>>()?;
    preparar();
    let a = Ajustes::ler();
    let pc = capture::pc();
    let (do_clipe, fps, _) = pc.resolver(a.altura, a.fps, a.mbps);
    let tela = if pc.largura > 0 { (pc.largura, pc.altura) } else { (1920, 1080) };
    // Nunca maior que o clipe: aumentar a imagem só gastaria internet.
    let clipe = capture::output_size(tela.0, tela.1, do_clipe);
    let tamanho = capture::output_size(clipe.0, clipe.1, if altura > 720 { 1080 } else { 720 });
    let l = Arc::new(live::Live::nova(d, ensaio, tamanho, fps.min(60)).com_taxa(kbps));
    log!("live: comecando, {}{}", canais.iter().map(|p| p.id()).collect::<Vec<_>>().join(" + "), if ensaio { " (ensaio)" } else { "" });
    *ultima = Some(l.clone());
    l.comecar();
    reler();
    Ok(())
}

/// Mais um canal na live que já está no ar, ou de novo um que tinha saído dela.
pub fn juntar_canal(p: Plataforma) -> Result<(), &'static str> {
    let l = live::atual().filter(|l| !l.ensaio).ok_or("ocupada")?;
    let d = destino(p, false).ok_or("sem_chave")?;
    if l.juntar(p, d) { Ok(()) } else { Err("ocupada") }
}

/// Os outros canais continuam no ar.
pub fn tirar_canal(p: Plataforma) {
    if let Some(l) = live::atual() {
        l.tirar(p);
    }
}

pub fn sair_do_ar() {
    if let Some(l) = live::atual() {
        l.encerrar();
    }
}

pub fn ao_vivo() -> bool {
    live::atual().is_some()
}

/// Sem valor, inverte. Vale só para a live: o clipe continua com a voz.
pub fn silenciar(mudo: Option<bool>) {
    let Some(l) = live::atual() else { return };
    let m = mudo.unwrap_or(!l.mudo.load(Ordering::Relaxed));
    l.mudo.store(m, Ordering::Relaxed);
    if mudo.is_none() {
        let (t, d) = if m { ("Microfone silenciado na live", "O clipe continua com a sua voz") } else { ("Microfone aberto na live", "Quem assiste volta a ouvir você") };
        notificacao::mostrar(t, d, !m);
    }
}

/// Nulo se não houve live desde que o programa abriu.
pub fn estado_da_live() -> Value {
    let mut v = LIVE.lock().as_ref().map_or(Value::Null, |l| l.estado());
    if v.is_object() {
        v["mudo_ok"] = json!(MUDO_OK.load(Ordering::Relaxed));
    }
    v
}

const ENSAIO: Duration = Duration::from_secs(20);
static ENSAIANDO: AtomicBool = AtomicBool::new(false);
static PARAR_ENSAIO: AtomicBool = AtomicBool::new(false);

pub fn parar_teste_da_live() {
    PARAR_ENSAIO.store(true, Ordering::Relaxed);
}

/// Envia uma imagem inventada por 20 segundos à Twitch, com a chave guardada, sem colocar o canal no ar.
/// `avisar` recebe o andamento; a resposta traz `fim` com o resultado.
pub fn testar_live(altura: u32, kbps: u32, avisar: impl Fn(Value)) -> Value {
    let fim = |r: &str| json!({"fim": r});
    if ao_vivo() || ENSAIANDO.swap(true, Ordering::Relaxed) {
        return Value::Null;
    }
    PARAR_ENSAIO.store(false, Ordering::Relaxed);
    let destino = destino(Plataforma::Twitch, true);
    let r = match destino {
        None => fim("sem_chave"),
        Some(d) => ensaiar(&Arc::new(live::Live::nova(vec![(Plataforma::Twitch, d)], true, if altura > 720 { (1920, 1080) } else { (1280, 720) }, 60).com_taxa(kbps)), avisar),
    };
    ENSAIANDO.store(false, Ordering::Relaxed);
    util::devolver_memoria();
    r
}

fn ensaiar(l: &Arc<live::Live>, avisar: impl Fn(Value)) -> Value {
    preparar();
    let parar = Arc::new(AtomicBool::new(false));
    let saida = l.saidas()[0].clone();
    let (a, p) = (l.clone(), parar.clone());
    let imagem = std::thread::spawn(move || capture::ensaio(&a, &p));
    let (a, s, p) = (l.clone(), saida.clone(), parar.clone());
    let envio = std::thread::spawn(move || a.conexao(&s, &p));
    let (comeco, mut durou) = (Instant::now(), Duration::ZERO);
    // Conectar pode levar alguns segundos; os vinte contam a partir de quando o servidor aceita.
    while !imagem.is_finished() && !envio.is_finished() && !PARAR_ENSAIO.load(Ordering::Relaxed) && comeco.elapsed() < ENSAIO * 3 {
        std::thread::sleep(Duration::from_millis(250));
        if let Some(t) = *saida.no_ar.lock() {
            durou = t.elapsed();
        }
        if durou >= ENSAIO {
            break;
        }
        let s = durou.as_secs_f64().max(0.001);
        let kbps = if durou.is_zero() { 0.0 } else { saida.bytes.load(Ordering::Relaxed) as f64 / 125.0 / s };
        avisar(json!({"pct": (durou.as_secs_f64() * 100.0 / ENSAIO.as_secs_f64()) as u32, "kbps": kbps as u32}));
    }
    let placa = imagem.is_finished();
    parar.store(true, Ordering::Relaxed);
    l.encerrar();
    let (imagem, envio) = (imagem.join(), envio.join());
    let n = |c: &AtomicU64| c.load(Ordering::Relaxed);
    let s = durou.as_secs_f64().max(0.001);
    let (fps, kbps) = (n(&saida.quadros) as f64 / s, n(&saida.bytes) as f64 / 125.0 / s);
    let resultado = if placa {
        log!("live: o teste nao comecou: {:?}", imagem.ok().and_then(|r| r.err()));
        "placa"
    } else {
        match envio {
            Ok(Err(f)) => {
                let (r, t) = match f {
                    live::Falha::Rede(t) => ("rede", t),
                    live::Falha::Recusada(t) => ("recusada", t),
                    // Aceitou e desligou logo: é o que acontece com uma chave errada.
                    live::Falha::Caiu(t) if durou < Duration::from_secs(8) => ("recusada", t),
                    live::Falha::Caiu(t) => ("caiu", t),
                };
                log!("live: teste {r}: {}", saida.sem_chave(&t));
                r
            }
            _ if PARAR_ENSAIO.load(Ordering::Relaxed) => "parado",
            _ if fps < 54.0 || n(&saida.pulados) > 150 || n(&saida.espera) > 1500 => "instavel",
            _ => "boa",
        }
    };
    log!("live: teste {resultado}, {fps:.1} quadros/s, {kbps:.0} kbps, maior espera {} ms, {} pulados, {} perdidos na placa", n(&saida.espera), n(&saida.pulados), n(&l.perdidos));
    json!({"fim": resultado, "kbps": kbps as u32, "fps": fps, "espera": n(&saida.espera)})
}

/// `--testar <segundos> <arquivo.mp4>`: grava a tela agora, com os ajustes atuais.
pub fn testar(segundos: u64, destino: &Path) {
    jogo::LIVRE.store(true, Ordering::Relaxed);
    let anel = Arc::new(Mutex::new(Ring::no_disco(MAXIMO, ajustes::pasta().join("temporario"))));
    let a = Ajustes { segundos: MAXIMO, ..Ajustes::ler() };
    jogo::definir(a.lista_de_jogos(), vec![], false);
    if live::de_mentira(Plataforma::Twitch).is_some() {
        let altura = std::env::var("CORTA_LIVE_ALTURA").ok().and_then(|a| a.parse().ok()).unwrap_or(1080);
        println!("live: {:?}", entrar_ao_vivo(&[Plataforma::Twitch], altura, 0, true).map_err(|e| e.0));
    }
    let g = Gravacao::iniciar(&a, &anel);
    // Igual ao programa: cinco segundos depois de ligar, devolve o que sobrou.
    std::thread::sleep(Duration::from_secs(segundos.min(5)));
    util::devolver_memoria();
    std::thread::sleep(Duration::from_secs(segundos.saturating_sub(5)));
    #[cfg(debug_assertions)]
    if std::env::var_os("CORTA_REPETIR").is_some() {
        // Os horários repetidos não podem se misturar com os da gravação.
        g.parar.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
        repetir(&anel);
    }
    let r = salvar_clipe(&anel, MAXIMO, destino);
    terminar_live();
    if a.camera {
        println!("camera: {}", g.camera.lock());
    }
    println!("{r:?} | {} | {} MB guardados", g.estado.lock(), anel.lock().bytes() / 1_000_000);
}

/// Só no teste: `CORTA_REPETIR=<segundos>` repete o que foi gravado até dar esse tempo, pelo mesmo caminho
/// da gravação. Serve para conferir meia hora sem esperar meia hora.
#[cfg(debug_assertions)]
fn repetir(anel: &Mutex<Ring>) {
    let Some(alvo) = std::env::var("CORTA_REPETIR").ok().and_then(|x| x.parse::<i64>().ok()) else { return };
    let c = anel.lock().snapshot(MAXIMO).unwrap();
    let volta = c.video.last().unwrap().pts - c.video[0].pts + clock::SECOND / c.format.fps as i64;
    let mut todos: Vec<_> = c.video.iter().map(|p| (None, p)).collect();
    todos.extend(c.audio.iter().enumerate().flat_map(|(t, f)| f.iter().map(move |p| (Some(t), p))));
    todos.sort_by_key(|(_, p)| p.pts);
    let dados: Vec<_> = todos.iter().map(|(t, p)| (*t, p.pts, p.key, p.ler().unwrap())).collect();
    println!("repetindo {} pacotes, {} ms por volta", dados.len(), volta / 10_000);
    drop(todos);
    drop(c);
    for n in 1..=alvo * clock::SECOND / volta {
        for (t, pts, key, d) in &dados {
            let p = ring::Packet { pts: pts + n * volta, key: *key, data: d.clone() };
            match t {
                None => anel.lock().push_video(p),
                Some(t) => anel.lock().push_audio(*t, p),
            }
        }
        cuidar_do_disco(&mut anel.lock());
        // Dá tempo ao disco, como na gravação de verdade.
        std::thread::sleep(Duration::from_millis(40));
    }
    util::devolver_memoria();
    let mut m = Default::default();
    unsafe {
        let _ = windows::Win32::System::ProcessStatus::K32GetProcessMemoryInfo(
            windows::Win32::System::Threading::GetCurrentProcess(), &mut m, size_of_val(&m) as u32);
    }
    let r = anel.lock();
    println!("{} s guardados, {} MB em disco, {} MB reservados", r.seconds(), r.bytes() / 1_000_000, m.PagefileUsage / 1_000_000);
}

/// Só quando for gravar ou consultar a placa: até lá, o programa parado ocupa bem menos.
fn preparar() {
    static UMA_VEZ: Once = Once::new();
    unsafe {
        // Sem isto, a escala do Windows falseia o tamanho da tela.
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        UMA_VEZ.call_once(|| {
            let _ = MFStartup(MF_VERSION, MFSTARTUP_FULL);
        });
    }
}

/// Ligar o codificador da placa e abrir a janela usam perto de 100 MB que depois ficam parados.
/// Alguns segundos depois disso, devolve ao Windows o que não está em uso.
pub fn devolver_memoria() {
    DEVOLVER.store(5, Ordering::Relaxed);
}

/// O mesmo para a janela do programa, daqui a estes segundos.
pub fn aparar_janela(em: u32) {
    APARAR.store(em, Ordering::Relaxed);
}

/// Guarda o link de uma fonte e responde com o site dele. O link nunca volta para a tela nem entra em registro.
pub fn guardar_fonte(id: u32, link: &str) -> Result<String, &'static str> {
    fontes::guardar(id, link)
}

pub fn apagar_fonte(id: u32) {
    fontes::apagar(id)
}

/// O lugar na live, enquanto a pessoa arrasta.
pub fn mover_fonte(id: u32, x: f64, y: f64, l: f64) {
    fontes::mudar(id, x as f32, y as f32, l as f32);
}

pub fn estado_das_fontes() -> Value {
    fontes::estados()
}

/// Se a gravação está ligada nos ajustes.
pub fn ligado() -> bool {
    LIGADO.load(Ordering::Relaxed)
}

pub fn estado() -> Value {
    ESTADO.lock().clone()
}

/// Lê os ajustes novos agora, sem esperar a volta de um segundo.
pub fn reler() {
    let j = HWND(JANELA.load(Ordering::Relaxed) as _);
    if !j.is_invalid() {
        let _ = unsafe { PostMessageW(Some(j), WM_TIMER, WPARAM(1), LPARAM(0)) };
    }
}

/// Põe o ícone perto do relógio e começa a acompanhar os jogos.
pub fn iniciar(ao_pedir: impl Fn(Pedido) + Send + Sync + 'static) {
    let _ = AVISAR.set(Box::new(ao_pedir));
    LIGADO.store(Ajustes::ler().ligado, Ordering::Relaxed);
    *LINHA.lock() = Some(std::thread::spawn(|| unsafe { linha() }));
}

/// Encerra e dá um tempo para o servidor ser avisado.
fn terminar_live() {
    sair_do_ar();
    let limite = Instant::now() + Duration::from_millis(1500);
    while ao_vivo() && Instant::now() < limite {
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Para a gravação e tira o ícone. Chamar antes de sair do programa.
pub fn encerrar() {
    terminar_live();
    fontes::encerrar();
    let Some(l) = LINHA.lock().take() else { return };
    let j = HWND(JANELA.load(Ordering::Relaxed) as _);
    if !j.is_invalid() && unsafe { PostMessageW(Some(j), WM_CLOSE, WPARAM(0), LPARAM(0)) }.is_ok() {
        let _ = l.join();
    }
    drop(SALVANDO.lock());
}

unsafe fn linha() {
    unsafe {
        let nome = if cfg!(debug_assertions) { w!("AfterClutchGravacaoTeste") } else { w!("AfterClutchGravacao") };
        let modulo = GetModuleHandleW(PCWSTR::null()).unwrap_or_default();
        let classe = WNDCLASSW { lpfnWndProc: Some(janela_proc), hInstance: modulo.into(), lpszClassName: nome, ..Default::default() };
        RegisterClassW(&classe);
        let Ok(janela) = CreateWindowExW(
            WINDOW_EX_STYLE(0), nome, w!("Gravação do AfterClutch"), WS_OVERLAPPED, 0, 0, 0, 0, None, None, Some(modulo.into()), None,
        ) else {
            return;
        };
        gravacao::recuperar();
        let inicial = Ajustes::ler();
        let mut app = App {
            ajustes: inicial.clone(),
            lido: mudou(),
            anel: Arc::new(Mutex::new(Ring::no_disco(inicial.segundos, ajustes::pasta().join("temporario")))),
            gravacao: None,
            jogo: None,
            tecla_ok: false,
            mudo: None,
            ultimo: Arc::default(),
            gravador: None,
            quer: false,
            gravar: None,
            a_toa: 0,
            voltas: 0,
        };
        app.aplicar(janela, inicial);
        app.passo(janela);
        APP.with(|a| *a.borrow_mut() = Some(app));
        bandeja(janela, NIM_ADD);
        SetTimer(Some(janela), 1, 1000, None);
        JANELA.store(janela.0 as isize, Ordering::Relaxed);
        let mut m = MSG::default();
        while GetMessageW(&mut m, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&m);
            DispatchMessageW(&m);
        }
        JANELA.store(0, Ordering::Relaxed);
    }
}
