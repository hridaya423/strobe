use std::collections::HashMap;
use std::fs;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::sync::atomic::Ordering;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow, ensure};
use ring::digest;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vrf::audio::{HyperframesTrack, hyperframes_clips, mix};
use vrf_encode::{Codec, Rational};

use super::{
    PerFrame, Progress, StageStats, add_track, audio_samples, cache_dir, contained_join,
    encode_track, hash_tree, partial_path, short_hex, since, write_if_changed,
};
use crate::driver::{Capture, Config, Plan, Runs, Warm, render_runs};
use crate::skip::{self, Skip, TRACK_JS};
use crate::video::NativeVideos;
use crate::{Mode, Project, Ui, View};

const HYPERFRAMES_JS: &str = include_str!("../../js/hyperframes.js");
const CLOCK_JS: &str = include_str!("../../js/clock.js");
const VIDEO_JS: &str = include_str!("../../js/video.js");
const PREPARE_JS: &str = include_str!("../../js/hyperframes-prepare.mjs");
const NATIVE_JS: &str = include_str!("../../js/hyperframes-native.mjs");

const PROBE_SIZE: (i32, i32) = (640, 360);
const COST_STEP: usize = 15;

/// Whether a HyperFrames render rasterises in software. It does not: HyperFrames' own
/// `chrome-headless-shell` rasterises on the GPU, and the pixels of Skia's GPU raster differ from
/// its CPU raster in blended fills and glyph edges, so frames only equal HyperFrames' on the GPU.
pub const CPU_RASTER: bool = false;

/// The ranges a render is cut into when its plan names none: the 8 workers the HyperFrames
/// references were rendered with. HyperFrames renders each worker's range in a browser of its own, and
/// Chromium keeps raster state of `will-change` layers from the frame where each first painted,
/// so a frame's pixels depend on where its range began.
pub const WORKERS: u64 = 8;
const AUDIO_BIT_RATE: u32 = 192_000;

const FRAMES_URL: &str = "/__hyperframes_video_frames/";
const DECODE_AHEAD: u64 = 2;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Options {
    pub project: PathBuf,
    /// The installed `hyperframes` package. Found in the project's `node_modules`, or in an
    /// ancestor's, if absent.
    pub hyperframes: Option<PathBuf>,
    pub fps: u32,
    pub mode: Mode,
    pub plan: Plan,
    /// Mix the composition's audio into the file. Off leaves a video-only file.
    pub audio: bool,
    pub native_video: bool,
    pub skip: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Composition {
    pub width: u32,
    pub height: u32,
    pub out_width: u32,
    pub out_height: u32,
    pub frames: u64,
    pub duration: f64,
}

#[derive(Deserialize)]
struct VideoSize {
    id: String,
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Prepared {
    total_frames: u64,
    has_video: bool,
    video_metadata: Vec<VideoSize>,
    frames: Vec<Vec<(String, Value)>>,
    #[serde(default)]
    natives: HashMap<String, Value>,
    tracks: Vec<HyperframesTrack>,
}

pub struct Prepare {
    pub dir: PathBuf,
    pub cached: bool,
    prepared: Prepared,
}

impl Prepare {
    pub fn native_videos(&self) -> Vec<&str> {
        let mut ids: Vec<&str> = self.prepared.natives.keys().map(String::as_str).collect();
        ids.sort_unstable();
        ids
    }
}

fn find_hyperframes(project: &Path) -> Result<PathBuf> {
    project
        .ancestors()
        .map(|dir| dir.join("node_modules/hyperframes"))
        .find(|dir| dir.join("dist").is_dir())
        .with_context(|| {
            format!(
                "no hyperframes package in node_modules above {}; pass one with --hyperframes",
                project.display()
            )
        })
}

fn input_hash(project: &Path, hyperframes: &Path, fps: u32, native: &str) -> Result<String> {
    let mut context = digest::Context::new(&digest::SHA256);
    hash_tree(&mut context, project, project)?;
    context.update(PREPARE_JS.as_bytes());
    context.update(NATIVE_JS.as_bytes());
    context.update(native.as_bytes());
    context.update(&fps.to_le_bytes());
    let manifest = hyperframes.join("package.json");
    context.update(
        &fs::read(&manifest).with_context(|| format!("{} is missing", manifest.display()))?,
    );
    Ok(short_hex(context))
}

/// Compiles the project and extracts its video frames with the project's `hyperframes` package in a
/// Node subprocess, the way `hyperframes render` does before it opens a browser. The result is
/// cached under `VRF_CACHE_DIR` (default: the system temp dir) by a hash of the project's files,
/// the package version, the frame rate and the preparation script.
pub fn prepare(
    project: &Path,
    hyperframes: Option<&Path>,
    fps: u32,
    native: Option<&[String]>,
) -> Result<Prepare> {
    let project = crate::canonical(project)
        .with_context(|| format!("project directory {} does not exist", project.display()))?;
    ensure!(
        project.join("index.html").is_file(),
        "{} has no index.html",
        project.display()
    );
    let hyperframes = match hyperframes {
        Some(dir) => dir.to_owned(),
        None => find_hyperframes(&project)?,
    };
    let native = match native {
        Some(extract) => json!({ "native": true, "extract": extract }).to_string(),
        None => "{}".to_owned(),
    };
    let hash = input_hash(&project, &hyperframes, fps, &native)?;
    let root = cache_dir().join("hyperframes");
    let dir = root.join(&hash);
    let read = |dir: PathBuf, cached| -> Result<Prepare> {
        let text = fs::read(dir.join("prepared.json"))?;
        Ok(Prepare {
            dir,
            cached,
            prepared: serde_json::from_slice(&text)?,
        })
    };
    if dir.join("prepared.json").is_file() {
        return read(dir, true);
    }
    fs::create_dir_all(&root)?;
    let script = root.join("hyperframes-prepare.mjs");
    write_if_changed(&script, PREPARE_JS)?;
    write_if_changed(&root.join("hyperframes-native.mjs"), NATIVE_JS)?;
    let partial = partial_path(&root, &hash);
    let _ = fs::remove_dir_all(&partial);
    let output = Command::new("node")
        .arg(&script)
        .arg(&hyperframes)
        .arg(&project)
        .arg(&partial)
        .arg(fps.to_string())
        .arg(&native)
        .output()
        .context("run node to prepare the project")?;
    ensure!(
        output.status.success(),
        "preparing {} failed:\n{}",
        project.display(),
        String::from_utf8_lossy(&output.stderr)
            .lines()
            .rev()
            .take(20)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n")
    );
    if let Err(error) = fs::rename(&partial, &dir) {
        ensure!(
            dir.join("prepared.json").is_file(),
            "cannot move the prepared project into place: {error}"
        );
        let _ = fs::remove_dir_all(&partial);
    }
    read(dir, false)
}

/// Prepares the project, and again with HyperFrames' own extraction for the clips the native
/// decoder refuses. Which clips those are depends only on the prepared files, so the answer is
/// kept beside them and a later render skips opening every clip.
pub fn prepare_for(options: &Options) -> Result<Prepare> {
    let hyperframes = options.hyperframes.as_deref();
    if !options.native_video {
        return prepare(&options.project, hyperframes, options.fps, None);
    }
    let first = prepare(&options.project, hyperframes, options.fps, Some(&[]))?;
    let checked = first.dir.join("refused.json");
    let refused: Vec<String> = match fs::read(&checked)
        .ok()
        .and_then(|text| serde_json::from_slice(&text).ok())
    {
        Some(refused) => refused,
        None => {
            let found = NativeVideos::new(
                &first.prepared.natives,
                &[&first.dir.join("plan/compiled"), &options.project],
            )?
            .refused();
            if found.cacheable {
                let partial = partial_path(&first.dir, "refused.json");
                fs::write(&partial, serde_json::to_vec(&found.clips)?)?;
                fs::rename(&partial, &checked)?;
            }
            found.clips
        }
    };
    if refused.is_empty() {
        return Ok(first);
    }
    prepare(&options.project, hyperframes, options.fps, Some(&refused))
}

/// Where a composition's `<video>` elements get their pictures. Frame `n` of each video comes
/// from a JPEG that HyperFrames' own extraction wrote, chosen by its own lookup (contract items 6
/// and 23). Anything that answers `at` with the same entries can replace it.
pub struct VideoFrames {
    table: Vec<Vec<(String, Value)>>,
    enabled: bool,
}

impl VideoFrames {
    /// The videos to show at output frame `frame`, as the `videos` option of `__vrf.hf.seek`.
    /// `None` leaves video elements alone; a composition with videos always gets a list, empty
    /// when none is on screen. Each extracted frame also lists in `ahead` the files the video
    /// shows in the next frames, for the page to decode before it needs them.
    pub fn at(&self, frame: u64) -> Option<Value> {
        self.enabled.then(|| {
            self.table.get(frame as usize).map_or(json!([]), |entries| {
                entries
                    .iter()
                    .map(|(id, shown)| match shown {
                        Value::String(path) => json!({
                            "id": id,
                            "src": format!("{FRAMES_URL}{path}"),
                            "ahead": self.ahead(frame, id, path),
                        }),
                        slot => json!({ "id": id, "slot": slot }),
                    })
                    .collect()
            })
        })
    }

    fn ahead(&self, frame: u64, id: &str, shown: &str) -> Vec<String> {
        let mut files: Vec<&str> = (frame + 1..=frame + DECODE_AHEAD)
            .filter_map(|next| {
                let (_, file) = self
                    .table
                    .get(next as usize)?
                    .iter()
                    .find(|(other, _)| other == id)?;
                file.as_str()
            })
            .filter(|file| *file != shown)
            .collect();
        files.dedup();
        files
            .into_iter()
            .map(|file| format!("{FRAMES_URL}{file}"))
            .collect()
    }
}

/// A prepared project that can open ready-to-seek views of its composition.
pub struct Page {
    project: Project,
    script: String,
    init: String,
    pub video: VideoFrames,
    native: NativeVideos,
    tracks: Vec<HyperframesTrack>,
    frames: u64,
    probed: PathBuf,
}

/// What a probe view learns about a composition.
#[derive(Serialize, Deserialize)]
struct Probe {
    composition: Composition,
    static_frames: Option<Vec<u64>>,
    /// Seconds a seek and its paint take at every `COST_STEP`th frame, the estimate of where the
    /// render is slow.
    costs: Vec<f64>,
}

impl Page {
    pub fn new(prepare: Prepare, options: &Options) -> Result<Page> {
        let Prepare {
            dir,
            prepared,
            cached: _,
        } = prepare;
        let early_stub = fs::read_to_string(dir.join("early-stub.js"))?;
        let project = Project::open_layers(
            dir.join("serve"),
            &[dir.join("plan/compiled"), options.project.clone()],
            options.mode,
        )?;
        let native = NativeVideos::new(
            &prepared.natives,
            &[&dir.join("plan/compiled"), &options.project],
        )?;
        let hints: Vec<Value> = prepared
            .video_metadata
            .iter()
            .map(|v| json!({ "id": v.id, "width": v.width, "height": v.height }))
            .collect();
        let script = format!(
            "{early_stub}\n{}\n{HYPERFRAMES_JS}\n{CLOCK_JS}\n{}",
            if native.is_empty() { "" } else { VIDEO_JS },
            if options.skip { TRACK_JS } else { "" }
        );
        let init = json!({ "fps": [options.fps, 1], "videoMetadataHints": hints, "nativeVideos": native.params() })
            .to_string();
        let mut context = digest::Context::new(&digest::SHA256);
        context.update(script.as_bytes());
        context.update(init.as_bytes());
        let probed = dir.join(format!("probe-{}.json", short_hex(context)));
        Ok(Page {
            project,
            script,
            init,
            probed,
            native,
            video: VideoFrames {
                table: prepared.frames,
                enabled: prepared.has_video,
            },
            tracks: prepared.tracks,
            frames: prepared.total_frames,
        })
    }

    /// Opens a view of `width` x `height` with the adapter and the virtual clock injected, and
    /// initialises the composition in it.
    pub fn open(&self, ui: &Ui, width: i32, height: i32) -> Result<(View, Composition)> {
        let mut view = View::launch_project(
            ui,
            &self.project,
            "index.html",
            width,
            height,
            Some(&self.script),
        )?;
        view.settle()?;
        if !self.native.is_empty() {
            self.native.attach(&mut view);
        }
        let meta = view
            .evaluate(&format!("__vrf.hf.init({})", self.init))
            .context("the composition did not initialise")?;
        Ok((view, serde_json::from_value(meta)?))
    }

    /// The composition's size and length, and the frames it plans to leave unchanged when `skip`
    /// is on. They depend only on the prepared files and the injected script, so they are kept
    /// beside the prepared project and a later render skips the probe view.
    fn probe(&self, ui: &Ui, skip: bool) -> Result<Probe> {
        if let Some(probe) = fs::read(&self.probed)
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok())
        {
            return Ok(probe);
        }
        let (mut view, composition) = self.open(ui, PROBE_SIZE.0, PROBE_SIZE.1)?;
        let static_frames = skip.then(|| static_frames(&mut view)).transpose()?;
        let mut capture = Capture::default();
        let costs = (0..composition.frames)
            .step_by(COST_STEP)
            .map(|frame| {
                let started = Instant::now();
                Page::seek(&mut view, frame, self.video.at(frame), false)?;
                capture.next(&view, Duration::from_secs(5))?;
                Ok(started.elapsed().as_secs_f64())
            })
            .collect::<Result<Vec<_>>>()?;
        view.close()?;
        let probe = Probe {
            composition,
            static_frames,
            costs,
        };
        self.keep(&probe)?;
        Ok(probe)
    }

    fn keep(&self, probe: &Probe) -> Result<()> {
        let partial = partial_path(
            self.probed
                .parent()
                .context("the probe cache has a directory")?,
            "probed",
        );
        fs::write(&partial, serde_json::to_vec(probe)?)?;
        fs::rename(&partial, &self.probed)?;
        Ok(())
    }

    /// Replaces the probe's cost estimate with what a render of frames from `first` measured, a
    /// better guide for the next render's order: the probe seeks ahead in jumps and pays one-time
    /// work the render spreads over a range.
    fn learn(&self, mut probe: Probe, first: u64, runs: &[(u64, u64, Duration)]) -> Result<()> {
        for &(from, frames, took) in runs {
            let per_frame = took.as_secs_f64() / frames.max(1) as f64;
            for frame in (first + from..first + from + frames).filter(|f| f % COST_STEP as u64 == 0)
            {
                if let Some(cost) = probe.costs.get_mut(frame as usize / COST_STEP) {
                    *cost = per_frame;
                }
            }
        }
        self.keep(&probe)
    }

    /// Leaves the view showing `frame`.
    pub fn seek(view: &mut View, frame: u64, videos: Option<Value>, ask: bool) -> Result<bool> {
        let options = videos.map_or_else(|| json!({}), |videos| json!({ "videos": videos }));
        let (_, unchanged) =
            skip::evaluate(view, &format!("__vrf.hf.seek({frame}, {options})"), ask)?;
        Ok(unchanged)
    }
}

/// One render: what to render, which frames of it, the codec, and where the file goes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RenderJob {
    pub options: Options,
    /// An inclusive range of output frames; `None` renders all of them.
    pub frames: Option<RangeInclusive<u64>>,
    pub codec: Codec,
    pub output: PathBuf,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Stages {
    pub prepare_s: f64,
    pub prepare_cached: bool,
    pub probe_s: f64,
    pub render_s: f64,
    pub audio_s: f64,
    pub finish_s: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Report {
    pub composition: Composition,
    pub first_frame: u64,
    pub frames: u64,
    pub elapsed_s: f64,
    pub fps: f64,
    pub views: usize,
    pub run: u64,
    pub lead_in: u64,
    pub lead_in_frames: u64,
    /// Command start to the first view being ready to seek.
    pub setup_ms: f64,
    /// Command start to the first frame handed to the encoder.
    pub first_frame_ms: f64,
    /// Command start to the finished file.
    pub total_ms: f64,
    pub stages: Stages,
    pub per_frame: PerFrame,
    pub repeats: u64,
    pub skipped: u64,
    pub capture_retries: u64,
}

fn static_frames(probe: &mut View) -> Result<Vec<u64>> {
    let plan = probe.evaluate("__vrf.hf.staticFrames()")?;
    Ok(serde_json::from_value(plan["frames"].clone())?)
}

fn track_file(project: &Path) -> impl Fn(&str) -> Result<PathBuf> + '_ {
    move |src| {
        let path = contained_join(project, src)
            .with_context(|| format!("audio source {src} is outside the project"))?;
        ensure!(path.is_file(), "audio source {src} is not in the project");
        Ok(path)
    }
}

/// Renders a HyperFrames composition to a video file: prepare it with HyperFrames' own compile and
/// frame extraction, serve it through `vrf://project/`, then drive each frame through the page's
/// seek, one begin frame, the GPU convert, the encoder and the muxer. The audio tracks are mixed
/// and added at the end.
///
/// `command_start` is when the user's command began; `first_frame_ms` and `setup_ms` count from
/// it. `progress` gets the frames done and the total, and a failure from it stops the render.
pub fn render(
    ui: &Ui,
    job: &RenderJob,
    warm: &mut Warm,
    command_start: SystemTime,
    progress: &mut (dyn FnMut(u64, u64) -> Result<()> + Send),
) -> Result<Report> {
    render_warming(ui, job, || Ok(warm), command_start, progress)
}

/// [`render`] with GPU state that may still be starting: `warm` is called once the project is
/// prepared and probed, so creating the state overlaps both.
pub(crate) fn render_warming<'w>(
    ui: &Ui,
    job: &RenderJob,
    warm: impl FnOnce() -> Result<&'w mut Warm>,
    command_start: SystemTime,
    progress: &mut (dyn FnMut(u64, u64) -> Result<()> + Send),
) -> Result<Report> {
    let RenderJob {
        options,
        frames,
        codec,
        output: out,
    } = job;
    let started = Instant::now();
    let step = Instant::now();
    let prepare = prepare_for(options)?;
    let (prepare_s, prepare_cached) = (step.elapsed(), prepare.cached);
    let page = Page::new(prepare, options)?;

    let step = Instant::now();
    let probe = page.probe(ui, options.skip)?;
    let composition = probe.composition;
    let probe_s = step.elapsed();
    ensure!(
        composition.frames == page.frames,
        "the page counts {} frames and HyperFrames' plan {}",
        composition.frames,
        page.frames
    );
    ensure!(
        composition.out_width == composition.width && composition.out_height == composition.height,
        "{}x{} has an odd side; padding to even is not implemented",
        composition.width,
        composition.height
    );
    let range = frames.clone().unwrap_or(0..=composition.frames - 1);
    let (first, last) = (*range.start(), *range.end());
    ensure!(
        first <= last && last < composition.frames,
        "frames {first}-{last} are outside the composition's {} frames",
        composition.frames
    );
    let count = last - first + 1;

    let frame_rate = Rational::new(i64::from(options.fps), 1);
    let mut config = Config::new(
        composition.width,
        composition.height,
        frame_rate,
        *codec,
        count,
    );
    config.skip = probe.static_frames.clone().map(Skip::planned);
    config.costs = Some(
        (first..=last)
            .map(|frame| {
                probe
                    .costs
                    .get(frame as usize / COST_STEP)
                    .copied()
                    .unwrap_or_default()
            })
            .collect(),
    );
    config.jpeg_capture = matches!(codec, Codec::H264 | Codec::Hevc);
    let (width, height) = (composition.width as i32, composition.height as i32);
    let progress = Progress::new(progress, count, command_start);
    let first_ready = OnceLock::new();
    let track = options
        .audio
        .then(|| -> Result<_> {
            let project_dir = crate::canonical(&options.project)?;
            let clips = hyperframes_clips(&page.tracks, track_file(&project_dir))?;
            if !clips.is_empty() {
                config
                    .audio_bit_rate
                    .store(AUDIO_BIT_RATE, Ordering::Relaxed);
            }
            let (from, length) = (
                audio_samples(first, frame_rate),
                audio_samples(composition.frames, frame_rate),
            );
            let to = from + audio_samples(count, frame_rate);
            Ok(thread::spawn(move || {
                let timeline = mix(&clips, length)?;
                encode_track(
                    &timeline[from as usize * 2..to as usize * 2],
                    AUDIO_BIT_RATE,
                )
            }))
        })
        .transpose()?;
    let warm = warm()?;
    let render_started = Instant::now();
    let plan = options
        .plan
        .ranged(options.plan.ranges.unwrap_or(WORKERS), count);
    let runs = render_runs(
        &config,
        plan,
        first,
        out,
        warm,
        || {
            let view = page.open(ui, width, height)?.0;
            first_ready.get_or_init(|| since(command_start));
            Ok(view)
        },
        |view, frame, ask| {
            Page::seek(view, frame, page.video.at(frame), ask)
                .map(|unchanged| ((), unchanged))
                .map_err(|error| match view.check_project() {
                    Err(refused) => error.context(refused.to_string()),
                    Ok(()) => error,
                })
        },
        |done, _, _| progress.frame(done),
    )?;
    let render_s = render_started.elapsed();
    let Runs {
        plan,
        mut muxer,
        stats,
        lead_in_frames,
        ..
    } = runs;
    page.learn(probe, first, &stats.runs)?;

    let step = Instant::now();
    if let Some(track) = track {
        add_track(
            &mut muxer,
            track
                .join()
                .map_err(|_| anyhow!("the audio mix panicked"))??,
        )?;
    }
    let audio_s = step.elapsed();
    let step = Instant::now();
    muxer.finish()?;
    let finish_s = step.elapsed();

    let elapsed = started.elapsed();
    Ok(Report {
        composition,
        first_frame: first,
        frames: count,
        elapsed_s: elapsed.as_secs_f64(),
        fps: count as f64 / elapsed.as_secs_f64(),
        views: plan.views,
        run: plan.run.min(count),
        lead_in: plan.lead_in,
        lead_in_frames,
        setup_ms: first_ready.get().copied().unwrap_or_default(),
        first_frame_ms: progress.first_frame_ms(),
        total_ms: since(command_start),
        stages: Stages {
            prepare_s: prepare_s.as_secs_f64(),
            prepare_cached,
            probe_s: probe_s.as_secs_f64(),
            render_s: render_s.as_secs_f64(),
            audio_s: audio_s.as_secs_f64(),
            finish_s: finish_s.as_secs_f64(),
        },
        per_frame: PerFrame {
            seek: StageStats::of(&stats.seek),
            begin_to_paint: StageStats::of(&stats.begin_to_paint),
            convert: StageStats::of(&stats.convert),
            encode: StageStats::of(&stats.encode),
        },
        repeats: stats.repeats,
        skipped: stats.skipped,
        capture_retries: stats.retries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_frame_names_the_files_the_video_shows_next() {
        let shown = |file: &str| vec![("v".to_owned(), json!(file))];
        let video = VideoFrames {
            table: vec![shown("a"), shown("a"), shown("b"), shown("c")],
            enabled: true,
        };
        let ahead = |frame| video.at(frame).unwrap()[0]["ahead"].clone();
        let url = |file: &str| format!("{FRAMES_URL}{file}");
        assert_eq!(ahead(0), json!([url("b")]));
        assert_eq!(ahead(1), json!([url("b"), url("c")]));
        assert_eq!(ahead(3), json!([]));
    }

    #[test]
    fn an_audio_source_must_stay_inside_the_project() -> Result<()> {
        let outer = std::env::temp_dir().join(format!("vrf-track-file-{}", std::process::id()));
        let project = outer.join("project");
        fs::create_dir_all(project.join("assets"))?;
        fs::write(project.join("assets/a.mp3"), "")?;
        fs::write(outer.join("secret.mp3"), "")?;
        let resolve = track_file(&project);
        assert_eq!(resolve("assets/a.mp3")?, project.join("assets/a.mp3"));
        assert!(resolve("../secret.mp3").is_err());
        assert!(resolve("assets/../../secret.mp3").is_err());
        let absolute = outer.join("secret.mp3");
        assert!(resolve(absolute.to_str().unwrap()).is_err());
        fs::remove_dir_all(&outer)?;
        Ok(())
    }
}
