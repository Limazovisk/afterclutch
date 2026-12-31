//! A chave de transmissão, guardada com a proteção do Windows (DPAPI): só abre nesta conta, neste PC.
//! Ela nunca volta para a tela nem entra em registro.

use std::path::PathBuf;
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};
use windows::core::PCWSTR;

fn arquivo() -> PathBuf {
    crate::ajustes::pasta().join("transmissao.chave")
}

/// Só a chave, mesmo que venha com espaços ou com opções depois dela.
fn limpar(t: &str) -> Option<&str> {
    let c = t.trim().split('?').next().unwrap_or("");
    ((16..=128).contains(&c.len()) && c.starts_with("live_") && c.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')).then_some(c)
}

fn passar(b: &[u8], fechar: bool) -> Option<Vec<u8>> {
    let e = CRYPT_INTEGER_BLOB { cbData: b.len() as u32, pbData: b.as_ptr() as _ };
    let mut s = CRYPT_INTEGER_BLOB::default();
    unsafe {
        if fechar {
            CryptProtectData(&e, PCWSTR::null(), None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut s).ok()?;
        } else {
            CryptUnprotectData(&e, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut s).ok()?;
        }
        let r = std::slice::from_raw_parts(s.pbData, s.cbData as usize).to_vec();
        LocalFree(Some(HLOCAL(s.pbData as _)));
        Some(r)
    }
}

pub fn guardar(t: &str) -> Result<(), &'static str> {
    let c = limpar(t).ok_or("formato")?;
    let b = passar(c.as_bytes(), true).ok_or("windows")?;
    std::fs::write(arquivo(), b).map_err(|_| "disco")
}

pub fn ler() -> Option<String> {
    String::from_utf8(passar(&std::fs::read(arquivo()).ok()?, false)?).ok()
}

pub fn existe() -> bool {
    arquivo().exists()
}

pub fn apagar() {
    let _ = std::fs::remove_file(arquivo());
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn protege_e_confere_o_formato() {
        let c = "live_123456789_AbCdEfGhIjKlMnOp";
        assert_eq!(limpar(&format!("  {c}?bandwidthtest=true\n")), Some(c));
        for ruim in ["", "live_1", "senha qualquer com espaço", "https://dashboard.twitch.tv/live_123456789_abc"] {
            assert!(limpar(ruim).is_none(), "{ruim}");
        }
        let f = passar(c.as_bytes(), true).unwrap();
        assert!(!f.windows(8).any(|j| j == &c.as_bytes()[..8]));
        assert_eq!(passar(&f, false).unwrap(), c.as_bytes());
        assert!(passar(b"lixo", false).is_none());
    }
}
