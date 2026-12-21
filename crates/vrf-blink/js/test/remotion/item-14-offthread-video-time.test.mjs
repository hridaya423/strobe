import { after, before, describe, test } from 'node:test';
import assert from 'node:assert/strict';
import { VERSIONS, bundleFixture, launch, seek } from './harness.mjs';
import { serve } from './serve.mjs';

const BMP = Buffer.from('424d3a000000000000003600000028000000010000000100000001001800000000000400000000000000000000000000000000000000ff00ff00', 'hex');
const FPS = 30;

const interpolate = (x, input, output) => {
  const [i0, i1, i2] = input;
  const [o0, o1, o2] = output;
  return x < i1 ? o0 + ((x - i0) * (o1 - o0)) / (i1 - i0) : o1 + ((x - i1) * (o2 - o1)) / (i2 - i1);
};

const FETCHING = ['4.0.240', '4.0.548'];
const PAGE_CLAMPS = new Set(['4.0.548']);

const pageTime = (frame, start, playbackRate) => interpolate(frame, [-1, start, start + 1], [-1, start, start + playbackRate]) / FPS;

describe('item_14_offthread_video_time', () => {
  let stub;
  let requests;
  before(async () => {
    requests = [];
    stub = await serve('/nonexistent', {
      onRequest: (url, _req, res) => {
        requests.push({ time: Number(url.searchParams.get('time')), src: url.searchParams.get('src'), transparent: url.searchParams.get('transparent'), path: url.pathname });
        res.writeHead(200, { 'content-type': 'image/bmp', 'access-control-allow-origin': '*', 'cache-control': 'no-store' });
        res.end(BMP);
        return true;
      },
    });
  });
  after(() => stub.close());

  const timesFor = async (version, compositionId, frames) => {
    const run = await launch(bundleFixture(version, 'offthread'), { width: 64, height: 64, config: { proxyPort: stub.port }, init: { compositionId } });
    try {
      const seen = {};
      for (const frame of frames) {
        requests.length = 0;
        await seek(run.page, frame);
        seen[frame] = requests.map((r) => r.time);
      }
      return seen;
    } finally {
      await run.close();
    }
  };

  const expectTimes = (seen, cases) => {
    for (const [frame, expected] of cases) {
      assert.equal(seen[frame].length, 1, `one request for frame ${frame}`);
      assert.ok(Math.abs(seen[frame][0] - expected) < 1e-9, `frame ${frame}: got ${seen[frame][0]}, formula says ${expected}`);
    }
  };

  for (const version of VERSIONS) {
    describe(version, () => {
      test('playbackRate 0.5 and 2 with startFrom follow the interpolate formula', async () => {
        const seen = await timesFor(version, 'Rates', [1, 15, 29, 31, 40, 61, 75]);
        expectTimes(seen, [
          [1, pageTime(1, 0, 0.5)],
          [15, pageTime(15, 0, 0.5)],
          [29, pageTime(29, 0, 0.5)],
          [31, pageTime(1 + 10, 10, 2)],
          [40, pageTime(10 + 10, 10, 2)],
          [61, pageTime(1, 0, 1)],
          [75, pageTime(15, 0, 1)],
        ]);
      });

      test('a Sequence that starts before zero reads ahead in the source', async () => {
        const seen = await timesFor(version, 'Negative', [5, 20, 30]);
        expectTimes(seen, [
          [5, pageTime(25, 0, 1)],
          [20, pageTime(40, 0, 1)],
          [30, pageTime(50, 0, 1)],
        ]);
      });

      test('a Loop restarts the source time every iteration', async () => {
        const seen = await timesFor(version, 'Looped', [1, 9, 11, 25]);
        expectTimes(seen, [
          [1, pageTime(1, 0, 1)],
          [9, pageTime(9, 0, 1)],
          [11, pageTime(1, 0, 1)],
          [25, pageTime(5, 0, 1)],
        ]);
      });

      test('a negative frame requests a negative time unless the page clamps it; the proxy clamps either way', async () => {
        requests.length = 0;
        const run = await launch(bundleFixture(version, 'offthread'), { width: 64, height: 64, config: { proxyPort: stub.port }, init: { compositionId: 'Frozen' } });
        await run.close();
        assert.equal(requests.length, 1);
        const expected = PAGE_CLAMPS.has(version) ? 0 : pageTime(-3, 0, 1);
        assert.ok(Math.abs(requests[0].time - expected) < 1e-9);
        assert.equal(Math.max(0, requests[0].time), 0);
      });

      test('the request goes to the proxy port with src, time and transparent', async () => {
        requests.length = 0;
        await timesFor(version, 'Alpha', [1]);
        assert.ok(requests.length >= 1);
        const last = requests.at(-1);
        assert.equal(last.path, '/proxy');
        assert.equal(last.src, 'http://assets.invalid/clip.mp4');
        assert.equal(last.transparent, 'true');
      });
    });
  }
});

describe('item_14_offthread_video_preload', () => {
  let stub;
  let requests;
  let failing;
  before(async () => {
    stub = await serve('/nonexistent', {
      onRequest: (url, _req, res) => {
        const media = Math.round(Number(url.searchParams.get('time')) * FPS);
        requests.push(media);
        const headers = { 'access-control-allow-origin': '*', 'cache-control': 'no-store' };
        if (failing.delete(media)) {
          res.writeHead(500, headers);
          res.end('not yet');
          return true;
        }
        const image = Buffer.from(BMP);
        image[56] = media;
        res.writeHead(200, { ...headers, 'content-type': 'image/bmp' });
        res.end(image);
        return true;
      },
    });
  });
  after(() => stub.close());

  const shown = `[...document.images].map((img) => {
    const canvas = new OffscreenCanvas(1, 1);
    const context = canvas.getContext('2d');
    context.drawImage(img, 0, 0, 1, 1);
    return context.getImageData(0, 0, 1, 1).data[0];
  })`;

  const play = async (version, compositionId, frames, fail = []) => {
    requests = [];
    failing = new Set(fail);
    const run = await launch(bundleFixture(version, 'offthread'), {
      width: 64,
      height: 64,
      config: { proxyPort: stub.port, serveUrl: 'http://unused.invalid' },
      init: { compositionId },
    });
    try {
      const seen = [];
      for (const frame of frames) {
        const before = requests.length;
        await seek(run.page, frame);
        await run.page.eval('new Promise((resolve) => requestIdleCallback(resolve, { timeout: 200 }))');
        seen.push({ frame, asked: requests.slice(before), shown: await run.page.eval(shown) });
      }
      return seen;
    } finally {
      await run.close();
    }
  };

  const range = (from, to) => Array.from({ length: to - from }, (_, i) => from + i);

  for (const version of FETCHING) {
    describe(version, () => {
      test('frames in order are each fetched once, one frame before they are shown', async () => {
        const seen = await play(version, 'Rates', range(60, 68));
        assert.deepEqual(seen.map((s) => s.shown), range(0, 8).map((media) => [media]));
        assert.deepEqual(seen.map((s) => s.asked), [[0], [1, 2], [3], [4], [5], [6], [7], [8]]);
      });

      test('a jump shows the frame it asked for, not the preloaded one', async () => {
        const seen = await play(version, 'Rates', [60, 61, 62, 70, 71, 72]);
        assert.deepEqual(seen.map((s) => s.shown), [[0], [1], [2], [10], [11], [12]]);
        assert.deepEqual(seen[3].asked, [10]);
      });

      test('a preload that fails is fetched again when the frame is shown', async () => {
        const seen = await play(version, 'Rates', range(60, 65), [3]);
        assert.deepEqual(seen.map((s) => s.shown), range(0, 5).map((media) => [media]));
        assert.equal(seen.flatMap((s) => s.asked).filter((media) => media === 3).length, 2);
      });

      test('two videos of one source preload nothing', async () => {
        const seen = await play(version, 'Twice', range(0, 5));
        assert.deepEqual(
          seen.slice(1).map((s) => s.asked.toSorted((a, b) => a - b)),
          range(1, 5).map((f) => [f, f + 20]),
        );
        assert.deepEqual(seen.map((s) => s.shown), range(0, 5).map((f) => [f, f + 20]));
      });
    });
  }
});
