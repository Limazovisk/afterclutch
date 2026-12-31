//! O volume de cada som na live, como no mixer do OBS, e o nível que a tela mostra. O clipe não muda.
//! Cada canal tem o nome da faixa do clipe: "Jogo", "Discord", "Microfone"…

use crate::rt::Mutex;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

/// Volume (1 = como no clipe) e se está mudo, por canal. Quem não está aqui sai sem mudança.
pub type Canais = BTreeMap<String, (f32, bool)>;

static CANAIS: Mutex<Canais> = Mutex::new(Canais::new());
static NIVEIS: Mutex<BTreeMap<String, f32>> = Mutex::new(BTreeMap::new());
static OLHOU: AtomicI64 = AtomicI64::new(i64::MIN / 2);

pub fn ler(v: &Value) -> Canais {
    let um = |c: &Value| (c["v"].as_f64().unwrap_or(1.0).clamp(0.0, 2.0) as f32, c["m"].as_bool().unwrap_or(false));
    v.as_object().into_iter().flatten().map(|(n, c)| (n.clone(), um(c))).collect()
}

pub fn definir(c: Canais) {
    *CANAIS.lock() = c;
}

/// Um canal só, enquanto o controle ainda está sendo arrastado.
pub fn mudar(nome: &str, v: &Value) {
    if let Some(c) = ler(&json!({nome: v})).remove(nome) {
        CANAIS.lock().insert(nome.into(), c);
    }
}

pub fn ganho(nome: &str) -> f32 {
    CANAIS.lock().get(nome).map_or(1.0, |&(v, mudo)| if mudo { 0.0 } else { v })
}

/// Só se mede enquanto a tela pergunta.
pub fn medindo() -> bool {
    crate::clock::now() - OLHOU.load(Relaxed) < crate::clock::SECOND
}

/// O canal sem nome é a soma de tudo.
pub fn medir(nome: &str, bloco: &[f32]) {
    let pico = bloco.iter().fold(0f32, |m, s| m.max(s.abs()));
    let mut n = NIVEIS.lock();
    match n.get_mut(nome) {
        Some(x) => *x = x.max(pico),
        None => drop(n.insert(nome.into(), pico)),
    }
}

/// O pico de cada canal desde a última pergunta.
pub fn niveis() -> Value {
    OLHOU.store(crate::clock::now(), Relaxed);
    std::mem::take(&mut *NIVEIS.lock()).into_iter().map(|(n, p)| (n, json!(p))).collect::<serde_json::Map<_, _>>().into()
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn volumes_e_niveis() {
        definir(ler(&json!({"Jogo": {"v": 0.5}, "Discord": {"v": 1.5, "m": true}, "Alto": {"v": 99}})));
        assert_eq!((ganho("Jogo"), ganho("Discord"), ganho("Alto"), ganho("Outro")), (0.5, 0.0, 2.0, 1.0));
        mudar("Discord", &json!({"v": 1.5, "m": false}));
        assert_eq!((ganho("Discord"), ganho("Jogo")), (1.5, 0.5));
        assert!(!medindo());
        niveis();
        assert!(medindo());
        medir("Jogo", &[0.1, -0.7]);
        medir("Jogo", &[0.2]);
        assert!((niveis()["Jogo"].as_f64().unwrap() - 0.7).abs() < 1e-6 && niveis()["Jogo"].is_null());
        definir(Canais::new());
    }
}
