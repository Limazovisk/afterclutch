//! Sabe se há um jogo aberto e se é ele que aparece na tela. Só pergunta ao Windows o nome e a pasta
//! do programa da frente; não abre nem lê nada dentro do jogo.

use crate::rt::Mutex;
use crate::rt::path::{file_name, file_stem};
use crate::util::{self, combina};
use std::sync::LazyLock;
use crate::clock::{self, SECOND};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, Ordering};
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::UI::Shell::{QUNS_RUNNING_D3D_FULL_SCREEN, SHQueryUserNotificationState};
use windows::Win32::UI::WindowsAndMessaging::{FindWindowW, GetForegroundWindow, GetWindowThreadProcessId};

/// Só no teste por linha de comando: grava o que estiver na tela.
pub static LIVRE: AtomicBool = AtomicBool::new(false);

static ULTIMA: AtomicIsize = AtomicIsize::new(0);
static ERA_JOGO: AtomicBool = AtomicBool::new(false);
/// A última janela do jogo que esteve na frente.
static JANELA: AtomicIsize = AtomicIsize::new(0);

/// Onde as lojas instalam. A pasta seguinte é o nome do jogo.
const LOJAS: [&str; 10] = [
    r"\steamapps\common\", r"\epic games\", r"\riot games\", r"\xboxgames\", r"\gog games\",
    r"\gog galaxy\games\", r"\ubisoft game launcher\games\", r"\ea games\", r"\origin games\", r"\rockstar games\",
];
/// Jogos que não ficam em pasta de loja.
const CONHECIDOS: [(&str, &str); 4] = [
    (r"\robloxplayerbeta.exe", "Roblox"),
    (r"\minecraft.windows.exe", "Minecraft"),
    (r"\java-runtime-", "Minecraft"),
    (r"\.minecraft\", "Minecraft"),
];
/// Programas que moram nas mesmas pastas, ou que usam a tela inteira, mas não são jogos.
const NAO_NOME: &[&str] = &[
    "launcher", "crash", "setup", "install", "unins", "redist", "helper", "updater", "wallpaper", "soundpad", "overlay",
    "editor", "vrserver", "vrmonitor", "start_protected_game",
];
const NAO_EXE: &[&str] = &[
    "afterclutch.exe", "corta-clipe.exe", "explorer.exe", "steam.exe", "riotclientservices.exe", "riotclientux.exe", "leagueclientux.exe",
    "leagueclient.exe", "brave.exe", "chrome.exe", "msedge.exe", "firefox.exe", "opera.exe", "vivaldi.exe", "zen.exe",
    "discord.exe", "discordptb.exe", "discordcanary.exe", "vesktop.exe", "spotify.exe", "vlc.exe", "mpv.exe",
    "mpc-hc64.exe", "mpc-be64.exe", "potplayermini64.exe", "obs64.exe", "medal.exe", "ascent.exe", "blender.exe",
    "adobe premiere pro.exe", "afterfx.exe", "photoshop.exe", "resolve.exe", "capcut.exe", "unity.exe", "godot.exe",
    "krita.exe", "aseprite.exe", "powerpnt.exe", "losslessscaling.exe", "vtube studio.exe", "lockapp.exe", "claude.exe",
];

#[derive(Clone)]
struct Atual {
    pid: u32,
    exe: String,
    nome: String,
}

struct Regras {
    lista: Vec<String>,
    ignorados: Vec<String>,
    automatico: bool,
    /// Reconhecidos sozinhos desde que o gravador abriu.
    descobertos: Vec<String>,
    /// O último jogo que apareceu na frente.
    atual: Option<Atual>,
}

static REGRAS: LazyLock<Mutex<Regras>> = LazyLock::new(|| {
    Mutex::new(Regras { lista: vec![], ignorados: vec![], automatico: false, descobertos: vec![], atual: None })
});

pub fn definir(lista: Vec<String>, ignorados: Vec<String>, automatico: bool) {
    {
        let mut r = REGRAS.lock();
        r.descobertos.retain(|d| automatico && !combina(&ignorados, d));
        r.lista = lista;
        r.ignorados = ignorados;
        r.automatico = automatico;
        // O jogo de agora continua sendo, se as regras novas ainda o aceitam.
        r.atual = r.atual.take().filter(|a| util::process_path(a.pid).is_some_and(|p| reconhecer(&r, &p, || false).is_some()));
    }
    ULTIMA.store(0, Ordering::Relaxed);
}

/// Executáveis que contam como jogo agora, para separar o som deles.
pub fn todos() -> Vec<String> {
    let r = REGRAS.lock();
    r.lista.iter().chain(&r.descobertos).filter(|x| !r.ignorados.contains(x)).cloned().collect()
}

/// Os jogos abertos agora, como (o que os identifica nos ajustes, nome). Os vários processos do RedM são um só.
pub fn abertos() -> Vec<(String, String)> {
    let r = REGRAS.lock();
    let mut v: Vec<(String, String)> = vec![];
    for p in util::processes() {
        let exe = p.exe.to_lowercase();
        let Some(chave) = r.lista.iter().chain(&r.descobertos).find(|x| combina(std::slice::from_ref(x), &exe)) else { continue };
        if v.iter().any(|(c, _)| c == chave) {
            continue;
        }
        let caminho = util::process_path(p.pid).unwrap_or(p.exe);
        if let Some(nome) = reconhecer(&r, &caminho, || false) {
            v.push((chave.clone(), nome));
        }
    }
    v
}

fn nome_da_loja(caminho: &str) -> Option<String> {
    let c = caminho.to_lowercase();
    if let Some((_, nome)) = CONHECIDOS.iter().find(|(p, _)| c.contains(p)) {
        return Some(nome.to_string());
    }
    // Se as minúsculas mudarem o tamanho do texto, as posições não batem: usa o texto em minúsculas.
    let texto = if c.len() == caminho.len() { caminho } else { &c };
    LOJAS.iter().find_map(|l| {
        let resto = texto.get(c.find(l)? + l.len()..)?;
        resto.split_once('\\').map(|(pasta, _)| pasta.to_string())
    })
}

fn nome_do_exe(caminho: &str) -> String {
    let n = file_stem(caminho);
    let n = n.split("-Win64-Shipping").next().unwrap_or(n);
    // "RedM_b1491_GTAProcess" e "RedM_ROSService" são todos RedM.
    n.split('_').next().filter(|x| !x.is_empty()).unwrap_or(n).to_string()
}

/// Nome do jogo, se este programa for um. `parece` só é consultado quando a pasta não responde.
fn reconhecer(r: &Regras, caminho: &str, parece: impl FnOnce() -> bool) -> Option<String> {
    let exe = file_name(caminho).to_lowercase();
    if combina(&r.ignorados, &exe) {
        return None;
    }
    let nome = nome_da_loja(caminho);
    if combina(&r.lista, &exe) || combina(&r.descobertos, &exe) {
        return Some(nome.unwrap_or_else(|| nome_do_exe(caminho)));
    }
    if !r.automatico || NAO_EXE.contains(&exe.as_str()) || NAO_NOME.iter().any(|n| exe.contains(n)) {
        return None;
    }
    nome.or_else(|| parece().then(|| nome_do_exe(caminho)))
}

fn tela_cheia_de_jogo() -> bool {
    unsafe { SHQueryUserNotificationState() }.is_ok_and(|s| s == QUNS_RUNNING_D3D_FULL_SCREEN)
}

/// Só no teste, o arquivo em `CORTA_FRENTE` diz onde está o jogo: "frente", "atras" ou "fechado".
fn de_mentira() -> Option<String> {
    let p = std::env::var_os("CORTA_FRENTE").filter(|_| cfg!(debug_assertions))?;
    Some(std::fs::read_to_string(p).unwrap_or_default().trim().to_string())
}

/// Chamado a cada quadro: só consulta o programa quando a janela da frente muda.
pub fn na_frente() -> bool {
    if LIVRE.load(Ordering::Relaxed) {
        return true;
    }
    if let Some(onde) = de_mentira() {
        return onde == "frente";
    }
    let janela = unsafe { GetForegroundWindow() };
    let id = janela.0 as isize;
    if id == 0 {
        return false;
    }
    if ULTIMA.load(Ordering::Relaxed) == id {
        return ERA_JOGO.load(Ordering::Relaxed);
    }
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(janela, Some(&mut pid)) };
    let sim = util::process_path(pid).is_some_and(|p| {
        let mut r = REGRAS.lock();
        let parece = || util::windows_diz_que_e_jogo(&p) || tela_cheia_de_jogo();
        let Some(nome) = reconhecer(&r, &p, parece) else { return false };
        let exe = file_name(&p).to_lowercase();
        if !combina(&r.lista, &exe) && !r.descobertos.contains(&exe) {
            log!("jogo reconhecido: {nome} ({exe})");
            r.descobertos.push(exe.clone());
        }
        r.atual = Some(Atual { pid, exe, nome });
        true
    });
    if sim {
        JANELA.store(id, Ordering::Relaxed);
    }
    ERA_JOGO.store(sim, Ordering::Relaxed);
    ULTIMA.store(id, Ordering::Relaxed);
    sim
}

/// Desde quando o jogo ocupa a tela (`FORA`: não ocupa), e a última vez que alguém conferiu.
static OCUPA_DESDE: AtomicI64 = AtomicI64::new(FORA);
static CONFERIDO: AtomicI64 = AtomicI64::new(0);
const FORA: i64 = i64::MAX;

/// O jogo está na frente, à mostra e ocupando a tela inteira agora?
pub fn ocupa_agora(tela: &RECT) -> bool {
    if LIVRE.load(Ordering::Relaxed) {
        return true;
    }
    let sim = na_frente() && {
        // A da frente, e não a guardada: o jogo troca de janela enquanto carrega.
        let j = if de_mentira().is_some() { janela() } else { Some(unsafe { GetForegroundWindow() }.0 as isize) };
        // Sem janela nenhuma, só nos testes que não abrem uma.
        j.map_or_else(|| std::env::var_os("CORTA_JANELA").is_none(), |j| crate::janela::cobre(j, tela) && crate::janela::a_mostra(j, tela))
    };
    let agora = clock::now();
    // Sem ninguém conferindo, não dá para dizer que ele acabou de chegar.
    let seguido = agora - CONFERIDO.swap(agora, Ordering::Relaxed) < SECOND;
    if !sim {
        OCUPA_DESDE.store(FORA, Ordering::Relaxed);
    } else if !seguido {
        OCUPA_DESDE.store(0, Ordering::Relaxed);
    } else if OCUPA_DESDE.load(Ordering::Relaxed) == FORA {
        OCUPA_DESDE.store(agora, Ordering::Relaxed);
    }
    sim
}

/// A imagem da tela é só do jogo? Logo que ele volta, a tela ainda pode mostrar por um instante o que estava na frente.
pub fn ocupa(tela: &RECT) -> bool {
    ocupa_agora(tela) && (LIVRE.load(Ordering::Relaxed) || clock::now() - OCUPA_DESDE.load(Ordering::Relaxed) >= SECOND / 2)
}

/// A janela do jogo aberto, na frente ou não.
pub fn janela() -> Option<isize> {
    if cfg!(debug_assertions) {
        // Só no teste: a janela com este título faz o papel do jogo.
        if let Ok(t) = std::env::var("CORTA_JANELA") {
            return unsafe { FindWindowW(None, &windows::core::HSTRING::from(t)) }.ok().map(|h| h.0 as isize);
        }
    }
    let id = JANELA.load(Ordering::Relaxed);
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(HWND(id as _), Some(&mut pid)) };
    (pid != 0 && REGRAS.lock().atual.as_ref().is_some_and(|a| a.pid == pid)).then_some(id)
}

/// Um jogo pode entrar em tela cheia, ou ser reconhecido pelo Windows, depois de já estar na frente.
pub fn reavaliar() {
    if !ERA_JOGO.load(Ordering::Relaxed) {
        ULTIMA.store(0, Ordering::Relaxed);
    }
}

/// Nome e executável do jogo aberto. O nome, como "RedM", vai no arquivo do clipe.
pub fn aberto() -> Option<(String, String)> {
    if let Some(onde) = de_mentira() {
        return (onde != "fechado").then(|| ("Jogo de teste".into(), "jogo-de-teste.exe".into()));
    }
    let processos = util::processes();
    let r = REGRAS.lock();
    if let Some(a) = &r.atual {
        if processos.iter().any(|p| p.pid == a.pid && p.exe.eq_ignore_ascii_case(&a.exe)) {
            return Some((a.nome.clone(), a.exe.clone()));
        }
    }
    processos.iter().filter(|p| combina(&r.lista, &p.exe) || combina(&r.descobertos, &p.exe)).find_map(|p| {
        let caminho = util::process_path(p.pid).unwrap_or_else(|| p.exe.clone());
        reconhecer(&r, &caminho, || false).map(|nome| (nome, p.exe.to_lowercase()))
    })
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn separa_jogo_de_programa() {
        let mut r = Regras {
            lista: vec!["redm*".into(), "rustclient.exe".into()],
            ignorados: vec!["chato.exe".into()],
            automatico: true,
            descobertos: vec![],
            atual: None,
        };
        let nome = |r: &Regras, c: &str, parece: bool| reconhecer(r, c, || parece).unwrap_or_default();
        for (caminho, parece, certo) in [
            (r"C:\Users\x\AppData\Local\RedM\RedM.app\data\cache\subprocess\RedM_b1491_GTAProcess.exe", false, "RedM"),
            (r"C:\Program Files (x86)\Steam\steamapps\common\Rust\RustClient.exe", false, "Rust"),
            (r"D:\SteamLibrary\steamapps\common\Counter-Strike 2\game\bin\win64\cs2.exe", false, "Counter-Strike 2"),
            (r"C:\Riot Games\VALORANT\live\ShooterGame\Binaries\Win64\VALORANT-Win64-Shipping.exe", false, "VALORANT"),
            (r"C:\Users\x\AppData\Local\Roblox\Versions\v1\RobloxPlayerBeta.exe", false, "Roblox"),
            (r"C:\Jogos\Doom_x64.exe", true, "Doom"),
            // A janelinha do anti-cheat, que abre o jogo e some.
            (r"C:\Steam\steamapps\common\Rob Run\start_protected_game.exe", true, ""),
            (r"C:\Steam\steamapps\common\Rob Run\ROB RUN.exe", false, "Rob Run"),
            (r"C:\Jogos\Doom_x64.exe", false, ""),
            (r"C:\Riot Games\Riot Client\RiotClientServices.exe", false, ""),
            (r"C:\Program Files\Epic Games\Launcher\Portal\EpicGamesLauncher.exe", true, ""),
            (r"C:\Steam\steamapps\common\wallpaper_engine\wallpaper64.exe", true, ""),
            (r"C:\Steam\steamapps\common\Chato\chato.exe", true, ""),
            (r"C:\Program Files\BraveSoftware\Brave-Browser\Application\brave.exe", true, ""),
        ] {
            assert_eq!(nome(&r, caminho, parece), certo, "{caminho}");
        }
        r.automatico = false;
        assert_eq!(nome(&r, r"D:\SteamLibrary\steamapps\common\Hades\Hades.exe", true), "");
        assert_eq!(nome(&r, r"C:\RedM\RedM.exe", false), "RedM");
    }
}
