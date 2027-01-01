//! Um programa só. Quem o abre de novo chama a janela do que já está rodando e sai.

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use tao::event_loop::EventLoopProxy;

#[link(name = "kernel32")]
extern "system" {
    fn CreateEventW(seguranca: *const c_void, manual: i32, inicial: i32, nome: *const u16) -> isize;
    fn CreateMutexW(seguranca: *const c_void, dono: i32, nome: *const u16) -> isize;
    fn SetEvent(h: isize) -> i32;
    fn WaitForSingleObject(h: isize, ms: u32) -> u32;
}
#[link(name = "user32")]
extern "system" {
    fn AllowSetForegroundWindow(processo: u32) -> i32;
    fn SetForegroundWindow(j: isize) -> i32;
    fn IsIconic(j: isize) -> i32;
    fn ShowWindow(j: isize, como: i32) -> i32;
    fn MessageBoxW(j: isize, texto: *const u16, titulo: *const u16, tipo: u32) -> i32;
}

const JA_EXISTE: i32 = 183;
const QUALQUER_PROCESSO: u32 = u32::MAX;

fn sinal(nome: &str) -> (isize, bool) {
    // O teste automático roda ao lado da versão de teste que a pessoa deixou aberta.
    let teste = match (cfg!(debug_assertions), std::env::var_os("CORTA_FORA")) {
        (true, Some(_)) => "Roteiro",
        (true, None) => "Teste",
        _ => "",
    };
    let nome: Vec<u16> = format!("{nome}{teste}").encode_utf16().chain([0]).collect();
    // O sinal fica armado até alguém esperar por ele: um clique durante a abertura não se perde.
    let h = unsafe { CreateEventW(std::ptr::null(), 0, 0, nome.as_ptr()) };
    (h, std::io::Error::last_os_error().raw_os_error() == Some(JA_EXISTE))
}

pub struct Sinal(isize);

/// Arquivo passado na linha de comando, como em "Abrir com".
pub fn argumento() -> Option<PathBuf> {
    let p = std::env::args_os().nth(1).and_then(|p| fs::canonicalize(p).ok()).filter(|p| p.is_file())?;
    Some(p.to_string_lossy().trim_start_matches(r"\\?\").into())
}

/// `None` se o programa já estava rodando: a janela dele foi chamada e este processo deve sair.
pub fn primeira(pasta: &Path, escondido: bool) -> Option<Sinal> {
    let (voltar, havia) = sinal("AfterClutchVoltar");
    if havia {
        if escondido {
            return None;
        }
        if let Some(p) = argumento() {
            let _ = fs::write(pasta.join("abrir.txt"), p.to_string_lossy().as_bytes());
        }
        unsafe {
            AllowSetForegroundWindow(QUALQUER_PROCESSO);
            SetEvent(voltar);
        }
        return None;
    }
    let _ = fs::remove_file(pasta.join("abrir.txt"));
    // O instalador e o desinstalador procuram este nome para pedir que o programa seja fechado.
    let nome = if cfg!(debug_assertions) { "AfterClutchAbertoTeste" } else { "AfterClutchAberto" };
    unsafe {
        CreateMutexW(std::ptr::null(), 0, nome.encode_utf16().chain([0]).collect::<Vec<_>>().as_ptr())
    };
    Some(Sinal(voltar))
}

impl Sinal {
    pub fn ouvir(self, envio: EventLoopProxy<String>) {
        std::thread::spawn(move || {
            while unsafe { WaitForSingleObject(self.0, u32::MAX) } == 0 && envio.send_event("janela:voltar".into()).is_ok() {}
        });
    }
}

/// Arquivo pedido por quem tentou abrir o programa de novo.
pub fn pedido(pasta: &Path) -> Option<PathBuf> {
    let f = pasta.join("abrir.txt");
    let p = PathBuf::from(fs::read_to_string(&f).ok()?);
    let _ = fs::remove_file(f);
    p.is_file().then_some(p)
}

/// Traz a janela para a frente, mesmo minimizada. `false` se o Windows não deixou.
pub fn trazer(janela: isize) -> bool {
    const RESTAURAR: i32 = 9;
    unsafe {
        if IsIconic(janela) != 0 {
            ShowWindow(janela, RESTAURAR);
        }
        SetForegroundWindow(janela) != 0
    }
}

/// Aviso do Windows, para quando a própria tela não abre.
pub fn dizer(texto: &str) {
    const ERRO: u32 = 0x10;
    let largo = |t: &str| t.encode_utf16().chain([0]).collect::<Vec<_>>();
    unsafe { MessageBoxW(0, largo(texto).as_ptr(), largo("AfterClutch").as_ptr(), ERRO) };
}
