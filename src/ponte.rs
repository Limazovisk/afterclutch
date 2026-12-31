//! Liga a tela à gravação, que roda em outra linha deste mesmo programa.
//! Os ajustes ficam em `gravador.json`.

use serde_json::{json, Value};
use std::fs;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;

/// O que está salvo, ou nulo antes da primeira escolha.
pub fn ajustes(pasta: &Path) -> Value {
    fs::read(pasta.join("gravador.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or(Value::Null)
}

pub fn estado(pasta: &Path) -> Value {
    let ajustes = ajustes(pasta);
    let (clipes, _) = gravador::pastas::escolhidas(&ajustes);
    let ligado = gravador::ligado();
    json!({
        "tipo": "gravador", "aberto": ligado, "ajustes": ajustes,
        "pasta": clipes, "livre": gravador::pastas::livre(&clipes),
        "estado": if ligado { gravador::estado() } else { Value::Null },
    })
}

/// Microfones, programas com som agora e o que este PC aguenta.
pub fn listar() -> Value {
    let v = std::env::current_exe()
        .and_then(|p| Command::new(p).arg("--listar").creation_flags(0x0800_0000).output())
        .ok()
        .and_then(|s| serde_json::from_slice::<Value>(&s.stdout).ok())
        .unwrap_or(json!({}));
    json!({"tipo": "gravador_lista", "microfones": v["microfones"], "programas": v["programas"], "pc": v["pc"]})
}

pub fn salvar(pasta: &Path, ajustes: &Value) -> Result<(), String> {
    // Troca de uma vez só: a gravação nunca lê um arquivo pela metade.
    let novo = pasta.join("gravador.novo");
    fs::create_dir_all(pasta)
        .and_then(|_| fs::write(&novo, ajustes.to_string()))
        .and_then(|_| fs::rename(&novo, pasta.join("gravador.json")))
        .map_err(|e| format!("Não consegui salvar os ajustes: {e}"))?;
    gravador::reler();
    Ok(())
}
