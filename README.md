# upscale-cli

`upscale` is a small fal.ai video-upscaling CLI for the Seedance 480p → 1080p/2K/4K resolution-arbitrage workflow.

## Install

Release assets are published as:

```text
https://github.com/radjathaher/upscale-cli/releases/download/v<version>/upscale-cli-<version>-darwin-aarch64.tar.gz
https://github.com/radjathaher/upscale-cli/releases/download/v<version>/upscale-cli-<version>-linux-x86_64.tar.gz
```

## Auth

Set `FAL_KEY`, or provide `/run/secrets/FAL_KEY`.

## Usage

```bash
upscale video input.mp4 --out upscaled.mp4
upscale video input.mp4 --model topaz --target 1080p --out topaz.mp4
upscale benchmark fal-face --video input.mp4 --out-dir ./bench
upscale pricing --seconds 15 --pretty
```

Default path:

```text
fal ByteDance Upscaler → 1080p · 30fps · standard tier · aigc preset
```

Supported models:

- `bytedance`
- `topaz`
- `flashvsr`
- `seedvr`

The CLI uploads local files to fal storage, submits queue jobs, polls to completion, downloads the resulting video, and prints JSON metadata.
