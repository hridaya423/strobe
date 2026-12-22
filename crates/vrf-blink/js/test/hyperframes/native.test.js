import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { after, before, test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { benchDir, launch } from './cdp.js';
import { composition, openHf, project } from './host.js';

const BITS = 13;
const BLOCK = 16;
const FPS = 10;
const SECONDS = 250;
const prepareScript = join(dirname(fileURLToPath(import.meta.url)), '../../hyperframes-prepare.mjs');

let browser;
before(async () => {
  browser = await launch();
});
after(async () => {
  await browser.close();
});

const indexOfPicture = (file) => {
  const pixels = execFileSync('ffmpeg', ['-v', 'error', '-i', file, '-f', 'rawvideo', '-pix_fmt', 'gray', '-']);
  let index = 0;
  for (let bit = 0; bit < BITS; bit++) if (pixels[(BLOCK / 2) * BITS * BLOCK + bit * BLOCK + BLOCK / 2] > 128) index |= 1 << bit;
  return index;
};

test('a clip longer than one extraction segment shows the frames HyperFrames extracts', async () => {
  const dir = project({
    'index.html': composition({
      width: BITS * BLOCK,
      height: BLOCK,
      duration: SECONDS,
      fps: FPS,
      body: `<video id="v" src="clip.mp4" muted data-start="0" data-duration="${SECONDS}" data-media-start="1.01" style="position:absolute;left:0;top:0;width:${BITS * BLOCK}px;height:${BLOCK}px"></video>`,
      script: `const tl = gsap.timeline({paused: true}); tl.to("#root", {duration: ${SECONDS}}); window.__timelines = {main: tl};`,
    }),
  });
  execFileSync('ffmpeg', [
    '-v', 'error', '-f', 'lavfi', '-i', `color=size=${BITS * BLOCK}x${BLOCK}:rate=30000/1001:duration=${SECONDS + 3}`,
    '-vf', `format=gray,geq=lum='255*mod(floor(N/pow(2,floor(X/${BLOCK}))),2)',format=yuv420p`,
    '-c:v', 'libx264', '-crf', '8', join(dir, 'clip.mp4'),
  ]);
  const prepare = (native) => {
    const out = join(mkdtempSync(join(tmpdir(), 'vrf-hf-prepared-')), 'out');
    execFileSync(process.execPath, [prepareScript, join(benchDir, 'engines/node_modules/hyperframes'), dir, out, String(FPS), JSON.stringify(native)], {
      stdio: ['ignore', 'ignore', 'inherit'],
      env: { ...process.env, HYPERFRAMES_EXTRACT_CACHE_DIR: join(out, '../cache') },
    });
    return { out, prepared: JSON.parse(readFileSync(join(out, 'prepared.json'), 'utf8')) };
  };
  const extracted = prepare({});
  const native = prepare({ native: true, extract: [] });
  const clip = native.prepared.natives.v;
  assert.ok(clip, 'the clip takes the native path');
  assert.equal(clip.segmentFrames, 120 * FPS);
  const { streams, packets } = JSON.parse(
    execFileSync('ffprobe', ['-v', 'error', '-select_streams', 'v', '-show_entries', 'stream=time_base:packet=pts', '-of', 'json', join(dir, 'clip.mp4')], {
      maxBuffer: 1 << 25,
    }),
  );
  const timescale = Number(streams[0].time_base.split('/')[1]);
  const pts = packets.map((packet) => Number(packet.pts)).sort((a, b) => a - b);

  const slots = native.prepared.frames.map((entries) => entries[0]?.[1]);
  const hf = await openHf(browser, dir, { init: false });
  const chosen = await hf.page.evaluate(
    `(() => { const at = __vrf.hf.sourceFrames(${JSON.stringify(pts)}, ${timescale}, ${JSON.stringify(clip)}); return ${JSON.stringify(slots)}.map((slot) => (slot === undefined ? null : at(slot))); })()`,
  );
  await hf.close();
  const checked = extracted.prepared.frames.flatMap((entries, frame) => (frame % 7 === 0 || frame % (120 * FPS) < 4 || frame % (120 * FPS) > 120 * FPS - 4 ? [frame] : []))
    .filter((frame) => extracted.prepared.frames[frame].length > 0);
  assert.ok(checked.some((frame) => frame >= 2 * 120 * FPS), 'the third segment is checked');
  const wrong = checked.filter((frame) => {
    const file = join(extracted.out, 'serve/__hyperframes_video_frames', extracted.prepared.frames[frame][0][1]);
    return indexOfPicture(file) !== chosen[frame];
  });
  assert.deepEqual(wrong, []);
});
