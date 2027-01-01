//! Microfone por tecla: a voz só entra no clipe enquanto a tecla ou o botão do mouse está apertado.
//! Consulta apenas a tecla escolhida, nenhuma outra.

use std::collections::VecDeque;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

const TAXA: i64 = crate::mux::AUDIO_RATE as i64;
/// Abre um pouco antes do aperto e fecha um pouco depois, para não comer a primeira e a última sílaba.
const ANTES: i64 = TAXA / 20;
const DEPOIS: i64 = TAXA / 5;

pub struct Portao {
    tecla: (u32, u32),
    /// Apertos em amostras (início, fim). Fim no máximo: ainda apertada.
    apertos: VecDeque<(i64, i64)>,
}

impl Portao {
    pub fn novo(tecla: (u32, u32)) -> Self {
        Self { tecla, apertos: VecDeque::new() }
    }

    pub fn olhar(&mut self, agora: i64) {
        let baixa = |v: u32| unsafe { GetAsyncKeyState(v as i32) as u16 & 0x8000 != 0 };
        let (tecla, mods) = self.tecla;
        // Alt 1, Ctrl 2, Shift 4.
        let sim = baixa(tecla) && [(1, 0x12), (2, 0x11), (4, 0x10)].iter().all(|&(m, v)| mods & m == 0 || baixa(v));
        self.anotar(sim, agora);
    }

    fn anotar(&mut self, apertada: bool, agora: i64) {
        match self.apertos.back_mut() {
            Some(a) if a.1 == i64::MAX => {
                if !apertada {
                    a.1 = agora;
                }
            }
            _ if apertada => self.apertos.push_back((agora, i64::MAX)),
            _ => {}
        }
    }

    /// Silencia o que foi captado fora dos apertos, com uma rampa de 8 ms para não estalar. Cada microfone guarda o `nivel` dele.
    pub fn aplicar(&mut self, pos: i64, bloco: &mut [f32], canais: usize, nivel: &mut f32) {
        while self.apertos.front().is_some_and(|a| a.1.saturating_add(DEPOIS) < pos) {
            self.apertos.pop_front();
        }
        let passo = 1.0 / (TAXA as f32 * 0.008);
        for (i, quadro) in bloco.chunks_exact_mut(canais).enumerate() {
            let t = pos + i as i64;
            let aberto = self.apertos.iter().any(|a| t >= a.0 - ANTES && t < a.1.saturating_add(DEPOIS));
            *nivel = (*nivel + if aberto { passo } else { -passo }).clamp(0.0, 1.0);
            for s in quadro {
                *s *= *nivel;
            }
        }
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn so_passa_enquanto_aperta() {
        let mut p = Portao::novo((1, 0));
        let s = TAXA;
        for (apertada, t) in [(false, 0), (true, s), (true, s + 10), (false, 2 * s), (false, 3 * s), (true, 4 * s)] {
            p.anotar(apertada, t);
        }
        let mut b = vec![1.0f32; (5 * s) as usize * 2];
        p.aplicar(0, &mut b, 2, &mut 0.0);
        let em = |t: f64| b[(t * s as f64) as usize * 2];
        assert_eq!((em(0.5), em(0.94), em(1.0), em(1.9), em(2.19)), (0.0, 0.0, 1.0, 1.0, 1.0));
        assert_eq!((em(2.25), em(3.9), em(4.0), em(4.9)), (0.0, 0.0, 1.0, 1.0));
        assert!(b.chunks(2).zip(b.chunks(2).skip(1)).all(|(x, y)| (x[0] - y[0]).abs() < 0.01));
    }
}
