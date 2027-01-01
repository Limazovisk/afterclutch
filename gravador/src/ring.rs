// De github.com/veyzyn/bufferless (licença MIT, ver LICENCA-bufferless.txt). Alterado para o AfterClutch.
//! Replay buffer of *encoded* packets. Saving a clip never re-encodes, it just
//! copies packets from the last keyframe before the requested start. The bytes
//! live in `deposito.rs`, on disk; only the index stays in memory.

use crate::prelude::*;

use alloc::collections::VecDeque;
use std::path::PathBuf;

use crate::clock::SECOND;
use crate::deposito::{Deposito, Guardado};

pub struct Packet {
    /// Presentation time on the shared clock, 100ns units.
    pub pts: i64,
    pub key: bool,
    pub data: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct VideoFormat {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Annex B SPS/PPS from the encoder's output type, if it reported one.
    pub seq_header: Vec<u8>,
}

pub struct Clip {
    pub format: VideoFormat,
    pub video: Vec<Guardado>,
    /// One list per audio track, in track order.
    pub audio: Vec<Vec<Guardado>>,
    pub audio_names: Vec<String>,
    pub camera: Option<(VideoFormat, Vec<Guardado>)>,
}

#[derive(Default)]
pub struct Ring {
    video: VecDeque<Guardado>,
    audio: Vec<VecDeque<Guardado>>,
    audio_names: Vec<String>,
    format: Option<VideoFormat>,
    /// Vazia para quem não grava a webcam.
    camera: VecDeque<Guardado>,
    camera_format: Option<VideoFormat>,
    /// How much history to keep, 100ns units.
    keep: i64,
    bytes: usize,
    /// Com o disco quase cheio, o máximo de bytes guardados. Zero: sem limite.
    teto: usize,
    deposito: Deposito,
    /// A fila do gravador: ele tira o que já copiou, e o que fica é só o que ainda não leu.
    de_passagem: bool,
}

/// Até onde o gravador já copiou: o último pacote de cada fila. A fila não sabe que ele existe.
#[derive(Default)]
pub struct Marca {
    filas: Vec<Option<Guardado>>,
    comeco: Option<i64>,
}

/// O que entrou desde a última vez: imagem, sons e câmera, nessa ordem.
pub struct Novos {
    pub formato: Option<VideoFormat>,
    pub camera: Option<VideoFormat>,
    pub nomes: Vec<String>,
    pub filas: Vec<Vec<Guardado>>,
}

impl Ring {
    pub fn new(seconds: u32) -> Self {
        // A couple of seconds of slack so we can always start on a keyframe.
        Self { keep: (seconds as i64 + 3) * SECOND, ..Default::default() }
    }

    /// Igual, com os dados em arquivos temporários nessa pasta.
    pub fn no_disco(seconds: u32, pasta: PathBuf) -> Self {
        Self { deposito: Deposito::em(pasta), ..Self::new(seconds) }
    }

    /// A fila do gravador, na memória. O tempo é só a folga para um disco que demora.
    pub fn de_passagem(seconds: u32) -> Self {
        Self { de_passagem: true, ..Self::new(seconds) }
    }

    pub fn set_keep(&mut self, seconds: u32) {
        self.keep = (seconds as i64 + 3) * SECOND;
        self.trim();
    }

    /// Não deixa o trecho guardado passar desse tamanho, mesmo que caiba menos tempo. Zero tira o limite.
    pub fn set_teto(&mut self, bytes: usize) {
        self.teto = bytes;
        self.trim();
    }

    pub fn teto(&self) -> usize {
        self.teto
    }

    /// Called when a capture session (re)starts. Packets from an encoder with a
    /// different format can't share a file, so the buffer is dropped in that case.
    pub fn set_format(&mut self, format: VideoFormat) {
        if self.format.as_ref() != Some(&format) {
            self.clear();
        }
        self.format = Some(format);
    }

    /// Name each audio track. Called when the pipeline starts.
    pub fn set_audio_tracks(&mut self, names: Vec<String>) {
        if names != self.audio_names {
            self.clear();
            self.audio = names.iter().map(|_| VecDeque::new()).collect();
            self.audio_names = names;
        }
    }

    pub fn audio_names(&self) -> Vec<String> {
        self.audio_names.clone()
    }

    pub fn update_seq_header(&mut self, seq: Vec<u8>) {
        if let Some(f) = self.format.as_mut() {
            f.seq_header = seq;
        }
    }

    /// A câmera abriu. Em outro formato, a imagem anterior dela não serve mais; o jogo continua guardado.
    pub fn set_camera(&mut self, format: VideoFormat) {
        if self.camera_format.as_ref() != Some(&format) {
            self.bytes -= self.camera.drain(..).map(|p| p.tamanho as usize).sum::<usize>();
        }
        self.camera_format = Some(format);
    }

    pub fn update_camera_header(&mut self, seq: Vec<u8>) {
        if let Some(f) = self.camera_format.as_mut() {
            f.seq_header = seq;
        }
    }

    pub fn push_camera(&mut self, p: Packet) {
        // Antes da imagem do jogo, não há clipe para acompanhar.
        if self.video.is_empty() {
            return;
        }
        self.bytes += p.data.len();
        self.camera.push_back(self.deposito.guardar(p.pts, p.key, &p.data, crate::mux::avcc_size(&p.data)));
    }

    pub fn push_video(&mut self, p: Packet) {
        self.bytes += p.data.len();
        self.video.push_back(self.deposito.guardar(p.pts, p.key, &p.data, crate::mux::avcc_size(&p.data)));
        self.trim();
    }

    pub fn push_audio(&mut self, track: usize, p: Packet) {
        let Some(queue) = self.audio.get_mut(track) else { return };
        self.bytes += p.data.len();
        queue.push_back(self.deposito.guardar(p.pts, p.key, &p.data, p.data.len() as u32));
        self.trim();
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// How many seconds of video are buffered right now.
    pub fn seconds(&self) -> u32 {
        match (self.video.front(), self.video.back()) {
            (Some(first), Some(last)) => ((last.pts - first.pts) / SECOND) as u32,
            _ => 0,
        }
    }

    pub fn clear(&mut self) {
        self.video.clear();
        for a in &mut self.audio {
            a.clear();
        }
        self.camera.clear();
        self.bytes = 0;
        self.deposito.soltar();
    }

    fn trim(&mut self) {
        let newest = self
            .video
            .back()
            .map(|p| p.pts)
            .into_iter()
            .chain(self.audio.iter().filter_map(|a| a.back().map(|p| p.pts)))
            .max()
            .unwrap_or(0);
        let cutoff = newest - self.keep;
        // The buffer must always start on a keyframe.
        while !self.de_passagem && self.video.front().is_some_and(|p| !p.key) {
            self.pop_video(1);
        }
        // Drop whole GOPs while the next keyframe is still older than the cutoff.
        while let Some(next_key) = self.video.iter().skip(1).position(|p| p.key).map(|i| i + 1) {
            let cheio = self.teto > 0 && self.bytes > self.teto;
            if self.video[next_key].pts > cutoff && !cheio {
                break;
            }
            self.pop_video(next_key);
        }
        // Na fila do gravador, o som chega depois da imagem que já foi copiada.
        let audio_cutoff = self.video.front().filter(|_| !self.de_passagem).map_or(cutoff, |p| p.pts);
        for queue in self.audio.iter_mut().chain([&mut self.camera]) {
            while queue.front().is_some_and(|p| p.pts < audio_cutoff) {
                let p = queue.pop_front().unwrap();
                self.bytes -= p.tamanho as usize;
            }
        }
    }

    fn pop_video(&mut self, n: usize) {
        for p in self.video.drain(..n) {
            self.bytes -= p.tamanho as usize;
        }
    }

    /// Solta o que o gravador já copiou. O último de cada fila fica: é por ele que se acha o próximo.
    pub fn soltar(&mut self, marca: &Marca) {
        let filas = [&mut self.video].into_iter().chain(&mut self.audio).chain([&mut self.camera]);
        for (f, m) in filas.zip(&marca.filas) {
            let Some(ate) = m.as_ref().and_then(|m| f.iter().rposition(|p| m.mesmo(p))) else { continue };
            self.bytes -= f.drain(..ate).map(|p| p.tamanho as usize).sum::<usize>();
        }
    }

    /// Na primeira vez, começa no primeiro quadro inteiro.
    pub fn desde(&self, marca: &mut Marca) -> Novos {
        if marca.comeco.is_none() {
            marca.comeco = self.video.iter().find(|p| p.key).map(|p| p.pts);
        }
        let filas: Vec<_> = [&self.video].into_iter().chain(&self.audio).chain([&self.camera]).collect();
        marca.filas.resize(filas.len(), None);
        let t0 = marca.comeco.unwrap_or(i64::MAX);
        let novas = filas.iter().zip(&mut marca.filas).enumerate().map(|(i, (f, m))| {
            let quantos = f.iter().rev().take_while(|p| p.pts >= t0 && !m.as_ref().is_some_and(|m| m.mesmo(p))).count();
            let mut v: Vec<_> = f.iter().skip(f.len() - quantos).cloned().collect();
            // A câmera também precisa começar em um quadro inteiro.
            if i + 1 == filas.len() && m.is_none() {
                v.drain(..v.iter().position(|p| p.key).unwrap_or(v.len()));
            }
            if let Some(u) = v.last() {
                *m = Some(u.clone());
            }
            v
        });
        Novos { filas: novas.collect(), formato: self.format.clone(), camera: self.camera_format.clone(), nomes: self.audio_names.clone() }
    }

    /// Grab the last `seconds` of footage, starting at the closest keyframe at
    /// or before the requested start.
    pub fn snapshot(&self, seconds: u32) -> Option<Clip> {
        let format = self.format.clone()?;
        let newest = self.video.back()?.pts;
        let start = newest - seconds as i64 * SECOND;
        let first = self
            .video
            .iter()
            .rposition(|p| p.key && p.pts <= start)
            .or_else(|| self.video.iter().position(|p| p.key))?;
        let video: Vec<_> = self.video.iter().skip(first).cloned().collect();
        let t0 = video[0].pts;
        let audio = self
            .audio
            .iter()
            .map(|a| a.iter().filter(|p| p.pts >= t0 && p.pts <= newest).cloned().collect())
            .collect();
        // A câmera começa no primeiro quadro inteiro dela, até meio segundo depois do jogo.
        let camera: Vec<_> = self.camera.iter().filter(|p| p.pts <= newest).skip_while(|p| p.pts < t0 || !p.key).cloned().collect();
        let camera = self.camera_format.clone().filter(|_| !camera.is_empty()).map(|f| (f, camera));
        Some(Clip { format, video, audio, audio_names: self.audio_names.clone(), camera })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Push `secs` seconds of 10 fps video with a keyframe every second.
    fn fill(ring: &mut Ring, from: i64, secs: i64) {
        for i in from * 10..(from + secs) * 10 {
            ring.push_video(Packet { pts: i * SECOND / 10, key: i % 10 == 0, data: vec![0; 100] });
            ring.push_audio(0, Packet { pts: i * SECOND / 10, key: true, data: vec![0; 10] });
        }
    }

    fn ring(seconds: u32) -> Ring {
        let mut ring = Ring::new(seconds);
        ring.set_audio_tracks(vec!["Audio".into()]);
        ring
    }

    #[test]
    fn counts_buffered_seconds() {
        let mut ring = ring(60);
        assert_eq!(ring.seconds(), 0);
        fill(&mut ring, 0, 12);
        assert_eq!(ring.seconds(), 11); // first to last frame
    }

    #[test]
    fn stops_growing_once_full() {
        let mut ring = ring(10);
        fill(&mut ring, 0, 40);
        // Keeps the replay length plus a little slack for keyframes, no more.
        let secs = ring.seconds();
        assert!((10..=14).contains(&secs), "buffered {secs}s");
    }

    #[test]
    fn camera_acompanha_o_jogo() {
        let f = VideoFormat { width: 2, height: 2, fps: 10, seq_header: vec![] };
        let mut ring = ring(5);
        ring.set_format(f.clone());
        let cam = |i: i64| Packet { pts: i * SECOND / 10 + 1, key: i % 5 == 3, data: vec![1; 50] };
        ring.set_camera(f.clone());
        ring.push_camera(cam(0));
        assert_eq!(ring.bytes(), 0);
        for i in 0..200 {
            ring.push_video(Packet { pts: i * SECOND / 10, key: i % 10 == 0, data: vec![0; 100] });
            ring.push_camera(cam(i));
        }
        let clip = ring.snapshot(3).unwrap();
        let (_, c) = clip.camera.unwrap();
        assert!(c[0].key && c[0].pts - clip.video[0].pts == 3 * SECOND / 10 + 1 && ring.camera.len() <= ring.video.len());
        let antes = ring.bytes();
        ring.set_camera(VideoFormat { fps: 30, ..f });
        assert!(ring.camera.is_empty() && ring.bytes() < antes && ring.seconds() >= 5);
        assert!(ring.snapshot(3).unwrap().camera.is_none());
    }

    #[test]
    fn a_fila_de_passagem_solta_o_que_ja_foi_copiado() {
        let mut ring = Ring::de_passagem(20);
        ring.set_audio_tracks(vec!["Audio".into()]);
        ring.set_format(VideoFormat { width: 2, height: 2, fps: 10, seq_header: vec![] });
        let (mut marca, mut total) = (Marca::default(), [0, 0]);
        for s in 0..60 {
            fill(&mut ring, s, 1);
            let n = ring.desde(&mut marca);
            ring.soltar(&marca);
            (total[0], total[1]) = (total[0] + n.filas[0].len(), total[1] + n.filas[1].len());
            // Só o último de cada fila fica, para achar o próximo.
            assert_eq!((ring.video.len(), ring.audio[0].len(), ring.bytes()), (1, 1, 110));
        }
        assert_eq!(total, [600, 600]);
        // Com o disco parado, ela não cresce para sempre.
        fill(&mut ring, 60, 60);
        assert!(ring.seconds() <= 25);
    }

    #[test]
    fn o_gravador_recebe_cada_pacote_uma_vez() {
        let mut ring = ring(5);
        ring.set_format(VideoFormat { width: 2, height: 2, fps: 10, seq_header: vec![] });
        fill(&mut ring, 0, 1);
        let mut marca = Marca::default();
        let mut tudo = ring.desde(&mut marca).filas;
        assert!(tudo[0].len() == 10 && tudo[0][0].key && tudo[1].len() == 10 && tudo[2].is_empty());
        assert!(ring.desde(&mut marca).filas.iter().all(|f| f.is_empty()));
        for s in 1..40 {
            fill(&mut ring, s, 1);
            for (t, n) in tudo.iter_mut().zip(ring.desde(&mut marca).filas) {
                t.extend(n);
            }
        }
        for f in &tudo[..2] {
            assert!(f.len() == 400 && f.windows(2).all(|p| p[1].pts - p[0].pts == SECOND / 10));
        }
        // Esvaziada e cheia de novo: continua do que entrou depois.
        ring.clear();
        fill(&mut ring, 50, 1);
        assert_eq!(ring.desde(&mut marca).filas[0].len(), 10);
    }

    #[test]
    fn respeita_o_teto_e_volta_a_crescer() {
        let mut ring = ring(60);
        fill(&mut ring, 0, 20);
        assert!(ring.seconds() == 19 && ring.bytes() > 20_000);
        ring.set_teto(11_000);
        fill(&mut ring, 20, 20);
        assert!((8..=11).contains(&ring.seconds()) && ring.bytes() <= 12_100, "{} s, {}", ring.seconds(), ring.bytes());
        ring.set_teto(0);
        fill(&mut ring, 40, 20);
        assert!(ring.seconds() >= 28);
    }

    #[test]
    fn snapshot_starts_at_a_keyframe_and_survives_trimming() {
        let mut ring = ring(5);
        ring.set_format(VideoFormat { width: 2, height: 2, fps: 10, seq_header: vec![] });
        fill(&mut ring, 0, 8);
        let clip = ring.snapshot(3).unwrap();
        assert!(clip.video[0].key);
        let n = clip.video.len();
        assert!((31..=41).contains(&n), "{n}");
        fill(&mut ring, 8, 60);
        ring.clear();
        assert!(clip.video.iter().all(|p| p.ler().unwrap() == vec![0; 100]));
    }
}
