//! O que aparece na gravação e na live: o jogo, a tela inteira ou uma janela só. Cada uma tem a sua escolha, e a
//! pessoa troca na hora, sem parar nada. Sem escolha, vale o ajuste. Os clipes seguem sempre o ajuste deles.

use crate::rt::Mutex;
use crate::rt::path::file_name;
use crate::util;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;

/// Para quem é a imagem e o som. Cada um tem os seus ajustes e a sua captura: mexer em um não toca nos outros.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Uso {
    Clipe,
    Gravacao,
    Live,
}

pub const USOS: [Uso; 3] = [Uso::Clipe, Uso::Gravacao, Uso::Live];

impl Uso {
    pub fn id(self) -> &'static str {
        ["clipe", "gravacao", "live"][self as usize]
    }

    pub fn de(t: &str) -> Option<Self> {
        USOS.into_iter().find(|u| u.id() == t)
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Vista {
    Jogo,
    Tela,
    Janela(isize),
}

// Nenhuma janela do Windows tem estes números.
const AJUSTE: isize = 0;
const JOGO: isize = 1;
const TELA: isize = 2;

struct Escolha {
    /// Lida a cada quadro.
    qual: AtomicIsize,
    /// A janela escolhida: o processo e o executável dela.
    dona: Mutex<Option<(u32, String)>>,
    /// A última janela pedida não deu imagem. A tela conta isso uma vez.
    nao_veio: AtomicBool,
    /// Conta as trocas: o som acompanha na hora.
    vez: AtomicU32,
    /// O ajuste é a tela inteira, e não o jogo?
    tela: AtomicBool,
}

static ESCOLHAS: [Escolha; 3] =
    [const { Escolha { qual: AtomicIsize::new(AJUSTE), dona: Mutex::new(None), nao_veio: AtomicBool::new(false), vez: AtomicU32::new(0), tela: AtomicBool::new(false) } }; 3];

fn de(u: Uso) -> &'static Escolha {
    &ESCOLHAS[u as usize]
}

pub fn escolhida(u: Uso) -> Option<Vista> {
    match de(u).qual.load(Relaxed) {
        AJUSTE => None,
        JOGO => Some(Vista::Jogo),
        TELA => Some(Vista::Tela),
        h => Some(Vista::Janela(h)),
    }
}

pub fn ajustar(u: Uso, tela: bool) {
    de(u).tela.store(tela, Relaxed);
}

fn normal(u: Uso) -> Vista {
    if de(u).tela.load(Relaxed) { Vista::Tela } else { Vista::Jogo }
}

pub fn atual(u: Uso) -> Vista {
    escolhida(u).unwrap_or_else(|| normal(u))
}

/// Há imagem mesmo sem jogo aberto?
pub fn sem_jogo(u: Uso) -> bool {
    atual(u) != Vista::Jogo
}

/// O programa da janela escolhida.
pub fn programa(u: Uso) -> Option<String> {
    de(u).dona.lock().as_ref().map(|d| d.1.clone())
}

/// O som da janela escolhida vai junto, na faixa do jogo.
pub fn com_som(u: Uso) -> Option<String> {
    programa(u).filter(|e| so_dele(e))
}

/// O Windows entrega o som de um programa junto com o dos que ele abriu, e o Explorador abre quase todos:
/// entrariam sons que a pessoa não escolheu.
fn so_dele(exe: &str) -> bool {
    !exe.eq_ignore_ascii_case("explorer.exe")
}

#[cfg(test)]
#[test]
fn cada_um_com_a_sua_escolha() {
    assert!(escolher(Uso::Live, "tela", 0));
    assert_eq!((atual(Uso::Live), atual(Uso::Gravacao), atual(Uso::Clipe)), (Vista::Tela, Vista::Jogo, Vista::Jogo));
    assert!(sem_jogo(Uso::Live) && !sem_jogo(Uso::Gravacao) && vez(Uso::Gravacao) == 0);
    voltar(Uso::Live);
    ajustar(Uso::Gravacao, true);
    assert!(escolhida(Uso::Live).is_none() && atual(Uso::Live) == Vista::Jogo && atual(Uso::Gravacao) == Vista::Tela);
    ajustar(Uso::Gravacao, false);
    assert!(USOS.into_iter().all(|u| Uso::de(u.id()) == Some(u)) && Uso::de("x").is_none());
}

#[cfg(test)]
#[test]
fn explorador_nao_traz_o_som_dos_outros() {
    assert!(!so_dele("explorer.exe") && !so_dele("Explorer.EXE"));
    assert!(so_dele("brave.exe") && so_dele("iexplore.exe"));
}

/// Continua o que está mesmo aparecendo, e não outra escolha que também não chegou a aparecer.
pub fn falhou(u: Uso, aparece: Vista) {
    de(u).nao_veio.store(true, Relaxed);
    match aparece {
        v if v == normal(u) => mudar(u, AJUSTE, None),
        Vista::Jogo => mudar(u, JOGO, None),
        Vista::Tela => mudar(u, TELA, None),
        Vista::Janela(h) => mudar(u, h, processo(h)),
    };
}

pub fn vez(u: Uso) -> u32 {
    de(u).vez.load(Relaxed)
}

fn mudar(u: Uso, nova: isize, dona: Option<(u32, String)>) -> isize {
    let e = de(u);
    let mut d = e.dona.lock();
    *d = dona;
    let antes = e.qual.swap(nova, Relaxed);
    e.vez.fetch_add(1, Relaxed);
    antes
}

pub fn voltar(u: Uso) {
    if de(u).qual.load(Relaxed) != AJUSTE && mudar(u, AJUSTE, None) != AJUSTE {
        log!("mostrar: {} de volta ao ajuste", u.id());
    }
}

/// `qual`: "jogo", "tela" ou "janela", com o número dela. Não aceita uma janela que já fechou.
pub fn escolher(u: Uso, qual: &str, id: isize) -> bool {
    let (nova, dona) = match qual {
        "jogo" => (JOGO, None),
        "tela" => (TELA, None),
        _ => match processo(id).filter(|_| id > TELA) {
            Some(d) => (id, Some(d)),
            None => return false,
        },
    };
    log!("mostrar: {} {qual} {}", u.id(), dona.as_ref().map_or("", |d| &d.1));
    de(u).nao_veio.store(false, Relaxed);
    mudar(u, nova, dona);
    true
}

/// A janela escolhida fechou? O Windows pode dar o mesmo número a outra.
pub fn conferir(u: Uso) {
    if let Some(Vista::Janela(h)) = escolhida(u) {
        let pid = de(u).dona.lock().as_ref().map(|d| d.0);
        if pid_de(h).is_none() || pid_de(h) != pid {
            log!("mostrar: a janela fechou");
            voltar(u);
        }
    }
}

fn pid_de(h: isize) -> Option<u32> {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(HWND(h as _), Some(&mut pid)) };
    (pid != 0).then_some(pid)
}

fn processo(h: isize) -> Option<(u32, String)> {
    let pid = pid_de(h)?;
    Some((pid, file_name(&util::process_path(pid)?).to_lowercase()))
}

/// De quem foi a janela que não deu imagem, se houve uma.
pub fn nao_veio() -> Option<&'static str> {
    USOS.into_iter().find(|&u| de(u).nao_veio.swap(false, Relaxed)).map(Uso::id)
}

/// A escolha da gravação e a da live.
pub fn estado() -> Value {
    json!({"gravacao": estado_de(Uso::Gravacao), "live": estado_de(Uso::Live)})
}

fn estado_de(u: Uso) -> Value {
    match escolhida(u) {
        None => Value::Null,
        Some(Vista::Jogo) => json!({"qual": "jogo"}),
        Some(Vista::Tela) => json!({"qual": "tela"}),
        Some(Vista::Janela(h)) => json!({"qual": "janela", "id": h, "exe": programa(u), "titulo": titulo(HWND(h as _)), "minimizada": crate::janela::minimizada(h)}),
    }
}

fn titulo(h: HWND) -> String {
    let mut t = [0u16; 256];
    let n = unsafe { GetWindowTextW(h, &mut t) };
    String::from_utf16_lossy(&t[..n.max(0) as usize]).trim().to_string()
}

/// As janelas abertas, como no Alt+Tab, da mais recente para a mais antiga. Sem as deste programa e sem o jogo.
pub fn janelas() -> Value {
    extern "system" fn uma(h: HWND, v: LPARAM) -> BOOL {
        unsafe { (*(v.0 as *mut Vec<HWND>)).push(h) };
        true.into()
    }
    let mut todas: Vec<HWND> = Vec::new();
    let _ = unsafe { EnumWindows(Some(uma), LPARAM(&mut todas as *mut _ as isize)) };
    let (jogo, eu) = (crate::jogo::janela(), std::process::id());
    let v: Vec<Value> = todas
        .into_iter()
        .filter(|&h| Some(h.0 as isize) != jogo && e_de_programa(h))
        .filter_map(|h| {
            let (t, (pid, exe)) = (titulo(h), processo(h.0 as isize)?);
            (pid != eu && !t.is_empty()).then(|| json!({"id": h.0 as isize, "exe": exe, "titulo": t, "minimizada": crate::janela::minimizada(h.0 as isize)}))
        })
        .collect();
    json!(v)
}

fn e_de_programa(h: HWND) -> bool {
    unsafe {
        let estilo = WINDOW_EX_STYLE(GetWindowLongPtrW(h, GWL_EXSTYLE) as u32);
        let dona = GetWindow(h, GW_OWNER).is_ok_and(|d| !d.is_invalid());
        let (mut oculta, mut r) = (0u32, RECT::default());
        let _ = DwmGetWindowAttribute(h, DWMWA_CLOAKED, &mut oculta as *mut _ as _, 4);
        let _ = GetWindowRect(h, &mut r);
        let mut classe = [0u16; 32];
        let n = GetClassNameW(h, &mut classe);
        IsWindowVisible(h).as_bool()
            && oculta == 0
            && estilo & WS_EX_TOOLWINDOW == WINDOW_EX_STYLE(0)
            && (!dona || estilo & WS_EX_APPWINDOW != WINDOW_EX_STYLE(0))
            && (IsIconic(h).as_bool() || r.right - r.left >= 100 && r.bottom - r.top >= 60)
            && String::from_utf16_lossy(&classe[..n.max(0) as usize]) != "Progman"
    }
}
