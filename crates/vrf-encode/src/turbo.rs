use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::avcc::AvcRecord;
use crate::videotoolbox::pool::{POOL_SIZE, PixelFormat, PixelPool, PoolBuffer};
use crate::videotoolbox::{VideoToolboxEncoder, capabilities};
use crate::x264::X264Encoder;
use crate::{Codec, Encoder, EncoderConfig, EncoderFrame, Packet, Rational, StreamInfo};

/// Frames VideoToolbox keeps in flight to reach its ceiling (`02` §2.3). With more than this
/// waiting, the renderer is outrunning the media engine.
const VT_HEADROOM: usize = 32;

/// Starting guesses for lane speed, replaced by measurements after a quarter second of work:
/// VideoToolbox H.264 runs about 480 Mpixel/s (`02` §2.1) and libx264 `veryfast` about half that.
const VT_PRIOR_PIXELS_PER_SECOND: f64 = 480e6;
const X264_PRIOR_SHARE: f64 = 0.5;

/// A renderer whose frames have arrived, over at least `ARRIVAL_WINDOW`, at under this share of
/// VideoToolbox's rate never gets the CPU lane: its bursts drain on the media engine before the
/// render ends, and the CPU it would take belongs to the pages.
const SLOW_ARRIVAL_SHARE: f64 = 0.75;
const ARRIVAL_WINDOW: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurboOptions {
    /// Frames per closed GOP. Each chunk starts with an IDR frame and goes whole to one lane.
    pub chunk_frames: u32,
    /// Threads for the libx264 lane; 0 lets libx264 choose, which is one and a half for each core,
    /// shared out when there are several encoders. Leave cores for the renderer.
    pub x264_threads: u32,
    /// Adds the libx264 lane (H.264 only).
    pub cpu_lane: bool,
    /// VideoToolbox sessions; `None` is the machine's `RecommendedParallelizationLimit`.
    pub vt_sessions: Option<usize>,
    /// Frames the VideoToolbox lane must have waiting before the CPU lane gets a chunk.
    pub vt_headroom: usize,
    /// Set when frames arrive as several runs at once instead of in order.
    pub runs: Option<Runs>,
}

/// A timeline of `total` frames cut into runs of `frames`, the last one shorter, of which up to
/// `parallel` arrive at the same time. Each run arrives in its own order, whatever the others do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Runs {
    pub total: u64,
    pub frames: u64,
    pub parallel: usize,
}

impl TurboOptions {
    /// Chunks of 60 frames up to 1080p and 30 above, which keeps the buffers a chunk holds under
    /// a gigabyte at 4K.
    pub fn for_frame(width: u32, height: u32) -> TurboOptions {
        let large = u64::from(width) * u64::from(height) > 1920 * 1088;
        TurboOptions {
            chunk_frames: if large { 30 } else { 60 },
            ..TurboOptions::default()
        }
    }
}

impl Default for TurboOptions {
    fn default() -> Self {
        TurboOptions {
            chunk_frames: 60,
            x264_threads: 0,
            cpu_lane: true,
            vt_sessions: None,
            vt_headroom: VT_HEADROOM,
            runs: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaneKind {
    VideoToolbox,
    X264,
}

/// How much of the timeline one lane was given.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaneStats {
    pub kind: LaneKind,
    pub chunks: u64,
    pub frames: u64,
}

enum LaneEncoder {
    VideoToolbox(Box<VideoToolboxEncoder>),
    X264(Box<X264Encoder>),
}

impl LaneEncoder {
    fn submit(&mut self, frame: EncoderFrame, pts: Rational, keyframe: bool) -> Result<()> {
        match self {
            LaneEncoder::VideoToolbox(e) => e.submit_keyframe(frame, pts, keyframe),
            LaneEncoder::X264(e) => e.submit_keyframe(frame, pts, keyframe),
        }
    }

    fn drain(&mut self) -> Result<Vec<Packet>> {
        match self {
            LaneEncoder::VideoToolbox(e) => e.drain(),
            LaneEncoder::X264(e) => e.drain(),
        }
    }

    fn flush(&mut self) -> Result<Vec<Packet>> {
        match self {
            LaneEncoder::VideoToolbox(e) => e.flush(),
            LaneEncoder::X264(e) => e.flush(),
        }
    }

    /// The packets of the chunk that just ended. libx264 holds dozens of frames until more come,
    /// and the next chunk may go to another lane. VideoToolbox holds only a few.
    fn release(&mut self) -> Result<Vec<Packet>> {
        match self {
            LaneEncoder::VideoToolbox(_) => Ok(Vec::new()),
            LaneEncoder::X264(e) => {
                let packets = e.flush()?;
                e.restart()?;
                Ok(packets)
            }
        }
    }

    fn stream_info(&self) -> Result<StreamInfo> {
        match self {
            LaneEncoder::VideoToolbox(e) => e.stream_info(),
            LaneEncoder::X264(e) => e.stream_info(),
        }
    }
}

enum Job {
    Frame {
        buffer: PoolBuffer,
        pts: Rational,
        keyframe: bool,
        ends_chunk: bool,
    },
    Flush(Sender<()>),
}

struct Ordered {
    next: u64,
    emitted: u64,
    pending: BTreeMap<u64, Packet>,
    ready: Vec<Packet>,
}

struct Shared {
    frame_rate: Rational,
    ordered: Mutex<Ordered>,
    video_toolbox_config: OnceLock<Vec<u8>>,
    error: OnceLock<String>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Ordered> {
        self.ordered.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn index(&self, time: Rational) -> u64 {
        let scaled = i128::from(time.num) * i128::from(self.frame_rate.num);
        (scaled / (i128::from(time.den) * i128::from(self.frame_rate.den))) as u64
    }

    fn push(&self, packets: Vec<Packet>) {
        let mut ordered = self.lock();
        for packet in packets {
            let index = self.index(packet.pts);
            ordered.pending.insert(index, packet);
        }
        loop {
            let next = ordered.next;
            let Some(packet) = ordered.pending.remove(&next) else {
                break;
            };
            ordered.ready.push(packet);
            ordered.next += 1;
            ordered.emitted += 1;
        }
    }

    fn fail(&self, message: String) {
        let _ = self.error.set(message);
    }

    fn verify(&self, submitted: u64) -> Result<()> {
        let ordered = self.lock();
        ensure!(
            ordered.pending.is_empty() && ordered.emitted == submitted,
            "{submitted} frames were submitted but {} came back in order with {} out of sequence",
            ordered.emitted,
            ordered.pending.len()
        );
        Ok(())
    }
}

struct LaneGuard<'a>(&'a Shared);

impl Drop for LaneGuard<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.fail("a lane thread panicked".to_string());
        }
    }
}

struct Counters {
    backlog: AtomicUsize,
    done: AtomicU64,
}

/// Runs reach a lane in any order, but its encoder wants times that increase. It gets the frames
/// numbered as they come, and each packet gets its frame's own time back.
struct Renumber {
    frame_duration: Rational,
    submitted: i64,
    waiting: VecDeque<Rational>,
}

impl Renumber {
    fn new(frame_rate: Rational) -> Renumber {
        Renumber {
            frame_duration: Rational::new(frame_rate.den, frame_rate.num),
            submitted: 0,
            waiting: VecDeque::new(),
        }
    }

    fn enter(&mut self, pts: Rational) -> Rational {
        self.waiting.push_back(pts);
        let time = Rational::new(
            self.submitted * self.frame_duration.num,
            self.frame_duration.den,
        );
        self.submitted += 1;
        time
    }

    fn leave(&mut self, packets: &mut [Packet]) {
        for packet in packets {
            if let Some(pts) = self.waiting.pop_front() {
                (packet.pts, packet.dts) = (pts, pts);
            }
        }
    }
}

fn run_lane(
    mut encoder: LaneEncoder,
    jobs: Receiver<Job>,
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    mut renumber: Option<Renumber>,
) {
    let output =
        |encoder: &LaneEncoder, renumber: &mut Option<Renumber>, mut packets: Vec<Packet>| {
            if packets.is_empty() {
                return;
            }
            if let Some(renumber) = renumber {
                renumber.leave(&mut packets);
            }
            if matches!(encoder, LaneEncoder::VideoToolbox(_))
                && shared.video_toolbox_config.get().is_none()
                && let Ok(info) = encoder.stream_info()
            {
                let _ = shared.video_toolbox_config.set(info.config);
            }
            counters.backlog.fetch_sub(packets.len(), Ordering::SeqCst);
            counters
                .done
                .fetch_add(packets.len() as u64, Ordering::SeqCst);
            shared.push(packets);
        };
    let fail = |error: anyhow::Error| shared.fail(format!("{error:#}"));
    let _guard = LaneGuard(&shared);
    let mut next = None;
    while let Some(job) = next.take().or_else(|| jobs.recv().ok()) {
        match job {
            Job::Frame {
                buffer,
                pts,
                keyframe,
                ends_chunk,
            } => {
                let pts = renumber
                    .as_mut()
                    .map_or(pts, |renumber| renumber.enter(pts));
                let result = encoder
                    .submit(EncoderFrame::PixelBuffer(buffer), pts, keyframe)
                    .and_then(|()| encoder.drain());
                match result {
                    Ok(packets) => output(&encoder, &mut renumber, packets),
                    Err(error) => fail(error),
                }
                if ends_chunk {
                    next = jobs.try_recv().ok();
                    if next.is_none() {
                        match encoder.release() {
                            Ok(packets) => output(&encoder, &mut renumber, packets),
                            Err(error) => fail(error),
                        }
                    }
                }
            }
            Job::Flush(done) => {
                match encoder.flush() {
                    Ok(packets) => output(&encoder, &mut renumber, packets),
                    Err(error) => fail(error),
                }
                let _ = done.send(());
            }
        }
    }
}

const RATE_WINDOW: Duration = Duration::from_millis(250);

/// A lane's throughput in frames per second while it has work, from windows of at least
/// `RATE_WINDOW` of busy time. A window in which fewer than `depth` frames were waiting shows how
/// fast frames came, not how fast the lane is, so it can raise the rate but not lower it.
struct Meter {
    rate: f64,
    depth: usize,
    starved: bool,
    measured: bool,
    sampled_at: Instant,
    backlog: usize,
    done: u64,
    window_done: u64,
    window_busy: Duration,
}

impl Meter {
    fn new(prior: f64, depth: usize) -> Meter {
        Meter {
            rate: prior,
            depth,
            starved: false,
            measured: false,
            sampled_at: Instant::now(),
            backlog: 0,
            done: 0,
            window_done: 0,
            window_busy: Duration::ZERO,
        }
    }

    fn sample(&mut self, now: Instant, backlog: usize, done: u64) {
        if self.backlog > 0 || backlog > 0 {
            self.window_busy += now - self.sampled_at;
        }
        self.starved |= backlog < self.depth;
        self.window_done += done - self.done;
        (self.sampled_at, self.backlog, self.done) = (now, backlog, done);
        if self.window_busy >= RATE_WINDOW {
            let window = self.window_done as f64 / self.window_busy.as_secs_f64();
            if self.starved {
                self.rate = self.rate.max(window);
            } else {
                self.rate = if self.measured {
                    (self.rate + window) / 2.0
                } else {
                    window
                };
                self.measured = true;
            }
            (self.window_done, self.window_busy, self.starved) = (0, Duration::ZERO, false);
        }
    }
}

struct LaneView {
    kind: LaneKind,
    backlog: usize,
    rate: f64,
}

fn arriving_slowly(elapsed: Duration, submitted: u64, pixels: f64) -> bool {
    elapsed >= ARRIVAL_WINDOW
        && (submitted as f64 / elapsed.as_secs_f64())
            < SLOW_ARRIVAL_SHARE * VT_PRIOR_PIXELS_PER_SECOND / pixels
}

fn choose_lane(lanes: &[LaneView], chunk_frames: u32, vt_headroom: usize, slow: bool) -> usize {
    let chunk = f64::from(chunk_frames);
    let finish = |i: usize| (lanes[i].backlog as f64 + chunk) / lanes[i].rate;
    let video_toolbox = (0..lanes.len())
        .filter(|&i| lanes[i].kind == LaneKind::VideoToolbox)
        .min_by(|&a, &b| finish(a).total_cmp(&finish(b)))
        .expect("a VideoToolbox lane exists");
    match lanes.iter().position(|l| l.kind == LaneKind::X264) {
        Some(cpu)
            if !slow
                && lanes[video_toolbox].backlog > vt_headroom
                && finish(cpu) < finish(video_toolbox) =>
        {
            cpu
        }
        _ => video_toolbox,
    }
}

struct Lane {
    kind: LaneKind,
    jobs: Option<Sender<Job>>,
    counters: Arc<Counters>,
    meter: Meter,
    thread: Option<JoinHandle<()>>,
    chunks: u64,
    frames: u64,
}

impl Lane {
    fn backlog(&self) -> usize {
        self.counters.backlog.load(Ordering::SeqCst)
    }

    fn done(&self) -> u64 {
        self.counters.done.load(Ordering::SeqCst)
    }
}

/// The frame a run continues with and the lane its current chunk went to.
struct Open {
    next: u64,
    lane: usize,
}

/// An H.264 or HEVC encoder that splits the timeline into closed-GOP chunks and runs them on
/// several encoders at once: VideoToolbox sessions (as many as the machine recommends) and, for
/// H.264, a libx264 lane on the CPU.
///
/// Frames come in order, as for any [`Encoder`]. The first frame of every chunk is an IDR frame
/// and the chunk goes whole to one lane, picked when it starts: the CPU lane gets it only when
/// VideoToolbox has more than a pipeline's worth of frames waiting and the CPU lane would finish
/// the chunk sooner, by the rates the lanes have shown, and frames have not been arriving well
/// below the media engine's rate. A renderer that is slower than the media engine therefore
/// never touches the CPU lane. Lanes buffer whole chunks, so
/// [`TurboEncoder::pool`] is larger than a single encoder's.
///
/// With [`TurboOptions::runs`] the frames of several runs arrive interleaved. There is then a
/// VideoToolbox session and a libx264 encoder for every run in progress, which share the media
/// engine and the CPU, and a lane takes no chunk while it is inside another run's. Chunks count
/// from the start of their run, so where the IDR frames are does not depend on how the runs were
/// interleaved.
///
/// Packets leave in presentation order with `dts` equal to `pts`, and the stream parameters are
/// one `avcC` that holds the SPS and PPS of every lane, so the file has one sample entry and the
/// muxer needs no special case. HEVC chunks come from VideoToolbox sessions only: mixing HEVC
/// encoders produced files that ffmpeg and AVFoundation cannot decode (`02` §3.3).
pub struct TurboEncoder {
    config: EncoderConfig,
    options: TurboOptions,
    shared: Arc<Shared>,
    lanes: Vec<Lane>,
    pool: PixelPool,
    first: Option<u64>,
    started: Option<Instant>,
    submitted: u64,
    open: Vec<Open>,
    engine: Meter,
    cpu: Meter,
    x264_record: Option<AvcRecord>,
    merged_config: OnceLock<Vec<u8>>,
}

fn spawn(
    kind: LaneKind,
    encoder: LaneEncoder,
    shared: &Arc<Shared>,
    prior: f64,
    renumber: Option<Renumber>,
) -> Lane {
    let (jobs, receiver) = channel();
    let counters = Arc::new(Counters {
        backlog: AtomicUsize::new(0),
        done: AtomicU64::new(0),
    });
    let thread = thread::Builder::new()
        .name(format!("turbo-{kind:?}"))
        .spawn({
            let (shared, counters) = (shared.clone(), counters.clone());
            move || run_lane(encoder, receiver, shared, counters, renumber)
        })
        .expect("spawning a lane thread");
    Lane {
        kind,
        jobs: Some(jobs),
        counters,
        meter: Meter::new(prior, 0),
        thread: Some(thread),
        chunks: 0,
        frames: 0,
    }
}

impl TurboEncoder {
    pub fn new(config: EncoderConfig) -> Result<TurboEncoder> {
        let options = TurboOptions::for_frame(config.width, config.height);
        TurboEncoder::with_options(config, options)
    }

    /// Buffers the lanes hold beyond what the renderer keeps in flight: a chunk for every
    /// VideoToolbox session after the first, and two for the CPU lane. The sessions of
    /// [`TurboOptions::runs`] take frames as they arrive and hold no chunks.
    pub fn lane_buffers(config: &EncoderConfig, options: &TurboOptions) -> Result<usize> {
        let cpu_lane = options.cpu_lane && config.codec == Codec::H264;
        if options.runs.is_some() {
            return Ok(options.chunk_frames as usize * if cpu_lane { 2 } else { 0 });
        }
        let sessions = match options.vt_sessions {
            Some(sessions) => sessions,
            None => capabilities(config.codec)?.parallelization_limit,
        };
        ensure!(sessions > 0, "turbo mode needs a VideoToolbox session");
        Ok(options.chunk_frames as usize * (sessions - 1 + if cpu_lane { 2 } else { 0 }))
    }

    pub fn with_options(config: EncoderConfig, options: TurboOptions) -> Result<TurboEncoder> {
        let format = if config.ten_bit {
            PixelFormat::P010
        } else {
            PixelFormat::Nv12
        };
        let size = POOL_SIZE + TurboEncoder::lane_buffers(&config, &options)?;
        let pool = PixelPool::with_colour(
            config.width as usize,
            config.height as usize,
            format,
            size,
            config.colour,
        )?;
        TurboEncoder::with_pool(config, options, pool)
    }

    /// Encodes frames from `pool`, which must hold the config's size and format and at least
    /// [`TurboEncoder::lane_buffers`] buffers more than the renderer keeps in flight.
    pub fn with_pool(
        config: EncoderConfig,
        options: TurboOptions,
        pool: PixelPool,
    ) -> Result<TurboEncoder> {
        ensure!(
            matches!(config.codec, Codec::H264 | Codec::Hevc) || options.runs.is_some(),
            "turbo mode chunks H.264 and HEVC; {:?} has its own engine",
            config.codec
        );
        ensure!(options.chunk_frames > 0, "chunks need at least one frame");
        let cpu_lane = options.cpu_lane && config.codec == Codec::H264;
        let sessions = match (options.runs, options.vt_sessions) {
            (Some(runs), _) => runs.parallel,
            (None, Some(sessions)) => sessions,
            (None, None) => capabilities(config.codec)?.parallelization_limit,
        };
        ensure!(sessions > 0, "turbo mode needs a VideoToolbox session");
        ensure!(
            options.runs.is_none_or(|runs| runs.frames > 0),
            "runs need at least one frame"
        );
        let session_limit = options.runs.map(|_| sessions).or(options.vt_sessions);
        let engines = capabilities(config.codec).map_or(1, |known| known.parallelization_limit);
        let renumber = || options.runs.map(|_| Renumber::new(config.frame_rate));
        let shared = Arc::new(Shared {
            frame_rate: config.frame_rate,
            ordered: Mutex::new(Ordered {
                next: 0,
                emitted: 0,
                pending: BTreeMap::new(),
                ready: Vec::new(),
            }),
            video_toolbox_config: OnceLock::new(),
            error: OnceLock::new(),
        });
        let pixels = f64::from(config.width) * f64::from(config.height);
        let video_toolbox_prior = VT_PRIOR_PIXELS_PER_SECOND / pixels;
        let mut lanes = Vec::new();
        for _ in 0..sessions {
            let mut lane_config = config.clone();
            lane_config.keyframe_interval = options.chunk_frames;
            let encoder = VideoToolboxEncoder::with_pool(lane_config, pool.clone(), session_limit)?;
            lanes.push(spawn(
                LaneKind::VideoToolbox,
                LaneEncoder::VideoToolbox(Box::new(encoder)),
                &shared,
                video_toolbox_prior,
                renumber(),
            ));
        }
        let mut x264_record = None;
        let cpu_lanes = match options.runs {
            _ if !cpu_lane => 0,
            Some(runs) => runs.parallel,
            None => 1,
        };
        let threads = match (options.x264_threads, thread::available_parallelism()) {
            (0, Ok(cores)) if cpu_lanes > 1 => {
                (cores.get() * 3 / 2).div_ceil(cpu_lanes).max(2) as u32
            }
            (threads, _) => threads,
        };
        for _ in 0..cpu_lanes {
            let mut lane_config = config.clone();
            lane_config.keyframe_interval = options.chunk_frames;
            let encoder = X264Encoder::new(lane_config, threads)?;
            x264_record = Some(AvcRecord::parse(&encoder.stream_info()?.config)?);
            lanes.push(spawn(
                LaneKind::X264,
                LaneEncoder::X264(Box::new(encoder)),
                &shared,
                video_toolbox_prior * X264_PRIOR_SHARE,
                renumber(),
            ));
        }
        Ok(TurboEncoder {
            config,
            options,
            shared,
            lanes,
            pool,
            first: None,
            started: None,
            submitted: 0,
            open: Vec::new(),
            engine: Meter::new(video_toolbox_prior * engines as f64, VT_HEADROOM),
            cpu: Meter::new(video_toolbox_prior * X264_PRIOR_SHARE, VT_HEADROOM),
            x264_record,
            merged_config: OnceLock::new(),
        })
    }

    /// The pool to render into. It holds more buffers than a single encoder's, because every
    /// lane keeps up to a chunk of frames waiting.
    pub fn pool(&self) -> &PixelPool {
        &self.pool
    }

    pub fn lane_stats(&self) -> Vec<LaneStats> {
        self.lanes
            .iter()
            .map(|lane| LaneStats {
                kind: lane.kind,
                chunks: lane.chunks,
                frames: lane.frames,
            })
            .collect()
    }

    fn check(&self) -> Result<()> {
        match self.shared.error.get() {
            Some(error) => bail!("{error}"),
            None => Ok(()),
        }
    }

    fn pick(&self) -> usize {
        let pixels = f64::from(self.config.width) * f64::from(self.config.height);
        let slow = self
            .started
            .is_some_and(|started| arriving_slowly(started.elapsed(), self.submitted, pixels));
        let choose = |views: &[LaneView]| {
            choose_lane(
                views,
                self.options.chunk_frames,
                self.options.vt_headroom,
                slow,
            )
        };
        let view = |lane: &Lane| LaneView {
            kind: lane.kind,
            backlog: lane.backlog(),
            rate: lane.meter.rate,
        };
        if self.options.runs.is_none() {
            return choose(&self.lanes.iter().map(view).collect::<Vec<_>>());
        }
        let cpu = !slow
            && self.lanes.iter().any(|lane| lane.kind == LaneKind::X264)
            && self.group(LaneKind::VideoToolbox).0 > self.options.vt_headroom
            && self.finish(LaneKind::X264, &self.cpu)
                < self.finish(LaneKind::VideoToolbox, &self.engine);
        let kind = if cpu {
            LaneKind::X264
        } else {
            LaneKind::VideoToolbox
        };
        (0..self.lanes.len())
            .filter(|&lane| self.lanes[lane].kind == kind && self.promised(lane) == 0)
            .min_by_key(|&lane| self.lanes[lane].backlog())
            .expect("there is a lane of each kind for every run in progress")
    }

    /// Frames of the chunk `lane` is inside that have not arrived.
    fn promised(&self, lane: usize) -> usize {
        self.open
            .iter()
            .filter(|open| open.lane == lane)
            .map(|open| {
                (open.next..)
                    .take_while(|&index| !self.starts_chunk(index) && !self.ends_run(index - 1))
                    .count()
            })
            .sum()
    }

    /// Frames waiting in the lanes of `kind`, and frames they have returned.
    fn group(&self, kind: LaneKind) -> (usize, u64) {
        self.lanes
            .iter()
            .filter(|lane| lane.kind == kind)
            .fold((0, 0), |(backlog, done), lane| {
                (backlog + lane.backlog(), done + lane.done())
            })
    }

    /// When the lanes of `kind`, which share one engine or the CPU, would finish another chunk.
    fn finish(&self, kind: LaneKind, meter: &Meter) -> f64 {
        let promised: usize = (0..self.lanes.len())
            .filter(|&lane| self.lanes[lane].kind == kind)
            .map(|lane| self.promised(lane))
            .sum();
        let frames = self.group(kind).0 + promised + self.options.chunk_frames as usize;
        frames as f64 / meter.rate
    }

    fn starts_run(&self, index: u64) -> bool {
        let at = index - self.first.unwrap_or(index);
        self.options
            .runs
            .map_or(at == 0, |runs| at.is_multiple_of(runs.frames))
    }

    fn ends_run(&self, index: u64) -> bool {
        self.starts_run(index + 1)
            || self
                .options
                .runs
                .is_some_and(|runs| index + 1 >= runs.total)
    }

    fn starts_chunk(&self, index: u64) -> bool {
        let at = index - self.first.unwrap_or(index);
        self.options
            .runs
            .map_or(at, |runs| at % runs.frames)
            .is_multiple_of(u64::from(self.options.chunk_frames))
    }

    /// Takes the run that `index` continues out of `open`, if `index` does not start one.
    fn continued(&mut self, index: u64) -> Result<Option<Open>> {
        if self.starts_run(index) {
            if let Some(runs) = self.options.runs {
                ensure!(
                    self.open.len() < runs.parallel,
                    "frame {index} starts a run while {} are in progress",
                    self.open.len()
                );
            }
            return Ok(None);
        }
        let Some(at) = self.open.iter().position(|open| open.next == index) else {
            let expected: Vec<_> = self.open.iter().map(|open| open.next).collect();
            bail!("frame {index} is out of order; expected one of {expected:?}");
        };
        Ok(Some(self.open.swap_remove(at)))
    }

    fn index_of(&self, pts: Rational) -> Result<u64> {
        let rate = self.config.frame_rate;
        let scaled = i128::from(pts.num) * i128::from(rate.num);
        let step = i128::from(pts.den) * i128::from(rate.den);
        ensure!(
            scaled >= 0 && scaled % step == 0,
            "{}/{} s is not a whole frame at {}/{} fps",
            pts.num,
            pts.den,
            rate.num,
            rate.den
        );
        u64::try_from(scaled / step).context("frame index out of range")
    }
}

impl Encoder for TurboEncoder {
    fn submit(&mut self, frame: EncoderFrame, pts: Rational) -> Result<()> {
        self.check()?;
        let EncoderFrame::PixelBuffer(buffer) = frame;
        let index = self.index_of(pts)?;
        let now = Instant::now();
        let (backlog, done) = self.group(LaneKind::VideoToolbox);
        self.engine.sample(now, backlog, done);
        let (backlog, done) = self.group(LaneKind::X264);
        self.cpu.sample(now, backlog, done);
        for lane in &mut self.lanes {
            let (backlog, done) = (lane.backlog(), lane.done());
            lane.meter.sample(now, backlog, done);
        }
        if self.first.is_none() {
            let first = if self.options.runs.is_some() {
                0
            } else {
                index
            };
            self.shared.lock().next = first;
            self.first = Some(first);
        }
        self.started.get_or_insert_with(Instant::now);
        ensure!(
            self.first.is_some_and(|first| index >= first),
            "frame {index} is out of order; it comes before the first one"
        );
        let continued = self.continued(index)?;
        let keyframe = self.starts_chunk(index);
        let current = match continued {
            Some(open) if !keyframe => open.lane,
            _ => {
                let lane = self.pick();
                self.lanes[lane].chunks += 1;
                lane
            }
        };
        let ends_run = self.ends_run(index);
        let ends_chunk = ends_run || self.starts_chunk(index + 1);
        if !ends_run {
            self.open.push(Open {
                next: index + 1,
                lane: current,
            });
        }
        self.submitted += 1;
        let lane = &mut self.lanes[current];
        lane.frames += 1;
        lane.counters.backlog.fetch_add(1, Ordering::SeqCst);
        lane.jobs
            .as_ref()
            .expect("lanes run until the encoder drops")
            .send(Job::Frame {
                buffer,
                pts,
                keyframe,
                ends_chunk,
            })
            .map_err(|_| anyhow::anyhow!("a lane stopped: {:?}", self.shared.error.get()))
    }

    fn drain(&mut self) -> Result<Vec<Packet>> {
        self.check()?;
        Ok(std::mem::take(&mut self.shared.lock().ready))
    }

    fn flush(&mut self) -> Result<Vec<Packet>> {
        let waits: Vec<_> = self
            .lanes
            .iter()
            .map(|lane| {
                let (done, wait) = channel();
                let sent = lane
                    .jobs
                    .as_ref()
                    .expect("lanes run until the encoder drops")
                    .send(Job::Flush(done));
                (sent.is_ok(), wait)
            })
            .collect();
        for (sent, wait) in waits {
            if sent {
                let _ = wait.recv();
            }
        }
        let packets = self.drain()?;
        self.shared.verify(self.submitted)?;
        Ok(packets)
    }

    fn stream_info(&self) -> Result<StreamInfo> {
        let video_toolbox = self
            .shared
            .video_toolbox_config
            .get()
            .context("no frame was encoded")?;
        let config = match (&self.x264_record, self.merged_config.get()) {
            (_, Some(merged)) => merged.clone(),
            (Some(x264), None) => {
                let mut record = AvcRecord::parse(video_toolbox)?;
                record.merge(x264)?;
                self.merged_config.get_or_init(|| record.to_bytes()).clone()
            }
            (None, None) => video_toolbox.clone(),
        };
        Ok(StreamInfo {
            codec: self.config.codec,
            width: self.config.width,
            height: self.config.height,
            colour: self.config.colour,
            timebase: Rational::new(1, self.config.frame_rate.num),
            config,
        })
    }

    fn finish(mut self) -> Result<StreamInfo> {
        let undrained = self.flush()?.len();
        ensure!(
            undrained == 0,
            "finish found {undrained} undrained packets; drain after flush"
        );
        self.stream_info()
    }
}

impl Drop for TurboEncoder {
    fn drop(&mut self) {
        for lane in &mut self.lanes {
            lane.jobs = None;
        }
        for lane in &mut self.lanes {
            if let Some(thread) = lane.thread.take() {
                let _ = thread.join();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shared(first: u64) -> Shared {
        Shared {
            frame_rate: Rational::new(30, 1),
            ordered: Mutex::new(Ordered {
                next: first,
                emitted: 0,
                pending: BTreeMap::new(),
                ready: Vec::new(),
            }),
            video_toolbox_config: OnceLock::new(),
            error: OnceLock::new(),
        }
    }

    fn packet(index: i64) -> Packet {
        let pts = Rational::new(index, 30);
        Packet {
            data: vec![index as u8],
            pts,
            dts: pts,
            keyframe: false,
        }
    }

    fn pts_of(shared: &Shared) -> Vec<i64> {
        std::mem::take(&mut shared.lock().ready)
            .iter()
            .map(|p| p.pts.num)
            .collect()
    }

    #[test]
    fn packets_leave_in_order_however_the_lanes_deliver_them() {
        let shared = shared(0);
        shared.push(vec![packet(3), packet(4)]);
        assert!(pts_of(&shared).is_empty());
        shared.push(vec![packet(1), packet(0)]);
        assert_eq!(pts_of(&shared), [0, 1]);
        shared.push(vec![packet(2)]);
        assert_eq!(pts_of(&shared), [2, 3, 4]);
        shared.verify(5).unwrap();
    }

    #[test]
    fn a_gap_in_the_indexes_fails_verification() {
        let shared = shared(0);
        shared.push(vec![packet(0), packet(1), packet(3), packet(4)]);
        assert_eq!(pts_of(&shared), [0, 1]);
        let error = shared.verify(5).unwrap_err().to_string();
        assert!(
            error.contains("2 came back in order with 2 out of sequence"),
            "{error}"
        );
    }

    #[test]
    fn a_lost_trailing_packet_fails_verification() {
        let shared = shared(10);
        shared.push(vec![packet(10), packet(11)]);
        assert!(shared.verify(3).is_err());
        shared.verify(2).unwrap();
    }

    #[test]
    fn a_repeated_index_does_not_hide_a_lost_frame() {
        let shared = shared(0);
        shared.push(vec![packet(1), packet(1)]);
        shared.push(vec![packet(0)]);
        assert_eq!(pts_of(&shared), [0, 1]);
        assert!(shared.verify(3).is_err());
    }

    #[test]
    fn a_packet_behind_the_cursor_fails_verification() {
        let shared = shared(0);
        shared.push(vec![packet(0), packet(1)]);
        shared.push(vec![packet(0)]);
        assert!(shared.verify(2).is_err());
    }

    #[test]
    fn a_panicking_lane_thread_records_a_failure() {
        let shared = Arc::new(shared(0));
        let lane = shared.clone();
        let joined = thread::spawn(move || {
            let _guard = LaneGuard(&lane);
            panic!("lane");
        })
        .join();
        assert!(joined.is_err());
        assert_eq!(
            shared.error.get().map(String::as_str),
            Some("a lane thread panicked")
        );
    }

    #[test]
    fn a_lane_thread_that_returns_records_nothing() {
        let shared = Arc::new(shared(0));
        let lane = shared.clone();
        thread::spawn(move || {
            let _guard = LaneGuard(&lane);
        })
        .join()
        .unwrap();
        assert!(shared.error.get().is_none());
    }

    fn lanes(video_toolbox_backlog: usize) -> Vec<LaneView> {
        vec![
            LaneView {
                kind: LaneKind::VideoToolbox,
                backlog: video_toolbox_backlog,
                rate: 100.0,
            },
            LaneView {
                kind: LaneKind::X264,
                backlog: 0,
                rate: 50.0,
            },
        ]
    }

    #[test]
    fn the_cpu_lane_takes_a_chunk_when_videotoolbox_is_backed_up_and_it_would_finish_sooner() {
        assert_eq!(choose_lane(&lanes(100), 30, 32, false), 1);
    }

    #[test]
    fn slow_arrival_keeps_the_cpu_lane_idle_however_backed_up_videotoolbox_is() {
        assert_eq!(choose_lane(&lanes(100), 30, 32, true), 0);
    }

    #[test]
    fn the_cpu_lane_waits_for_the_headroom_and_for_a_sooner_finish() {
        assert_eq!(choose_lane(&lanes(32), 30, 32, false), 0);
        assert_eq!(choose_lane(&lanes(33), 30, 32, false), 1);
        let mut busy_cpu = lanes(100);
        busy_cpu[1].backlog = 400;
        assert_eq!(choose_lane(&busy_cpu, 30, 32, false), 0);
    }

    #[test]
    fn videotoolbox_chunks_go_to_the_session_that_finishes_first() {
        let mut views = lanes(0);
        views.insert(
            1,
            LaneView {
                kind: LaneKind::VideoToolbox,
                backlog: 10,
                rate: 100.0,
            },
        );
        views[0].backlog = 50;
        assert_eq!(choose_lane(&views, 30, 1000, false), 1);
    }

    #[test]
    fn arrival_is_slow_only_after_the_window_and_below_the_share_of_the_media_engine_rate() {
        let pixels = 1920.0 * 1080.0;
        let engine_rate = VT_PRIOR_PIXELS_PER_SECOND / pixels;
        let seconds = 2.0;
        let fast = (engine_rate * seconds) as u64;
        let slow = (engine_rate * seconds * (SLOW_ARRIVAL_SHARE - 0.1)) as u64;
        let elapsed = Duration::from_secs_f64(seconds);
        assert!(!arriving_slowly(elapsed, fast, pixels));
        assert!(arriving_slowly(elapsed, slow, pixels));
        assert!(!arriving_slowly(
            ARRIVAL_WINDOW - Duration::from_millis(1),
            0,
            pixels
        ));
    }

    #[test]
    fn a_starved_lane_does_not_look_slow() {
        let run = |backlog: usize| {
            let mut meter = Meter::new(200.0, 32);
            let start = meter.sampled_at;
            for step in 0..=60u64 {
                meter.sample(start + Duration::from_millis(step * 10), backlog, step / 2);
            }
            meter.rate
        };
        assert_eq!(run(4), 200.0);
        assert!((run(40) - 50.0).abs() < 5.0, "{}", run(40));
    }
}
