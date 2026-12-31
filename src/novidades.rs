//! O que mudou desde a última versão usada: a tela mostra uma vez, depois de atualizar. O texto fica em
//! `ui/index.html` (NOVIDADES); aqui só se guarda, no arquivo `versao`, até qual versão a pessoa já viu.

use crate::atualizar::{numeros, ATUAL};
use std::fs;
use std::path::Path;

/// A última versão sem este aviso que já se atualizava sozinha: quem vem dela, ou de antes, vê daí em diante.
const ANTES_DO_AVISO: &str = "1.3.0";

/// A versão a partir da qual há novidades para mostrar. Chamar antes de abrir a janela: na primeira
/// instalação ainda não existe a pasta da tela, e aí não há o que contar.
pub fn desde(pasta: &Path) -> Option<String> {
    let vista = fs::read_to_string(pasta.join("versao")).ok().map(|v| v.trim().to_string()).filter(|v| numeros(v).is_some());
    let ja_usou = ["webview", "webview-teste"].iter().any(|p| pasta.join(p).exists());
    let vista = match vista {
        Some(v) => v,
        None if ja_usou => ANTES_DO_AVISO.into(),
        None => {
            marcar(pasta);
            return None;
        }
    };
    (numeros(&vista) < numeros(ATUAL)).then_some(vista)
}

pub fn marcar(pasta: &Path) {
    let _ = fs::write(pasta.join("versao"), ATUAL);
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn mostra_uma_vez_e_so_para_quem_atualizou() {
        let p = std::env::temp_dir().join(format!("afterclutch-novidades-{}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        // Primeira instalação: nada, nem depois que a janela já abriu uma vez.
        assert_eq!(desde(&p), None);
        fs::create_dir_all(p.join("webview")).unwrap();
        assert_eq!(desde(&p), None);
        // Quem já usava uma versão sem o aviso.
        fs::remove_file(p.join("versao")).unwrap();
        assert_eq!(desde(&p).as_deref(), Some(ANTES_DO_AVISO));
        // Enquanto não fechar o quadro, continua valendo; depois, não volta.
        assert_eq!(desde(&p).as_deref(), Some(ANTES_DO_AVISO));
        marcar(&p);
        assert_eq!(desde(&p), None);
        // Atualização seguinte, volta a uma versão anterior e arquivo estragado.
        for (guardado, esperado) in [("1.4.0\n", Some("1.4.0")), ("99.0.0", None), ("???", Some(ANTES_DO_AVISO))] {
            fs::write(p.join("versao"), guardado).unwrap();
            assert_eq!(desde(&p).as_deref(), esperado);
        }
        let _ = fs::remove_dir_all(&p);
    }

    /// Publicar sem escrever o que mudou deixaria o quadro vazio.
    #[test]
    fn a_versao_atual_tem_texto() {
        assert!(include_str!("../ui/index.html").contains(&format!("{{ v: '{ATUAL}',")), "falta a {ATUAL} em NOVIDADES");
    }
}
