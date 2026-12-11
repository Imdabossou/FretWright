//! Audio for Rocksmith 2014 packages.
//!
//! * [`decode`] any common format (mp3, flac, ogg/vorbis, wav, m4a/aac, alac)
//! * [`Audio::to_rocksmith`] resample to 48 kHz stereo
//! * [`volume`] the Rocksmith volume from BS.1770 integrated loudness
//! * [`Audio::preview`] the 28 s faded song-select preview
//! * [`encode_wem`] Wwise 2013 Vorbis `.wem`, without Wwise (rabbit-smith/wem)
//!
//! The loudness meter implements ITU-R BS.1770-4. The volume formula and the
//! preview follow Rocksmith2014.NET's `Rocksmith2014.Audio` (MIT, Tapio
//! Malmberg).

mod loudness;
pub mod resample;

use std::path::Path;

use symphonia::core::audio::SampleBuffer;
use symphonia::core::codecs::DecoderOptions;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::FormatOptions;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::probe::Hint;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("could not decode the audio: {0}")]
    Decode(String),
    #[error("encoding the .wem failed: {0}")]
    Wem(String),
    #[error("encoding the .ogg failed: {0}")]
    Ogg(String),
    #[error("the audio is empty")]
    Empty,
}

pub type Result<T> = std::result::Result<T, Error>;

/// Bumped whenever decoding, resampling or encoding output changes, so
/// cached audio from an older version is re-encoded instead of reused.
/// 2: gapless MP3 trimming and the exactly aligned resampler.
/// 3: the .wem carries a seek table (Riff Repeater and section restarts need it).
pub const REVISION: u32 = 3;

/// Planar float audio (one Vec per channel), samples in -1.0..1.0.
#[derive(Debug, Clone, PartialEq)]
pub struct Audio {
    pub sample_rate: u32,
    pub channels: Vec<Vec<f32>>,
}

impl Audio {
    pub fn frames(&self) -> usize {
        self.channels.first().map_or(0, Vec::len)
    }

    pub fn duration(&self) -> f64 {
        self.frames() as f64 / self.sample_rate as f64
    }

    /// Mono mix (for analysis).
    pub fn mono(&self) -> Vec<f32> {
        let n = self.channels.len().max(1) as f32;
        (0..self.frames()).map(|i| self.channels.iter().map(|c| c[i]).sum::<f32>() / n).collect()
    }

    /// 48 kHz stereo, the format Rocksmith's audio is encoded in.
    pub fn to_rocksmith(&self) -> Result<Audio> {
        let stereo = match self.channels.len() {
            0 => return Err(Error::Empty),
            1 => vec![self.channels[0].clone(), self.channels[0].clone()],
            2 => self.channels.clone(),
            // keep front left/right of surround material
            _ => vec![self.channels[0].clone(), self.channels[1].clone()],
        };
        let audio = Audio { sample_rate: self.sample_rate, channels: stereo };
        audio.resample(48_000)
    }

    /// Band-limited resampling with exact timing (see [`resample`](mod@resample)).
    pub fn resample(&self, rate: u32) -> Result<Audio> {
        let channels = self.channels.iter().map(|c| resample::resample(c, self.sample_rate, rate)).collect();
        Ok(Audio { sample_rate: rate, channels })
    }

    /// Signed 16-bit samples (clipped). Exact inverse of [`Audio::from_i16`].
    pub fn to_i16(&self) -> Vec<Vec<i16>> {
        self.channels
            .iter()
            .map(|c| c.iter().map(|&s| (s * 32768.0).round().clamp(-32768.0, 32767.0) as i16).collect())
            .collect()
    }

    /// Back from 16-bit, as audio tools read a 16-bit WAV.
    pub fn from_i16(sample_rate: u32, pcm: &[Vec<i16>]) -> Audio {
        Audio { sample_rate, channels: pcm.iter().map(|c| c.iter().map(|&s| s as f32 / 32768.0).collect()).collect() }
    }

    /// The song-select preview: 28 s from `start` seconds, faded in over
    /// 2.5 s and out over 3 s (shorter fades for very short audio).
    pub fn preview(&self, start: f64) -> Audio {
        const LENGTH_MS: i64 = 28_000;
        let total_ms = (self.duration() * 1000.0) as i64;
        let (fade_in, fade_out) = if total_ms < 5_500 { (total_ms / 2, total_ms / 2) } else { (2_500, 3_000) };
        let length_ms = total_ms.min(LENGTH_MS);
        let sr = self.sample_rate as i64;
        let from = ((start.max(0.0) * sr as f64) as usize).min(self.frames());
        let to = (from + (length_ms * sr / 1000) as usize).min(self.frames());
        let fade_in_n = (fade_in * sr / 1000) as usize;
        let fade_out_n = (fade_out * sr / 1000) as usize;
        let fade_out_start = ((length_ms - fade_out) * sr / 1000) as usize;
        let channels = self
            .channels
            .iter()
            .map(|c| {
                c[from..to]
                    .iter()
                    .enumerate()
                    .map(|(i, &s)| {
                        let mut g = 1.0;
                        if i <= fade_in_n && fade_in_n > 0 {
                            g *= i as f32 / fade_in_n as f32;
                        }
                        if i >= fade_out_start && fade_out_n > 0 {
                            g *= (1.0 - (i - fade_out_start) as f32 / fade_out_n as f32).max(0.0);
                        }
                        s * g
                    })
                    .collect()
            })
            .collect();
        Audio { sample_rate: self.sample_rate, channels }
    }

    /// 16-bit PCM WAV bytes (for previews and debugging).
    pub fn to_wav(&self) -> Vec<u8> {
        let pcm = self.to_i16();
        let ch = pcm.len() as u16;
        let frames = self.frames();
        let data_len = frames * ch as usize * 2;
        let mut w = Vec::with_capacity(44 + data_len);
        w.extend_from_slice(b"RIFF");
        w.extend_from_slice(&(36 + data_len as u32).to_le_bytes());
        w.extend_from_slice(b"WAVEfmt ");
        w.extend_from_slice(&16u32.to_le_bytes());
        w.extend_from_slice(&1u16.to_le_bytes());
        w.extend_from_slice(&ch.to_le_bytes());
        w.extend_from_slice(&self.sample_rate.to_le_bytes());
        w.extend_from_slice(&(self.sample_rate * ch as u32 * 2).to_le_bytes());
        w.extend_from_slice(&(ch * 2).to_le_bytes());
        w.extend_from_slice(&16u16.to_le_bytes());
        w.extend_from_slice(b"data");
        w.extend_from_slice(&(data_len as u32).to_le_bytes());
        for i in 0..frames {
            for c in &pcm {
                w.extend_from_slice(&c[i].to_le_bytes());
            }
        }
        w
    }
}

/// Decodes an audio file (format detected from its contents and extension).
pub fn decode(path: impl AsRef<Path>) -> Result<Audio> {
    let path = path.as_ref();
    let file = std::fs::File::open(path)?;
    let mss = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        hint.with_extension(ext);
    }
    let probed = symphonia::default::get_probe()
        // gapless: trim MP3/AAC encoder delay and padding (LAME/iTunes info), as
        // libsndfile/mpg123 (and so librosa) do; otherwise audio starts ~25 ms late
        .format(&hint, mss, &FormatOptions { enable_gapless: true, ..Default::default() }, &MetadataOptions::default())
        .map_err(|e| Error::Decode(e.to_string()))?;
    let mut format = probed.format;
    let track = format
        .default_track()
        .ok_or_else(|| Error::Decode("no audio track".into()))?;
    let track_id = track.id;
    let mut decoder = symphonia::default::get_codecs()
        .make(&track.codec_params, &DecoderOptions::default())
        .map_err(|e| Error::Decode(e.to_string()))?;
    let mut sample_rate = track.codec_params.sample_rate.unwrap_or(44_100);
    let mut channels: Vec<Vec<f32>> = Vec::new();

    loop {
        let packet = match format.next_packet() {
            Ok(p) => p,
            Err(SymError::IoError(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
            Err(SymError::ResetRequired) => break,
            Err(e) => return Err(Error::Decode(e.to_string())),
        };
        if packet.track_id() != track_id {
            continue;
        }
        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(SymError::DecodeError(_)) => continue, // skip a corrupt frame
            Err(e) => return Err(Error::Decode(e.to_string())),
        };
        let spec = *decoded.spec();
        sample_rate = spec.rate;
        let n = spec.channels.count();
        if channels.is_empty() {
            channels = vec![Vec::new(); n];
        }
        let mut buf = SampleBuffer::<f32>::new(decoded.capacity() as u64, spec);
        buf.copy_interleaved_ref(decoded);
        for frame in buf.samples().chunks_exact(n) {
            for (c, s) in channels.iter_mut().zip(frame) {
                c.push(*s);
            }
        }
    }
    if channels.is_empty() || channels[0].is_empty() {
        return Err(Error::Empty);
    }
    Ok(Audio { sample_rate, channels })
}

/// Rocksmith volume (dB) for the audio: -16 LUFS reference minus its
/// integrated loudness, rounded to 0.1 dB. Analyses the audio as it would be
/// stored (16-bit), like DLC Builder does.
pub fn volume(audio: &Audio) -> f32 {
    let pcm = audio.to_i16();
    let as_read = Audio::from_i16(audio.sample_rate, &pcm);
    let l = loudness::integrated(&as_read);
    if l.is_infinite() || l.is_nan() {
        0.0
    } else {
        // MidpointRounding.AwayFromZero, which Rust's round() does
        ((-16.0 - l) * 10.0).round() as f32 / 10.0
    }
}

/// Decodes a Wwise Vorbis `.wem` (the audio inside a Rocksmith package).
///
/// The built-in decoder knows stereo at 48 kHz and six channels at 44.1 kHz.
/// Other files (many official songs are stereo at 44.1 kHz) are handed to
/// `vgmstream-cli` when it is installed.
pub fn decode_wem(bytes: &[u8]) -> Result<Audio> {
    match decode_wem_builtin(bytes) {
        Ok(a) => Ok(a),
        Err(first) => decode_wem_vgmstream(bytes).map_err(|second| match second {
            Some(m) => Error::Wem(format!("{first}; vgmstream also failed: {m}")),
            None => Error::Wem(format!("{first} (install vgmstream-cli to read these)")),
        }),
    }
}

/// `Err(None)`: vgmstream-cli is not installed.
fn decode_wem_vgmstream(bytes: &[u8]) -> std::result::Result<Audio, Option<String>> {
    let dir = std::env::temp_dir().join(format!("fretwright-wem-{}", std::process::id()));
    std::fs::create_dir_all(&dir).map_err(|e| Some(e.to_string()))?;
    let (wem, wav) = (dir.join("in.wem"), dir.join("out.wav"));
    let run = || -> std::result::Result<Audio, Option<String>> {
        std::fs::write(&wem, bytes).map_err(|e| Some(e.to_string()))?;
        let out = std::process::Command::new("vgmstream-cli").arg("-o").arg(&wav).arg(&wem).output().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound { None } else { Some(e.to_string()) }
        })?;
        if !out.status.success() {
            return Err(Some(String::from_utf8_lossy(&out.stderr).trim().to_string()));
        }
        decode(&wav).map_err(|e| Some(e.to_string()))
    };
    let result = run();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

fn decode_wem_builtin(bytes: &[u8]) -> Result<Audio> {
    use wem_core::decoder::DecodeSession;
    const PUSH: usize = 8192;
    let mut session = DecodeSession::new();
    let (mut rate, mut channels): (u32, Vec<Vec<f32>>) = (0, Vec::new());
    let mut absorb = |step: wem_core::decoder::DecodeStep| -> Result<()> {
        if let Some(h) = &step.header {
            rate = h.sample_rate;
            channels = vec![Vec::with_capacity(h.total_frames as usize); h.channels as usize];
        }
        let n = step.channels as usize;
        if n > 0 && n == channels.len() {
            for frame in step.pcm.chunks_exact(n) {
                for (c, &v) in channels.iter_mut().zip(frame) {
                    c.push(v);
                }
            }
        }
        step.outcome.map_err(|e| Error::Wem(e.to_string()))
    };
    for chunk in bytes.chunks(PUSH) {
        absorb(session.push_bytes(chunk))?;
    }
    absorb(session.finish())?;
    if channels.is_empty() || rate == 0 {
        return Err(Error::Wem("the .wem holds no audio".into()));
    }
    Ok(Audio { sample_rate: rate, channels })
}

/// Encodes 48 kHz stereo audio as a Rocksmith-compatible Wwise Vorbis `.wem`.
pub fn encode_wem(audio: &Audio) -> Result<Vec<u8>> {
    if audio.sample_rate != 48_000 || audio.channels.len() != 2 {
        return Err(Error::Wem("audio must be 48 kHz stereo; call to_rocksmith() first".into()));
    }
    let profile = wem_core::WwiseProfile::new(wem_core::WwiseVersion::Wwise2013, 2, 48_000)
        .map_err(|e| Error::Wem(e.to_string()))?;
    let encoder = wem_core::Encoder::new(profile).map_err(|e| Error::Wem(e.to_string()))?;
    let mut pcm = audio.to_i16();
    // the encoder needs a minimum number of frames
    let min = wem_core::MIN_PCM_FRAMES as usize;
    for c in &mut pcm {
        if c.len() < min {
            c.resize(min, 0);
        }
    }
    let pcm = wem_core::Pcm16::new(48_000, pcm).map_err(|e| Error::Wem(e.to_string()))?;
    let wem = encoder.encode_pcm(&pcm).map_err(|e| Error::Wem(e.to_string()))?.data;
    add_seek_table(&wem)
}

/// Samples between seek table entries, as in every official Rocksmith `.wem`.
const SEEK_GRANULARITY: u32 = 1024;

/// Rebuilds a Wwise Vorbis `.wem` with a seek table.
///
/// The encoder writes none, and without one Rocksmith cannot start the audio
/// part-way through: Riff Repeater (practising a section) does nothing. Each
/// entry is a little-endian `(u16 samples, u16 bytes)` step from the previous
/// one: an entry is made at the packet where at least [`SEEK_GRANULARITY`]
/// samples have accumulated, recording those samples (counted to the end of
/// that packet) and the distance from the last entry's packet start to this
/// packet's start (the first measured from the setup packet). This rule
/// reproduces the seek tables of all 40 `.wem` files in the 20-song test set
/// byte for byte.
fn add_seek_table(wem: &[u8]) -> Result<Vec<u8>> {
    let err = |e: wem_container::ContainerError| Error::Wem(e.to_string());
    let parts = wem_container::load_wem_parts_bytes(wem).map_err(err)?;
    let setup = parts.setup_packet.ok_or_else(|| Error::Wem("the .wem has no setup packet".into()))?;
    let seek =
        seek_table(&parts.audio_packets, 2 + setup.len(), parts.fmt.u_blocksize0_pow, parts.fmt.u_blocksize1_pow)?;
    let extra: Vec<_> = wem_container::parse_chunks(wem)
        .map_err(err)?
        .1
        .into_iter()
        .filter(|c| c.id != *b"fmt " && c.id != *b"data")
        .map(|c| (c.id, c.payload))
        .collect();
    // Official files count the seek table in only two fmt fields: its own size
    // (0x28) and the first audio packet's offset in the data chunk (0x2C). The
    // setup end (0x1C) and the payload size (0x20) leave it out, unlike
    // wem-container's own recompute, so the fields are written here.
    let setup_end = 2 + setup.len();
    let mut packets = Vec::with_capacity(1 + parts.audio_packets.len());
    packets.push(setup);
    packets.extend(parts.audio_packets);
    let payload: usize = packets.iter().map(|p| 2 + p.len()).sum();
    let mut fmt = parts.fmt_raw;
    let mut put = |at: usize, v: usize| -> Result<()> {
        let v = u32::try_from(v).map_err(|_| Error::Wem("the .wem is too large".into()))?;
        fmt[at..at + 4].copy_from_slice(&v.to_le_bytes());
        Ok(())
    };
    put(0x1C, setup_end)?;
    put(0x20, payload)?;
    put(0x28, seek.len())?;
    put(0x2C, seek.len() + setup_end)?;
    let built = wem_container::build_vorbis_wem(parts.fmt, &packets, &seek, parts.endian, &extra, false, Some(&fmt))
        .map_err(err)?;
    Ok(built.wem_bytes)
}

/// The seek table for `audio` packets (without their 2-byte size prefixes)
/// that start `first_offset` bytes into the packet stream. Packets carry their
/// Vorbis mode in the first bit (mode 0 short blocks, mode 1 long blocks).
fn seek_table(audio: &[Vec<u8>], first_offset: usize, short_pow: u8, long_pow: u8) -> Result<Vec<u8>> {
    let block = |long: bool| 1u32 << if long { long_pow } else { short_pow };
    let mut table = Vec::new();
    let (mut samples, mut offset, mut last_offset) = (0u32, first_offset, 0usize);
    let mut previous: Option<bool> = None;
    for packet in audio {
        // an empty packet decodes to nothing and leaves the block size chain alone
        let Some(first) = packet.first() else {
            offset += 2;
            continue;
        };
        // the encoder's profile has two modes: 0 short blocks, 1 long blocks
        let long = first & 1 == 1;
        if let Some(prev) = previous {
            samples += (block(prev) + block(long)) / 4;
        }
        previous = Some(long);
        if samples >= SEEK_GRANULARITY {
            let step = u16::try_from(offset - last_offset).map_err(|_| Error::Wem("seek step too large".into()))?;
            table.extend_from_slice(&(samples as u16).to_le_bytes());
            table.extend_from_slice(&step.to_le_bytes());
            last_offset = offset;
            samples = 0;
        }
        offset += 2 + packet.len();
    }
    Ok(table)
}

/// Encodes audio as Ogg Vorbis at about `-q:a 5`, the feedpak format's recommended quality.
pub fn encode_ogg(audio: &Audio) -> Result<Vec<u8>> {
    use std::num::{NonZeroU8, NonZeroU32};
    let error = |e: vorbis_rs::VorbisError| Error::Ogg(e.to_string());
    let rate = NonZeroU32::new(audio.sample_rate).ok_or(Error::Empty)?;
    let channels = u8::try_from(audio.channels.len()).ok().and_then(NonZeroU8::new).ok_or(Error::Empty)?;
    let mut out = Vec::new();
    let mut builder = vorbis_rs::VorbisEncoderBuilder::new(rate, channels, &mut out).map_err(error)?;
    builder.bitrate_management_strategy(vorbis_rs::VorbisBitrateManagementStrategy::QualityVbr { target_quality: 0.5 });
    let mut encoder = builder.build().map_err(error)?;
    const BLOCK: usize = 1 << 16;
    for start in (0..audio.frames()).step_by(BLOCK) {
        let end = (start + BLOCK).min(audio.frames());
        let block: Vec<&[f32]> = audio.channels.iter().map(|c| &c[start..end]).collect();
        encoder.encode_audio_block(&block).map_err(error)?;
    }
    encoder.finish().map_err(error)?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ogg_round_trip_keeps_length_and_timing() {
        let rate = 48_000usize;
        // silence with a burst at exactly 1 s
        let mut x = vec![0.0f32; rate * 3];
        for (i, s) in x[rate..rate + 480].iter_mut().enumerate() {
            *s = (i as f32 * 0.3).sin() * 0.8;
        }
        let audio = Audio { sample_rate: 48_000, channels: vec![x.clone(), x] };
        let dir = std::env::temp_dir().join(format!("fw-ogg-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.ogg");
        std::fs::write(&path, encode_ogg(&audio).unwrap()).unwrap();
        let back = decode(&path).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(back.sample_rate, 48_000);
        assert_eq!(back.channels.len(), 2);
        assert!(back.frames().abs_diff(audio.frames()) < 2048, "{} frames", back.frames());
        let onset = back.channels[0].iter().position(|s| s.abs() > 0.1).unwrap();
        assert!(onset.abs_diff(rate) < 240, "burst at frame {onset}, expected about {rate}");
    }

    #[test]
    fn wem_has_a_seek_table_on_packet_boundaries() {
        // a transient every 0.25 s gives a mix of short and long blocks
        let rate = 48_000usize;
        let x: Vec<f32> =
            (0..rate * 3)
                .map(|i| {
                    if i % (rate / 4) < 200 { ((i as f32) * 0.7).sin() * 0.9 } else { ((i as f32) * 0.01).sin() * 0.2 }
                })
                .collect();
        let audio = Audio { sample_rate: 48_000, channels: vec![x.clone(), x] };
        let wem = encode_wem(&audio).unwrap();
        let parts = wem_container::load_wem_parts_bytes(&wem).unwrap();
        let table: Vec<(u32, usize)> = parts
            .seek_table
            .as_chunks::<4>()
            .0
            .iter()
            .map(|e| (u16::from_le_bytes([e[0], e[1]]) as u32, u16::from_le_bytes([e[2], e[3]]) as usize))
            .collect();
        assert!(!table.is_empty());
        // header fields laid out as in official files
        let setup_end = 2 + parts.setup_packet.as_ref().unwrap().len() as u32;
        let seek_len = parts.seek_table.len() as u32;
        assert_eq!(parts.fmt.dw_seek_table_size, seek_len);
        assert_eq!(parts.fmt.dw_first_audio_packet_offset, setup_end);
        assert_eq!(parts.fmt.dw_data_payload_size, parts.data_raw.len() as u32 - seek_len);
        assert_eq!(parts.fmt.dw_vorbis_data_offset, seek_len + setup_end);
        // every entry must land on the start of an audio packet
        let mut starts = Vec::new();
        let mut at = 2 + parts.setup_packet.as_ref().unwrap().len();
        for p in &parts.audio_packets {
            starts.push(at);
            at += 2 + p.len();
        }
        let mut offset = 0;
        let mut samples = 0;
        for (s, step) in &table {
            assert!((SEEK_GRANULARITY..2 * SEEK_GRANULARITY).contains(s), "{s} samples in one step");
            offset += step;
            samples += s;
            assert!(starts.contains(&offset), "entry at byte {offset} is not a packet start");
        }
        assert!(samples as usize <= audio.frames() + 2048, "table covers {samples} samples");
        assert!(samples as usize + 2 * SEEK_GRANULARITY as usize >= audio.frames(), "table covers {samples} samples");
        // the table changes no audio
        let back = decode_wem(&wem).unwrap();
        assert_eq!(back.frames(), audio.frames());
    }

    /// Checks the seek-table rule against official `.wem` files (copyrighted,
    /// so not in the repo): `FW_OFFICIAL_WEMS=<folder> cargo test -p fw-audio -- --ignored`.
    #[test]
    #[ignore]
    fn seek_table_matches_official_wems() {
        let dir = std::env::var("FW_OFFICIAL_WEMS").expect("set FW_OFFICIAL_WEMS to a folder of official .wem files");
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|e| e != "wem") {
                continue;
            }
            let parts = wem_container::load_wem_parts_bytes(&std::fs::read(&path).unwrap()).unwrap();
            let first = 2 + parts.setup_packet.as_ref().unwrap().len();
            let table = seek_table(&parts.audio_packets, first, parts.fmt.u_blocksize0_pow, parts.fmt.u_blocksize1_pow)
                .unwrap();
            assert!(table == parts.seek_table, "{} differs", path.display());
            checked += 1;
        }
        assert!(checked > 0);
    }

    fn peak(a: &Audio) -> usize {
        a.channels[0].iter().enumerate().fold(0, |b, (i, v)| if v.abs() > a.channels[0][b].abs() { i } else { b })
    }

    #[test]
    fn resampling_keeps_timing() {
        for (from, to) in [(44_100u32, 22_050u32), (44_100, 48_000), (48_000, 22_050), (22_050, 48_000), (44_056, 48_000)] {
            let mut x = vec![0.0f32; from as usize * 3];
            let at = from as usize; // impulse at 1.0 s
            x[at] = 1.0;
            let a = Audio { sample_rate: from, channels: vec![x] }.resample(to).unwrap();
            let expected = to as usize;
            let got = peak(&a);
            assert!(got.abs_diff(expected) <= 1, "{from}->{to}: impulse at {got}, expected {expected}");
            assert_eq!(a.frames(), to as usize * 3);
        }
    }

    #[test]
    fn resampling_is_exact_to_a_fraction_of_a_sample() {
        // a passband tone must come out as the same tone sampled at the new
        // times; a 1/100-sample timing error alone would leave ~-30 dB error
        for (from, to) in [(48_000u32, 22_050u32), (44_100, 48_000), (22_050, 48_000), (44_056, 48_000)] {
            let tone = |rate: u32, n: usize| (2.0 * std::f64::consts::PI * 3_000.0 * n as f64 / rate as f64 + 0.3).sin();
            let x: Vec<f32> = (0..from as usize).map(|n| tone(from, n) as f32).collect();
            let y = resample::resample(&x, from, to);
            let mid = to as usize / 4..3 * to as usize / 4;
            let err = mid.clone().map(|n| (y[n] as f64 - tone(to, n)).abs()).fold(0.0, f64::max);
            assert!(err < 1e-5, "{from}->{to}: max error {err}");
        }
    }

    #[test]
    fn resampling_rejects_aliases() {
        // 12 kHz cannot be represented at 22.05 kHz and must vanish
        let x: Vec<f32> = (0..48_000).map(|n| (2.0 * std::f64::consts::PI * 12_000.0 * n as f64 / 48_000.0).sin() as f32).collect();
        let y = resample::resample(&x, 48_000, 22_050);
        let peak = y[5_000..17_000].iter().map(|v| v.abs()).fold(0.0, f32::max);
        assert!(peak < 1e-4, "alias peak {peak}");
    }
}

