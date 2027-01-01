//! O volume de cada som na live e na gravação, como no mixer do OBS, e o nível que a tela mostra. São duas
//! mesas separadas, e o clipe não muda com nenhuma. Cada canal tem o nome da faixa do clipe: "Jogo", "Discord"…

use crate::rt::Mutex;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};

/// Volume (1 = como no clipe) e se está mudo, por canal. Quem não está aqui sai sem mudança.
pub type Canais = BTreeMap<String, (f32, bool)>;

pub struct Mesa {
    canais: Mutex<Canais>,
    niveis: Mutex<BTreeMap<String, f32>>,
    olhou: AtomicI64,
}

pub static LIVE: Mesa = Mesa::nova();
pub static GRAVACAO: Mesa = Mesa::nova();

pub fn ler(v: &Value) -> Canais {
    let um = |c: &Value| (c["v"].as_f64().unwrap_or(1.0).clamp(0.0, 2.0) as f32, c["m"].as_bool().unwrap_or(false));
    v.as_object().into_iter().flatten().map(|(n, c)| (n.clone(), um(c))).collect()
}

impl Mesa {
    const fn nova() -> Self {
        Self { canais: Mutex::new(Canais::new()), niveis: Mutex::new(BTreeMap::new()), olhou: AtomicI64::new(i64::MIN / 2) }
    }

    pub fn definir(&self, c: Canais) {
        *self.canais.lock() = c;
    }

    /// Um canal só, enquanto o controle ainda está sendo arrastado.
    pub fn mudar(&self, nome: &str, v: &Value) {
        if let Some(c) = ler(&json!({nome: v})).remove(nome) {
            self.canais.lock().insert(nome.into(), c);
        }
    }

    pub fn ganho(&self, nome: &str) -> f32 {
        self.canais.lock().get(nome).map_or(1.0, |&(v, mudo)| if mudo { 0.0 } else { v })
    }

    /// Algum canal está fora do volume normal?
    pub fn mexida(&self) -> bool {
        self.canais.lock().values().any(|&(v, mudo)| mudo || v != 1.0)
    }

    /// Só se mede enquanto a tela pergunta.
    pub fn medindo(&self) -> bool {
        crate::clock::now() - self.olhou.load(Relaxed) < crate::clock::SECOND
    }

    /// O canal sem nome é a soma de tudo.
    pub fn medir(&self, nome: &str, bloco: &[f32]) {
        let pico = bloco.iter().fold(0f32, |m, s| m.max(s.abs()));
        let mut n = self.niveis.lock();
        match n.get_mut(nome) {
            Some(x) => *x = x.max(pico),
            None => drop(n.insert(nome.into(), pico)),
        }
    }

    /// O pico de cada canal desde a última pergunta.
    pub fn niveis(&self) -> Value {
        self.olhou.store(crate::clock::now(), Relaxed);
        std::mem::take(&mut *self.niveis.lock()).into_iter().map(|(n, p)| (n, json!(p))).collect::<serde_json::Map<_, _>>().into()
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn volumes_e_niveis() {
        let m = Mesa::nova();
        assert!(!m.mexida());
        m.definir(ler(&json!({"Jogo": {"v": 0.5}, "Discord": {"v": 1.5, "m": true}, "Alto": {"v": 99}})));
        assert_eq!((m.ganho("Jogo"), m.ganho("Discord"), m.ganho("Alto"), m.ganho("Outro")), (0.5, 0.0, 2.0, 1.0));
        m.mudar("Discord", &json!({"v": 1.5, "m": false}));
        assert_eq!((m.ganho("Discord"), m.ganho("Jogo")), (1.5, 0.5));
        assert!(m.mexida() && !m.medindo());
        m.niveis();
        assert!(m.medindo());
        m.medir("Jogo", &[0.1, -0.7]);
        m.medir("Jogo", &[0.2]);
        assert!((m.niveis()["Jogo"].as_f64().unwrap() - 0.7).abs() < 1e-6 && m.niveis()["Jogo"].is_null());
        m.definir(ler(&json!({"Jogo": {"v": 1, "m": false}})));
        assert!(!m.mexida());
    }
}
