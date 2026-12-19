# Encoder clips for the decoder check

Two short H.264 streams made by a real encoder (x264 through ffmpeg 6.1.1) from ffmpeg's own
synthetic test source, so the board check (`vdec=test`) also decodes CABAC, B pictures, intra and
inter prediction, transforms and the deblocking filter, which the generated streams of
`vibe_vdec::synth` (I_PCM and skipped macroblocks only) leave out. Nothing here comes from outside
the repository but these encoder outputs; no source image or video is involved.

| File | What |
|---|---|
| `x264-baseline.h264` | 320x180 (cropped from 320x192), 30 pictures, Constrained Baseline (CAVLC, no B pictures), 34 014 bytes |
| `x264-high.h264` | the same pictures, High profile (CABAC, up to 3 B pictures), 31 543 bytes |
| `*.fnv` | `320x180 30`, then the hash of each picture ffmpeg's own decoder outputs, in output order (`vibe_vdec::hash`: 64-bit FNV-1a over the NV12 picture, luma then interleaved chroma) |

Made with (the `make_clips` test in `../ffmpeg.rs` runs exactly this and writes the hash files):

```sh
ffmpeg -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 30 -c:v libx264 -profile:v baseline -pix_fmt yuv420p -f h264 x264-baseline.h264
ffmpeg -f lavfi -i testsrc2=size=320x180:rate=30 -frames:v 30 -c:v libx264 -profile:v high -bf 3 -pix_fmt yuv420p -f h264 x264-high.h264
# hashes: ffmpeg -f h264 -i CLIP -f rawvideo -pix_fmt nv12 -, hashed per 86 400-byte frame
```

To make them again: `VDEC_CLIPS_OUT=$PWD/libs/vdec/tests/data cargo test -p vibe-vdec --release
--test ffmpeg -- --ignored make_clips` (another x264 version gives other bytes and other hashes:
commit both together). `cargo test -p vibe-vdec --release --test ffmpeg -- --ignored
committed_clips_match_ffmpeg` checks the committed pair. For the Banana Pi builds xtask puts both
pairs into the system image at `/lib/vdec-test/`, where the board check finds them.
