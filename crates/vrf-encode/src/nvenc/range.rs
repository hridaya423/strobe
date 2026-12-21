use std::collections::{BTreeMap, VecDeque};

use anyhow::{Context, Result, ensure};

use super::{InputPool, NvencEncoder};
use crate::d3d12ve::D3d12H264Encoder;
use crate::{Encoder, EncoderFrame, Packet, Rational, StreamInfo};

/// An encoder that takes frames from its own pool and can start a closed GOP at any of them.
pub trait PooledEncoder: Encoder {
    fn pool(&self) -> &InputPool;

    /// Drops what the encoder carries over from earlier frames. The next frame is `first` of the
    /// timeline and starts a range.
    fn restart(&mut self, first: u64) -> Result<()>;

    /// Submits a frame, as an IDR frame if `keyframe` is set.
    fn submit_keyframe(&mut self, frame: EncoderFrame, pts: Rational, keyframe: bool)
    -> Result<()>;
}

impl PooledEncoder for NvencEncoder {
    fn pool(&self) -> &InputPool {
        NvencEncoder::pool(self)
    }

    fn restart(&mut self, _first: u64) -> Result<()> {
        NvencEncoder::restart(self)
    }

    fn submit_keyframe(
        &mut self,
        frame: EncoderFrame,
        pts: Rational,
        keyframe: bool,
    ) -> Result<()> {
        NvencEncoder::submit_keyframe(self, frame, pts, keyframe)
    }
}

impl PooledEncoder for D3d12H264Encoder {
    fn pool(&self) -> &InputPool {
        D3d12H264Encoder::pool(self)
    }

    fn restart(&mut self, first: u64) -> Result<()> {
        self.number_idr_frames_from(first);
        Ok(())
    }

    fn submit_keyframe(
        &mut self,
        frame: EncoderFrame,
        pts: Rational,
        keyframe: bool,
    ) -> Result<()> {
        D3d12H264Encoder::submit_keyframe(self, frame, pts, keyframe)
    }
}

struct Lane<E> {
    encoder: E,
    next: Option<u64>,
    submitted: i64,
    waiting: VecDeque<u64>,
}

/// One encoder session for each view of a render cut into fixed ranges. The ranges arrive
/// interleaved, each in its own order, and every frame goes to the session whose pool it was
/// written into. A range starts with an IDR frame, so it decodes alone and the sessions' packets
/// make one ordinary stream, which leaves in presentation order. The encoder also starts over at
/// a range, so its packets do not depend on what the session encoded before.
pub struct RangeSessions<E> {
    lanes: Vec<Lane<E>>,
    range_frames: u64,
    frame_rate: Rational,
    pending: BTreeMap<u64, Packet>,
    next: u64,
}

impl<E: PooledEncoder> RangeSessions<E> {
    /// The encoders must not reorder frames, and all have the same settings.
    pub fn new(encoders: Vec<E>, range_frames: u64, frame_rate: Rational) -> Result<Self> {
        ensure!(!encoders.is_empty(), "at least one session is needed");
        ensure!(range_frames > 0, "ranges need at least one frame");
        Ok(RangeSessions {
            lanes: encoders
                .into_iter()
                .map(|encoder| Lane {
                    encoder,
                    next: None,
                    submitted: 0,
                    waiting: VecDeque::new(),
                })
                .collect(),
            range_frames,
            frame_rate,
            pending: BTreeMap::new(),
            next: 0,
        })
    }

    pub fn pools(&self) -> Vec<InputPool> {
        self.lanes
            .iter()
            .map(|lane| lane.encoder.pool().clone())
            .collect()
    }

    fn time(&self, frames: i64) -> Rational {
        Rational::new(frames * self.frame_rate.den, self.frame_rate.num)
    }

    fn collect(&mut self, lane: usize, packets: Vec<Packet>) -> Result<()> {
        for mut packet in packets {
            let index = self.lanes[lane]
                .waiting
                .pop_front()
                .context("a session returned more packets than it got frames")?;
            packet.pts = self.time(index as i64);
            packet.dts = packet.pts;
            self.pending.insert(index, packet);
        }
        Ok(())
    }

    fn release(&mut self) -> Vec<Packet> {
        let mut ready = Vec::new();
        while let Some(packet) = self.pending.remove(&self.next) {
            ready.push(packet);
            self.next += 1;
        }
        ready
    }
}

impl<E: PooledEncoder> Encoder for RangeSessions<E> {
    fn submit(&mut self, frame: EncoderFrame, pts: Rational) -> Result<()> {
        let EncoderFrame::D3d12(pool_frame) = &frame;
        let at = self
            .lanes
            .iter()
            .position(|lane| pool_frame.pool_is(lane.encoder.pool()))
            .context("the frame comes from no session's pool")?;
        let scaled = i128::from(pts.num) * i128::from(self.frame_rate.num);
        let index = (scaled / (i128::from(pts.den) * i128::from(self.frame_rate.den))) as u64;
        let time = self.time(self.lanes[at].submitted);
        let lane = &mut self.lanes[at];
        let starts = index.is_multiple_of(self.range_frames);
        ensure!(
            starts || lane.next == Some(index),
            "frame {index} is out of order in its range; the session expected {:?}",
            lane.next
        );
        if starts {
            lane.encoder.restart(index)?;
        }
        lane.encoder.submit_keyframe(frame, time, starts)?;
        lane.waiting.push_back(index);
        lane.submitted += 1;
        lane.next = Some(index + 1);
        Ok(())
    }

    fn drain(&mut self) -> Result<Vec<Packet>> {
        for lane in 0..self.lanes.len() {
            let packets = self.lanes[lane].encoder.drain()?;
            self.collect(lane, packets)?;
        }
        Ok(self.release())
    }

    fn flush(&mut self) -> Result<Vec<Packet>> {
        for lane in 0..self.lanes.len() {
            let packets = self.lanes[lane].encoder.flush()?;
            self.collect(lane, packets)?;
        }
        let ready = self.release();
        ensure!(
            self.pending.is_empty() && self.lanes.iter().all(|lane| lane.waiting.is_empty()),
            "frame {} never came back from its session",
            self.next
        );
        Ok(ready)
    }

    fn stream_info(&self) -> Result<StreamInfo> {
        self.lanes
            .iter()
            .find_map(|lane| lane.encoder.stream_info().ok())
            .context("no frame was encoded")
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
