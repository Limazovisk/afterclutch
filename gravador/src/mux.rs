// De github.com/veyzyn/bufferless (licença MIT, ver LICENCA-bufferless.txt). Alterado para o AfterClutch.
//! Minimal MP4 writer for H.264 + AAC-LC. Clips are written with the moov box
//! before mdat ("faststart") so they start playing immediately when uploaded
//! somewhere.
//!
//! With several audio tracks, the first is the full mix and the only one marked
//! enabled; the rest share its alternate group, so players pick one (the mix)
//! while video editors import them all.

use crate::prelude::*;

use crate::rt::fs::{BufWriter, File};
use crate::rt::{self, error};

use crate::clock::SECOND;
use crate::deposito::Guardado;
use crate::ring::{Clip, VideoFormat};

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
/// A mistura precisa da maior taxa: o player do Windows ignora qual faixa está ligada e toca a de maior taxa
/// (no empate, a última, que pode ser só um Discord em silêncio).
const TAXA_DA_MISTURA: u32 = 192_000;
const TAXA_DAS_OUTRAS: u32 = 160_000;

/// O idioma do Windows, em três letras ("por"). O Windows Media Player antigo não olha a taxa: toca a faixa no idioma
/// da pessoa e, sem nenhuma, a última. Por isso só a mistura leva o idioma.
pub fn idioma() -> String {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLocaleInfoEx(nome: *const u16, tipo: u32, saida: *mut u16, tamanho: i32) -> i32;
    }
    const LOCALE_SISO639LANGNAME2: u32 = 0x67;
    let mut b = [0u16; 9];
    let n = unsafe { GetLocaleInfoEx(std::ptr::null(), LOCALE_SISO639LANGNAME2, b.as_mut_ptr(), b.len() as i32) };
    let t = String::from_utf16_lossy(&b[..(n - 1).clamp(0, 8) as usize]);
    if t.len() == 3 && t.bytes().all(|c| c.is_ascii_lowercase()) { t } else { "und".into() }
}

/// A taxa de cada faixa de som. A primeira é a mistura.
pub fn taxa_do_som(faixa: usize) -> u32 {
    if faixa == 0 { TAXA_DA_MISTURA } else { TAXA_DAS_OUTRAS }
}
const AAC_FRAME: u32 = 1024;

const MOVIE_TIMESCALE: u32 = 1000;
const VIDEO_TIMESCALE: u32 = 90_000;
const VIDEO_TRACK: u32 = 1;

// ---------------------------------------------------------------------------
// Annex B helpers

/// Iterate NAL units in an Annex B byte stream (start codes stripped).
fn nal_units(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            starts.push(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    let ends: Vec<usize> = starts.iter().skip(1).map(|&s| s - 3).chain([data.len()]).collect();
    starts.into_iter().zip(ends).map(move |(s, e)| {
        // A 4-byte start code leaves a zero at the end of the previous NAL.
        let mut e = e;
        while e > s && data[e - 1] == 0 {
            e -= 1;
        }
        &data[s..e]
    })
}

fn nal_type(nal: &[u8]) -> u8 {
    nal.first().map_or(0, |b| b & 0x1f)
}

/// NALs that belong in the sample data (parameter sets live in avcC, and
/// access unit delimiters are pointless in MP4).
fn keep_nal(nal: &[u8]) -> bool {
    !nal.is_empty() && !matches!(nal_type(nal), 7 | 8 | 9)
}

/// Um vídeo com este cabeçalho abre com o outro? O fim do SPS só descreve cor, proporção e tempo, e não conta: no arquivo
/// vale o de quem começou.
pub fn mesmo_cabecalho(a: &[u8], b: &[u8]) -> bool {
    let partes = |d: &[u8]| {
        let n = |tipo| nal_units(d).find(|n| nal_type(n) == tipo);
        Some((ate_a_descricao(n(7)?)?, n(8)?.to_vec()))
    };
    partes(a).is_some_and(|p| partes(b) == Some(p))
}

/// Os bits do SPS antes da descrição.
fn ate_a_descricao(sps: &[u8]) -> Option<Vec<bool>> {
    let mut bits = Vec::with_capacity(sps.len() * 8);
    for (i, b) in sps.iter().enumerate() {
        // O 3 depois de dois zeros só separa; não é dado.
        if !(*b == 3 && i >= 2 && sps[i - 2..i] == [0, 0]) {
            bits.extend((0..8).rev().map(|n| b >> n & 1 == 1));
        }
    }
    let mut p = 32;
    let pular = |p: &mut usize, n: usize| {
        *p += n;
        (*p <= bits.len()).then_some(())
    };
    let numero = |p: &mut usize| {
        let zeros = bits.get(*p..)?.iter().position(|b| *b).filter(|z| *z < 32)?;
        let v = bits.get(*p + zeros..*p + 2 * zeros + 1)?.iter().fold(0u64, |v, b| v << 1 | *b as u64) - 1;
        *p += 2 * zeros + 1;
        Some(v)
    };
    numero(&mut p)?;
    // Só o perfil que pedimos, com as cores do vídeo comum e sem tabelas próprias.
    if sps.get(1) != Some(&100) || numero(&mut p)? != 1 {
        return None;
    }
    (numero(&mut p)?, numero(&mut p)?);
    if bits.get(p..p + 2)?.iter().any(|b| *b) {
        return None;
    }
    p += 2;
    numero(&mut p)?;
    match numero(&mut p)? {
        0 => drop(numero(&mut p)?),
        2 => {}
        _ => return None,
    }
    numero(&mut p)?;
    pular(&mut p, 1)?;
    (numero(&mut p)?, numero(&mut p)?);
    if !*bits.get(p)? {
        p += 1;
    }
    pular(&mut p, 2)?;
    if *bits.get(p)? {
        p += 1;
        for _ in 0..4 {
            numero(&mut p)?;
        }
    } else {
        p += 1;
    }
    bits.truncate(p);
    Some(bits)
}

pub fn avcc_size(annexb: &[u8]) -> u32 {
    nal_units(annexb).filter(|n| keep_nal(n)).map(|n| 4 + n.len() as u32).sum()
}

/// O quadro como o MP4 e o FLV pedem: cada parte com o tamanho na frente.
pub fn avcc(annexb: &[u8]) -> Vec<u8> {
    let mut r = Vec::with_capacity(annexb.len() + 16);
    for nal in nal_units(annexb).filter(|n| keep_nal(n)) {
        r.extend_from_slice(&(nal.len() as u32).to_be_bytes());
        r.extend_from_slice(nal);
    }
    r
}

fn write_avcc(annexb: &[u8], w: &mut BufWriter) -> rt::Result<()> {
    for nal in nal_units(annexb).filter(|n| keep_nal(n)) {
        w.write_all(&(nal.len() as u32).to_be_bytes())?;
        w.write_all(nal)?;
    }
    Ok(())
}

/// SPS and PPS from the first of `sources` that has both.
pub fn find_param_sets<'a>(sources: impl IntoIterator<Item = &'a [u8]>) -> Option<(Vec<u8>, Vec<u8>)> {
    for data in sources {
        let mut sps = None;
        let mut pps = None;
        for nal in nal_units(data) {
            match nal_type(nal) {
                7 if sps.is_none() => sps = Some(nal.to_vec()),
                8 if pps.is_none() => pps = Some(nal.to_vec()),
                _ => {}
            }
        }
        if let (Some(s), Some(p)) = (sps, pps) {
            if s.len() >= 4 {
                return Some((s, p));
            }
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Box building

struct Mp4 {
    buf: Vec<u8>,
    stack: Vec<usize>,
}

impl Mp4 {
    fn new() -> Self {
        Self { buf: Vec::new(), stack: Vec::new() }
    }
    fn begin(&mut self, kind: &[u8; 4]) {
        self.stack.push(self.buf.len());
        self.u32(0);
        self.buf.extend_from_slice(kind);
    }
    fn begin_full(&mut self, kind: &[u8; 4], version: u8, flags: u32) {
        self.begin(kind);
        self.u32((version as u32) << 24 | flags);
    }
    fn end(&mut self) {
        let start = self.stack.pop().unwrap();
        let size = (self.buf.len() - start) as u32;
        self.buf[start..start + 4].copy_from_slice(&size.to_be_bytes());
    }
    fn u8(&mut self, v: u8) {
        self.buf.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_be_bytes());
    }
    fn bytes(&mut self, b: &[u8]) {
        self.buf.extend_from_slice(b);
    }
    fn zeros(&mut self, n: usize) {
        self.buf.resize(self.buf.len() + n, 0);
    }
    fn matrix(&mut self) {
        for v in [0x0001_0000u32, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000] {
            self.u32(v);
        }
    }
}

fn ftyp() -> Vec<u8> {
    let mut m = Mp4::new();
    m.begin(b"ftyp");
    m.bytes(b"isom");
    m.u32(0x200);
    m.bytes(b"isomiso2avc1mp41");
    m.end();
    m.buf
}

struct Track {
    id: u32,
    audio: bool,
    timescale: u32,
    sizes: Vec<u32>,
    offsets: Vec<u64>,
    /// Run-length encoded (count, delta) sample durations.
    stts: Vec<(u32, u32)>,
    /// Run-length encoded (count, offset) composition offsets; empty when
    /// frames are never reordered.
    ctts: Vec<(u32, i32)>,
    /// 1-based sample numbers of sync samples (video only).
    sync: Vec<u32>,
    duration: u64,
    /// Quantas amostras há em cada posição, como (primeira posição, quantas). Vazio: uma por posição.
    blocos: Vec<(u32, u32)>,
    /// Onde a faixa começa, na escala dela. Só na gravação longa.
    primeiro: u64,
    /// Delay before the first sample, in movie timescale.
    start_offset: u64,
}

impl Track {
    fn new(id: u32, timescale: u32, audio: bool) -> Self {
        Self {
            id,
            audio,
            timescale,
            sizes: Vec::new(),
            offsets: Vec::new(),
            stts: Vec::new(),
            ctts: Vec::new(),
            sync: Vec::new(),
            duration: 0,
            blocos: Vec::new(),
            primeiro: 0,
            start_offset: 0,
        }
    }

    /// Video sample table from presentation times (shared clock), in decode
    /// order. Decode times are the sorted presentation times, which also covers
    /// encoders that emit B-frames (their reordering goes into ctts). Durations
    /// come from timestamp deltas so dropped frames keep the clip in sync with
    /// audio.
    fn video(id: u32, pts: &[i64], t0: i64, keys: &[bool], sizes: Vec<u32>, fps: u32) -> Self {
        let mut t = Self::new(id, VIDEO_TIMESCALE, false);
        let pts: Vec<i64> = pts.iter().map(|&p| to_scale(p - t0, VIDEO_TIMESCALE) as i64).collect();
        let mut dts = pts.clone();
        dts.sort_unstable();
        let nominal = VIDEO_TIMESCALE / fps.max(1);
        for (i, &key) in keys.iter().enumerate() {
            if key {
                t.sync.push(i as u32 + 1);
            }
            let d = dts.get(i + 1).map_or(nominal, |next| (next - dts[i]) as u32);
            t.push_duration(d.max(1));
        }
        if pts != dts {
            for (p, d) in pts.iter().zip(&dts) {
                let offset = (p - d) as i32;
                match t.ctts.last_mut() {
                    Some((count, o)) if *o == offset => *count += 1,
                    _ => t.ctts.push((1, offset)),
                }
            }
        }
        t.sizes = sizes;
        t
    }

    /// Audio sample table: back-to-back AAC frames starting at `first_pts`.
    fn audio(id: u32, first_pts: i64, t0: i64, sizes: Vec<u32>) -> Self {
        let mut t = Self::new(id, AUDIO_RATE, true);
        t.start_offset = to_scale(first_pts - t0, MOVIE_TIMESCALE);
        for _ in 0..sizes.len() {
            t.push_duration(AAC_FRAME);
        }
        t.sizes = sizes;
        t
    }

    fn push_duration(&mut self, d: u32) {
        match self.stts.last_mut() {
            Some((count, delta)) if *delta == d => *count += 1,
            _ => self.stts.push((1, d)),
        }
        self.duration += d as u64;
    }

    fn movie_duration(&self) -> u32 {
        (self.duration * MOVIE_TIMESCALE as u64 / self.timescale as u64) as u32
    }

    fn write_stbl_tables(&self, m: &mut Mp4) {
        m.begin_full(b"stts", 0, 0);
        m.u32(self.stts.len() as u32);
        for &(count, delta) in &self.stts {
            m.u32(count);
            m.u32(delta);
        }
        m.end();

        if !self.ctts.is_empty() {
            m.begin_full(b"ctts", 1, 0); // version 1: signed offsets
            m.u32(self.ctts.len() as u32);
            for &(count, offset) in &self.ctts {
                m.u32(count);
                m.u32(offset as u32);
            }
            m.end();
        }

        if !self.sync.is_empty() {
            m.begin_full(b"stss", 0, 0);
            m.u32(self.sync.len() as u32);
            for &s in &self.sync {
                m.u32(s);
            }
            m.end();
        }

        // One sample per chunk keeps the bookkeeping trivial.
        m.begin_full(b"stsc", 0, 0);
        let um = [(1, 1)];
        let blocos = if self.blocos.is_empty() { &um[..self.offsets.len().min(1)] } else { &self.blocos[..] };
        m.u32(blocos.len() as u32);
        for &(primeira, quantas) in blocos {
            m.u32(primeira);
            m.u32(quantas);
            m.u32(1);
        }
        m.end();

        m.begin_full(b"stsz", 0, 0);
        m.u32(0);
        m.u32(self.sizes.len() as u32);
        for &s in &self.sizes {
            m.u32(s);
        }
        m.end();

        m.begin_full(b"co64", 0, 0);
        m.u32(self.offsets.len() as u32);
        for &o in &self.offsets {
            m.u64(o);
        }
        m.end();
    }

    fn write_header(&self, m: &mut Mp4, width: u32, height: u32) {
        let audio = self.audio;
        // Only the first audio track is enabled; the others are alternatives. A câmera também fica
        // desligada: os players mostram o jogo, e só o editor usa as duas.
        let enabled = self.id <= VIDEO_TRACK + 1;
        m.begin_full(b"tkhd", 0, if enabled { 3 } else { 2 }); // enabled | in movie
        m.u32(0);
        m.u32(0);
        m.u32(self.id);
        m.u32(0);
        m.u32(self.movie_duration() + self.start_offset as u32);
        m.zeros(8);
        m.u16(0); // layer
        m.u16(if audio { 1 } else { 0 }); // alternate group
        m.u16(if audio { 0x0100 } else { 0 }); // volume
        m.u16(0);
        m.matrix();
        m.u32(width << 16);
        m.u32(height << 16);
        m.end();

        if self.start_offset > 0 {
            m.begin(b"edts");
            m.begin_full(b"elst", 0, 0);
            m.u32(2);
            m.u32(self.start_offset as u32); // empty edit
            m.u32(u32::MAX); // media_time = -1
            m.u32(0x0001_0000);
            m.u32(self.movie_duration());
            m.u32(0);
            m.u32(0x0001_0000);
            m.end();
            m.end();
        }
    }

    fn write_mdhd(&self, m: &mut Mp4, handler: &[u8; 4], name: &str) {
        // Acima de 13 horas, a duração da imagem não cabe em 32 bits.
        if let Ok(d) = u32::try_from(self.duration) {
            m.begin_full(b"mdhd", 0, 0);
            m.u32(0);
            m.u32(0);
            m.u32(self.timescale);
            m.u32(d);
        } else {
            m.begin_full(b"mdhd", 1, 0);
            m.u64(0);
            m.u64(0);
            m.u32(self.timescale);
            m.u64(self.duration);
        }
        let idioma = if self.audio && self.id == VIDEO_TRACK + 1 { idioma() } else { "und".into() };
        m.u16(idioma.bytes().fold(0, |v, c| v << 5 | (c - 0x60) as u16));
        m.u16(0);
        m.end();

        m.begin_full(b"hdlr", 0, 0);
        m.u32(0);
        m.bytes(handler);
        m.zeros(12);
        m.bytes(name.as_bytes());
        m.u8(0);
        m.end();
    }
}

fn write_dinf(m: &mut Mp4) {
    m.begin(b"dinf");
    m.begin_full(b"dref", 0, 0);
    m.u32(1);
    m.begin_full(b"url ", 0, 1);
    m.end();
    m.end();
    m.end();
}

fn write_video(m: &mut Mp4, f: &VideoFormat, sps: &[u8], pps: &[u8], t: &Track, nome: &str) {
    m.begin(b"trak");
    t.write_header(m, f.width, f.height);
    m.begin(b"mdia");
    t.write_mdhd(m, b"vide", nome);
    m.begin(b"minf");
    m.begin_full(b"vmhd", 0, 1);
    m.zeros(8);
    m.end();
    write_dinf(m);
    m.begin(b"stbl");
    m.begin_full(b"stsd", 0, 0);
    m.u32(1);
    m.begin(b"avc1");
    m.zeros(6);
    m.u16(1); // data reference index
    m.zeros(16);
    m.u16(f.width as u16);
    m.u16(f.height as u16);
    m.u32(0x0048_0000);
    m.u32(0x0048_0000);
    m.u32(0);
    m.u16(1); // frame count
    let mut compressor = [0u8; 32];
    compressor[0] = 10;
    compressor[1..11].copy_from_slice(b"bufferless");
    m.bytes(&compressor);
    m.u16(0x0018);
    m.u16(0xffff);
    m.begin(b"avcC");
    m.u8(1);
    m.u8(sps[1]);
    m.u8(sps[2]);
    m.u8(sps[3]);
    m.u8(0xff); // 4-byte NAL lengths
    m.u8(0xe1); // 1 SPS
    m.u16(sps.len() as u16);
    m.bytes(sps);
    m.u8(1);
    m.u16(pps.len() as u16);
    m.bytes(pps);
    m.end();
    // BT.709 limited range, matching what the video processor outputs.
    m.begin(b"colr");
    m.bytes(b"nclx");
    m.u16(1);
    m.u16(1);
    m.u16(1);
    m.u8(0);
    m.end();
    m.end(); // avc1
    m.end(); // stsd
    t.write_stbl_tables(m);
    m.end(); // stbl
    m.end(); // minf
    m.end(); // mdia
    m.end(); // trak
}

/// Formato, SPS, PPS e tabela da câmera.
type Camera<'a> = (&'a VideoFormat, &'a [u8], &'a [u8], &'a Track);

fn write_moov(f: &VideoFormat, sps: &[u8], pps: &[u8], video: &Track, audio: &[(&Track, &str)], camera: Option<Camera>, aos_poucos: bool) -> Vec<u8> {
    let mut m = Mp4::new();
    m.begin(b"moov");

    let movie_duration = audio
        .iter()
        .map(|(a, _)| a.movie_duration() + a.start_offset as u32)
        .chain([video.movie_duration()])
        .chain(camera.map(|(.., t)| t.movie_duration() + t.start_offset as u32))
        .max()
        .unwrap_or(0);
    m.begin_full(b"mvhd", 0, 0);
    m.u32(0);
    m.u32(0);
    m.u32(MOVIE_TIMESCALE);
    m.u32(movie_duration);
    m.u32(0x0001_0000); // rate
    m.u16(0x0100); // volume
    m.zeros(10);
    m.matrix();
    m.zeros(24);
    m.u32(VIDEO_TRACK + 1 + audio.len() as u32 + camera.is_some() as u32); // next track id
    m.end();

    // --- video tracks
    write_video(&mut m, f, sps, pps, video, "VideoHandler");

    // --- audio tracks
    for (i, (audio, name)) in audio.iter().enumerate() {
        m.begin(b"trak");
        audio.write_header(&mut m, 0, 0);
        m.begin(b"mdia");
        audio.write_mdhd(&mut m, b"soun", name);
        m.begin(b"minf");
        m.begin_full(b"smhd", 0, 0);
        m.u32(0);
        m.end();
        write_dinf(&mut m);
        m.begin(b"stbl");
        m.begin_full(b"stsd", 0, 0);
        m.u32(1);
        m.begin(b"mp4a");
        m.zeros(6);
        m.u16(1);
        m.zeros(8);
        m.u16(AUDIO_CHANNELS);
        m.u16(16);
        m.u32(0);
        m.u32(AUDIO_RATE << 16);
        m.begin_full(b"esds", 0, 0);
        // ES_Descriptor
        m.u8(0x03);
        m.u8(25);
        m.u16(audio.id as u16); // ES_ID
        m.u8(0);
        // DecoderConfigDescriptor
        m.u8(0x04);
        m.u8(17);
        m.u8(0x40); // MPEG-4 audio
        m.u8(0x15); // audio stream
        m.u8(0);
        m.u16(0); // buffer size
        m.u32(taxa_do_som(i)); // máxima
        m.u32(taxa_do_som(i)); // média
        // DecoderSpecificInfo: AudioSpecificConfig for AAC-LC
        m.u8(0x05);
        m.u8(2);
        let freq_index: u16 = match AUDIO_RATE {
            44_100 => 4,
            _ => 3, // 48 kHz
        };
        m.u16(2 << 11 | freq_index << 7 | (AUDIO_CHANNELS << 3));
        // SLConfigDescriptor
        m.u8(0x06);
        m.u8(1);
        m.u8(0x02);
        m.end(); // esds
        m.end(); // mp4a
        m.end(); // stsd
        audio.write_stbl_tables(&mut m);
        m.end();
        m.end();
        m.end();
        m.end();
    }

    if let Some((f, sps, pps, t)) = camera {
        write_video(&mut m, f, sps, pps, t, "Camera");
    }

    if aos_poucos {
        m.begin(b"mvex");
        for id in 1..=VIDEO_TRACK + audio.len() as u32 + camera.is_some() as u32 {
            m.begin_full(b"trex", 0, 0);
            for v in [id, 1, 0, 0, 0] {
                m.u32(v);
            }
            m.end();
        }
        m.end();
    }

    m.end(); // moov
    m.buf
}

/// Convert a timestamp relative to the clip start into track timescale units.
fn to_scale(t: i64, scale: u32) -> u64 {
    (t.max(0) as i128 * scale as i128 / SECOND as i128) as u64
}

// ---------------------------------------------------------------------------
// Clips: everything is in memory, so the moov box goes first.

/// A faixa da câmera: tabela, formato, SPS, PPS e pacotes.
type Imagem<'a> = (Track, &'a VideoFormat, Vec<u8>, Vec<u8>, &'a [Guardado]);

pub fn write_mp4(path: &str, clip: &Clip) -> rt::Result<u64> {
    let invalid = error;
    let mut params = None;
    for p in clip.video.iter().filter(|p| p.key) {
        params = find_param_sets([p.ler()?.as_slice()]);
        if params.is_some() {
            break;
        }
    }
    let (sps, pps) = params
        .or_else(|| find_param_sets([clip.format.seq_header.as_slice()]))
        .ok_or_else(|| invalid("no SPS/PPS in stream"))?;
    let t0 = clip.video.iter().map(|p| p.pts).min().ok_or_else(|| invalid("empty clip"))?;

    let pts: Vec<i64> = clip.video.iter().map(|p| p.pts).collect();
    let keys: Vec<bool> = clip.video.iter().map(|p| p.key).collect();
    let sizes = clip.video.iter().map(|p| p.no_mp4).collect();
    let mut video = Track::video(VIDEO_TRACK, &pts, t0, &keys, sizes, clip.format.fps);

    // Tracks without packets are left out, but the rest keep their order.
    let mut audio: Vec<(Track, &str, &[Guardado])> = Vec::new();
    for (packets, name) in clip.audio.iter().zip(&clip.audio_names) {
        if let Some(first) = packets.first() {
            let id = VIDEO_TRACK + 1 + audio.len() as u32;
            let sizes = packets.iter().map(|p| p.tamanho).collect();
            audio.push((Track::audio(id, first.pts, t0, sizes), name, packets));
        }
    }

    let mut camera = None;
    if let Some((f, packets)) = &clip.camera {
        let mut achou = None;
        for p in packets.iter().filter(|p| p.key).take(3) {
            achou = achou.or(find_param_sets([p.ler()?.as_slice()]));
        }
        // Sem os parâmetros da imagem ela não abre: o clipe sai sem a câmera.
        if let Some((sps, pps)) = achou.or_else(|| find_param_sets([f.seq_header.as_slice()])) {
            let pts: Vec<i64> = packets.iter().map(|p| p.pts).collect();
            let keys: Vec<bool> = packets.iter().map(|p| p.key).collect();
            let sizes = packets.iter().map(|p| p.no_mp4).collect();
            let mut t = Track::video(VIDEO_TRACK + 1 + audio.len() as u32, &pts, pts[0], &keys, sizes, f.fps);
            t.start_offset = to_scale(pts[0] - t0, MOVIE_TIMESCALE);
            camera = Some((t, f, sps, pps, packets.as_slice()));
        }
    }
    let da_camera = audio.len() + 1;

    // Interleave samples by timestamp: (track index, sample index), where
    // track 0 is video and n is audio track n - 1.
    let mut order: Vec<(usize, usize, i64)> = Vec::new();
    order.extend(clip.video.iter().enumerate().map(|(i, p)| (0, i, p.pts)));
    for (t, (_, _, packets)) in audio.iter().enumerate() {
        order.extend(packets.iter().enumerate().map(|(i, p)| (t + 1, i, p.pts)));
    }
    if let Some((.., packets)) = &camera {
        order.extend(packets.iter().enumerate().map(|(i, p)| (da_camera, i, p.pts)));
    }
    order.sort_by_key(|&(_, _, pts)| pts);

    let assign_offsets = |base: u64, video: &mut Track, audio: &mut [(Track, &str, &[Guardado])], camera: &mut Option<Imagem>| {
        video.offsets.clear();
        for a in audio.iter_mut() {
            a.0.offsets.clear();
        }
        if let Some(c) = camera {
            c.0.offsets.clear();
        }
        let mut off = base;
        for &(t, i, _) in &order {
            let track = match camera {
                Some(c) if t == da_camera => &mut c.0,
                _ if t == 0 => &mut *video,
                _ => &mut audio[t - 1].0,
            };
            track.offsets.push(off);
            off += track.sizes[i] as u64;
        }
        off - base
    };

    let ftyp = ftyp();
    let moov = |video: &Track, audio: &[(Track, &str, &[Guardado])], camera: &Option<Imagem>| {
        let tracks: Vec<(&Track, &str)> = audio.iter().map(|(t, name, _)| (t, *name)).collect();
        write_moov(&clip.format, &sps, &pps, video, &tracks, camera.as_ref().map(|(t, f, s, p, _)| (*f, s.as_slice(), p.as_slice(), t)), false)
    };

    // co64 entries are fixed size, so the moov size doesn't depend on the
    // offsets: build once to measure, then again with real offsets.
    let mdat_payload = assign_offsets(0, &mut video, &mut audio, &mut camera);
    let moov_len = moov(&video, &audio, &camera).len() as u64;
    let mdat_header = 16u64;
    let base = ftyp.len() as u64 + moov_len + mdat_header;
    assign_offsets(base, &mut video, &mut audio, &mut camera);
    let moov = moov(&video, &audio, &camera);
    debug_assert_eq!(moov.len() as u64, moov_len);

    let mut w = BufWriter::new(File::create(path)?, 1 << 20);
    w.write_all(&ftyp)?;
    w.write_all(&moov)?;
    w.write_all(&1u32.to_be_bytes())?;
    w.write_all(b"mdat")?;
    w.write_all(&(mdat_header + mdat_payload).to_be_bytes())?;
    for &(t, i, _) in &order {
        if t == 0 {
            write_avcc(&clip.video[i].ler()?, &mut w)?;
        } else if t == da_camera {
            write_avcc(&camera.as_ref().unwrap().4[i].ler()?, &mut w)?;
        } else {
            w.write_all(&audio[t - 1].2[i].ler()?)?;
        }
    }
    w.flush()?;
    Ok(base + mdat_payload)
}

// ---------------------------------------------------------------------------
// Gravação longa: o arquivo cresce em pedaços que já tocam sozinhos (MP4 fragmentado). No fim, um
// índice comum vai para o final do arquivo e uma caixa `mdat` passa a cobrir todos os pedaços: vira um
// MP4 normal sem reescrever nada.

/// O que não muda do começo ao fim. As faixas vão nesta ordem: imagem, sons, câmera.
pub struct Cabeca {
    pub formato: VideoFormat,
    pub sps: Vec<u8>,
    pub pps: Vec<u8>,
    pub sons: Vec<String>,
    pub camera: Option<(VideoFormat, Vec<u8>, Vec<u8>)>,
}

/// O lugar da caixa que no fim cobre os pedaços.
const RESERVA: u64 = 16;
const INTEIRO: u32 = 0x0200_0000;
const DEPENDE: u32 = 0x0101_0000;

impl Cabeca {
    fn faixas(&self) -> Vec<Track> {
        let n = self.sons.len() as u32;
        let mut v = vec![Track::new(VIDEO_TRACK, VIDEO_TIMESCALE, false)];
        v.extend((0..n).map(|i| Track::new(VIDEO_TRACK + 1 + i, AUDIO_RATE, true)));
        v.extend(self.camera.iter().map(|_| Track::new(VIDEO_TRACK + 1 + n, VIDEO_TIMESCALE, false)));
        v
    }

    fn moov(&self, faixas: &[Track], aos_poucos: bool) -> Vec<u8> {
        let sons: Vec<_> = faixas[1..].iter().zip(self.sons.iter().map(String::as_str)).collect();
        let camera = self.camera.as_ref().map(|(f, s, p)| (f, s.as_slice(), p.as_slice(), &faixas[1 + self.sons.len()]));
        write_moov(&self.formato, &self.sps, &self.pps, &faixas[0], &sons, camera, aos_poucos)
    }

    pub fn comeco(&self) -> Vec<u8> {
        let mut b = ftyp();
        b.extend((RESERVA as u32).to_be_bytes());
        b.extend(b"free\0\0\0\0\0\0\0\0");
        b.extend(self.moov(&self.faixas(), true));
        b
    }

    /// Guardado à parte durante a gravação, para terminar o arquivo se o PC desligar.
    pub fn anotar(&self) -> serde_json::Value {
        let f = |f: &VideoFormat, s: &[u8], p: &[u8]| serde_json::json!({"l": f.width, "a": f.height, "fps": f.fps, "sps": s, "pps": p});
        serde_json::json!({"imagem": f(&self.formato, &self.sps, &self.pps), "sons": self.sons, "camera": self.camera.as_ref().map(|(x, s, p)| f(x, s, p))})
    }

    pub fn de(v: &serde_json::Value) -> Option<Self> {
        let f = |v: &serde_json::Value| {
            let n = |c: &str| v[c].as_u64().map(|n| n as u32);
            let b = |c: &str| v[c].as_array()?.iter().map(|x| x.as_u64().map(|x| x as u8)).collect::<Option<Vec<u8>>>();
            let sps = b("sps").filter(|s| s.len() >= 4)?;
            Some((VideoFormat { width: n("l")?, height: n("a")?, fps: n("fps")?, seq_header: Vec::new() }, sps, b("pps")?))
        };
        let (formato, sps, pps) = f(&v["imagem"])?;
        let sons = v["sons"].as_array()?.iter().filter_map(|s| s.as_str().map(String::from)).collect();
        Some(Self { formato, sps, pps, sons, camera: f(&v["camera"]) })
    }
}

/// Escreve um pedaço e devolve o tamanho. `fim`: a hora do próximo quadro, se já se sabe.
pub fn pedaco(w: &mut BufWriter, cab: &Cabeca, numero: u32, t0: i64, partes: &[Vec<Guardado>], fim: Option<i64>) -> rt::Result<u64> {
    let mut m = Mp4::new();
    let mut lugares = Vec::new();
    m.begin(b"moof");
    m.begin_full(b"mfhd", 0, 0);
    m.u32(numero);
    m.end();
    let faixas = cab.faixas();
    let usadas: Vec<_> = faixas.iter().zip(partes).filter(|(_, p)| !p.is_empty()).collect();
    for (f, p) in &usadas {
        let pts: Vec<u64> = p.iter().map(|p| to_scale(p.pts - t0, f.timescale)).collect();
        let mut dts = pts.clone();
        dts.sort_unstable();
        m.begin(b"traf");
        // Os endereços contam a partir do começo deste pedaço.
        m.begin_full(b"tfhd", 0, if f.audio { 0x02_0008 } else { 0x02_0000 });
        m.u32(f.id);
        if f.audio {
            m.u32(AAC_FRAME);
        }
        m.end();
        m.begin_full(b"tfdt", 1, 0);
        m.u64(dts[0]);
        m.end();
        m.begin_full(b"trun", 1, if f.audio { 0x201 } else { 0xf01 });
        m.u32(p.len() as u32);
        lugares.push(m.buf.len());
        m.u32(0);
        if f.audio {
            p.iter().for_each(|p| m.u32(p.tamanho));
        } else {
            let fps = if f.id == VIDEO_TRACK { cab.formato.fps } else { cab.camera.as_ref().map_or(30, |c| c.0.fps) };
            let ultimo = fim.filter(|_| f.id == VIDEO_TRACK).map(|t| to_scale(t - t0, VIDEO_TIMESCALE));
            let ultimo = ultimo.unwrap_or(dts[dts.len() - 1] + (VIDEO_TIMESCALE / fps.max(1)) as u64);
            for (i, p) in p.iter().enumerate() {
                let proximo = dts.get(i + 1).copied().unwrap_or(ultimo);
                m.u32(proximo.saturating_sub(dts[i]).max(1) as u32);
                m.u32(p.no_mp4);
                m.u32(if p.key { INTEIRO } else { DEPENDE });
                m.u32((pts[i] as i64 - dts[i] as i64) as i32 as u32);
            }
        }
        m.end();
        m.end();
    }
    m.end();
    let moof = m.buf.len() as u32;
    let mut dados = 0;
    for (lugar, (f, p)) in lugares.into_iter().zip(&usadas) {
        m.buf[lugar..lugar + 4].copy_from_slice(&(moof + 8 + dados).to_be_bytes());
        dados += p.iter().map(|p| if f.audio { p.tamanho } else { p.no_mp4 }).sum::<u32>();
    }
    m.u32(8 + dados);
    m.bytes(b"mdat");
    w.write_all(&m.buf)?;
    for (f, p) in &usadas {
        for p in *p {
            let b = p.ler()?;
            if f.audio { w.write_all(&b)? } else { write_avcc(&b, w)? }
        }
    }
    Ok((moof + 8 + dados) as u64)
}

pub(crate) fn n32(b: &[u8], i: usize) -> u32 {
    b.get(i..i + 4).map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()))
}

/// As caixas dentro de `b`: tipo e conteúdo.
fn caixas(mut b: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    std::iter::from_fn(move || {
        let t = n32(b, 0) as usize;
        if t < 8 || t > b.len() {
            return None;
        }
        let (esta, resto) = b.split_at(t);
        b = resto;
        Some((&esta[4..8], &esta[8..]))
    })
}

/// Soma um pedaço às tabelas. `moof` é onde ele começa no arquivo.
fn somar(faixas: &mut [Track], corpo: &[u8], moof: u64) -> Option<()> {
    for (_, traf) in caixas(corpo).filter(|(t, _)| *t == b"traf") {
        let achar = |q: &[u8]| caixas(traf).find(|(t, _)| *t == q).map(|(_, c)| c);
        let (tfhd, tfdt, trun) = (achar(b"tfhd")?, achar(b"tfdt")?, achar(b"trun")?);
        let f = faixas.get_mut((n32(tfhd, 4) as usize).checked_sub(1)?)?;
        let inicio = (n32(tfdt, 4) as u64) << 32 | n32(tfdt, 8) as u64;
        if f.sizes.is_empty() {
            f.start_offset = inicio * MOVIE_TIMESCALE as u64 / f.timescale as u64;
            f.duration = 0;
        }
        // A hora escrita no pedaço vale mais que a soma: um vão no meio estica a última amostra.
        // No som, um arredondamento não conta.
        let primeiro = if f.sizes.is_empty() { inicio } else { f.primeiro };
        f.primeiro = primeiro;
        let vao = inicio as i64 - (primeiro + f.duration) as i64;
        if vao != 0 && !f.sizes.is_empty() && (!f.audio || vao > 2 * AAC_FRAME as i64) {
            let (n, d) = f.stts.pop()?;
            f.duration -= d as u64;
            if n > 1 {
                f.stts.push((n - 1, d));
            }
            f.push_duration((d as i64 + vao).clamp(1, u32::MAX as i64) as u32);
        }
        let n = n32(trun, 4);
        f.offsets.push(moof + n32(trun, 8) as u64);
        if f.blocos.last().is_none_or(|b| b.1 != n) {
            f.blocos.push((f.offsets.len() as u32, n));
        }
        for i in 0..n as usize {
            if f.audio {
                f.sizes.push(n32(trun, 12 + i * 4));
                f.push_duration(AAC_FRAME);
                continue;
            }
            let p = 12 + i * 16;
            f.push_duration(n32(trun, p));
            f.sizes.push(n32(trun, p + 4));
            if n32(trun, p + 8) == INTEIRO {
                f.sync.push(f.sizes.len() as u32);
            }
            let desvio = n32(trun, p + 12) as i32;
            match f.ctts.last_mut() {
                Some((c, o)) if *o == desvio => *c += 1,
                _ => f.ctts.push((1, desvio)),
            }
        }
    }
    Some(())
}

/// Termina o arquivo: confere os pedaços inteiros, escreve o índice no fim e cobre os pedaços. Serve
/// também para um arquivo cortado no meio. Devolve a duração, ou nada se nenhum pedaço se salvou.
pub fn fechar(f: &File, cab: &Cabeca) -> std::io::Result<Option<i64>> {
    use std::io::{Error, ErrorKind};
    use std::os::windows::fs::FileExt;
    let ler = |pos: u64, n: usize| -> std::io::Result<Vec<u8>> {
        let (mut b, mut lido) = (vec![0; n], 0);
        while lido < n {
            match f.seek_read(&mut b[lido..], pos + lido as u64)? {
                0 => return Err(ErrorKind::UnexpectedEof.into()),
                x => lido += x,
            }
        }
        Ok(b)
    };
    let total = f.metadata()?.len();
    let reserva = ftyp().len() as u64;
    if total < reserva + RESERVA + 8 {
        return Ok(None);
    }
    let c = ler(reserva, 24)?;
    if &c[4..8] != b"free" || &c[20..24] != b"moov" {
        // Já tinha sido terminado, ou não é um arquivo nosso: não se mexe.
        return Ok((&c[4..8] == b"mdat").then_some(0));
    }
    let mut faixas = cab.faixas();
    let mut pos = reserva + RESERVA + n32(&c, 16) as u64;
    while pos + 16 <= total {
        let c = ler(pos, 8)?;
        let t = n32(&c, 0) as u64;
        if &c[4..8] != b"moof" || t < 16 || pos + t + 8 > total {
            break;
        }
        let b = ler(pos + 8, t as usize)?;
        let (corpo, mdat) = b.split_at(t as usize - 8);
        let fim = pos + t + n32(mdat, 0) as u64;
        if &mdat[4..8] != b"mdat" || fim > total {
            break;
        }
        somar(&mut faixas, corpo, pos).ok_or_else(|| Error::from(ErrorKind::InvalidData))?;
        pos = fim;
    }
    if faixas[0].sizes.is_empty() {
        return Ok(None);
    }
    for t in &mut faixas {
        // Quase sempre os quadros já estão em ordem, e a tabela não é necessária.
        if t.ctts.iter().all(|c| c.1 == 0) {
            t.ctts.clear();
        }
    }
    let duracao = faixas[0].duration as i128 * SECOND as i128 / VIDEO_TIMESCALE as i128;
    let moov = cab.moov(&faixas, false);
    f.set_len(pos)?;
    let escrever = |b: &[u8], mut em: u64| -> std::io::Result<()> {
        let mut b = b;
        while !b.is_empty() {
            let n = f.seek_write(b, em)?;
            (b, em) = (&b[n..], em + n as u64);
        }
        Ok(())
    };
    escrever(&moov, pos)?;
    // Só depois do índice no disco: se a energia cair aqui, os pedaços ainda valem.
    f.sync_data()?;
    let mut m = Mp4::new();
    m.u32(1);
    m.bytes(b"mdat");
    m.u64(pos - reserva);
    escrever(&m.buf, reserva)?;
    f.sync_data()?;
    Ok(Some(duracao as i64))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Os dois saíram da mesma placa: um do codificador comum, outro do que lê a captura, com ela lotada.
    #[test]
    fn o_cabecalho_so_muda_na_descricao() {
        let comum = [0, 0, 0, 1, 0x67, 0x64, 4, 0x2a, 0xac, 0xd1, 0x40, 0x78, 2, 0x27, 0xe5, 0xff, 0xc0, 0, 0x40, 0, 0x50, 0x80, 0x80, 0x80, 0xa0, 0, 0, 3, 0, 0x20, 0, 0, 0xf, 0x11, 0xe1, 0x10, 0x8c, 0xb0, 0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80];
        let direto = [0, 0, 0, 1, 0x67, 0x64, 4, 0x2a, 0xac, 0xd1, 0x40, 0x78, 2, 0x27, 0xe5, 0x80, 0x78, 0x44, 0x23, 0x2c, 0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80];
        assert!(mesmo_cabecalho(&comum, &direto));
        // Outra altura, outro PPS e sem cabeçalho.
        for (i, v) in [(13, 0x26), (26, 0x3d)] {
            let mut outro = direto;
            outro[i] = v;
            assert!(!mesmo_cabecalho(&comum, &outro));
        }
        assert!(!mesmo_cabecalho(&comum, &[0, 0, 0, 1, 0x65, 1, 2]));
        assert!(!mesmo_cabecalho(&[], &[]));
    }

    #[test]
    fn splits_annexb() {
        let data = [0, 0, 0, 1, 0x67, 1, 2, 0, 0, 1, 0x68, 3, 0, 0, 0, 1, 0x65, 4, 5];
        let nals: Vec<&[u8]> = nal_units(&data).collect();
        assert_eq!(nals, vec![&[0x67, 1, 2][..], &[0x68, 3][..], &[0x65, 4, 5][..]]);
        assert_eq!(avcc_size(&data), 4 + 3);
    }

    const NAL: u32 = 40;

    /// Sem zeros seguidos, que pareceriam o começo de outra parte do quadro.
    fn numero(n: u32) -> u32 {
        0x8080_8080 | n & 127 | (n >> 7 & 127) << 8 | (n >> 14 & 127) << 16
    }

    fn cabeca(camera: bool) -> Cabeca {
        let f = |fps| VideoFormat { width: 1280, height: 720, fps, seq_header: vec![] };
        let (sps, pps) = (vec![0x67, 0x64, 0, 0x1f, 1], vec![0x68, 1]);
        Cabeca { formato: f(60), sps: sps.clone(), pps: pps.clone(), sons: vec!["Tudo".into(), "Jogo".into()], camera: camera.then(|| (f(30), sps, pps)) }
    }

    /// Um segundo por pedaço, com um número em cada amostra. `salto` abre um vão antes do quinto.
    fn gravar(nome: &str, cab: &Cabeca, pedacos: i64, salto: i64) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("afterclutch-{nome}-{}.mp4", std::process::id()));
        let mut d = crate::deposito::Deposito::em(p.with_extension("partes"));
        let mut w = BufWriter::new(File::create(&p).unwrap(), 1 << 16);
        w.write_all(&cab.comeco()).unwrap();
        for s in 0..pedacos {
            let t = 7 * SECOND + s * SECOND + if s >= 5 { salto } else { 0 };
            let video = |fps: i64, d: &mut crate::deposito::Deposito| -> Vec<Guardado> {
                (0..fps).map(|i| {
                    let mut b = vec![0, 0, 0, 1, if i == 0 { 0x65 } else { 0x41 }];
                    b.extend(numero((s * fps + i) as u32).to_be_bytes());
                    b.resize(NAL as usize, 9);
                    d.guardar(t + i * SECOND / fps, i == 0, &b, NAL)
                }).collect()
            };
            let mut partes = vec![video(60, &mut d)];
            for n in 0..cab.sons.len() as u32 {
                partes.push((0..47u32).map(|i| d.guardar(t + i as i64 * 1024 * SECOND / 48000, true, &vec![n as u8 + 1; 50 + i as usize], 0)).collect());
            }
            if cab.camera.is_some() {
                partes.push(video(30, &mut d));
            }
            let fim = t + SECOND + if s == 4 { salto } else { 0 };
            super::pedaco(&mut w, cab, s as u32 + 1, 7 * SECOND, &partes, Some(fim)).unwrap();
        }
        w.flush().unwrap();
        p
    }

    /// Confere o arquivo pronto como um programa de vídeo leria: cada amostra está onde o índice diz.
    fn conferir(p: &std::path::Path, faixas: usize, quadros: usize) {
        let b = std::fs::read(p).unwrap();
        let mut pos = 0;
        let mut moov = None;
        let mut ordem = vec![];
        while pos < b.len() {
            let (t, c) = match n32(&b, pos) {
                1 => (u64::from_be_bytes(b[pos + 8..pos + 16].try_into().unwrap()) as usize, 16),
                t => (t as usize, 8),
            };
            ordem.push(&b[pos + 4..pos + 8]);
            if &b[pos + 4..pos + 8] == b"moov" {
                moov = Some(&b[pos + c..pos + t]);
            }
            pos += t;
        }
        assert_eq!(ordem, [b"ftyp", b"mdat", b"moov"]);
        let traks: Vec<_> = caixas(moov.unwrap()).filter(|c| c.0 == b"trak").map(|c| c.1).collect();
        // Só a mistura declara a maior taxa: é por ela que o player do Windows escolhe o que tocar.
        let taxas: Vec<_> = traks.iter().filter_map(|t| t.windows(4).position(|w| w == b"esds").map(|i| (n32(t, i + 20), n32(t, i + 24)))).collect();
        assert!(taxas[0] == (192_000, 192_000) && taxas[1..].iter().all(|&t| t == (160_000, 160_000)), "{taxas:?}");
        // E só ela leva o idioma do Windows, que é por onde o Windows Media Player antigo escolhe.
        let idiomas: Vec<_> = traks.iter().map(|t| {
            let i = t.windows(4).position(|w| w == b"mdhd").unwrap();
            let v = n32(t, i + if t[i + 4] == 1 { 36 } else { 24 }) >> 16;
            [10, 5, 0].map(|d| ((v >> d & 31) as u8 + 0x60) as char).iter().collect::<String>()
        }).collect();
        assert!(idiomas.iter().enumerate().all(|(i, x)| *x == if i == 1 { idioma() } else { "und".into() }), "{idiomas:?}");
        assert_eq!(traks.len(), faixas);
        for (f, t) in traks.iter().enumerate() {
            let achar = |c: &'_ [u8], q: &[u8]| caixas(c).find(|x| x.0 == q).map(|x| x.1.to_vec());
            let mdia = achar(t, b"mdia").unwrap();
            let stbl = achar(&achar(&mdia, b"minf").unwrap(), b"stbl").unwrap();
            let (stsz, stsc, co64) = (achar(&stbl, b"stsz").unwrap(), achar(&stbl, b"stsc").unwrap(), achar(&stbl, b"co64"));
            let lugar = |i: usize| match &co64 {
                Some(c) => u64::from_be_bytes(c[8 + i * 8..16 + i * 8].try_into().unwrap()) as usize,
                None => n32(&achar(&stbl, b"stco").unwrap(), 8 + i * 4) as usize,
            };
            let posicoes = n32(co64.as_ref().unwrap_or(&achar(&stbl, b"stco").unwrap_or_default()), 4) as usize;
            let (mut amostra, mut bloco) = (0usize, 0usize);
            for i in 0..posicoes {
                while bloco + 1 < n32(&stsc, 4) as usize && n32(&stsc, 8 + (bloco + 1) * 12) as usize <= i + 1 {
                    bloco += 1;
                }
                let mut em = lugar(i);
                for _ in 0..n32(&stsc, 12 + bloco * 12) {
                    let t = n32(&stsz, 12 + amostra * 4) as usize;
                    if f == 0 {
                        assert_eq!((n32(&b, em), n32(&b, em + 5)), (NAL - 4, numero(amostra as u32)));
                    } else if f < 3 {
                        assert!(b[em..em + t].iter().all(|&x| x == f as u8));
                    }
                    em += t;
                    amostra += 1;
                }
            }
            assert_eq!(amostra, n32(&stsz, 8) as usize);
            if f == 0 {
                assert_eq!(amostra, quadros);
            }
        }
    }

    #[test]
    fn gravacao_longa_vira_um_mp4_normal() {
        for camera in [false, true] {
            let cab = cabeca(camera);
            let p = gravar(&format!("normal{camera}"), &cab, 12, 0);
            let f = std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
            assert_eq!(fechar(&f, &cab).unwrap(), Some(12 * SECOND));
            conferir(&p, 3 + camera as usize, 720);
            // De novo, não mexe.
            let antes = std::fs::read(&p).unwrap();
            assert_eq!(fechar(&f, &cab).unwrap(), Some(0));
            assert!(antes == std::fs::read(&p).unwrap());
            drop(f);
            std::fs::remove_file(&p).unwrap();
        }
    }

    #[test]
    fn queda_de_energia_perde_so_o_pedaco_do_fim() {
        let cab = cabeca(true);
        let p = gravar("queda", &cab, 9, 0);
        // As anotações voltam iguais do disco.
        let cab = Cabeca::de(&serde_json::from_str(&cab.anotar().to_string()).unwrap()).unwrap();
        let inteiro = std::fs::read(&p).unwrap();
        for corte in [1, 700, 9_000] {
            std::fs::write(&p, &inteiro[..inteiro.len() - corte]).unwrap();
            let f = std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
            let d = fechar(&f, &cab).unwrap().unwrap();
            drop(f);
            assert!(d == 8 * SECOND || corte == 9_000 && d == 7 * SECOND, "{corte}: {d}");
            conferir(&p, 4, (d / SECOND * 60) as usize);
        }
        // Zeros no fim, como o Windows deixa às vezes.
        std::fs::write(&p, [&inteiro[..], &[0; 5000]].concat()).unwrap();
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
        assert_eq!(fechar(&f, &cab).unwrap(), Some(9 * SECOND));
        drop(f);
        conferir(&p, 4, 540);
        // Nada aproveitável.
        std::fs::write(&p, &inteiro[..cab.comeco().len() + 30]).unwrap();
        assert!(fechar(&std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap(), &cab).unwrap().is_none());
        std::fs::remove_file(&p).unwrap();
    }

    #[test]
    fn vinte_horas_cabem_e_um_vao_nao_desloca_nada() {
        let cab = cabeca(false);
        let p = gravar("vinte", &cab, 10, 20 * 3600 * SECOND);
        let f = std::fs::OpenOptions::new().read(true).write(true).open(&p).unwrap();
        assert_eq!(fechar(&f, &cab).unwrap(), Some((20 * 3600 + 10) * SECOND));
        conferir(&p, 3, 600);
        drop(f);
        std::fs::remove_file(&p).unwrap();
    }
}
