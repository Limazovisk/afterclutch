//! O que aparece na gravação, na live e nos clipes: o jogo, a tela inteira ou uma janela só. A pessoa troca
//! na hora, sem parar nada. Sem escolha, vale o ajuste "O que gravar".

use crate::rt::Mutex;
use crate::rt::path::file_name;
use crate::util;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering::Relaxed};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::BOOL;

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

/// Lida a cada quadro.
static ESCOLHA: AtomicIsize = AtomicIsize::new(AJUSTE);
/// A janela escolhida: o processo e o executável dela.
static DONA: Mutex<Option<(u32, String)>> = Mutex::new(None);

pub fn escolhida() -> Option<Vista> {
    match ESCOLHA.load(Relaxed) {
        AJUSTE => None,
        JOGO => Some(Vista::Jogo),
        TELA => Some(Vista::Tela),
        h => Some(Vista::Janela(h)),
    }
}

pub fn atual(tela_inteira: bool) -> Vista {
    escolhida().unwrap_or(if tela_inteira { Vista::Tela } else { Vista::Jogo })
}

/// A escolha tem imagem mesmo sem jogo aberto?
pub fn sem_jogo() -> bool {
    matches!(escolhida(), Some(Vista::Tela | Vista::Janela(_)))
}

/// O programa da janela escolhida.
pub fn programa() -> Option<String> {
    DONA.lock().as_ref().map(|d| d.1.clone())
}

/// O som da janela escolhida vai junto, na faixa do jogo.
pub fn com_som() -> Option<String> {
    programa().filter(|e| so_dele(e))
}

/// O Windows entrega o som de um programa junto com o dos que ele abriu, e o Explorador abre quase todos:
/// entrariam sons que a pessoa não escolheu.
fn so_dele(exe: &str) -> bool {
    !exe.eq_ignore_ascii_case("explorer.exe")
}

#[cfg(test)]
#[test]
fn explorador_nao_traz_o_som_dos_outros() {
    assert!(!so_dele("explorer.exe") && !so_dele("Explorer.EXE"));
    assert!(so_dele("brave.exe") && so_dele("iexplore.exe"));
}

/// A última janela pedida não deu imagem. A tela conta isso uma vez.
static NAO_VEIO: AtomicBool = AtomicBool::new(false);

/// Continua o que está mesmo aparecendo, e não outra escolha que também não chegou a aparecer.
pub fn falhou(aparece: Vista, tela_inteira: bool) {
    NAO_VEIO.store(true, Relaxed);
    let normal = if tela_inteira { Vista::Tela } else { Vista::Jogo };
    match aparece {
        v if v == normal => mudar(AJUSTE, None),
        Vista::Jogo => mudar(JOGO, None),
        Vista::Tela => mudar(TELA, None),
        Vista::Janela(h) => mudar(h, processo(h)),
    };
}

/// Conta as trocas: o som acompanha na hora.
static VEZ: AtomicU32 = AtomicU32::new(0);

pub fn vez() -> u32 {
    VEZ.load(Relaxed)
}

fn mudar(nova: isize, dona: Option<(u32, String)>) -> isize {
    let mut d = DONA.lock();
    *d = dona;
    let antes = ESCOLHA.swap(nova, Relaxed);
    VEZ.fetch_add(1, Relaxed);
    antes
}

pub fn voltar() {
    if ESCOLHA.load(Relaxed) != AJUSTE && mudar(AJUSTE, None) != AJUSTE {
        log!("mostrar: de volta ao ajuste");
    }
}

/// `qual`: "jogo", "tela" ou "janela", com o número dela. Não aceita uma janela que já fechou.
pub fn escolher(qual: &str, id: isize) -> bool {
    let (nova, dona) = match qual {
        "jogo" => (JOGO, None),
        "tela" => (TELA, None),
        _ => match processo(id).filter(|_| id > TELA) {
            Some(d) => (id, Some(d)),
            None => return false,
        },
    };
    log!("mostrar: {qual} {}", dona.as_ref().map_or("", |d| &d.1));
    NAO_VEIO.store(false, Relaxed);
    mudar(nova, dona);
    true
}

/// A janela escolhida fechou? O Windows pode dar o mesmo número a outra.
pub fn conferir() {
    if let Some(Vista::Janela(h)) = escolhida() {
        let pid = DONA.lock().as_ref().map(|d| d.0);
        if pid_de(h).is_none() || pid_de(h) != pid {
            log!("mostrar: a janela fechou");
            voltar();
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

pub fn nao_veio() -> bool {
    NAO_VEIO.swap(false, Relaxed)
}

pub fn estado() -> Value {
    match escolhida() {
        None => Value::Null,
        Some(Vista::Jogo) => json!({"qual": "jogo"}),
        Some(Vista::Tela) => json!({"qual": "tela"}),
        Some(Vista::Janela(h)) => json!({"qual": "janela", "id": h, "exe": programa(), "titulo": titulo(HWND(h as _)), "minimizada": crate::janela::minimizada(h)}),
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
