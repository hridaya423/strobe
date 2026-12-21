use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context, Result, ensure};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Container {
    Mp4,
    Mov,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
    Av1,
    ProRes422,
}

impl Codec {
    fn sample_entry(self) -> &'static [u8; 4] {
        match self {
            Codec::H264 => b"avc1",
            Codec::Hevc => b"hvc1",
            Codec::Av1 => b"av01",
            Codec::ProRes422 => b"apcn",
        }
    }

    fn config_box(self) -> Option<&'static [u8; 4]> {
        match self {
            Codec::H264 => Some(b"avcC"),
            Codec::Hevc => Some(b"hvcC"),
            Codec::Av1 => Some(b"av1C"),
            Codec::ProRes422 => None,
        }
    }
}

/// The `colr` `nclx` tags written into a sample entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Colour {
    pub primaries: u16,
    pub transfer: u16,
    pub matrix: u16,
    pub full_range: bool,
}

impl Colour {
    pub const BT709: Colour = Colour {
        primaries: 1,
        transfer: 1,
        matrix: 1,
        full_range: false,
    };
}

impl From<vrf_encode::ColourSpace> for Colour {
    fn from(space: vrf_encode::ColourSpace) -> Colour {
        Colour {
            primaries: 1,
            transfer: 1,
            matrix: match space.matrix {
                vrf_encode::Matrix::Bt601 => 6,
                vrf_encode::Matrix::Bt709 => 1,
            },
            full_range: space.range == vrf_encode::Range::Full,
        }
    }
}

/// One sample entry. `config` is the body of the `avcC`, `hvcC` or `av1C` box (the decoder configuration
/// record, without the box header) and is empty for ProRes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamConfig {
    pub codec: Codec,
    pub width: u16,
    pub height: u16,
    pub colour: Colour,
    pub config: Vec<u8>,
}

/// One coded frame in length-prefixed (AVCC or HVCC) form, with times in ticks of `1 / timescale`
/// seconds. `dts + duration` of one sample must equal the `dts` of the next, across chunks too.
#[derive(Debug, Clone)]
pub struct Sample {
    pub data: Vec<u8>,
    pub pts: i64,
    pub dts: i64,
    pub duration: u32,
    pub keyframe: bool,
}

impl TryFrom<&vrf_encode::StreamInfo> for StreamConfig {
    type Error = anyhow::Error;

    fn try_from(info: &vrf_encode::StreamInfo) -> Result<Self> {
        Ok(StreamConfig {
            codec: match info.codec {
                vrf_encode::Codec::H264 => Codec::H264,
                vrf_encode::Codec::Hevc => Codec::Hevc,
                vrf_encode::Codec::Av1 => Codec::Av1,
                vrf_encode::Codec::ProRes422 => Codec::ProRes422,
            },
            width: u16::try_from(info.width).context("width does not fit 16 bits")?,
            height: u16::try_from(info.height).context("height does not fit 16 bits")?,
            colour: info.colour.into(),
            config: info.config.clone(),
        })
    }
}

impl Sample {
    /// Converts an encoder packet, whose times are in seconds, to ticks of `timebase`. Fails if
    /// a time is not a whole number of ticks.
    pub fn from_packet(
        packet: vrf_encode::Packet,
        timebase: vrf_encode::Rational,
        duration: u32,
    ) -> Result<Sample> {
        ensure!(
            timebase.num != 0 && timebase.den != 0,
            "timebase {}/{} has a zero term",
            timebase.num,
            timebase.den
        );
        let ticks = |time: vrf_encode::Rational| -> Result<i64> {
            ensure!(
                time.den != 0,
                "{}/{} s has a zero denominator",
                time.num,
                time.den
            );
            let scaled = i128::from(time.num) * i128::from(timebase.den);
            let divisor = i128::from(time.den) * i128::from(timebase.num);
            ensure!(
                scaled % divisor == 0,
                "{}/{} s is not a whole tick of {}/{}",
                time.num,
                time.den,
                timebase.num,
                timebase.den
            );
            i64::try_from(scaled / divisor).context("time out of range")
        };
        Ok(Sample {
            pts: ticks(packet.pts)?,
            dts: ticks(packet.dts)?,
            data: packet.data,
            duration,
            keyframe: packet.keyframe,
        })
    }
}

#[derive(Clone)]
struct Chunk {
    entry: u32,
    samples: u32,
    offset: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioCodec {
    /// AAC-LC. `audio_specific_config` goes in the `esds` box and `max_packet_bytes` sets its
    /// decoder buffer size.
    Aac {
        audio_specific_config: Vec<u8>,
        max_packet_bytes: u32,
    },
}

/// A complete audio track. `packets` hold one AAC frame of 1024 samples each.
///
/// `priming` samples at the start of the decoded stream are hidden by an edit list, and the
/// track ends after `frames` samples more.
#[derive(Debug, Clone)]
pub struct AudioTrack {
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    pub priming: u32,
    pub frames: u64,
    pub packets: Vec<Vec<u8>>,
}

impl From<&vrf_encode::AacStream> for AudioTrack {
    fn from(stream: &vrf_encode::AacStream) -> AudioTrack {
        AudioTrack {
            codec: AudioCodec::Aac {
                audio_specific_config: stream.audio_specific_config.clone(),
                max_packet_bytes: stream.max_packet_bytes,
            },
            sample_rate: stream.config.sample_rate,
            channels: stream.config.channels as u16,
            priming: stream.priming_frames,
            frames: stream.frames,
            packets: stream.packets.clone(),
        }
    }
}

impl AudioTrack {
    fn media_frames(&self) -> u64 {
        self.packets.len() as u64 * u64::from(vrf_encode::AAC_FRAME_SAMPLES)
    }
}

const INTERLEAVES_PER_SECOND: u64 = 2;

#[derive(Clone, Copy)]
struct Slot {
    offset: u64,
    capacity: u64,
}

struct Plan {
    video: Vec<Chunk>,
    audio: Vec<Chunk>,
}

struct Run {
    first: usize,
    last: usize,
}

struct Layout {
    front: u64,
    wide: bool,
    moov: Vec<u8>,
}

const FTYP_MAX: u64 = 32;
const FREE_HEADER: u64 = 8;
const WIDE_MDAT_HEADER: u64 = 16;
const MOOV_BASE: u64 = 4096;
const MOOV_PER_FRAME: u64 = 16;
const MOOV_PER_SECOND: u64 = 256;
const SHIFT_BUFFER_BYTES: u64 = 1 << 23;

fn front_for(frames: u64, seconds: u64) -> u64 {
    FTYP_MAX
        + MOOV_BASE
        + MOOV_PER_FRAME * frames
        + MOOV_PER_SECOND * seconds
        + FREE_HEADER
        + WIDE_MDAT_HEADER
}

fn slot_capacity(bit_rate: u32) -> u64 {
    match bit_rate {
        0 => 0,
        rate => u64::from(rate) / 8 * 513 / 1000 + 1024,
    }
}

/// Writes an MP4 or MOV file with `moov` before `mdat`.
///
/// Sample data goes straight into `<path>.part`, behind a front region that [`Muxer::reserve`]
/// sizes. `finish` writes `ftyp`, `moov` and a `free` box that fills the rest of that region, then
/// renames the file to `path`, so no sample is copied. A `moov` longer than the region makes
/// `finish` move the sample data forward to fit it.
///
/// Each chunk started with [`Muxer::start_chunk`] becomes one run of samples that points at its own
/// `stsd` entry. Chunks with equal configs share an entry. The presentation timeline starts at the
/// smallest pts: when B-frames put it after the first dts, an edit list hides the gap.
///
/// An audio track set with [`Muxer::set_audio`] is written in `finish` in runs of half a second.
/// After [`Muxer::interleave`], each half second of video is followed by a slot that its run fills.
/// A run with no slot, or too long for it, goes after the video. When audio is present the movie
/// timescale is the least common multiple of the video timescale and the sample rate, so the audio
/// edit list is exact.
pub struct Muxer {
    path: PathBuf,
    part: PathBuf,
    front: u64,
    finished: bool,
    audio_bit_rate: Arc<AtomicU32>,
    slots: Vec<Slot>,
    ticks: u64,
    chunk_starts: bool,
    container: Container,
    timescale: u32,
    wide: bool,
    mdat: BufWriter<File>,
    mdat_len: u64,
    entries: Vec<StreamConfig>,
    chunks: Vec<Chunk>,
    open: Option<Chunk>,
    sizes: Vec<u32>,
    durations: Vec<u32>,
    offsets: Vec<i32>,
    sync: Vec<u32>,
    first_dts: i64,
    next_dts: i64,
    min_pts: i64,
    max_end: i64,
    audio: Option<AudioTrack>,
}

impl Muxer {
    pub fn create(path: &Path, container: Container, timescale: u32) -> Result<Muxer> {
        ensure!(timescale > 0, "timescale must be positive");
        let mut part_name: OsString = path.as_os_str().to_owned();
        part_name.push(".part");
        let part = PathBuf::from(part_name);
        let mut mdat = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&part)
            .with_context(|| format!("create {part:?}"))?;
        let front = front_for(0, 0);
        mdat.seek(SeekFrom::Start(front))?;
        Ok(Muxer {
            path: path.to_owned(),
            part,
            front,
            finished: false,
            audio_bit_rate: Arc::default(),
            slots: Vec::new(),
            ticks: 0,
            chunk_starts: false,
            container,
            timescale,
            wide: false,
            mdat: BufWriter::new(mdat),
            mdat_len: 0,
            entries: Vec::new(),
            chunks: Vec::new(),
            open: None,
            sizes: Vec::new(),
            durations: Vec::new(),
            offsets: Vec::new(),
            sync: Vec::new(),
            first_dts: 0,
            next_dts: 0,
            min_pts: i64::MAX,
            max_end: i64::MIN,
            audio: None,
        })
    }

    /// Sizes the region in front of the sample data for the `moov` of `frames` video samples of
    /// `frame_duration` ticks each, with audio as long. Call it before the first write.
    pub fn reserve(&mut self, frames: u64, frame_duration: u32) -> Result<()> {
        ensure!(self.sizes.is_empty(), "reserve after the first write");
        let seconds = (frames * u64::from(frame_duration)).div_ceil(u64::from(self.timescale));
        self.front = front_for(frames, seconds);
        self.mdat.seek(SeekFrom::Start(self.front))?;
        Ok(())
    }

    /// Leaves room for audio of `audio_bit_rate` bits per second after each half second of video
    /// written from now on. The rate is read at each of those points, and 0 leaves no room, so it
    /// can be stored once a render finds out that it has sound.
    pub fn interleave(&mut self, audio_bit_rate: Arc<AtomicU32>) {
        self.audio_bit_rate = audio_bit_rate;
    }

    /// Adds the audio track. The first call wins; there is one audio track per file.
    pub fn set_audio(&mut self, audio: AudioTrack) -> Result<()> {
        ensure!(self.audio.is_none(), "the file already has an audio track");
        ensure!(!audio.packets.is_empty(), "audio track has no packets");
        ensure!(
            (1..=2).contains(&audio.channels),
            "audio is mono or stereo, got {} channels",
            audio.channels
        );
        ensure!(
            (1..=u32::from(u16::MAX)).contains(&audio.sample_rate),
            "sample rate {} does not fit the sample entry",
            audio.sample_rate
        );
        ensure!(
            u64::from(audio.priming) + audio.frames <= audio.media_frames(),
            "audio edit list ({} priming + {} frames) runs past the {} samples in the packets",
            audio.priming,
            audio.frames,
            audio.media_frames()
        );
        self.audio = Some(audio);
        Ok(())
    }

    /// Writes `co64` and a 64-bit `mdat` size even when 32 bits would do. They are used
    /// automatically once the file passes 4 GiB.
    pub fn force_wide_offsets(&mut self) {
        self.wide = true;
    }

    /// Starts a run of samples from one encoder. The first sample written must be a keyframe.
    pub fn start_chunk(&mut self, config: StreamConfig) -> Result<()> {
        if config.codec.config_box().is_some() {
            ensure!(
                !config.config.is_empty(),
                "{:?} needs its config record",
                config.codec
            );
        } else {
            ensure!(
                self.container == Container::Mov,
                "{:?} is only allowed in a MOV container",
                config.codec
            );
        }
        if let Some(first) = self.entries.first() {
            ensure!(
                first.codec == config.codec,
                "cannot mix {:?} and {:?} in one track",
                first.codec,
                config.codec
            );
            ensure!(
                (first.width, first.height) == (config.width, config.height),
                "chunk is {}x{}, the track is {}x{}",
                config.width,
                config.height,
                first.width,
                first.height
            );
        }
        self.close_chunk();
        let entry = match self.entries.iter().position(|e| *e == config) {
            Some(i) => i,
            None => {
                self.entries.push(config);
                self.entries.len() - 1
            }
        };
        self.open = Some(Chunk {
            entry: entry as u32 + 1,
            samples: 0,
            offset: 0,
        });
        self.chunk_starts = true;
        Ok(())
    }

    pub fn write(&mut self, sample: &Sample) -> Result<()> {
        let chunk = self.open.as_mut().context("write before start_chunk")?;
        ensure!(!sample.data.is_empty(), "empty sample");
        ensure!(sample.duration > 0, "sample duration must be positive");
        if self.chunk_starts {
            ensure!(sample.keyframe, "a chunk must start with a keyframe");
        }
        if self.sizes.is_empty() {
            self.first_dts = sample.dts;
        } else {
            ensure!(
                sample.dts == self.next_dts,
                "dts {} is not contiguous, expected {}",
                sample.dts,
                self.next_dts
            );
        }
        let size = u32::try_from(sample.data.len()).context("sample over 4 GiB")?;
        let offset = i32::try_from(sample.pts - sample.dts).context("pts - dts out of range")?;
        self.mdat.write_all(&sample.data)?;
        if chunk.samples == 0 {
            chunk.offset = self.mdat_len;
        }
        chunk.samples += 1;
        self.chunk_starts = false;
        self.mdat_len += sample.data.len() as u64;
        self.sizes.push(size);
        self.durations.push(sample.duration);
        self.offsets.push(offset);
        if sample.keyframe {
            self.sync.push(self.sizes.len() as u32);
        }
        self.next_dts = sample.dts + i64::from(sample.duration);
        self.min_pts = self.min_pts.min(sample.pts);
        self.max_end = self.max_end.max(sample.pts + i64::from(sample.duration));
        self.ticks += u64::from(sample.duration);
        self.leave_slots()
    }

    fn leave_slots(&mut self) -> Result<()> {
        while self.ticks * INTERLEAVES_PER_SECOND
            >= (self.slots.len() as u64 + 1) * u64::from(self.timescale)
        {
            let capacity = slot_capacity(self.audio_bit_rate.load(Ordering::Relaxed));
            if capacity > 0 {
                if let Some(entry) = self.open.as_ref().map(|c| c.entry) {
                    self.close_chunk();
                    self.open = Some(Chunk {
                        entry,
                        samples: 0,
                        offset: 0,
                    });
                }
                io::copy(&mut io::repeat(0).take(capacity), &mut self.mdat)?;
            }
            self.slots.push(Slot {
                offset: self.mdat_len,
                capacity,
            });
            self.mdat_len += capacity;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<()> {
        self.close_chunk();
        ensure!(!self.sizes.is_empty(), "no samples written");

        let ftyp = self.ftyp();
        let (plan, runs) = self.plan();
        let mut payload = self.mdat_len;
        if let Some(audio) = &self.audio {
            for (chunk, run) in plan.audio.iter().zip(&runs) {
                if chunk.offset >= self.mdat_len {
                    for packet in &audio.packets[run.first..run.last] {
                        self.mdat.write_all(packet)?;
                        payload += packet.len() as u64;
                    }
                }
            }
            for (chunk, run) in plan.audio.iter().zip(&runs) {
                if chunk.offset < self.mdat_len {
                    self.mdat.seek(SeekFrom::Start(self.front + chunk.offset))?;
                    for packet in &audio.packets[run.first..run.last] {
                        self.mdat.write_all(packet)?;
                    }
                }
            }
        }
        self.mdat.flush()?;

        let layout = self.layout(&ftyp, &plan, payload)?;
        self.write_front(&ftyp, &layout, payload)?;
        fs::rename(&self.part, &self.path)
            .with_context(|| format!("rename {:?} to {:?}", self.part, self.path))?;
        self.finished = true;
        Ok(())
    }

    fn layout(&self, ftyp: &[u8], plan: &Plan, payload: u64) -> Result<Layout> {
        let mut front = self.front;
        let mut wide = self.wide;
        loop {
            wide |= front + payload > u64::from(u32::MAX);
            let moov = self.moov(wide, front, plan)?;
            let need = ftyp.len() as u64 + moov.len() as u64 + FREE_HEADER + WIDE_MDAT_HEADER;
            if need <= front {
                return Ok(Layout { front, wide, moov });
            }
            front = need;
        }
    }

    fn write_front(&mut self, ftyp: &[u8], layout: &Layout, payload: u64) -> Result<()> {
        let file = self.mdat.get_mut();
        if layout.front != self.front {
            shift(file, self.front, payload, layout.front - self.front)?;
        }
        let mdat = if layout.wide {
            let mut header = 1u32.to_be_bytes().to_vec();
            header.extend_from_slice(b"mdat");
            header.extend_from_slice(&(payload + WIDE_MDAT_HEADER).to_be_bytes());
            header
        } else {
            let mut header = (payload as u32 + 8).to_be_bytes().to_vec();
            header.extend_from_slice(b"mdat");
            header
        };
        let free = layout.front - (ftyp.len() + layout.moov.len() + mdat.len()) as u64;
        let mut front = Vec::with_capacity(layout.front as usize);
        front.extend_from_slice(ftyp);
        front.extend_from_slice(&layout.moov);
        front.extend_from_slice(&(free as u32).to_be_bytes());
        front.extend_from_slice(b"free");
        front.resize(layout.front as usize - mdat.len(), 0);
        front.extend_from_slice(&mdat);
        file.seek(SeekFrom::Start(0))?;
        file.write_all(&front)?;
        Ok(())
    }

    fn plan(&self) -> (Plan, Vec<Run>) {
        let mut plan = Plan {
            video: self.chunks.clone(),
            audio: Vec::new(),
        };
        let mut runs = Vec::new();
        let Some(audio) = &self.audio else {
            return (plan, runs);
        };
        let slot_of = |packet: usize| {
            let start = packet as u64 * u64::from(vrf_encode::AAC_FRAME_SAMPLES);
            start * INTERLEAVES_PER_SECOND / u64::from(audio.sample_rate)
        };
        let mut appended = self.mdat_len;
        let mut first = 0;
        while first < audio.packets.len() {
            let slot = slot_of(first);
            let mut last = first + 1;
            while last < audio.packets.len() && slot_of(last) == slot {
                last += 1;
            }
            let bytes: u64 = audio.packets[first..last]
                .iter()
                .map(|p| p.len() as u64)
                .sum();
            let offset = match self.slots.get(slot as usize) {
                Some(room) if bytes <= room.capacity => room.offset,
                _ => {
                    appended += bytes;
                    appended - bytes
                }
            };
            plan.audio.push(Chunk {
                entry: 1,
                samples: (last - first) as u32,
                offset,
            });
            runs.push(Run { first, last });
            first = last;
        }
        (plan, runs)
    }

    fn close_chunk(&mut self) {
        if let Some(chunk) = self.open.take()
            && chunk.samples > 0
        {
            self.chunks.push(chunk);
        }
    }

    fn ftyp(&self) -> Vec<u8> {
        bx(b"ftyp", |w| {
            match self.container {
                Container::Mov => {
                    w.bytes(b"qt  ").u32(0x200).bytes(b"qt  ");
                }
                Container::Mp4 => {
                    let codec = self.entries[0].codec.sample_entry();
                    w.bytes(b"isom").u32(512);
                    w.bytes(b"isom").bytes(b"iso2").bytes(codec).bytes(b"mp41");
                }
            };
        })
    }

    fn moov(&self, wide: bool, base: u64, plan: &Plan) -> Result<Vec<u8>> {
        let first = &self.entries[0];
        let start = self.min_pts - self.first_dts;
        ensure!(start >= 0, "pts precedes the first dts");
        let presentation =
            u32::try_from(self.max_end - self.min_pts).context("duration does not fit 32 bits")?;
        let media = u32::try_from(self.next_dts - self.first_dts)
            .context("duration does not fit 32 bits")?;

        let movie_timescale = match &self.audio {
            Some(audio) => lcm(self.timescale, audio.sample_rate)?,
            None => self.timescale,
        };
        let to_movie = |ticks: u32| {
            u32::try_from(u64::from(ticks) * u64::from(movie_timescale / self.timescale))
                .context("duration does not fit 32 bits")
        };
        let video_duration = to_movie(presentation)?;
        let audio_trak = match &self.audio {
            Some(audio) => Some(self.audio_trak(audio, wide, base, plan, movie_timescale)?),
            None => None,
        };
        let movie_duration = match &self.audio {
            Some(audio) => video_duration.max(audio_movie_duration(audio, movie_timescale)?),
            None => video_duration,
        };

        let mvhd = full(b"mvhd", 0, 0, |w| {
            w.u32(0).u32(0).u32(movie_timescale).u32(movie_duration);
            w.u32(0x0001_0000).u16(0x0100).bytes(&[0; 10]);
            w.bytes(&MATRIX)
                .bytes(&[0; 24])
                .u32(if audio_trak.is_some() { 3 } else { 2 });
        });
        let tkhd = full(b"tkhd", 0, 3, |w| {
            w.u32(0).u32(0).u32(1).u32(0).u32(video_duration);
            w.bytes(&[0; 8]).u16(0).u16(0).u16(0).u16(0);
            w.bytes(&MATRIX);
            w.u32(u32::from(first.width) << 16)
                .u32(u32::from(first.height) << 16);
        });
        let edts = if start > 0 {
            bx(b"edts", |w| {
                w.bytes(&full(b"elst", 0, 0, |w| {
                    w.u32(1)
                        .u32(video_duration)
                        .i32(start as i32)
                        .u32(0x0001_0000);
                }));
            })
        } else {
            Vec::new()
        };
        let mdhd = full(b"mdhd", 0, 0, |w| {
            w.u32(0)
                .u32(0)
                .u32(self.timescale)
                .u32(media)
                .u16(0x55c4)
                .u16(0);
        });
        let hdlr = full(b"hdlr", 0, 0, |w| {
            w.u32(0)
                .bytes(b"vide")
                .bytes(&[0; 12])
                .bytes(b"VideoHandler\0");
        });
        let vmhd = full(b"vmhd", 0, 1, |w| {
            w.bytes(&[0; 8]);
        });
        let dinf = bx(b"dinf", |w| {
            w.bytes(&full(b"dref", 0, 0, |w| {
                w.u32(1).bytes(&full(b"url ", 0, 1, |_| {}));
            }));
        });
        let stbl = self.stbl(wide, base, plan)?;
        let minf = bx(b"minf", |w| {
            w.bytes(&vmhd).bytes(&dinf).bytes(&stbl);
        });
        let mdia = bx(b"mdia", |w| {
            w.bytes(&mdhd).bytes(&hdlr).bytes(&minf);
        });
        let trak = bx(b"trak", |w| {
            w.bytes(&tkhd).bytes(&edts).bytes(&mdia);
        });
        Ok(bx(b"moov", |w| {
            w.bytes(&mvhd)
                .bytes(&trak)
                .bytes(&audio_trak.unwrap_or_default());
        }))
    }

    fn audio_trak(
        &self,
        audio: &AudioTrack,
        wide: bool,
        base: u64,
        plan: &Plan,
        movie_timescale: u32,
    ) -> Result<Vec<u8>> {
        let duration = audio_movie_duration(audio, movie_timescale)?;
        let media = u32::try_from(audio.media_frames()).context("duration does not fit 32 bits")?;
        let tkhd = full(b"tkhd", 0, 3, |w| {
            w.u32(0).u32(0).u32(2).u32(0).u32(duration);
            w.bytes(&[0; 8]).u16(0).u16(0).u16(0x0100).u16(0);
            w.bytes(&MATRIX).u32(0).u32(0);
        });
        let edts = if audio.priming > 0 {
            bx(b"edts", |w| {
                w.bytes(&full(b"elst", 0, 0, |w| {
                    w.u32(1).u32(duration).u32(audio.priming).u32(0x0001_0000);
                }));
            })
        } else {
            Vec::new()
        };
        let mdhd = full(b"mdhd", 0, 0, |w| {
            w.u32(0)
                .u32(0)
                .u32(audio.sample_rate)
                .u32(media)
                .u16(0x55c4)
                .u16(0);
        });
        let hdlr = full(b"hdlr", 0, 0, |w| {
            w.u32(0)
                .bytes(b"soun")
                .bytes(&[0; 12])
                .bytes(b"SoundHandler\0");
        });
        let smhd = full(b"smhd", 0, 0, |w| {
            w.u16(0).u16(0);
        });
        let dinf = bx(b"dinf", |w| {
            w.bytes(&full(b"dref", 0, 0, |w| {
                w.u32(1).bytes(&full(b"url ", 0, 1, |_| {}));
            }));
        });
        let stsd = full(b"stsd", 0, 0, |w| {
            w.u32(1).bytes(&audio_entry(audio, self.container));
        });
        let stts = full(b"stts", 0, 0, |w| {
            w.u32(1)
                .u32(audio.packets.len() as u32)
                .u32(vrf_encode::AAC_FRAME_SAMPLES);
        });
        let stsz = full(b"stsz", 0, 0, |w| {
            w.u32(0).u32(audio.packets.len() as u32);
            for packet in &audio.packets {
                w.u32(packet.len() as u32);
            }
        });
        let (stsc, stco) = chunk_tables(&plan.audio, wide, base)?;
        let roll = {
            let sgpd = full(b"sgpd", 1, 0, |w| {
                w.bytes(b"roll").u32(2).u32(1).i16(-1);
            });
            let sbgp = full(b"sbgp", 0, 0, |w| {
                w.bytes(b"roll")
                    .u32(1)
                    .u32(audio.packets.len() as u32)
                    .u32(1);
            });
            [sgpd, sbgp].concat()
        };
        let stbl = bx(b"stbl", |w| {
            w.bytes(&stsd)
                .bytes(&stts)
                .bytes(&stsc)
                .bytes(&stsz)
                .bytes(&stco)
                .bytes(&roll);
        });
        let minf = bx(b"minf", |w| {
            w.bytes(&smhd).bytes(&dinf).bytes(&stbl);
        });
        let mdia = bx(b"mdia", |w| {
            w.bytes(&mdhd).bytes(&hdlr).bytes(&minf);
        });
        Ok(bx(b"trak", |w| {
            w.bytes(&tkhd).bytes(&edts).bytes(&mdia);
        }))
    }

    fn stbl(&self, wide: bool, base: u64, plan: &Plan) -> Result<Vec<u8>> {
        let stsd = full(b"stsd", 0, 0, |w| {
            w.u32(self.entries.len() as u32);
            for entry in &self.entries {
                w.bytes(&sample_entry(entry));
            }
        });
        let stts = full(b"stts", 0, 0, |w| {
            let runs = runs(&self.durations);
            w.u32(runs.len() as u32);
            for (count, duration) in runs {
                w.u32(count).u32(duration);
            }
        });
        let ctts = if self.offsets.iter().any(|&o| o != 0) {
            let signed = self.offsets.iter().any(|&o| o < 0);
            full(b"ctts", u8::from(signed), 0, |w| {
                let runs = runs(&self.offsets);
                w.u32(runs.len() as u32);
                for (count, offset) in runs {
                    w.u32(count).i32(offset);
                }
            })
        } else {
            Vec::new()
        };
        let stss = if self.sync.len() < self.sizes.len() {
            full(b"stss", 0, 0, |w| {
                w.u32(self.sync.len() as u32);
                for &index in &self.sync {
                    w.u32(index);
                }
            })
        } else {
            Vec::new()
        };
        let stsz = full(b"stsz", 0, 0, |w| {
            w.u32(0).u32(self.sizes.len() as u32);
            for &size in &self.sizes {
                w.u32(size);
            }
        });
        let (stsc, stco) = chunk_tables(&plan.video, wide, base)?;
        Ok(bx(b"stbl", |w| {
            w.bytes(&stsd)
                .bytes(&stts)
                .bytes(&ctts)
                .bytes(&stss)
                .bytes(&stsc)
                .bytes(&stsz)
                .bytes(&stco);
        }))
    }
}

impl Drop for Muxer {
    fn drop(&mut self) {
        if !self.finished {
            let _ = fs::remove_file(&self.part);
        }
    }
}

fn shift(file: &mut File, from: u64, len: u64, by: u64) -> io::Result<()> {
    let mut buffer = vec![0u8; SHIFT_BUFFER_BYTES.min(len) as usize];
    let mut end = len;
    while end > 0 {
        let n = end.min(SHIFT_BUFFER_BYTES);
        end -= n;
        let chunk = &mut buffer[..n as usize];
        file.seek(SeekFrom::Start(from + end))?;
        file.read_exact(chunk)?;
        file.seek(SeekFrom::Start(from + end + by))?;
        file.write_all(chunk)?;
    }
    Ok(())
}

fn chunk_tables(chunks: &[Chunk], wide: bool, base: u64) -> Result<(Vec<u8>, Vec<u8>)> {
    let stsc = full(b"stsc", 0, 0, |w| {
        let mut rows: Vec<(u32, u32, u32)> = Vec::new();
        for (i, chunk) in chunks.iter().enumerate() {
            if rows
                .last()
                .is_none_or(|&(_, samples, entry)| (samples, entry) != (chunk.samples, chunk.entry))
            {
                rows.push((i as u32 + 1, chunk.samples, chunk.entry));
            }
        }
        w.u32(rows.len() as u32);
        for (first_chunk, samples, entry) in rows {
            w.u32(first_chunk).u32(samples).u32(entry);
        }
    });
    let offsets = chunks.iter().map(|c| base + c.offset);
    let stco = if wide {
        full(b"co64", 0, 0, |w| {
            w.u32(chunks.len() as u32);
            for offset in offsets {
                w.u64(offset);
            }
        })
    } else {
        let mut narrow = Vec::with_capacity(chunks.len());
        for offset in offsets {
            narrow.push(u32::try_from(offset).context("chunk offset needs co64")?);
        }
        full(b"stco", 0, 0, |w| {
            w.u32(narrow.len() as u32);
            for offset in narrow {
                w.u32(offset);
            }
        })
    };
    Ok((stsc, stco))
}

fn audio_movie_duration(audio: &AudioTrack, movie_timescale: u32) -> Result<u32> {
    let ticks = audio.frames * u64::from(movie_timescale / audio.sample_rate);
    u32::try_from(ticks).context("duration does not fit 32 bits")
}

fn lcm(a: u32, b: u32) -> Result<u32> {
    let (mut x, mut y) = (a, b);
    while y != 0 {
        (x, y) = (y, x % y);
    }
    u32::try_from(u64::from(a) / u64::from(x) * u64::from(b))
        .context("movie timescale does not fit 32 bits")
}

fn audio_entry(audio: &AudioTrack, container: Container) -> Vec<u8> {
    let AudioCodec::Aac {
        audio_specific_config,
        max_packet_bytes,
    } = &audio.codec;
    let bytes: u64 = audio.packets.iter().map(|p| p.len() as u64).sum();
    let rate = u64::from(audio.sample_rate);
    let average = (bytes * 8 * rate / audio.media_frames()) as u32;
    let maximum =
        (u64::from(*max_packet_bytes) * 8 * rate / u64::from(vrf_encode::AAC_FRAME_SAMPLES)) as u32;
    let esds = esds(audio_specific_config, *max_packet_bytes, maximum, average);
    let quicktime = container == Container::Mov;
    bx(b"mp4a", |w| {
        w.bytes(&[0; 6]).u16(1);
        w.u16(u16::from(quicktime)).u16(0).u32(0);
        w.u16(audio.channels)
            .u16(16)
            .u16(if quicktime { 0xfffe } else { 0 })
            .u16(0);
        w.u32(audio.sample_rate << 16);
        if quicktime {
            w.u32(vrf_encode::AAC_FRAME_SAMPLES).u32(0).u32(0).u32(2);
            w.bytes(&bx(b"wave", |w| {
                w.bytes(&bx(b"frma", |w| {
                    w.bytes(b"mp4a");
                }));
                w.bytes(&bx(b"mp4a", |w| {
                    w.u32(0);
                }));
                w.bytes(&esds).u32(8).u32(0);
            }));
            let layout: u32 = if audio.channels == 1 {
                0x0064_0001
            } else {
                0x0065_0002
            };
            w.bytes(&full(b"chan", 0, 0, |w| {
                w.u32(layout).u32(0).u32(0).u32(0);
            }));
        } else {
            w.bytes(&esds);
        }
    })
}

fn esds(config: &[u8], buffer: u32, maximum: u32, average: u32) -> Vec<u8> {
    full(b"esds", 0, 0, |w| {
        let specific = 2 + config.len();
        let decoder = 13 + specific;
        w.u8(0x03).u8((3 + 2 + decoder + 3) as u8).u16(0).u8(0);
        w.u8(0x04).u8(decoder as u8).u8(0x40).u8(0x15);
        w.u8((buffer >> 16) as u8).u16(buffer as u16);
        w.u32(maximum).u32(average);
        w.u8(0x05).u8(config.len() as u8).bytes(config);
        w.u8(0x06).u8(1).u8(2);
    })
}

const MATRIX: [u8; 36] = {
    let mut m = [0u8; 36];
    m[1] = 1;
    m[17] = 1;
    m[32] = 0x40;
    m
};

fn runs<T: Copy + PartialEq>(values: &[T]) -> Vec<(u32, T)> {
    let mut out: Vec<(u32, T)> = Vec::new();
    for &value in values {
        match out.last_mut() {
            Some((count, last)) if *last == value => *count += 1,
            _ => out.push((1, value)),
        }
    }
    out
}

fn sample_entry(entry: &StreamConfig) -> Vec<u8> {
    let prores = entry.codec.config_box().is_none();
    bx(entry.codec.sample_entry(), |w| {
        w.bytes(&[0; 6]).u16(1);
        if prores {
            w.u16(0).u16(0).bytes(b"appl").u32(0).u32(0x200);
        } else {
            w.bytes(&[0; 16]);
        }
        w.u16(entry.width).u16(entry.height);
        w.u32(0x0048_0000).u32(0x0048_0000).u32(0).u16(1);
        w.bytes(&[0; 32]).u16(0x18).i16(-1);
        if let Some(name) = entry.codec.config_box() {
            w.bytes(&bx(name, |w| {
                w.bytes(&entry.config);
            }));
        } else {
            w.bytes(&bx(b"fiel", |w| {
                w.u8(1).u8(0);
            }));
        }
        let c = entry.colour;
        w.bytes(&bx(b"colr", |w| {
            w.bytes(b"nclx")
                .u16(c.primaries)
                .u16(c.transfer)
                .u16(c.matrix);
            w.u8(u8::from(c.full_range) << 7);
        }));
    })
}

#[derive(Default)]
struct W(Vec<u8>);

impl W {
    fn u8(&mut self, v: u8) -> &mut Self {
        self.0.push(v);
        self
    }

    fn u16(&mut self, v: u16) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    fn i16(&mut self, v: i16) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    fn u32(&mut self, v: u32) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    fn i32(&mut self, v: i32) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    fn u64(&mut self, v: u64) -> &mut Self {
        self.bytes(&v.to_be_bytes())
    }

    fn bytes(&mut self, v: &[u8]) -> &mut Self {
        self.0.extend_from_slice(v);
        self
    }
}

fn bx(typ: &[u8; 4], body: impl FnOnce(&mut W)) -> Vec<u8> {
    let mut w = W::default();
    body(&mut w);
    let mut out = Vec::with_capacity(w.0.len() + 8);
    out.extend_from_slice(&(w.0.len() as u32 + 8).to_be_bytes());
    out.extend_from_slice(typ);
    out.extend_from_slice(&w.0);
    out
}

fn full(typ: &[u8; 4], version: u8, flags: u32, body: impl FnOnce(&mut W)) -> Vec<u8> {
    bx(typ, |w| {
        w.u32(u32::from(version) << 24 | flags);
        body(w);
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet_at(pts: vrf_encode::Rational) -> vrf_encode::Packet {
        vrf_encode::Packet {
            data: vec![0],
            pts,
            dts: pts,
            keyframe: true,
        }
    }

    #[test]
    fn a_packet_time_with_a_zero_term_or_a_huge_product_is_an_error_not_a_panic() {
        use vrf_encode::Rational;
        let timebase = Rational::new(1, 30);
        let zero_den = Sample::from_packet(packet_at(Rational::new(1, 0)), timebase, 1);
        assert!(
            zero_den
                .unwrap_err()
                .to_string()
                .contains("zero denominator")
        );
        let zero_base =
            Sample::from_packet(packet_at(Rational::new(1, 30)), Rational::new(0, 30), 1);
        assert!(zero_base.unwrap_err().to_string().contains("zero term"));
        let wide = Sample::from_packet(
            packet_at(Rational::new(i64::MAX, i64::MAX - 1)),
            Rational::new(i64::MAX, 30),
            1,
        );
        assert!(wide.unwrap_err().to_string().contains("not a whole tick"));
        let ok =
            Sample::from_packet(packet_at(Rational::new(i64::MAX, i64::MAX)), timebase, 1).unwrap();
        assert_eq!(ok.pts, 30);
    }

    #[test]
    fn audio_whose_edit_list_runs_past_its_packets_is_refused() {
        let dir = std::env::temp_dir().join(format!("vrf-mux-edit-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut muxer = Muxer::create(&dir.join("out.mov"), Container::Mov, 30).unwrap();
        let track = |priming, frames| AudioTrack {
            codec: AudioCodec::Aac {
                audio_specific_config: vec![0x11, 0x90],
                max_packet_bytes: 8,
            },
            sample_rate: 48_000,
            channels: 2,
            priming,
            frames,
            packets: vec![vec![0; 8]; 2],
        };
        let error = muxer.set_audio(track(1024, 1025)).unwrap_err().to_string();
        assert!(error.contains("runs past"), "{error}");
        muxer.set_audio(track(1024, 1024)).unwrap();
        drop(muxer);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn one_frame_muxer(path: &Path) -> Muxer {
        let mut muxer = Muxer::create(path, Container::Mov, 30).unwrap();
        muxer
            .start_chunk(StreamConfig {
                codec: Codec::ProRes422,
                width: 320,
                height: 192,
                colour: Colour::BT709,
                config: Vec::new(),
            })
            .unwrap();
        muxer
            .write(&Sample {
                data: vec![7; 64],
                pts: 0,
                dts: 0,
                duration: 1,
                keyframe: true,
            })
            .unwrap();
        muxer
    }

    #[test]
    fn a_failed_finish_leaves_no_file_under_the_real_name() {
        let dir = std::env::temp_dir().join(format!("vrf-mux-atomic-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.mov");

        fs::create_dir(&path).unwrap();
        assert!(one_frame_muxer(&path).finish().is_err());
        assert!(!dir.join("out.mov.part").exists());
        fs::remove_dir(&path).unwrap();

        one_frame_muxer(&path).finish().unwrap();
        assert!(path.is_file());
        assert!(!dir.join("out.mov.part").exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_dropped_muxer_leaves_the_previous_file_and_no_part() {
        let dir = std::env::temp_dir().join(format!("vrf-mux-drop-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.mov");
        fs::write(&path, b"previous").unwrap();
        let muxer = one_frame_muxer(&path);
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        drop(muxer);
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_file_over_four_gib_with_audio_gets_wide_offsets() {
        let dir = std::env::temp_dir().join(format!("vrf-mux-wide-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("out.mov");
        let mut muxer = Muxer::create(&path, Container::Mov, 30).unwrap();
        muxer
            .start_chunk(StreamConfig {
                codec: Codec::ProRes422,
                width: 320,
                height: 192,
                colour: Colour::BT709,
                config: Vec::new(),
            })
            .unwrap();
        for i in 0..40 {
            muxer
                .write(&Sample {
                    data: vec![0; 16],
                    pts: i,
                    dts: i,
                    duration: 1,
                    keyframe: true,
                })
                .unwrap();
        }
        muxer
            .set_audio(AudioTrack {
                codec: AudioCodec::Aac {
                    audio_specific_config: vec![0x11, 0x90],
                    max_packet_bytes: 8,
                },
                sample_rate: 48_000,
                channels: 2,
                priming: 0,
                frames: 63 * 1024,
                packets: vec![vec![0; 8]; 63],
            })
            .unwrap();
        muxer.close_chunk();
        muxer.mdat_len = u64::from(u32::MAX) + 1;

        let ftyp = muxer.ftyp();
        let (plan, _) = muxer.plan();
        let layout = muxer.layout(&ftyp, &plan, muxer.mdat_len + 63 * 8);
        drop(muxer);
        fs::remove_dir_all(&dir).unwrap();
        let layout = layout.unwrap();

        assert!(layout.wide);
        assert!(layout.moov.windows(4).any(|w| w == b"co64"));
        assert!(!layout.moov.windows(4).any(|w| w == b"stco"));
    }
}
