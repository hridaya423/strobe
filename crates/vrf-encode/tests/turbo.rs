#![cfg(target_os = "macos")]

use std::ptr::null_mut;
use std::sync::{Mutex, MutexGuard};
use std::thread::sleep;
use std::time::Duration;

use anyhow::Result;
use objc2_io_surface::IOSurfaceLockOptions;
use vrf_encode::turbo::{LaneKind, Runs, TurboEncoder, TurboOptions};
use vrf_encode::videotoolbox::VideoToolboxEncoder;
use vrf_encode::videotoolbox::pool::{PixelFormat, PixelPool, PoolBuffer};
use vrf_encode::x264::X264Encoder;
use vrf_encode::{
    Codec, ColourSpace, Encoder, EncoderConfig, EncoderFrame, Matrix, Packet, Range, Rational,
};

const WIDTH: usize = 640;
const HEIGHT: usize = 360;
const RATE: Rational = Rational::new(30, 1);

static ENGINE: Mutex<()> = Mutex::new(());

fn engine() -> MutexGuard<'static, ()> {
    ENGINE.lock().unwrap_or_else(|e| e.into_inner())
}

fn hash(v: u32) -> u32 {
    let mut x = v;
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846ca68b);
    x ^ (x >> 16)
}

fn fill(buffer: &PoolBuffer, index: usize) {
    let surface = buffer.surface();
    unsafe { surface.lock(IOSurfaceLockOptions::empty(), null_mut()) };
    for plane in 0..2 {
        let rows = surface.height_of_plane(plane);
        let stride = surface.bytes_per_row_of_plane(plane);
        let base = surface.base_address_of_plane(plane).as_ptr().cast::<u8>();
        let bytes = unsafe { std::slice::from_raw_parts_mut(base, stride * rows) };
        for (y, line) in bytes.chunks_mut(stride).enumerate() {
            for (x, byte) in line.iter_mut().enumerate() {
                let noise = (hash((x + y * stride + index * 7919) as u32) & 7) as usize;
                *byte = if plane == 0 {
                    let inside = x.abs_diff(40 + index * 5 % 500) < 60 && y.abs_diff(180) < 50;
                    let ramp = 40 + (x * 150 / WIDTH + y * 40 / HEIGHT + index * 2) % 150;
                    (if inside { 220 } else { ramp } + noise) as u8
                } else {
                    (110 + (x / 2 + index) % 40 + noise) as u8
                };
            }
        }
    }
    unsafe { surface.unlock(IOSurfaceLockOptions::empty(), null_mut()) };
}

fn config(codec: Codec) -> EncoderConfig {
    EncoderConfig::new(codec, WIDTH as u32, HEIGHT as u32, RATE)
}

fn time(index: usize) -> Rational {
    Rational::new(index as i64, 30)
}

fn nal_types(packet: &Packet) -> Vec<u8> {
    let mut rest = packet.data.as_slice();
    let mut types = Vec::new();
    while !rest.is_empty() {
        let size = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
        types.push(rest[4] & 0x1f);
        rest = &rest[4 + size..];
    }
    types
}

fn feed(
    encoder: &mut impl Encoder,
    pool: &PixelPool,
    frames: usize,
    pause: Duration,
) -> Result<Vec<Packet>> {
    let mut packets = Vec::new();
    for index in 0..frames {
        let buffer = pool.acquire()?;
        fill(&buffer, index);
        encoder.submit(EncoderFrame::PixelBuffer(buffer), time(index))?;
        packets.extend(encoder.drain()?);
        sleep(pause);
    }
    packets.extend(encoder.flush()?);
    Ok(packets)
}

fn turbo_options(chunk_frames: u32) -> TurboOptions {
    TurboOptions {
        chunk_frames,
        x264_threads: 4,
        vt_headroom: 0,
        ..TurboOptions::default()
    }
}

fn assert_in_order(packets: &[Packet], frames: usize) {
    assert_eq!(packets.len(), frames);
    for (index, packet) in packets.iter().enumerate() {
        assert_eq!(packet.pts, time(index), "packet {index} pts");
        assert_eq!(packet.dts, packet.pts, "packet {index} dts");
    }
}

#[test]
fn the_x264_lane_encodes_in_order_and_obeys_a_forced_keyframe() {
    let _engine = engine();
    let mut encoder = X264Encoder::new(config(Codec::H264), 4).unwrap();
    let pool = PixelPool::with_size(
        WIDTH,
        HEIGHT,
        vrf_encode::videotoolbox::pool::PixelFormat::Nv12,
        8,
    )
    .unwrap();
    let mut packets = Vec::new();
    for index in 0..45 {
        let buffer = pool.acquire().unwrap();
        fill(&buffer, index);
        encoder
            .submit_keyframe(EncoderFrame::PixelBuffer(buffer), time(index), index == 20)
            .unwrap();
        packets.extend(encoder.drain().unwrap());
    }
    packets.extend(encoder.flush().unwrap());
    assert_in_order(&packets, 45);
    let keyframes: Vec<_> = (0..45).filter(|&i| packets[i].keyframe).collect();
    assert_eq!(keyframes, [0, 20]);
    assert!(nal_types(&packets[20]).contains(&5));
    assert!(!nal_types(&packets[21]).contains(&5));
    let info = encoder.finish().unwrap();
    assert_eq!(info.codec, Codec::H264);
    assert_eq!(info.config[0], 1);
}

#[test]
fn the_x264_lane_rejects_other_codecs_odd_sizes_and_ten_bit() {
    assert!(X264Encoder::new(config(Codec::Hevc), 0).is_err());
    let mut odd = config(Codec::H264);
    odd.width = 641;
    assert!(X264Encoder::new(odd, 0).is_err());
    let mut ten = config(Codec::H264);
    ten.ten_bit = true;
    assert!(X264Encoder::new(ten, 0).is_err());
}

#[test]
fn turbo_h264_returns_every_frame_in_order_with_an_idr_at_each_chunk_start() {
    let _engine = engine();
    let mut encoder = TurboEncoder::with_options(config(Codec::H264), turbo_options(30)).unwrap();
    let pool = encoder.pool().clone();
    let packets = feed(&mut encoder, &pool, 300, Duration::ZERO).unwrap();
    assert_in_order(&packets, 300);
    for chunk in 0..10 {
        let first = &packets[chunk * 30];
        assert!(first.keyframe, "chunk {chunk} does not start on a keyframe");
        assert!(nal_types(first).contains(&5), "chunk {chunk} has no IDR");
    }
    let stats = encoder.lane_stats();
    assert_eq!(stats.iter().map(|l| l.chunks).sum::<u64>(), 10);
    assert_eq!(stats.iter().map(|l| l.frames).sum::<u64>(), 300);
    let info = encoder.finish().unwrap();
    let record = parse_avcc(&info.config);
    assert_eq!(record.0, 2, "one SPS per lane");
    assert_eq!(record.1, 2, "one PPS per lane");
}

fn parse_avcc(config: &[u8]) -> (usize, usize) {
    assert_eq!(config[0], 1);
    let mut at = 6;
    for _ in 0..(config[5] & 31) {
        at += 2 + u16::from_be_bytes([config[at], config[at + 1]]) as usize;
    }
    let pps = config[at] as usize;
    ((config[5] & 31) as usize, pps)
}

#[test]
fn turbo_hevc_uses_videotoolbox_chunks_only() {
    let _engine = engine();
    let mut encoder = TurboEncoder::with_options(config(Codec::Hevc), turbo_options(30)).unwrap();
    assert!(
        encoder
            .lane_stats()
            .iter()
            .all(|l| l.kind == LaneKind::VideoToolbox)
    );
    let pool = encoder.pool().clone();
    let packets = feed(&mut encoder, &pool, 120, Duration::ZERO).unwrap();
    assert_in_order(&packets, 120);
    for chunk in 0..4 {
        assert!(packets[chunk * 30].keyframe, "chunk {chunk}");
    }
    let info = encoder.finish().unwrap();
    assert_eq!(info.codec, Codec::Hevc);
    assert!(!info.config.is_empty());
}

#[test]
fn frames_must_arrive_in_order_on_whole_frame_times() {
    let _engine = engine();
    let mut encoder = TurboEncoder::with_options(config(Codec::H264), turbo_options(30)).unwrap();
    let pool = encoder.pool().clone();
    let buffer = pool.acquire().unwrap();
    fill(&buffer, 0);
    encoder
        .submit(EncoderFrame::PixelBuffer(buffer.clone()), time(0))
        .unwrap();
    let skipped = encoder.submit(EncoderFrame::PixelBuffer(buffer.clone()), time(2));
    assert!(skipped.unwrap_err().to_string().contains("out of order"));
    let between = encoder.submit(EncoderFrame::PixelBuffer(buffer), Rational::new(1, 60));
    assert!(between.unwrap_err().to_string().contains("whole frame"));
}

#[test]
fn turbo_rejects_codecs_with_their_own_engine() {
    assert!(TurboEncoder::new(config(Codec::ProRes422)).is_err());
}

fn halftone(x: usize, y: usize, index: usize) -> u8 {
    let dots = ((x + index * 3) as f64 * 0.9).sin() * (y as f64 * 0.9).sin();
    let noise = (hash((x + y * WIDTH + index * 7919) as u32) & 7) as f64 - 4.0;
    (128.0 + 90.0 * dots + noise).round().clamp(0.0, 255.0) as u8
}

fn fill_with(buffer: &PoolBuffer, index: usize, luma: &dyn Fn(usize, usize, usize) -> u8) {
    let surface = buffer.surface();
    unsafe { surface.lock(IOSurfaceLockOptions::empty(), null_mut()) };
    for plane in 0..2 {
        let rows = surface.height_of_plane(plane);
        let stride = surface.bytes_per_row_of_plane(plane);
        let base = surface.base_address_of_plane(plane).as_ptr().cast::<u8>();
        let bytes = unsafe { std::slice::from_raw_parts_mut(base, stride * rows) };
        for (y, line) in bytes.chunks_mut(stride).enumerate() {
            for (x, byte) in line.iter_mut().enumerate() {
                *byte = if plane == 0 { luma(x, y, index) } else { 128 };
            }
        }
    }
    unsafe { surface.unlock(IOSurfaceLockOptions::empty(), null_mut()) };
}

fn annex_b(packets: &[Packet], avcc: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 6;
    for _ in 0..(avcc[5] & 31) {
        let size = u16::from_be_bytes([avcc[at], avcc[at + 1]]) as usize;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[at + 2..at + 2 + size]);
        at += 2 + size;
    }
    let pps = avcc[at] as usize;
    at += 1;
    for _ in 0..pps {
        let size = u16::from_be_bytes([avcc[at], avcc[at + 1]]) as usize;
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&avcc[at + 2..at + 2 + size]);
        at += 2 + size;
    }
    for packet in packets {
        let mut rest = packet.data.as_slice();
        while !rest.is_empty() {
            let size = u32::from_be_bytes(rest[..4].try_into().unwrap()) as usize;
            out.extend_from_slice(&[0, 0, 0, 1]);
            out.extend_from_slice(&rest[4..4 + size]);
            rest = &rest[4 + size..];
        }
    }
    out
}

fn over_eight(
    encoder: &mut impl Encoder,
    pool: &PixelPool,
    frames: usize,
    name: &str,
    luma: &dyn Fn(usize, usize, usize) -> u8,
) -> Result<f64> {
    let mut packets = Vec::new();
    for index in 0..frames {
        let buffer = pool.acquire()?;
        fill_with(&buffer, index, luma);
        encoder.submit(EncoderFrame::PixelBuffer(buffer), time(index))?;
        packets.extend(encoder.drain()?);
    }
    packets.extend(encoder.flush()?);
    assert_in_order(&packets, frames);
    let info = encoder.stream_info()?;
    let stream = std::env::temp_dir().join(format!("vrf-lane-{name}-{}.h264", std::process::id()));
    std::fs::write(&stream, annex_b(&packets, &info.config))?;
    let output = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&stream)
        .args(["-pix_fmt", "yuv420p", "-f", "rawvideo", "-"])
        .output()?;
    std::fs::remove_file(&stream)?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout.len(), frames * WIDTH * HEIGHT * 3 / 2);
    let mut over = 0usize;
    for (index, frame) in output.stdout.chunks(WIDTH * HEIGHT * 3 / 2).enumerate() {
        for (at, decoded) in frame[..WIDTH * HEIGHT].iter().enumerate() {
            if decoded.abs_diff(luma(at % WIDTH, at / WIDTH, index)) > 8 {
                over += 1;
            }
        }
    }
    Ok(over as f64 / (frames * WIDTH * HEIGHT) as f64)
}

fn lanes_over_eight(
    config: EncoderConfig,
    luma: &dyn Fn(usize, usize, usize) -> u8,
    frames: usize,
) -> (f64, f64) {
    let mut vt = VideoToolboxEncoder::new(config.clone()).unwrap();
    let pool = vt.pool().clone();
    let vt_over = over_eight(&mut vt, &pool, frames, "vt", luma).unwrap();
    let mut x264 = X264Encoder::new(config, 4).unwrap();
    let pool = PixelPool::with_size(WIDTH, HEIGHT, PixelFormat::Nv12, 8).unwrap();
    let x264_over = over_eight(&mut x264, &pool, frames, "x264", luma).unwrap();
    eprintln!("over 8: VideoToolbox {vt_over:.5}, x264 {x264_over:.5}");
    (vt_over, x264_over)
}

#[test]
fn the_cpu_lane_holds_fine_detail_as_well_as_videotoolbox() {
    let _engine = engine();
    let (vt_over, x264_over) = lanes_over_eight(config(Codec::H264), &halftone, 60);
    assert!(
        x264_over <= vt_over * 1.25 + 0.0005,
        "the x264 lane has {x264_over} of its luma over 8 against VideoToolbox's {vt_over}"
    );
}

fn static_text_luma() -> Vec<u8> {
    let png = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/frames/static-text.png");
    let output = std::process::Command::new("ffmpeg")
        .args(["-v", "error", "-i", png, "-vf"])
        .arg("scale=out_color_matrix=bt601:out_range=pc:flags=accurate_rnd+full_chroma_int,format=yuvj420p")
        .args(["-f", "rawvideo", "-"])
        .output()
        .unwrap();
    assert!(output.status.success());
    output.stdout[..WIDTH * HEIGHT].to_vec()
}

#[test]
fn the_cpu_lane_keeps_the_top_edge_of_text_on_a_page_that_holds_still() {
    let _engine = engine();
    let luma = static_text_luma();
    let mut config = config(Codec::H264);
    config.colour = ColourSpace {
        matrix: Matrix::Bt601,
        range: Range::Full,
    };
    let (vt_over, x264_over) = lanes_over_eight(config, &|x, y, _| luma[y * WIDTH + x], 1);
    assert!(
        x264_over <= vt_over + 0.0005,
        "the x264 lane has {x264_over} of its luma over 8 against VideoToolbox's {vt_over}"
    );
}

fn interleaved(total: usize, run: usize, parallel: usize, order: &[usize]) -> Vec<usize> {
    let mut waiting = order.iter().copied();
    let mut active: Vec<_> = waiting
        .by_ref()
        .take(parallel)
        .map(|r| r * run..((r + 1) * run).min(total))
        .collect();
    let mut frames = Vec::new();
    let mut turn = 0;
    while !active.is_empty() {
        turn += 1;
        let at = hash(turn) as usize % active.len();
        frames.extend(active[at].by_ref().take(1 + hash(turn) as usize / 7 % 9));
        if active[at].is_empty() {
            active.swap_remove(at);
            active.extend(waiting.next().map(|r| r * run..((r + 1) * run).min(total)));
        }
    }
    frames
}

fn encode_runs(
    codec: Codec,
    options: TurboOptions,
    frames: &[usize],
) -> (Vec<Packet>, Vec<(LaneKind, u64)>) {
    let mut encoder = TurboEncoder::with_options(config(codec), options).unwrap();
    let pool = encoder.pool().clone();
    let mut packets = Vec::new();
    for &index in frames {
        let buffer = pool.acquire().unwrap();
        fill(&buffer, index);
        encoder
            .submit(EncoderFrame::PixelBuffer(buffer), time(index))
            .unwrap();
        packets.extend(encoder.drain().unwrap());
    }
    packets.extend(encoder.flush().unwrap());
    let lanes = encoder
        .lane_stats()
        .iter()
        .map(|lane| (lane.kind, lane.frames))
        .collect();
    encoder.finish().unwrap();
    (packets, lanes)
}

fn runs(total: usize, frames: usize, parallel: usize) -> TurboOptions {
    TurboOptions {
        cpu_lane: false,
        runs: Some(Runs {
            total: total as u64,
            frames: frames as u64,
            parallel,
        }),
        ..turbo_options(20)
    }
}

#[test]
fn runs_that_arrive_together_encode_like_runs_that_arrive_one_by_one() {
    let _engine = engine();
    let (total, run) = (230, 50);
    for codec in [Codec::H264, Codec::Hevc, Codec::ProRes422] {
        let in_order: Vec<_> = (0..total).collect();
        let (alone, _) = encode_runs(codec, runs(total, run, 1), &in_order);
        assert_in_order(&alone, total);
        let mixed = interleaved(total, run, 3, &[4, 1, 0, 3, 2]);
        assert_ne!(mixed, in_order);
        let (together, lanes) = encode_runs(codec, runs(total, run, 3), &mixed);
        assert_in_order(&together, total);
        assert_eq!(lanes.len(), 3);
        for index in 0..total {
            let (a, b) = (&alone[index], &together[index]);
            assert_eq!(a.keyframe, b.keyframe, "{codec:?} frame {index}");
            if codec == Codec::ProRes422 {
                assert!(b.keyframe);
            } else {
                assert_eq!(b.keyframe, (index % run).is_multiple_of(20));
                if !b.keyframe {
                    assert_eq!(a.data, b.data, "{codec:?} frame {index}");
                }
            }
        }
    }
}

#[test]
fn the_cpu_lane_helps_with_runs_that_arrive_together() {
    let _engine = engine();
    let mut options = runs(300, 100, 3);
    options.cpu_lane = true;
    let mixed = interleaved(300, 100, 3, &[2, 0, 1]);
    let (packets, lanes) = encode_runs(Codec::H264, options, &mixed);
    assert_in_order(&packets, 300);
    for (index, packet) in packets.iter().enumerate() {
        if (index % 100).is_multiple_of(20) {
            assert!(nal_types(packet).contains(&5), "frame {index} is no IDR");
        }
    }
    assert_eq!(lanes.len(), 6);
    let cpu = lanes.iter().filter(|(kind, _)| *kind == LaneKind::X264);
    assert!(cpu.map(|(_, frames)| frames).sum::<u64>() > 0, "{lanes:?}");
    assert_eq!(lanes.iter().map(|(_, frames)| frames).sum::<u64>(), 300);
}

#[test]
fn a_run_must_arrive_in_its_own_order() {
    let _engine = engine();
    let mut encoder = TurboEncoder::with_options(config(Codec::H264), runs(100, 50, 2)).unwrap();
    let pool = encoder.pool().clone();
    let buffer = pool.acquire().unwrap();
    fill(&buffer, 0);
    let mut submit = |index| encoder.submit(EncoderFrame::PixelBuffer(buffer.clone()), time(index));
    submit(50).unwrap();
    submit(0).unwrap();
    submit(51).unwrap();
    let error = submit(3).unwrap_err().to_string();
    assert!(error.contains("frame 3 is out of order"), "{error}");
}

#[test]
fn the_cpu_lane_returns_a_chunk_without_waiting_for_the_next() {
    let _engine = engine();
    let run = 20;
    let mut options = runs(3 * run, run, 3);
    options.cpu_lane = true;
    options.vt_headroom = 0;
    let mut encoder = TurboEncoder::with_options(config(Codec::H264), options).unwrap();
    for index in (0..run).flat_map(|at| [run + at, 2 * run + at, at]) {
        let buffer = encoder.pool().acquire().unwrap();
        fill(&buffer, index);
        encoder
            .submit(EncoderFrame::PixelBuffer(buffer), time(index))
            .unwrap();
    }
    let given: u64 = encoder
        .lane_stats()
        .iter()
        .filter(|lane| lane.kind == LaneKind::X264)
        .map(|lane| lane.frames)
        .sum();
    assert_eq!(given, run as u64);
    let started = std::time::Instant::now();
    let mut packets = Vec::new();
    while packets.len() < run {
        assert!(
            started.elapsed().as_secs() < 5,
            "only {} packets came back",
            packets.len()
        );
        packets.extend(encoder.drain().unwrap());
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    packets.extend(encoder.flush().unwrap());
    assert_in_order(&packets, 3 * run);
}
