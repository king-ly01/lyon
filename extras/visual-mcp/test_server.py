#!/usr/bin/env python3
"""Offline regression tests for the image, video and DOM sampling in server.py.

They use tiny synthetic fixtures only: no browser, network or project server.
Run from any directory with Pillow installed (``-B`` keeps the tree free of caches):

    python -B -m unittest discover -s extras/visual-mcp -p 'test_*.py'

Video cases need ``/usr/bin/ffmpeg`` with libx264 and DOM cases need ``node``;
those cases are skipped when the dependency is missing.
"""
import base64
import io
import json
import os
import shutil
import subprocess
import tempfile
import unittest

from PIL import Image

import server

HERE = os.path.dirname(os.path.abspath(__file__))
FFMPEG = '/usr/bin/ffmpeg'
CELL = (448, 252)  # inspect_video thumbnail cell, matches server.py


def workspace():
    """Return (files, directory) with an empty workspace rooted in a temporary directory."""
    directory = tempfile.mkdtemp(prefix='lyon-visual-test-')
    files = server.Files(os.open(directory, server.DIR_FLAGS), False)
    return files, directory


def release(files, directory):
    os.close(files.root)
    shutil.rmtree(directory)


def put(directory, name, image, **options):
    image.save(os.path.join(directory, name), **options)
    return name


def rendered(picture):
    with Image.open(io.BytesIO(base64.b64decode(picture['data']))) as image:
        return image.convert('RGB')


def pixels(image):
    raw = image.tobytes()
    return [tuple(raw[i:i + 3]) for i in range(0, len(raw), 3)]


def grey_levels(image):
    """Return per-pixel grey levels, asserting the picture is neutral grey on white."""
    coloured = sorted({p for p in pixels(image) if p[0] != p[1] or p[1] != p[2]})
    assert not coloured, f'coloured fringe pixels: {coloured[:8]}'
    return [r for r, _, _ in pixels(image)]


# A miniature stand-in for the browser surface the DOM sampler reads. It models the CSS
# facts the sampler depends on: opacity is not inherited, visibility is, `visible`
# overflow computes to `auto` beside a clipping axis, and `display: none` boxes are 0x0.
DOM_HARNESS = r'''
'use strict';
const fs = require('fs');
const source = fs.readFileSync(process.argv[2], 'utf8');
const spec = JSON.parse(fs.readFileSync(process.argv[3], 'utf8'));
function build(node, parent) {
  const el = {nodeType: 1, tagName: (node.tag || 'div').toUpperCase(), parentElement: parent,
              style: node.style || {}, children: [], width: node.width, height: node.height,
              rect: node.rect || [0, 0, 0, 0]};
  el.getBoundingClientRect = function () {
    for (let e = this; e; e = e.parentElement) if (e.style.display === 'none')
      return {x: 0, y: 0, width: 0, height: 0, left: 0, top: 0, right: 0, bottom: 0};
    const [x, y, w, h] = this.rect;
    return {x, y, width: w, height: h, left: x, top: y, right: x + w, bottom: y + h};
  };
  for (const child of node.children || []) el.children.push(build(child, el));
  return el;
}
const root = build(spec.tree, null), all = [];
(function walk(e) { all.push(e); e.children.forEach(walk); })(root);
const byTag = t => all.filter(e => e.tagName === t.toUpperCase());
function getComputedStyle(el) {
  const s = el.style, ox = s.overflowX || s.overflow || 'visible', oy = s.overflowY || s.overflow || 'visible';
  let visibility = s.visibility;
  for (let p = el.parentElement; visibility === undefined && p; p = p.parentElement) visibility = p.style.visibility;
  return {opacity: s.opacity === undefined ? '1' : String(s.opacity), visibility: visibility || 'visible',
          position: s.position || 'static', transform: s.transform || 'none',
          filter: s.filter || 'none', perspective: s.perspective || 'none',
          overflowX: ox === 'visible' && oy !== 'visible' ? 'auto' : ox,
          overflowY: oy === 'visible' && ox !== 'visible' ? 'auto' : oy};
}
globalThis.innerWidth = spec.innerWidth; globalThis.innerHeight = spec.innerHeight;
globalThis.getComputedStyle = getComputedStyle;
globalThis.document = {readyState: 'complete', images: [], getElementsByTagName: () => all,
                       querySelectorAll: sel => byTag(sel)};
console.log(JSON.stringify((0, eval)('(' + source.trim() + ')')()));
'''


def sample_dom(tree, viewport=(1152, 648)):
    """Run server.DOM against the fake DOM and return the canvases it reports."""
    node = shutil.which('node')
    if not node:
        raise unittest.SkipTest('node is unavailable')
    with tempfile.TemporaryDirectory(prefix='lyon-visual-dom-') as directory:
        script, dom, spec = (os.path.join(directory, n) for n in ('harness.js', 'dom.js', 'spec.json'))
        for path, text in ((script, DOM_HARNESS), (dom, server.DOM),
                           (spec, json.dumps({'innerWidth': viewport[0], 'innerHeight': viewport[1],
                                              'tree': tree}))):
            with open(path, 'w', encoding='utf-8') as out:
                out.write(text)
        done = subprocess.run([node, script, dom, spec], capture_output=True, text=True, timeout=60)
    assert done.returncode == 0, done.stderr
    return json.loads(done.stdout)


def box(rect=(0, 0, 1152, 648), style=None, *children, tag='div', **attrs):
    """Describe an element; rects are [x, y, width, height] in viewport pixels."""
    return {'tag': tag, 'rect': list(rect), 'style': style or {}, 'children': list(children), **attrs}


def canvas(rect=(0, 0, 800, 400), style=None, **attrs):
    return box(rect, style, tag='canvas', **{'width': 800, 'height': 400, **attrs})


def page(*children):
    return box((0, 0, 1152, 648), {}, box((0, 0, 1152, 648), {}, *children), tag='html')


def visible(tree):
    canvases = sample_dom(tree)['canvases']
    assert len(canvases) == 1, canvases
    return canvases[0]['visible']


class ImageSampling(unittest.TestCase):
    def test_rgb_colour_key_has_no_fringe_after_downscaling(self):
        # PNG colour-key transparency (tRNS on a truecolour image) opens as RGB. The key has
        # to become alpha before the Lanczos thumbnail, otherwise blended edge pixels keep
        # the key colour and show as an opaque coloured fringe.
        files, directory = workspace()
        try:
            image = Image.new('RGB', (512, 512), (255, 0, 0))  # red = transparent key
            for y in range(128, 384):
                for x in range(128, 384):
                    image.putpixel((x, y), (0, 0, 0))
            name = put(directory, 'key.png', image, transparency=(255, 0, 0))
            meta, picture = server.inspect_image(files, {'paths': [name], 'max_side': 256})
            levels = grey_levels(rendered(picture))
            print(f'   C07 corner {levels[0]}, centre {levels[128 * 256 + 128]}, '
                  f'{len(set(levels))} distinct grey levels', flush=True)
            self.assertEqual(list(meta['size']), [256, 256])
            self.assertEqual((levels[0], levels[128 * 256 + 128]), (255, 0))
            self.assertGreater(len(set(levels)), 2, 'edges were not resampled')
        finally:
            release(files, directory)

    def test_16bit_grey_is_scaled_by_bit_depth(self):
        files, directory = workspace()
        try:
            values = [0, 9362, 18724, 28086, 37448, 46810, 56172, 65535]
            image = Image.new('I;16', (8, 1))
            for x, value in enumerate(values):
                image.putpixel((x, 0), value)
            name = put(directory, 'grey16.png', image)
            with Image.open(os.path.join(directory, name)) as check:
                self.assertEqual(check.mode, 'I;16')
            _, picture = server.inspect_image(files, {'paths': [name]})
            levels = [r for r, _, _ in pixels(rendered(picture))]
            print(f'   C08 16-bit {values} -> grey {levels}', flush=True)
            self.assertEqual(levels, [round(v * 255 / 65535) for v in values])
        finally:
            release(files, directory)

    def test_plain_rgb_and_rgba_panels_are_unchanged(self):
        files, directory = workspace()
        try:
            rgb = put(directory, 'rgb.png', Image.new('RGB', (16, 8), (10, 200, 30)))
            rgba = Image.new('RGBA', (16, 8), (200, 10, 30, 128))
            for x in range(8, 16):
                for y in range(8):
                    rgba.putpixel((x, y), (200, 10, 30, 0))
            alpha = put(directory, 'rgba.png', rgba)
            meta, picture = server.inspect_image(files, {'paths': [rgb, alpha], 'max_side': 256})
            self.assertEqual(([list(s) for s in meta['sourceSizes']], list(meta['size'])),
                             ([[16, 8], [16, 8]], [32, 8]))
            flat = pixels(rendered(picture))
            self.assertEqual((flat[0], flat[24]), ((10, 200, 30), (255, 255, 255)))
            blend = Image.alpha_composite(Image.new('RGBA', (1, 1), 'white'),
                                          Image.new('RGBA', (1, 1), (200, 10, 30, 128))).convert('RGB')
            self.assertTrue(all(abs(a - b) <= 1 for a, b in zip(flat[16], blend.getpixel((0, 0)))), flat[16])
        finally:
            release(files, directory)


@unittest.skipUnless(os.access(FFMPEG, os.X_OK) and b'libx264' in subprocess.run(
    [FFMPEG, '-hide_banner', '-encoders'], capture_output=True).stdout, 'ffmpeg with libx264 is unavailable')
class VideoSampling(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.directory = tempfile.mkdtemp(prefix='lyon-visual-video-')
        cls.files = server.Files(os.open(cls.directory, server.DIR_FLAGS), False)
        cls.clips = {}
        for label, sar in (('wide', '2/1'), ('square', '1/1'), ('tall', '1/2')):
            cls.clips[label] = name = f'{label}.mp4'
            subprocess.run([FFMPEG, '-v', 'error', '-f', 'lavfi', '-i', 'color=c=white:s=160x120:r=4:d=1',
                            '-vf', f'setsar={sar}', '-c:v', 'libx264', '-pix_fmt', 'yuv420p',
                            '-y', os.path.join(cls.directory, name)], check=True, timeout=60)

    @classmethod
    def tearDownClass(cls):
        os.close(cls.files.root)
        shutil.rmtree(cls.directory)

    def content_box(self, label):
        """Bounding box (x0, x1, y0, y1) of the bright frame inside the first sheet cell."""
        meta, picture = server.inspect_video(self.files, {'path': self.clips[label], 'frames': 4})
        self.assertEqual(meta['sourceSize'], [160, 120])
        sheet = rendered(picture)
        self.assertEqual(sheet.size, (CELL[0] * 2, (CELL[1] + 26) * 2))
        bright = [(x, y) for y in range(CELL[1]) for x in range(CELL[0])
                  if min(sheet.getpixel((x, y))) > 32]
        xs, ys = [p[0] for p in bright], [p[1] for p in bright]
        return min(xs), max(xs) + 1, min(ys), max(ys) + 1

    def test_frames_keep_the_display_aspect_ratio(self):
        # 160x120 with SAR 2:1 displays as 320x120 (8:3), so the cell is letterboxed top and
        # bottom; SAR 1:2 displays as 80x120 (2:3) and is pillarboxed left and right.
        for label, expected in (('wide', (0, 448, 42, 210)), ('tall', (140, 308, 0, 252))):
            with self.subTest(label):
                box_ = self.content_box(label)
                print(f'   C09 {label}: content box {box_}', flush=True)
                self.assertEqual(box_, expected)

    def test_square_pixels_keep_storage_aspect_ratio(self):
        box_ = self.content_box('square')
        print(f'   C09 square: content box {box_}', flush=True)
        self.assertEqual(box_, (56, 392, 0, 252))


class DomSampling(unittest.TestCase):
    CLIP = {'overflow': 'hidden'}

    def test_hidden_canvas_cases(self):
        cases = {
            'parent opacity 0': page(box(style={'opacity': 0}, children=[canvas()])),
            'grandparent opacity 0': page(box(children=[box(style={'opacity': 0}, children=[canvas()])])),
            'parent visibility hidden': page(box(style={'visibility': 'hidden'}, children=[canvas()])),
            'parent display none': page(box(style={'display': 'none'}, children=[canvas()])),
            'scrolled above viewport': page(canvas((0, -500, 800, 400))),
            'outside clipping parent': page(box((0, 0, 100, 100), self.CLIP, canvas((200, 200, 800, 400)))),
            'outside clipping grandparent': page(box((0, 0, 100, 100), self.CLIP,
                                                     box(children=[canvas((200, 200, 800, 400))]))),
            'absolute canvas under positioned clipping parent':
                page(box((0, 0, 100, 100), {**self.CLIP, 'position': 'relative'},
                         canvas((300, 300, 800, 400), {'position': 'absolute'}))),
            'fixed canvas under transformed clipping parent':
                page(box((0, 0, 100, 100), {**self.CLIP, 'transform': 'scale(1)'},
                         canvas((300, 300, 800, 400), {'position': 'fixed'}))),
        }
        for label, tree in cases.items():
            with self.subTest(label):
                result = sample_dom(tree)['canvases'][0]
                print(f'   C10 {label}: visible={result["visible"]}', flush=True)
                self.assertIs(result['visible'], False)

    def test_visible_canvas_cases(self):
        cases = {
            'plain': page(canvas()),
            'parent opacity 0.5 twice': page(box(style={'opacity': 0.5}, children=[
                box(style={'opacity': 0.5}, children=[canvas()])])),
            'child overrides inherited visibility': page(box(style={'visibility': 'hidden'}, children=[
                canvas(style={'visibility': 'visible'})])),
            'partly clipped by parent': page(box((0, 0, 100, 100), self.CLIP, canvas())),
            'partly clipped by grandparent': page(box((0, 0, 100, 100), self.CLIP,
                                                     box(children=[canvas()]))),
            'partly outside viewport': page(canvas((1000, 500, 800, 400))),
            'absolute canvas escapes unpositioned clipping parent':
                page(box((0, 0, 100, 100), self.CLIP, canvas((300, 300, 800, 400), {'position': 'absolute'}))),
            'fixed canvas escapes unpositioned clipping parent':
                page(box((0, 0, 100, 100), self.CLIP, canvas((300, 300, 800, 400), {'position': 'fixed'}))),
            'hidden sibling': page(box(style={'opacity': 0}), canvas()),
        }
        for label, tree in cases.items():
            with self.subTest(label):
                result = sample_dom(tree)['canvases'][0]
                print(f'   C10 {label}: visible={result["visible"]}', flush=True)
                self.assertIs(result['visible'], True)

    def test_reports_sizes_and_counts(self):
        result = sample_dom(page(canvas(), canvas((0, 0, 10, 10), width=3, height=4)))
        self.assertEqual((result['canvasCount'], len(result['canvases'])), (2, 2))
        self.assertEqual((result['canvases'][0]['width'], result['canvases'][0]['cssHeight']), (800, 400))
        self.assertEqual((result['canvases'][1]['width'], result['canvases'][1]['cssWidth']), (3, 10))


class BlankDetection(unittest.TestCase):
    @staticmethod
    def checkerboard(cell):
        dark, light = bytes((0, 0, 0)) * cell, bytes((255, 255, 255)) * cell
        rows = [(light + dark) * (1152 // (2 * cell)), (dark + light) * (1152 // (2 * cell))]
        band = bytes(rows[0]) * cell + bytes(rows[1]) * cell
        return Image.frombytes('RGB', (1152, 648), band * (648 // (2 * cell)))

    def test_periodic_textures_are_not_blank(self):
        # Box-averaged thumbnails fold a checkerboard whose period divides the block into flat grey.
        for cell in (1, 2, 3, 4, 6, 12):
            with self.subTest(cell):
                stats = server.visual_stats(self.checkerboard(cell))
                print(f'   C11 checkerboard cell {cell}px: {stats}', flush=True)
                self.assertFalse(stats['likelyBlank'])
                self.assertAlmostEqual(stats['maxChannelStddev'], 127.5, delta=1)

    def test_uniform_frames_are_blank(self):
        for colour in ('white', '#fdfdfd', '#010101', '#f0f0f0', '#202020'):
            with self.subTest(colour):
                stats = server.visual_stats(Image.new('RGB', (1152, 648), colour))
                self.assertTrue(stats['likelyBlank'])
                self.assertEqual(stats['maxChannelStddev'], 0)

    def test_low_contrast_layout_is_not_blank(self):
        image = Image.new('RGB', (1152, 648), 'white')
        image.paste((32, 32, 32), (0, 0, 800, 400))
        stats = server.visual_stats(image)
        self.assertFalse(stats['likelyBlank'])
        self.assertGreater(stats['maxChannelStddev'], 100)



@unittest.skipUnless(os.name == 'posix', 'POSIX signal and pipe behavior')
class InputTransport(unittest.TestCase):
    def test_pipe_and_file_oversize_recovery(self):
        import sys
        with tempfile.TemporaryDirectory() as root:
            cmd = [sys.executable, '-B', server.__file__, '--workspace', root]
            ping = b'{"jsonrpc":"2.0","method":"ping","id":1}'
            data = (ping.ljust(server.LINE-1) + b'\n' + ping.ljust(server.LINE) + b'\n' +
                    b'x' * (4 * server.LINE) + b'\n' + ping + b'\n' + ping)
            with tempfile.TemporaryFile() as stream:
                stream.write(data)
                stream.seek(0)
                for kwargs in [{'input': data}, {'stdin': stream}]:
                    result = subprocess.run(cmd, **kwargs, capture_output=True, timeout=10, check=True)
                    rows = [json.loads(line) for line in result.stdout.splitlines()]
                    self.assertEqual([r.get('error', {}).get('code', r['id']) for r in rows],
                                     [1, -32700, -32700, 1, 1])

    def test_interrupt_idle_pipe(self):
        import select
        import signal
        import sys
        with tempfile.TemporaryDirectory() as root:
            cmd = [sys.executable, '-B', server.__file__, '--workspace', root]
            # Background shell jobs can inherit SIG_IGN. Emulate a foreground child.
            cmd[2:2] = ['-c', 'import runpy,signal,sys; '
                        'signal.signal(signal.SIGINT,signal.default_int_handler); '
                        'sys.argv.pop(0); runpy.run_path(sys.argv[0],run_name="__main__")']
            with subprocess.Popen(cmd, stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
                try:
                    child.stdin.write(b'{"jsonrpc":"2.0","method":"ping","id":1}\n')
                    child.stdin.flush()
                    self.assertTrue(select.select([child.stdout], [], [], 5)[0])
                    self.assertEqual(json.loads(child.stdout.readline())['id'], 1)
                    child.send_signal(signal.SIGINT)
                    self.assertEqual(child.wait(timeout=3), 0)
                finally:
                    if child.poll() is None:
                        child.kill()


if __name__ == '__main__':
    unittest.main(verbosity=2)
