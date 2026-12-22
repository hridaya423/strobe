use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result};
use vrf::colour::{Chroma, Format};
use vrf::gpu::Gpu;
use vrf::gpu::convert::Converter;
use vrf::gpu::d3d12::{PoolTarget, Releaser};
use vrf::mux::Muxer;
use vrf::sched::Consumer;
use vrf::sink::Sink;
use vrf_encode::d3d12ve::D3d12H264Encoder;
use vrf_encode::nvenc::{
    InputPool, NvencEncoder, NvencSessions, Options, PoolFrame, PooledEncoder, RangeSessions,
};
use vrf_encode::{Codec, ColourSpace, Encoder};

use crate::Paint;
use crate::driver::{Config, Ranges, submit_loop};
use crate::win;

pub const POOL_MARGIN: usize = 32;

fn chunk_frames(width: u32, height: u32) -> u64 {
    if u64::from(width) * u64::from(height) > 1920 * 1088 {
        30
    } else {
        60
    }
}

pub type Frame = PoolFrame;
pub type Keep = ();
pub type Submit = JoinHandle<Result<(Muxer, Vec<Duration>)>>;

pub fn turbo_default(_: Codec) -> bool {
    false
}

/// The GPU device and the converter, kept from one render to the next. An NVENC input pool
/// belongs to its encoder session, so it is made per render.
pub struct Warm {
    gpu: Gpu,
    converter: Arc<Converter>,
}

unsafe impl Send for Warm {}

impl Warm {
    pub fn new() -> Result<Warm> {
        let gpu = match win::adapter() {
            Some(luid) => Gpu::with_luid(luid)?,
            None => Gpu::new()?,
        };
        let converter = Converter::new(&gpu, Format::Nv12);
        Ok(Warm {
            gpu,
            converter: Arc::new(converter),
        })
    }

    pub fn prepare(&mut self, _width: u32, _height: u32, _colour: ColourSpace) -> Result<()> {
        Ok(())
    }

    pub fn keep(&mut self, _: Keep, _: Converting) {}
}

pub struct Started {
    pub converting: Converting,
    pub keep: Keep,
    pub submit: Submit,
    /// Views the encoder has a session for.
    pub views: usize,
}

pub fn start(
    config: &Config,
    warm: &mut Warm,
    consumer: Consumer<Frame>,
    sink: Sink,
) -> Result<Started> {
    let encoder_config = config.encoder_config();
    let options = Options::from(encoder_config.quality);
    let device = warm.gpu.d3d12_device()?;
    if let Some(ranges) = config.ranges {
        return start_ranges(config, ranges, warm, consumer, sink);
    }
    let pool_size = config.window + POOL_MARGIN;
    let frame_rate = config.frame_rate;
    let chunk = chunk_frames(config.width, config.height);
    let (converting, submit) = if config.sessions > 1 {
        let encoder =
            NvencSessions::new(&device, encoder_config, options, config.sessions, pool_size)?;
        let converting = Converting::new(
            warm.gpu.clone(),
            warm.converter.clone(),
            encoder.pools(),
            chunk,
            config.chroma(),
        )?;
        let submit = thread::spawn(move || submit_loop(encoder, consumer, sink, frame_rate));
        (converting, submit)
    } else {
        match NvencEncoder::with_pool_size(&device, encoder_config.clone(), options, pool_size) {
            Ok(encoder) => {
                let pool = encoder.pool().clone();
                single(warm, config, encoder, pool, consumer, sink)?
            }
            Err(nvenc) if encoder_config.codec == Codec::H264 => {
                let encoder = D3d12H264Encoder::new(&device, &encoder_config, pool_size)
                    .with_context(|| {
                        format!("NVENC cannot open ({nvenc:#}) and neither can D3D12 Video Encode")
                    })?;
                let pool = encoder.pool().clone();
                single(warm, config, encoder, pool, consumer, sink)?
            }
            Err(nvenc) => {
                return Err(nvenc.context(
                    "NVENC cannot open, and the D3D12 Video Encode fallback encodes H.264 only",
                ));
            }
        }
    };
    Ok(Started {
        converting,
        keep: (),
        submit,
        views: usize::MAX,
    })
}

/// Opens a session for every view. A driver that allows fewer still renders, with fewer views.
fn start_ranges(
    config: &Config,
    ranges: Ranges,
    warm: &Warm,
    consumer: Consumer<Frame>,
    sink: Sink,
) -> Result<Started> {
    let encoder_config = config.encoder_config();
    let options = Options::from(encoder_config.quality);
    let device = warm.gpu.d3d12_device()?;
    let pool_size = config.window / ranges.views;
    let nvenc = open_sessions(ranges.views, || {
        NvencEncoder::with_pool_size(&device, encoder_config.clone(), options, pool_size)
    });
    match nvenc {
        Ok(encoders) => ranged(config, ranges, warm, encoders, consumer, sink),
        Err(nvenc) if encoder_config.codec == Codec::H264 => {
            let encoders = open_sessions(ranges.views, || {
                D3d12H264Encoder::new(&device, &encoder_config, pool_size)
            })
            .with_context(|| {
                format!("NVENC cannot open ({nvenc:#}) and neither can D3D12 Video Encode")
            })?;
            ranged(config, ranges, warm, encoders, consumer, sink)
        }
        Err(nvenc) => Err(nvenc
            .context("NVENC cannot open, and the D3D12 Video Encode fallback encodes H.264 only")),
    }
}

fn open_sessions<E>(views: usize, open: impl Fn() -> Result<E>) -> Result<Vec<E>> {
    let mut encoders = vec![open()?];
    encoders.extend((1..views).map_while(|_| open().ok()));
    Ok(encoders)
}

fn ranged<E: PooledEncoder + Send + 'static>(
    config: &Config,
    ranges: Ranges,
    warm: &Warm,
    encoders: Vec<E>,
    consumer: Consumer<Frame>,
    sink: Sink,
) -> Result<Started> {
    let views = encoders.len();
    let encoder = RangeSessions::new(encoders, ranges.frames, config.frame_rate)?;
    let mut converting = Converting::new(
        warm.gpu.clone(),
        warm.converter.clone(),
        encoder.pools(),
        0,
        config.chroma(),
    )?;
    converting.view = Some(0);
    let frame_rate = config.frame_rate;
    Ok(Started {
        converting,
        keep: (),
        submit: thread::spawn(move || submit_loop(encoder, consumer, sink, frame_rate)),
        views,
    })
}

fn single<E: Encoder + Send + 'static>(
    warm: &Warm,
    config: &Config,
    encoder: E,
    pool: InputPool,
    consumer: Consumer<Frame>,
    sink: Sink,
) -> Result<(Converting, Submit)> {
    let converting = Converting::new(
        warm.gpu.clone(),
        warm.converter.clone(),
        vec![pool],
        chunk_frames(config.width, config.height),
        config.chroma(),
    )?;
    let frame_rate = config.frame_rate;
    let submit = thread::spawn(move || submit_loop(encoder, consumer, sink, frame_rate));
    Ok((converting, submit))
}

pub struct ConvertingSpec {
    gpu: Gpu,
    converter: Arc<Converter>,
    pools: Vec<InputPool>,
    chunk_frames: u64,
    chroma: Chroma,
    view: Option<usize>,
}

impl ConvertingSpec {
    pub fn open(self) -> Result<Converting> {
        let mut converting = Converting::new(
            self.gpu,
            self.converter,
            self.pools,
            self.chunk_frames,
            self.chroma,
        )?;
        converting.view = self.view;
        Ok(converting)
    }
}

pub struct Converting {
    gpu: Gpu,
    converter: Arc<Converter>,
    releaser: Releaser,
    pools: Vec<InputPool>,
    chunk_frames: u64,
    chroma: Chroma,
    view: Option<usize>,
}

impl Converting {
    fn new(
        gpu: Gpu,
        converter: Arc<Converter>,
        pools: Vec<InputPool>,
        chunk_frames: u64,
        chroma: Chroma,
    ) -> Result<Converting> {
        let releaser = Releaser::new(&gpu)?;
        Ok(Converting {
            gpu,
            converter,
            releaser,
            pools,
            chunk_frames,
            chroma,
            view: None,
        })
    }

    pub fn spec(&self, view: usize) -> ConvertingSpec {
        ConvertingSpec {
            gpu: self.gpu.clone(),
            converter: self.converter.clone(),
            pools: self.pools.clone(),
            chunk_frames: self.chunk_frames,
            chroma: self.chroma,
            view: self.view.map(|_| view),
        }
    }

    pub fn convert(&mut self, index: u64, paint: &Paint) -> Result<Frame> {
        let texture = self.gpu.import_shared_handle(
            &paint.surface,
            wgpu::TextureUsages::COPY_SRC | wgpu::TextureUsages::TEXTURE_BINDING,
        )?;
        let source = self
            .converter
            .source(&texture.create_view(&Default::default()));
        let session = self.view.unwrap_or_else(|| {
            NvencSessions::session_of(index, self.chunk_frames, self.pools.len())
        });
        let frame = self.pools[session].acquire();
        let planes = PoolTarget::new(&self.gpu, &self.converter, &frame)?;
        let mut commands = self.gpu.device.create_command_encoder(&Default::default());
        {
            let mut pass = commands.begin_compute_pass(&Default::default());
            self.converter.encode(
                &mut pass,
                &source,
                &planes.target,
                paint.visible,
                self.chroma,
            );
        }
        self.gpu.queue.submit([commands.finish()]);
        let done = self.releaser.release(&self.gpu, &frame)?;
        self.releaser.wait(done)?;
        Ok(frame)
    }
}
