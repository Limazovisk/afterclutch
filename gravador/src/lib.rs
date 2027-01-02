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
mod amd;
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
mod mouse;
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
use mostrar::{USOS, Uso};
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
const RELOGIO_MOUSE: usize = 2;
/// Começar (1) ou parar (0) o gravador, ou o contrário do que está (2).
const WM_GRAVAR: u32 = WM_APP + 2;

/// Com menos que isto livre no disco dos arquivos temporários, o trecho guardado para de crescer.
const DISCO_MINIMO: u64 = 1_000_000_000;
/// E, com isto livre, volta a crescer.
const DISCO_FOLGA: u64 = 3_000_000_000;
/// O que ainda se guarda com o disco cheio ou com defeito, quando tudo pode ficar na memória.
const TETO_SEM_DISCO: usize = 300_000_000;
/// Segundos até esquecer uma janela escolhida que não está em uso.
const LARGADA: u32 = 300;
/// Segundos que a gravação pode esperar por um disco lento, na memória.
const FILA: u32 = 20;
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

/// Linhas que trabalham juntas. Ao sair de uso, param, e quem as soltou espera terminarem.
#[derive(Default)]
struct Linhas {
    parar: Arc<AtomicBool>,
    linhas: Vec<JoinHandle<()>>,
}

impl Linhas {
    fn abrir(&mut self, f: impl FnOnce(Arc<AtomicBool>) + Send + 'static) {
        let p = self.parar.clone();
        self.linhas.push(std::thread::spawn(move || f(p)));
    }
}

impl Drop for Linhas {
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

/// O que não muda em uma captura já aberta: mexer nisto é começar outra. A webcam dentro da imagem, os volumes, o que
/// aparece e os alertas mudam com ela andando.
#[derive(Clone, PartialEq)]
struct Receita {
    altura: u32,
    fps: u32,
    mbps: u32,
    faixa_da_camera: bool,
    /// Só nos clipes: o que já estava guardado era da outra escolha.
    tela: bool,
}

impl Receita {
    fn de(a: &Ajustes, u: Uso) -> Self {
        let e = a.escolhas(u);
        Self { altura: e.altura, fps: e.fps, mbps: e.mbps, faixa_da_camera: e.faixa_da_camera() && u != Uso::Live, tela: u == Uso::Clipe && e.tela }
    }
}

/// A captura de imagem e de som de um dos três: clipes, gravação ou live. Nenhuma depende da outra.
struct Captura {
    uso: Uso,
    receita: Receita,
    som_de: audio::AudioConfig,
    imagem: Linhas,
    som: Linhas,
    camera: Option<camera::Ligada>,
    estado: Arc<Mutex<String>>,
    /// Para onde vai o que é comprimido. Sem ela, só a live e a prévia recebem.
    anel: Option<Arc<Mutex<Ring>>>,
}

impl Captura {
    fn iniciar(uso: Uso, a: &Ajustes, anel: Option<&Arc<Mutex<Ring>>>) -> Self {
        let (receita, som_de) = (Receita::de(a, uso), a.som(uso));
        if let Some(r) = anel {
            r.lock().set_audio_tracks(som_de.track_names());
        }
        let (height, fps, mbps) = capture::pc().resolver(receita.altura, receita.fps, receita.mbps);
        let video = VideoConfig { uso, monitor: 0, fps, bitrate: mbps * 1_000_000, height, keep_stretched: true };
        preparar();
        let estado = Arc::new(Mutex::new(String::new()));
        let (mut imagem, r, e) = (Linhas::default(), anel.cloned(), estado.clone());
        imagem.abrir(move |p| capture::run(video, r, p, e));
        if let (true, Some(r)) = (receita.faixa_da_camera, anel.cloned()) {
            imagem.abrir(move |p| camera::faixa(r, p));
        }
        let mut c = Self { uso, receita, som_de, imagem, som: Linhas::default(), camera: None, estado, anel: anel.cloned() };
        c.abrir_som();
        c.mudar(a);
        c
    }

    fn abrir_som(&mut self) {
        // Sem nenhum som escolhido, a live ainda pode levar o dos alertas.
        if self.uso == Uso::Live || !self.som_de.track_names().is_empty() {
            let (cfg, r) = (self.som_de.clone(), self.anel.clone());
            self.som.abrir(move |p| audio::run(cfg, r, p));
        }
    }

    /// O que muda com ela andando.
    fn mudar(&mut self, a: &Ajustes) {
        let e = a.escolhas(self.uso);
        let faixa = self.receita.faixa_da_camera;
        camera::definir(self.uso, e.camera && !faixa && e.camera_dentro, e.camera_lugar);
        let precisa = faixa || camera::na_imagem(self.uso);
        if precisa != self.camera.is_some() {
            self.camera = precisa.then(camera::Ligada::nova);
        }
    }

    /// Troca só o som: a imagem da live não pisca por causa dele.
    fn mudar_som(&mut self, a: &Ajustes) {
        let novo = a.som(self.uso);
        if novo != self.som_de {
            self.som = Linhas::default();
            self.som_de = novo;
            self.abrir_som();
        }
    }
}

impl Drop for Captura {
    fn drop(&mut self) {
        // As duas param ao mesmo tempo; a espera vem depois.
        self.imagem.parar.store(true, Ordering::Relaxed);
        self.som.parar.store(true, Ordering::Relaxed);
    }
}

struct App {
    ajustes: Ajustes,
    lido: Option<SystemTime>,
    /// Os últimos segundos, para os clipes.
    anel: Arc<Mutex<Ring>>,
    /// Clipes, gravação e live, cada captura só enquanto é usada.
    capturas: [Option<Captura>; 3],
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
    /// Segundos com uma janela escolhida que ninguém está usando, na gravação e na live.
    a_toa: [u32; 3],
    voltas: u32,
}

thread_local!(static APP: RefCell<Option<App>> = const { RefCell::new(None) });

/// Liga o atalho `id`, ou desliga com `None`. Tecla: o Windows avisa. Botão do mouse: `mouse.rs` consulta.
/// Falso quando a tecla já é de outro programa.
fn atalho(janela: HWND, id: i32, novo: Option<(u32, u32)>) -> bool {
    let do_mouse = novo.filter(|&(_, t)| mouse::serve(t));
    unsafe {
        let _ = UnregisterHotKey(Some(janela), id);
        if mouse::trocar(id, do_mouse) {
            SetTimer(Some(janela), RELOGIO_MOUSE, 15, None);
        } else {
            let _ = KillTimer(Some(janela), RELOGIO_MOUSE);
        }
        do_mouse.is_some() || novo.is_none_or(|(m, t)| RegisterHotKey(Some(janela), id, HOT_KEY_MODIFIERS(m) | MOD_NOREPEAT, t).is_ok())
    }
}

/// O botão do mouse também é usado fora do jogo, como o "voltar" do navegador: ali ele não salva nem grava.
fn mouse_vale(id: i32) -> bool {
    match id {
        TECLA => jogo::na_frente() || mostrar::sem_jogo(Uso::Clipe),
        TECLA_GRAVAR => jogo::na_frente() || mostrar::sem_jogo(Uso::Gravacao),
        _ => true,
    }
}

/// Dois ajustes salvos no mesmo instante ficam com a mesma hora no arquivo: quem salva avisa.
static RELER: AtomicBool = AtomicBool::new(false);

fn mudou() -> Option<SystemTime> {
    std::fs::metadata(ajustes::pasta().join("gravador.json")).and_then(|m| m.modified()).ok()
}

impl App {
    fn aplicar(&mut self, janela: HWND, novos: Ajustes) {
        jogo::definir(novos.lista_de_jogos(), novos.ignorados.clone(), novos.automatico);
        util::abrir_com_windows(novos.com_windows);
        self.tecla_ok = atalho(janela, TECLA, novos.ligado.then_some((novos.modificadores, novos.tecla)));
        LIGADO.store(novos.ligado, Ordering::Relaxed);
        mixer::LIVE.definir(novos.sons_na_live.clone());
        mixer::GRAVACAO.definir(novos.sons_na_gravacao.clone());
        fontes::definir(novos.fontes.clone());
        camera::escolher(&novos.camera_id);
        self.anel.lock().set_keep(novos.segundos);
        for u in USOS {
            mostrar::ajustar(u, novos.escolhas(u).tela);
        }
        for c in self.capturas.iter_mut().flatten() {
            c.mudar(&novos);
        }
        self.ajustes = novos;
    }

    fn soltar(&mut self, u: Uso) {
        if self.capturas[u as usize].take().is_some() && u == Uso::Clipe {
            self.anel.lock().clear();
        }
    }

    /// Abre e fecha a captura de cada um. Nenhuma olha para as outras.
    fn cuidar_das_capturas(&mut self, frente: bool) {
        for u in USOS {
            let olhando = previa::querem(u) || mixer::de(u).is_some_and(|m| m.medindo());
            let quero = match u {
                Uso::Clipe => self.ajustes.ligado,
                // Enquanto o arquivo termina, não começa outra.
                Uso::Gravacao => self.gravador.is_some() || olhando,
                Uso::Live => ao_vivo() || olhando,
            } && self.tem_imagem(u);
            let no_ar = match u {
                Uso::Clipe => false,
                Uso::Gravacao => self.gravador.is_some(),
                Uso::Live => ao_vivo(),
            };
            if !quero {
                // O gravador ainda pega o fim do que foi comprimido.
                if let (Uso::Gravacao, Some(g)) = (u, &self.gravador) {
                    g.acabou();
                }
                self.soltar(u);
                continue;
            }
            // Gravando ou no ar, nada recomeça: o que não dá para mudar andando vale na próxima vez.
            if let Some(c) = &mut self.capturas[u as usize] {
                if u == Uso::Live {
                    c.mudar_som(&self.ajustes);
                }
                if !no_ar && (c.receita != Receita::de(&self.ajustes, u) || c.som_de != self.ajustes.som(u)) {
                    self.soltar(u);
                }
            }
            let da_para = frente || mostrar::sem_jogo(u) || jogo::janela().is_some();
            if self.capturas[u as usize].is_none() && da_para && !(u == Uso::Gravacao && no_ar) {
                log!("{}: comecando, jogo {:?}", u.id(), self.jogo);
                self.capturas[u as usize] = Some(Captura::iniciar(u, &self.ajustes, (u == Uso::Clipe).then_some(&self.anel)));
            }
        }
    }

    fn tem_imagem(&self, u: Uso) -> bool {
        self.jogo.is_some() || mostrar::sem_jogo(u)
    }

    /// O nome que vai no arquivo: o do jogo, o da janela escolhida ou "Tela".
    fn nome(&self, u: Uso) -> String {
        match mostrar::atual(u) {
            mostrar::Vista::Janela(_) => mostrar::programa(u).map_or("Janela".into(), |e| maiuscula(rt::path::file_stem(&e))),
            // Com o jogo atrás de outra janela, a imagem é da tela.
            mostrar::Vista::Tela if !jogo::na_frente() => "Tela".into(),
            _ => self.jogo.as_ref().map_or("Clipe", |j| &j.0).into(),
        }
    }

    fn mandar_gravar(&mut self, janela: HWND, como: usize) {
        let quer = como == 1 || como == 2 && !self.quer;
        // Com o resto desligado, ninguém estava procurando o jogo.
        if quer && self.jogo.is_none() {
            jogo::reavaliar();
        }
        if quer && !(mostrar::sem_jogo(Uso::Gravacao) || jogo::aberto().is_some()) {
            gravacao::avisar("Abra o jogo, ou escolha a tela ou uma janela para gravar.");
            return notificacao::mostrar("Nada para gravar ainda", "Abra o jogo ou escolha o que mostrar", false);
        }
        self.quer = quer;
        gravacao::avisar("");
        self.passo(janela);
    }

    /// Liga e desliga o gravador conforme o pedido.
    fn cuidar_do_gravador(&mut self, frente: bool) {
        // O jogo fechou: a gravação dele termina junto.
        self.quer &= self.tem_imagem(Uso::Gravacao);
        if let Some(g) = &self.gravador {
            // O arquivo já tem tudo: a captura não precisa esperar ele ser fechado.
            if g.colhido() || g.terminou() {
                self.capturas[Uso::Gravacao as usize] = None;
            }
            if g.terminou() {
                // Parou sozinho: disco cheio ou defeito.
                self.quer &= g.pediram();
                self.gravador = None;
            }
        }
        match &self.gravador {
            None if self.quer && (frente || mostrar::sem_jogo(Uso::Gravacao) || jogo::janela().is_some()) => {
                let (pasta, nome) = (pastas::gravacoes(&json!({"pasta": self.ajustes.pasta})), self.nome(Uso::Gravacao));
                // A que mostrava a prévia dá lugar a uma que comprime. O vídeo começa aqui, e não antes do pedido.
                self.capturas[Uso::Gravacao as usize] = None;
                let fila = Arc::new(Mutex::new(Ring::de_passagem(FILA)));
                let c = Captura::iniciar(Uso::Gravacao, &self.ajustes, Some(&fila));
                self.gravador = Some(gravacao::Gravador::comecar(&fila, nome.clone(), pasta, c.receita.faixa_da_camera, &self.ultimo));
                self.capturas[Uso::Gravacao as usize] = Some(c);
                notificacao::mostrar("Gravando", &nome, true);
                util::tocar_aviso(true);
            }
            Some(g) if !self.quer => g.parar(),
            _ => {}
        }
        gravacao::QUER.store(self.quer, Ordering::Relaxed);
    }

    /// Uma janela escolhida vale enquanto serve para alguma coisa: depois, volta ao ajuste daquela aba.
    fn cuidar_da_escolha(&mut self) {
        for (u, usando) in [(Uso::Gravacao, self.quer || self.gravador.is_some()), (Uso::Live, ao_vivo())] {
            mostrar::conferir(u);
            let a_toa = &mut self.a_toa[u as usize];
            if usando {
                *a_toa = u32::MAX;
            } else if mostrar::escolhida(u).is_none() || previa::querem(u) && *a_toa != u32::MAX {
                *a_toa = 0;
            } else if *a_toa >= LARGADA {
                *a_toa = 0;
                mostrar::voltar(u);
            } else {
                *a_toa += 1;
            }
        }
    }

    /// Uma vez por segundo: ajustes novos, jogo aberto ou fechado, e o estado para a tela.
    fn passo(&mut self, janela: HWND) {
        let abertas = |a: &Self| a.capturas.iter().map(|c| c.is_some()).collect::<Vec<_>>();
        let antes = abertas(self);
        self.cuidar_da_escolha();
        let frente = self.conferir(janela);
        self.cuidar_do_gravador(frente);
        self.cuidar_das_capturas(frente);
        let gravar = self.ajustes.gravar_atalho.then_some((self.ajustes.gravar_modificadores, self.ajustes.gravar_tecla));
        if gravar != self.gravar {
            self.gravar = gravar;
            GRAVAR_OK.store(atalho(janela, TECLA_GRAVAR, gravar), Ordering::Relaxed);
        }
        // Só durante a live a tecla deixa de funcionar nos outros programas.
        let mudo = ao_vivo().then_some((self.ajustes.mudo_modificadores, self.ajustes.mudo_tecla));
        if mudo != self.mudo {
            self.mudo = mudo;
            let ok = atalho(janela, TECLA_MUDO, mudo);
            if mudo.is_some() {
                MUDO_OK.store(ok, Ordering::Relaxed);
            }
        }
        if abertas(self) != antes {
            devolver_memoria();
        }
        fontes::conferir();
        let chegou = |c: &AtomicU32| c.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1)) == Ok(1);
        if chegou(&APARAR) {
            // Com a prévia da live à vista, a janela está em uso mesmo atrás de outro programa: confere logo mais.
            if previa::alguem() {
                aparar_janela(5);
            } else if util::aparar_janela() {
                aparar_janela(60);
            }
        }
        // Quem estiver nesta conta chega a zero uma vez só.
        if chegou(&DEVOLVER) {
            util::devolver_memoria();
        }
        let clipe = self.capturas[Uso::Clipe as usize].as_ref();
        let (guardados, bytes, apertado) = {
            let mut r = self.anel.lock();
            if clipe.is_some() {
                cuidar_do_disco(&mut r);
            }
            (r.seconds().min(self.ajustes.segundos), r.bytes() / 1_000_000, r.teto() > 0)
        };
        *ESTADO.lock() = json!({
            "jogo": self.jogo.as_ref().map(|j| &j.0), "exe": self.jogo.as_ref().map(|j| &j.1),
            "tela": self.ajustes.clipe.tela, "gravando": clipe.is_some(), "guardados": guardados, "disco": bytes,
            "disco_cheio": apertado, "tecla_ok": self.tecla_ok, "ultimo": *self.ultimo.lock(),
            "camera": Some(camera::estado()).filter(|t| !t.is_empty()),
            "erro": clipe.map(|g| g.estado.lock().clone()).filter(|t| t.starts_with("Video error")),
        });
    }

    /// Ajustes novos e o jogo de agora. Responde se ele está na frente.
    fn conferir(&mut self, janela: HWND) -> bool {
        let agora = mudou();
        if RELER.swap(false, Ordering::AcqRel) || agora != self.lido {
            self.lido = agora;
            let novos = Ajustes::ler();
            if novos != self.ajustes {
                self.aplicar(janela, novos);
            }
        }
        // Com tudo desligado, nem o jogo é procurado.
        let olhando = previa::alguem() || [&mixer::GRAVACAO, &mixer::LIVE].iter().any(|m| m.medindo());
        if !(self.ajustes.ligado || self.quer || self.gravador.is_some() || ao_vivo() || olhando) {
            self.jogo = None;
            // A próxima volta já procura o jogo.
            self.voltas = 0;
            return false;
        }
        if self.voltas % 2 == 0 {
            jogo::reavaliar();
        }
        let frente = jogo::na_frente();
        if self.voltas % 2 == 0 || (frente && self.jogo.is_none()) {
            self.jogo = jogo::aberto();
        }
        self.voltas = self.voltas.wrapping_add(1);
        frente
    }

    fn salvar(&self) {
        let (anel, ultimo, segundos) = (self.anel.clone(), self.ultimo.clone(), self.ajustes.segundos);
        let jogo = self.nome(Uso::Clipe);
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
        WM_TIMER if wp.0 == RELOGIO_MOUSE => {
            for id in mouse::olhar().into_iter().filter(|&id| mouse_vale(id)) {
                janela_proc(h, WM_HOTKEY, WPARAM(id as usize), LPARAM(0));
            }
        }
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
            if let Some(a) = APP.with(|a| a.borrow_mut().take()) {
                if let Some(g) = &a.gravador {
                    g.acabou();
                }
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
    // Um navegador ou Discord aberto já pode ser escolhido, mesmo antes de tocar alguma coisa.
    let mut programas = audio::apps_with_audio();
    let abertos = util::processes();
    programas.extend(ajustes::NAVEGADORES.iter().chain(&ajustes::DISCORD).filter(|n| abertos.iter().any(|p| p.exe.eq_ignore_ascii_case(n))).map(|n| n.to_string()));
    println!("{}", json!({
        "microfones": mics, "mic_padrao": audio::mic_padrao(), "programas": programas,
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
    camera::escolher(&a.camera_id);
    if USOS.into_iter().any(|u| a.escolhas(u).camera) { camera::previa(visto) } else { Err("") }
}

/// A imagem que está indo para a gravação ou a live ("gravacao", "live") ou, antes dela, a que iria. Nada, se o que
/// foi escolhido não está aparecendo.
pub fn previa_de(uso: &str) -> Option<Vec<u8>> {
    previa::buscar(Uso::de(uso)?)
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
pub use mux::idioma;
pub use jogo::abertos as jogos_abertos;
pub use mostrar::{estado as o_que_aparece, janelas, nao_veio as janela_nao_veio};

/// O que aparece na gravação ou na live, a partir de agora: "jogo", "tela", "janela" ou, vazio, o ajuste dela.
pub fn trocar_imagem(uso: &str, qual: &str, id: isize) -> bool {
    let Some(u) = Uso::de(uso).filter(|u| *u != Uso::Clipe) else { return false };
    let ok = if qual.is_empty() { mostrar::voltar(u); true } else { mostrar::escolher(u, qual, id) };
    reler();
    ok
}

pub use live::Plataforma;

/// O volume de um som na gravação ou na live.
pub fn mudar_volume(uso: &str, nome: &str, v: &Value) {
    if let Some(m) = Uso::de(uso).and_then(mixer::de) {
        m.mudar(nome, v);
    }
}

pub fn niveis(uso: &str) -> Value {
    Uso::de(uso).and_then(mixer::de).map_or(Value::Null, |m| m.niveis())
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
    let (_, fps, _) = pc.resolver(a.live.altura, a.live.fps, 0);
    let tela = if pc.largura > 0 { (pc.largura, pc.altura) } else { (1920, 1080) };
    let tamanho = capture::output_size(tela.0, tela.1, if altura > 720 { 1080 } else { 720 });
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
    anel.lock().set_keep(MAXIMO);
    let g = Captura::iniciar(Uso::Clipe, &a, Some(&anel));
    let _live = ao_vivo().then(|| Captura::iniciar(Uso::Live, &a, None));
    // Igual ao programa: cinco segundos depois de ligar, devolve o que sobrou.
    std::thread::sleep(Duration::from_secs(segundos.min(5)));
    util::devolver_memoria();
    std::thread::sleep(Duration::from_secs(segundos.saturating_sub(5)));
    #[cfg(debug_assertions)]
    if std::env::var_os("CORTA_REPETIR").is_some() {
        // Os horários repetidos não podem se misturar com os da gravação.
        g.imagem.parar.store(true, Ordering::Relaxed);
        g.som.parar.store(true, Ordering::Relaxed);
        std::thread::sleep(Duration::from_secs(1));
        repetir(&anel);
    }
    let r = salvar_clipe(&anel, MAXIMO, destino);
    terminar_live();
    if a.clipe.camera {
        println!("camera: {}", camera::estado());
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
    RELER.store(true, Ordering::Release);
    let j = HWND(JANELA.load(Ordering::Relaxed) as _);
    if !j.is_invalid() {
        let _ = unsafe { PostMessageW(Some(j), WM_TIMER, WPARAM(1), LPARAM(0)) };
    }
}

/// Põe o ícone perto do relógio e começa a acompanhar os jogos.
pub fn iniciar(ao_pedir: impl Fn(Pedido) + Send + Sync + 'static) {
    let _ = AVISAR.set(Box::new(ao_pedir));
    ajustes::atualizar();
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
            capturas: [None, None, None],
            jogo: None,
            tecla_ok: false,
            mudo: None,
            ultimo: Arc::default(),
            gravador: None,
            quer: false,
            gravar: None,
            a_toa: [0; 3],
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
