RainViewer public tile fixtures downloaded on 2026-12-20 from the current
`https://api.rainviewer.com/public/weather-maps.json` index. The index's latest
frame at capture time was `/v2/radar/5cf84e43799e`.

- `unsupported-zoom-z8.png`: `/256/8/128/128/2/1_1.png`, a 1370-byte palette
  image. A second z=8 tile at x=130,y=88 had identical decoded RGBA pixels,
  despite being requested for the Paris tile coordinate.
- `fully-transparent-z7.png`: `/256/7/64/64/2/1_1.png`, a 334-byte PNG that
  decodes to a uniform `[0, 0, 0, 0]` 256x256 image. This is documented only as
  a fully transparent tile; its pixels do not distinguish no-data from clear
  weather, and the PNG itself carries no label.
- `paris-z7-sample.png`: `/256/7/65/44/2/1_1.png`, a public z=7 Paris-area tile
  with both transparent and non-transparent pixels (49 distinct RGBA values).
  It is retained as a genuine non-placeholder response sample; the fixture
  alone does not establish that precipitation was present at that instant.
  Its encoded size is 16,444 bytes, so it is not evidence for the small-valid-
  image regression; that edge case is covered with a deterministic sparse
  256x256 PNG under 2,000 bytes.

These are small response samples from RainViewer's public API. No explicit
fixture redistribution license was located during this task; consult the
upstream terms before redistributing them outside this repository. Detection
is exact decoded-pixel matching, so unobserved placeholder variants remain
unknown and are intentionally not guessed.
