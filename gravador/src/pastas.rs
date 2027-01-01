//! Onde os clipes são salvos: a pasta que a pessoa escolheu ou, sem escolha, `Vídeos\Clipes`.

use serde_json::Value;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::Win32::Foundation::HWND;
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog, IFileOpenDialog, IShellItem, SHCreateItemFromParsingName,
    SIGDN_FILESYSPATH,
};
use windows::core::{PCWSTR, w};

pub fn videos() -> PathBuf {
    // Só no teste: outra pasta de vídeos, para não encostar nos clipes de verdade.
    if let Some(p) = std::env::var_os("CORTA_VIDEOS").filter(|_| cfg!(debug_assertions)) {
        return p.into();
    }
    PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or_default()).join("Videos")
}

pub fn padrao() -> PathBuf {
    videos().join("Clipes")
}

/// Pastas dos clipes e dos exportados. Na escolhida, os exportados ficam em `Editados`, dentro dela.
pub fn escolhidas(ajustes: &Value) -> (PathBuf, PathBuf) {
    match ajustes["pasta"].as_str().filter(|p| !p.is_empty()) {
        Some(p) => (p.into(), Path::new(p).join("Editados")),
        None => (padrao(), videos().join("Clipes editados")),
    }
}

/// Onde ficam as gravações longas: ao lado dos clipes ou, com uma pasta escolhida, dentro dela.
pub fn gravacoes(ajustes: &Value) -> PathBuf {
    ajustes["pasta"].as_str().filter(|p| !p.is_empty()).map_or_else(videos, PathBuf::from).join("Gravações")
}

/// Bytes livres no disco dessa pasta, mesmo que ela ainda não exista. `None` se o disco não responde.
pub fn livre(p: &Path) -> Option<u64> {
    let p = p.ancestors().find(|p| p.is_dir())?;
    let nome: Vec<u16> = p.as_os_str().encode_wide().chain([0]).collect();
    let mut n = 0;
    unsafe { GetDiskFreeSpaceExW(PCWSTR(nome.as_ptr()), Some(&mut n), None, None).ok()? };
    Some(n)
}

/// Cria a pasta, se preciso, e confere se dá mesmo para gravar nela.
pub fn aceita(p: &Path) -> bool {
    let teste = p.join(format!(".afterclutch-{}", std::process::id()));
    let ok = std::fs::create_dir_all(p).and_then(|_| std::fs::write(&teste, "")).is_ok();
    let _ = std::fs::remove_file(teste);
    ok
}

/// Janela do Windows para escolher uma pasta, presa à janela do programa. `None` se a pessoa cancelou.
pub fn perguntar(dono: isize, inicial: &Path) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CORTA_PASTA").filter(|_| cfg!(debug_assertions)) {
        return Some(p.into());
    }
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let r = dialogo(dono, inicial);
        CoUninitialize();
        r.ok()
    }
}

unsafe fn dialogo(dono: isize, inicial: &Path) -> windows::core::Result<PathBuf> {
    unsafe {
        let d: IFileOpenDialog = CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)?;
        d.SetOptions(d.GetOptions()? | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM)?;
        d.SetTitle(w!("Onde salvar os clipes"))?;
        d.SetOkButtonLabel(w!("Salvar aqui"))?;
        let nome: Vec<u16> = inicial.as_os_str().encode_wide().chain([0]).collect();
        if let Ok(i) = SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(nome.as_ptr()), None) {
            let _ = d.SetFolder(&i);
        }
        d.Show(Some(HWND(dono as _)))?;
        let t = d.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)?;
        let r = t.to_string().map(PathBuf::from);
        CoTaskMemFree(Some(t.0 as _));
        Ok(r?)
    }
}

#[cfg(test)]
mod testes {
    use super::*;
    use serde_json::json;

    #[test]
    fn sem_escolha_usa_a_pasta_videos() {
        for v in [json!({}), json!({"pasta": ""}), Value::Null] {
            assert_eq!(escolhidas(&v), (videos().join("Clipes"), videos().join("Clipes editados")));
        }
        let (c, e) = escolhidas(&json!({"pasta": "D:\\Jogos"}));
        assert_eq!((c, e), ("D:\\Jogos".into(), "D:\\Jogos\\Editados".into()));
    }

    #[test]
    fn reconhece_pasta_que_nao_serve() {
        let p = std::env::temp_dir().join(format!("afterclutch-pasta-{}", std::process::id()));
        assert!(aceita(&p.join("nova")) && livre(&p.join("nao/existe")).unwrap() > 0);
        assert_eq!(std::fs::read_dir(p.join("nova")).unwrap().count(), 0);
        std::fs::remove_dir_all(&p).unwrap();
        assert!(!aceita(Path::new("Q:\\nao\\existe")) && livre(Path::new("Q:\\nao\\existe")).is_none());
    }
}
