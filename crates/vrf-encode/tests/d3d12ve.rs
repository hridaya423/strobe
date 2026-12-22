#![cfg(windows)]

use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use vrf_encode::d3d12ve::{D3d12H264Encoder, video_devices};
use vrf_encode::nvenc::{RangeSessions, Ready};
use vrf_encode::{
    Codec, Encoder, EncoderConfig, EncoderFrame, Packet, Quality, Rational, StreamInfo,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, D3D12_MESSAGE, D3D12GetDebugInterface, ID3D12Debug, ID3D12Device,
    ID3D12Fence, ID3D12InfoQueue, ID3D12Resource,
};
use windows::core::{IUnknown, Interface};

#[allow(dead_code)]
mod video_support;

use video_support::*;

fn config(width: u32, height: u32, quality: Quality) -> EncoderConfig {
    let mut config = EncoderConfig::new(Codec::H264, width, height, Rational::new(30000, 1001));
    config.keyframe_interval = 30;
    config.quality = quality;
    config
}

fn encode(
    device: &ID3D12Device,
    config: EncoderConfig,
    frames: usize,
    fill: impl Fn(usize) -> Box<dyn FnOnce(&mut Planes)>,
) -> Result<(Vec<Packet>, StreamInfo)> {
    let mut encoder = D3d12H264Encoder::new(device, &config, 4)?;
    let mut uploader = Uploader::new(device, config.width, config.height, encoder.pool().format());
    let mut packets = Vec::new();
    for index in 0..frames {
        let mut frame = encoder.pool().acquire();
        uploader.write(&mut frame, fill(index));
        encoder.submit(EncoderFrame::D3d12(frame), pts_of(index, config.frame_rate))?;
        packets.extend(encoder.drain()?);
    }
    packets.extend(encoder.flush()?);
    let info = encoder.finish()?;
    uploader.settle();
    Ok((packets, info))
}

fn decoded_luma(file: &std::path::Path, width: usize, height: usize) -> Vec<Vec<u8>> {
    run(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-i",
            file.to_str().unwrap(),
            "-vf",
            "extractplanes=y",
            "-pix_fmt",
            "gray",
            "-f",
            "rawvideo",
            "-",
        ],
    )
    .chunks_exact(width * height)
    .map(<[u8]>::to_vec)
    .collect()
}

fn psnr(a: &[u8], b: &[u8]) -> f64 {
    let squares: u64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| (i64::from(*x) - i64::from(*y)).pow(2) as u64)
        .sum();
    if squares == 0 {
        return 99.0;
    }
    10.0 * (255.0f64 * 255.0 * a.len() as f64 / squares as f64).log10()
}

fn worst_moving_psnr(file: &std::path::Path, frames: usize) -> f64 {
    let decoded = decoded_luma(file, WIDTH, HEIGHT);
    assert_eq!(decoded.len(), frames);
    let mut worst = f64::MAX;
    for (index, luma) in decoded.iter().enumerate() {
        let mut expected = vec![0u8; WIDTH * HEIGHT];
        let mut chroma = vec![0u8; WIDTH * HEIGHT / 2];
        moving(index as u32, WIDTH, HEIGHT)(&mut Planes {
            luma: &mut expected,
            luma_pitch: WIDTH,
            chroma: &mut chroma,
            chroma_pitch: WIDTH,
            ten_bit: false,
        });
        worst = worst.min(psnr(luma, &expected));
    }
    worst
}

fn debug_messages(device: &ID3D12Device) -> String {
    let Ok(queue) = device.cast::<ID3D12InfoQueue>() else {
        return "no info queue".into();
    };
    let mut out = String::new();
    unsafe {
        for index in 0..queue.GetNumStoredMessages() {
            let mut length = 0;
            let _ = queue.GetMessage(index, None, &mut length);
            let mut raw = vec![0u8; length];
            let message = raw.as_mut_ptr().cast::<D3D12_MESSAGE>();
            if queue.GetMessage(index, Some(message), &mut length).is_ok() {
                let text = std::slice::from_raw_parts(
                    (*message).pDescription,
                    (*message).DescriptionByteLength.saturating_sub(1),
                );
                out.push_str(&String::from_utf8_lossy(text));
                out.push('\n');
            }
        }
    }
    out
}

fn devices() -> Vec<(String, ID3D12Device)> {
    if std::env::var_os("VRF_D3D12_DEBUG").is_some() {
        let mut debug: Option<ID3D12Debug> = None;
        unsafe {
            D3D12GetDebugInterface(&mut debug).unwrap();
            debug.unwrap().EnableDebugLayer();
        }
    }
    let devices = video_devices().unwrap();
    assert!(!devices.is_empty(), "no adapter encodes H.264 on D3D12");
    devices
}

#[test]
fn every_adapter_encodes_60_frames_and_frame_37_decodes_as_37() {
    for (name, device) in devices() {
        let frame_rate = Rational::new(30000, 1001);
        let (packets, info) = encode(
            &device,
            config(WIDTH as u32, HEIGHT as u32, Quality::Balanced),
            FRAMES,
            |index| Box::new(flat(index)),
        )
        .unwrap_or_else(|error| panic!("{name}: {error:#}\n{}", debug_messages(&device)));
        assert_eq!(packets.len(), FRAMES, "{name}");
        let keyframes: Vec<usize> = (0..FRAMES).filter(|i| packets[*i].keyframe).collect();
        assert_eq!(keyframes, [0, 30], "{name}");
        for (index, packet) in packets.iter().enumerate() {
            assert!(same(packet.pts, pts_of(index, frame_rate)), "{name}");
            assert_eq!(packet.dts, packet.pts, "{name}");
            assert!(!packet.data.is_empty(), "{name}");
        }
        assert_eq!(info.codec, Codec::H264);
        assert!(!info.config.is_empty());

        let scratch = Scratch::new("d3d12ve-flat");
        let file = scratch.path("out.mp4");
        write_mp4(&file, packets, &info, frame_rate);
        assert_eq!(
            probe(&file, "stream=codec_name,width,height,nb_read_frames"),
            format!("h264,{WIDTH},{HEIGHT},60"),
            "{name}"
        );
        let indexes = decoded_indexes(&file, false);
        assert_eq!(indexes, (0..FRAMES as i64).collect::<Vec<_>>(), "{name}");
    }
}

#[test]
fn predicted_frames_decode_to_the_source_picture() {
    for (name, device) in devices() {
        let frame_rate = Rational::new(30000, 1001);
        let (packets, info) = encode(
            &device,
            config(WIDTH as u32, HEIGHT as u32, Quality::High),
            FRAMES,
            |index| Box::new(moving(index as u32, WIDTH, HEIGHT)),
        )
        .unwrap_or_else(|error| panic!("{name}: {error:#}"));
        let bytes: usize = packets.iter().map(|p| p.data.len()).sum();
        let scratch = Scratch::new("d3d12ve-moving");
        let file = scratch.path("out.mp4");
        write_mp4(&file, packets, &info, frame_rate);
        let worst = worst_moving_psnr(&file, FRAMES);
        println!(
            "{name}: worst luma PSNR {worst:.1} dB, {:.1} kb/frame",
            bytes as f64 / FRAMES as f64 / 125.0
        );
        assert!(worst > 30.0, "{name}: worst PSNR {worst:.1} dB");
    }
}

struct Gate(ID3D12Fence);

unsafe impl Send for Gate {}

impl Gate {
    fn new(device: &ID3D12Device) -> Gate {
        Gate(unsafe { device.CreateFence(0, D3D12_FENCE_FLAG_NONE).unwrap() })
    }

    fn opened(&self) -> bool {
        unsafe { self.0.GetCompletedValue() >= 1 }
    }

    fn open_after(&self, delay: Duration) -> thread::JoinHandle<()> {
        let gate = Gate(self.0.clone());
        thread::spawn(move || {
            thread::sleep(delay);
            let gate = gate;
            unsafe { gate.0.Signal(1).unwrap() };
        })
    }
}

fn submit_gated(
    encoder: &mut D3d12H264Encoder,
    uploader: &mut Uploader,
    gate: &Gate,
    index: usize,
) {
    let mut frame = encoder.pool().acquire();
    uploader.write(&mut frame, flat(index));
    uploader.settle();
    frame.ready = Some(Ready {
        fence: gate.0.clone(),
        value: 1,
    });
    encoder
        .submit(
            EncoderFrame::D3d12(frame),
            pts_of(index, Rational::new(30000, 1001)),
        )
        .unwrap();
}

fn stream(device: &ID3D12Device, frames: usize, pool: usize) -> (Vec<Packet>, StreamInfo) {
    let mut config = config(WIDTH as u32, HEIGHT as u32, Quality::High);
    config.keyframe_interval = 7;
    let mut encoder = D3d12H264Encoder::new(device, &config, pool).unwrap();
    let mut uploader = Uploader::new(device, config.width, config.height, encoder.pool().format());
    let mut packets = Vec::new();
    for index in 0..frames {
        let mut frame = encoder.pool().acquire();
        uploader.write(&mut frame, moving(index as u32, WIDTH, HEIGHT));
        encoder
            .submit(EncoderFrame::D3d12(frame), pts_of(index, config.frame_rate))
            .unwrap();
        if index % 11 == 10 {
            packets.extend(encoder.drain().unwrap());
        }
    }
    packets.extend(encoder.flush().unwrap());
    let info = encoder.finish().unwrap();
    uploader.settle();
    assert_eq!(packets.len(), frames);
    for (index, packet) in packets.iter().enumerate() {
        assert!(same(packet.pts, pts_of(index, config.frame_rate)));
    }
    (packets, info)
}

fn ranges(device: &ID3D12Device, frames: u64, views: &[&[u64]]) -> (Vec<Packet>, StreamInfo) {
    let range = 15;
    let mut config = config(WIDTH as u32, HEIGHT as u32, Quality::High);
    config.keyframe_interval = 7;
    let encoders = views
        .iter()
        .map(|_| D3d12H264Encoder::new(device, &config, 6).unwrap())
        .collect();
    let mut encoder = RangeSessions::new(encoders, range, config.frame_rate).unwrap();
    let pools = encoder.pools();
    let mut uploader = Uploader::new(device, config.width, config.height, pools[0].format());
    let mut packets = Vec::new();
    let mut views: Vec<_> = views
        .iter()
        .map(|ranges| {
            ranges
                .iter()
                .flat_map(|at| at * range..((at + 1) * range).min(frames))
        })
        .collect();
    for _ in 0..frames {
        for (view, pool) in views.iter_mut().zip(&pools) {
            for index in view.by_ref().take(3) {
                let mut frame = pool.acquire();
                uploader.write(&mut frame, moving(index as u32, WIDTH, HEIGHT));
                let pts = pts_of(index as usize, config.frame_rate);
                encoder.submit(EncoderFrame::D3d12(frame), pts).unwrap();
                packets.extend(encoder.drain().unwrap());
            }
        }
    }
    packets.extend(encoder.flush().unwrap());
    let info = encoder.finish().unwrap();
    uploader.settle();
    (packets, info)
}

#[test]
fn ranges_from_several_sessions_make_the_stream_of_one() {
    for (name, device) in devices() {
        let (alone, _) = ranges(&device, 52, &[&[0, 1, 2, 3]]);
        let (together, info) = ranges(&device, 52, &[&[3, 1], &[0], &[2]]);
        assert_eq!(together.len(), 52, "{name}");
        let repeats = ranges(&device, 52, &[&[0, 1, 2, 3]])
            .0
            .iter()
            .zip(&alone)
            .all(|(again, one)| again.data == one.data);
        println!("{name}: an encoder repeats itself: {repeats}");
        for (index, (packet, one)) in together.iter().zip(&alone).enumerate() {
            assert!(same(packet.pts, one.pts), "{name}: frame {index}");
            assert_eq!(packet.keyframe, (index % 15).is_multiple_of(7), "{name}");
            assert!(!repeats || packet.data == one.data, "{name}: frame {index}");
        }
        let scratch = Scratch::new("d3d12ve-ranges");
        let file = scratch.path("out.mp4");
        write_mp4(&file, together, &info, Rational::new(30000, 1001));
        let worst = worst_moving_psnr(&file, 52);
        assert!(worst > 30.0, "{name}: {worst:.1} dB");
    }
}

#[test]
fn a_wrapped_ring_keeps_every_frame_on_its_own_reference() {
    for (name, device) in devices() {
        let bytes = |packets: &[Packet]| -> Vec<Vec<u8>> {
            packets.iter().map(|p| p.data.clone()).collect()
        };
        let serial = bytes(&stream(&device, 37, 1).0);
        let repeats = bytes(&stream(&device, 37, 1).0) == serial;
        for pool in [2, 3, 4, 9] {
            let (packets, info) = stream(&device, 37, pool);
            if repeats {
                assert!(bytes(&packets) == serial, "{name}: pool {pool}");
            }
            let scratch = Scratch::new("d3d12ve-ring");
            let file = scratch.path("out.mp4");
            write_mp4(&file, packets, &info, Rational::new(30000, 1001));
            let worst = worst_moving_psnr(&file, 37);
            assert!(worst > 30.0, "{name}: pool {pool}: {worst:.1} dB");
        }
    }
}

#[test]
fn flush_returns_the_frames_still_on_the_gpu_in_order() {
    for (name, device) in devices() {
        let config = config(WIDTH as u32, HEIGHT as u32, Quality::Balanced);
        let mut encoder = D3d12H264Encoder::new(&device, &config, 8).unwrap();
        let mut uploader = Uploader::new(
            &device,
            config.width,
            config.height,
            encoder.pool().format(),
        );
        let gate = Gate::new(&device);
        let opener = gate.open_after(Duration::from_millis(500));
        for index in 0..3 {
            submit_gated(&mut encoder, &mut uploader, &gate, index);
        }
        assert!(encoder.drain().unwrap().is_empty(), "{name}");
        assert!(!gate.opened(), "{name}: submit waited for the GPU");
        let packets = encoder.flush().unwrap();
        assert!(gate.opened(), "{name}");
        opener.join().unwrap();
        assert_eq!(packets.len(), 3, "{name}");
        for (index, packet) in packets.iter().enumerate() {
            assert!(same(packet.pts, pts_of(index, config.frame_rate)), "{name}");
            assert_eq!(packet.keyframe, index == 0, "{name}");
        }
        assert!(encoder.flush().unwrap().is_empty(), "{name}");
    }
}

#[test]
fn drop_waits_for_the_frames_still_on_the_gpu() {
    for (name, device) in devices() {
        let config = config(WIDTH as u32, HEIGHT as u32, Quality::Balanced);
        let mut encoder = D3d12H264Encoder::new(&device, &config, 4).unwrap();
        let mut uploader = Uploader::new(
            &device,
            config.width,
            config.height,
            encoder.pool().format(),
        );
        let pool = encoder.pool().clone();
        let gate = Gate::new(&device);
        let opener = gate.open_after(Duration::from_millis(500));
        for index in 0..3 {
            submit_gated(&mut encoder, &mut uploader, &gate, index);
        }
        assert!(!gate.opened(), "{name}: submit waited for the GPU");
        drop(encoder);
        assert!(gate.opened(), "{name}: drop returned with frames pending");
        opener.join().unwrap();
        let free: Vec<_> = (0..4).filter_map(|_| pool.try_acquire()).collect();
        assert_eq!(free.len(), 4, "{name}");
        unsafe { device.GetDeviceRemovedReason() }.unwrap();
    }
}

#[test]
fn keyframes_fall_on_the_interval_while_frames_are_in_flight() {
    for (name, device) in devices() {
        for gop in [1, 2, 5] {
            let frame_rate = Rational::new(30000, 1001);
            let mut config = config(WIDTH as u32, HEIGHT as u32, Quality::Balanced);
            config.keyframe_interval = gop;
            let (packets, info) =
                encode(&device, config, 23, |index| Box::new(flat(index))).unwrap();
            for (index, packet) in packets.iter().enumerate() {
                assert_eq!(
                    packet.keyframe,
                    index % gop as usize == 0,
                    "{name}: gop {gop} frame {index}"
                );
            }
            let scratch = Scratch::new("d3d12ve-gop");
            let file = scratch.path("out.mp4");
            write_mp4(&file, packets, &info, frame_rate);
            assert_eq!(
                decoded_indexes(&file, false),
                (0..23).collect::<Vec<_>>(),
                "{name}: gop {gop}"
            );
        }
    }
}

#[test]
fn a_forced_keyframe_restarts_the_group_of_pictures() {
    for (name, device) in devices() {
        let frame_rate = Rational::new(30000, 1001);
        let mut config = config(WIDTH as u32, HEIGHT as u32, Quality::Balanced);
        config.keyframe_interval = 10;
        let mut encoder = D3d12H264Encoder::new(&device, &config, 4).unwrap();
        let mut uploader = Uploader::new(
            &device,
            config.width,
            config.height,
            encoder.pool().format(),
        );
        let mut packets = Vec::new();
        for index in 0..29 {
            let mut frame = encoder.pool().acquire();
            uploader.write(&mut frame, flat(index));
            encoder
                .submit_keyframe(
                    EncoderFrame::D3d12(frame),
                    pts_of(index, frame_rate),
                    [4, 5, 17].contains(&index),
                )
                .unwrap();
        }
        packets.extend(encoder.flush().unwrap());
        let info = encoder.finish().unwrap();
        uploader.settle();
        let keyframes: Vec<usize> = (0..packets.len())
            .filter(|i| packets[*i].keyframe)
            .collect();
        assert_eq!(keyframes, [0, 4, 5, 15, 17, 27], "{name}");
        let scratch = Scratch::new("d3d12ve-forced");
        let file = scratch.path("out.mp4");
        write_mp4(&file, packets, &info, frame_rate);
        assert_eq!(
            decoded_indexes(&file, false),
            (0..29).collect::<Vec<_>>(),
            "{name}"
        );
    }
}

fn references(resource: &ID3D12Resource) -> u32 {
    let unknown: IUnknown = resource.cast().unwrap();
    unsafe {
        (unknown.vtable().AddRef)(unknown.as_raw());
        (unknown.vtable().Release)(unknown.as_raw()) - 1
    }
}

#[test]
fn an_encoder_releases_its_input_textures() {
    for (name, device) in devices() {
        let config = config(WIDTH as u32, HEIGHT as u32, Quality::Balanced);
        let encoder = D3d12H264Encoder::new(&device, &config, 2).unwrap();
        let textures: Vec<ID3D12Resource> = {
            let frames = [encoder.pool().acquire(), encoder.pool().acquire()];
            frames.iter().map(|f| f.resource().clone()).collect()
        };
        let mut encoder = encoder;
        for index in 0..10 {
            let frame = encoder.pool().acquire();
            encoder
                .submit(EncoderFrame::D3d12(frame), pts_of(index, config.frame_rate))
                .unwrap();
        }
        encoder.flush().unwrap();
        drop(encoder);
        for texture in &textures {
            assert_eq!(references(texture), 1, "{name}");
        }
    }
}

fn ceiling(device: &ID3D12Device, width: u32, height: u32, frames: usize) -> Result<f64> {
    let config = config(width, height, Quality::Balanced);
    let mut encoder = D3d12H264Encoder::new(device, &config, 4)?;
    let mut uploader = Uploader::new(device, width, height, encoder.pool().format());
    let held: Vec<_> = (0..4).map(|_| encoder.pool().acquire()).collect();
    for (index, mut frame) in held.into_iter().enumerate() {
        uploader.write(
            &mut frame,
            moving(index as u32, width as usize, height as usize),
        );
    }
    uploader.settle();
    let mut rates = Vec::new();
    for _ in 0..5 {
        let started = Instant::now();
        for index in 0..frames {
            let frame = encoder.pool().acquire();
            let pts = Rational::new(index as i64 * 1001, 30000);
            encoder.submit(EncoderFrame::D3d12(frame), pts)?;
            encoder.drain()?;
        }
        encoder.flush()?;
        rates.push(frames as f64 / started.elapsed().as_secs_f64());
        encoder = D3d12H264Encoder::new(device, &config, 4)?;
        uploader = Uploader::new(device, width, height, encoder.pool().format());
        let held: Vec<_> = (0..4).map(|_| encoder.pool().acquire()).collect();
        for (index, mut frame) in held.into_iter().enumerate() {
            uploader.write(
                &mut frame,
                moving(index as u32, width as usize, height as usize),
            );
        }
        uploader.settle();
    }
    rates.sort_by(f64::total_cmp);
    Ok(rates[rates.len() / 2])
}

#[test]
#[ignore]
fn d3d12ve_ceilings() {
    for (name, device) in devices() {
        for (width, height) in [(1920, 1080), (3840, 2160)] {
            let fps = ceiling(&device, width, height, 300).unwrap();
            println!("RESULT D3D12VE H264 {width}x{height} adapter=\"{name}\" median_fps={fps:.1}");
        }
    }
}
