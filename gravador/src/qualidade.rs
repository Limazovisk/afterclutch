//! Escolhe resolução, quadros por segundo e taxa de bits conforme a tela e a placa de vídeo do PC.

/// O que importa do PC para gravar: a placa que cuida da tela gravada.
#[derive(Clone, Default, Debug)]
pub struct Pc {
    pub placa: String,
    pub memoria_mb: u32,
    pub largura: u32,
    pub altura: u32,
    /// A placa comprime vídeo sozinha, sem pesar no processador.
    pub codificador: bool,
}

/// Mbps que deixam o jogo nítido sem inchar o arquivo.
pub fn taxa(altura: u32, fps: u32) -> u32 {
    let (a30, a60) = match altura {
        0..=720 => (5, 8),
        721..=1200 => (8, 12),
        1201..=1600 => (14, 20),
        _ => (25, 40),
    };
    if fps > 30 { a60 } else { a30 }
}

impl Pc {
    /// Altura e quadros recomendados. Acima de 1440p o clipe fica pesado para mandar aos amigos.
    pub fn recomendado(&self) -> (u32, u32) {
        let (teto, fps) = match (self.codificador, self.memoria_mb) {
            (false, _) => (720, 30),
            (_, 0..1500) => (1080, 30), // vídeo integrado, que divide a memória com o jogo
            (_, 1500..6000) => (1080, 60),
            _ => (1440, 60),
        };
        (if self.altura == 0 { teto.min(1080) } else { self.altura.min(teto) }, fps)
    }

    /// Junta as escolhas com o recomendado (0 = recomendado). Devolve altura, fps e Mbps.
    pub fn resolver(&self, altura: u32, fps: u32, mbps: u32) -> (u32, u32, u32) {
        let (ra, rf) = self.recomendado();
        let altura = match altura {
            0 => ra,
            a if self.altura > 0 => a.min(self.altura),
            a => a,
        };
        let fps = if fps == 0 { rf } else { fps };
        (altura, fps, if mbps == 0 { taxa(altura, fps) } else { mbps })
    }
}

#[cfg(test)]
mod testes {
    use super::*;

    #[test]
    fn recomenda_conforme_o_pc() {
        let pc = |altura, memoria_mb, codificador| Pc { altura, memoria_mb, codificador, ..Default::default() };
        assert_eq!(pc(1080, 8176, true).resolver(0, 0, 0), (1080, 60, 12));
        assert_eq!(pc(1440, 12000, true).resolver(0, 0, 0), (1440, 60, 20));
        assert_eq!(pc(2160, 16000, true).resolver(0, 0, 0), (1440, 60, 20));
        assert_eq!(pc(1440, 4096, true).resolver(0, 0, 0), (1080, 60, 12));
        assert_eq!(pc(1080, 128, true).resolver(0, 0, 0), (1080, 30, 8));
        assert_eq!(pc(1080, 8176, false).resolver(0, 0, 0), (720, 30, 5));
        // Escolhas do usuário: valem sempre, menos passar do tamanho da tela.
        assert_eq!(pc(1080, 8176, true).resolver(720, 30, 0), (720, 30, 5));
        assert_eq!(pc(1080, 8176, true).resolver(2160, 60, 30), (1080, 60, 30));
        assert_eq!(pc(2160, 8176, true).resolver(2160, 60, 0), (2160, 60, 40));
    }
}
