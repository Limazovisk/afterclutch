//! Botões do mouse como atalho. O Windows só avisa de teclas, então estes são consultados 64 vezes por segundo, e apenas
//! enquanto houver um escolhido. Nada é interceptado: o botão continua funcionando no jogo e nos outros programas.

use std::cell::RefCell;
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

/// Um atalho: quem é, modificadores (Alt 1, Ctrl 2, Shift 4) e botão.
struct Atalho {
    id: i32,
    mods: u32,
    botao: u32,
    baixo: bool,
}

thread_local!(static ATALHOS: RefCell<Vec<Atalho>> = const { RefCell::new(Vec::new()) });

/// Meio (4) e laterais (5 e 6). O direito é a mira em quase todo jogo: só serve para segurar e falar.
pub fn serve(tecla: u32) -> bool {
    matches!(tecla, 4..=6)
}

/// Apertado agora, ou apertado e solto desde a última consulta.
fn apertado(v: u32) -> bool {
    unsafe { GetAsyncKeyState(v as i32) != 0 }
}

/// Troca o atalho `id`. Devolve se ainda há algum para consultar.
pub fn trocar(id: i32, novo: Option<(u32, u32)>) -> bool {
    ATALHOS.with_borrow_mut(|v| {
        v.retain(|a| a.id != id);
        if let Some((mods, botao)) = novo {
            // Começa como apertado: o clique que escolheu o botão não conta.
            apertado(botao);
            v.push(Atalho { id, mods, botao, baixo: true });
        }
        !v.is_empty()
    })
}

/// Os atalhos apertados desde a última consulta.
pub fn olhar() -> Vec<i32> {
    ATALHOS.with_borrow_mut(|v| quais(v, apertado, |t| unsafe { GetAsyncKeyState(t as i32) < 0 }))
}

/// Com o mesmo botão em dois atalhos, vale o que pede mais teclas junto: Ctrl + botão não dispara também o botão sozinho.
/// Teclas a mais não atrapalham: quem corre segurando Shift também consegue clipar.
fn quais(v: &mut [Atalho], botao: impl Fn(u32) -> bool, tecla: impl Fn(u32) -> bool) -> Vec<i32> {
    let mods = [(1, 0x12), (2, 0x11), (4, 0x10)].iter().filter(|&&(_, t)| tecla(t)).fold(0, |m, &(b, _)| m | b);
    let mut saida = vec![];
    for b in 4..=6 {
        if !v.iter().any(|a| a.botao == b) {
            continue;
        }
        let agora = botao(b);
        let novo = |a: &&Atalho| a.botao == b && !a.baixo && a.mods & !mods == 0;
        if agora {
            saida.extend(v.iter().filter(novo).max_by_key(|a| a.mods.count_ones()).map(|a| a.id));
        }
        v.iter_mut().filter(|a| a.botao == b).for_each(|a| a.baixo = agora);
    }
    saida
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn um_disparo_por_aperto() {
        let a = |id, mods, botao| Atalho { id, mods, botao, baixo: true };
        let mut v = vec![a(1, 0, 5), a(3, 2, 5), a(2, 0, 4)];
        let mut ver = |botoes: &[u32], teclas: &[u32]| quais(&mut v, |b| botoes.contains(&b), |t| teclas.contains(&t));
        assert!(ver(&[5], &[]).is_empty(), "o clique que escolheu o botão não conta");
        assert!(ver(&[], &[]).is_empty());
        assert_eq!(ver(&[5], &[]), [1]);
        assert!(ver(&[5], &[]).is_empty(), "segurar não repete");
        ver(&[], &[]);
        assert_eq!(ver(&[5], &[0x11]), [3], "Ctrl + botão ganha do botão sozinho");
        ver(&[], &[]);
        assert_eq!(ver(&[5, 4], &[0x10]), [2, 1], "Shift a mais não atrapalha");
        assert!(serve(4) && serve(6) && !serve(2) && !serve(1) && !serve(0x79));
    }
}
