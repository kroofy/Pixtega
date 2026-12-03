# pixtega

Reference URL builders for [Pixtega](https://github.com/kroofy/Pixtega),
the on-demand image derivation service. Pure string helpers; no fetching,
no dependencies.

**Not published to npm.** Copy [`src/index.ts`](src/index.ts) into your
project, or the shorter [`examples/minimal.ts`](examples/minimal.ts) (see
[the URL builder docs](https://pixtega.com/docs/url-builder.html)). The npm
packages `pixtega` and `@pixtega/url` stay at 0.1.1.

The file is TypeScript. Node 22.6+ strips types on import; bundlers
compile it as usual.

```js
import { pixtegaUrl, pixtegaSrcSet, pixtegaPicture } from "./pixtega";

pixtegaUrl({
  base: "https://images.example.com",
  mount: "public",
  path: "photos/example.6acca6c1.jpg",
  width: 1280,
  format: "webp",
});
// => "https://images.example.com/images/public/photos/example.6acca6c1.jpg/w1280.webp"

pixtegaSrcSet({ base, mount, path, format: "webp", widths: [640, 1280] });
// => ".../w640.webp 640w, .../w1280.webp 1280w"

pixtegaPicture({
  base, mount, path,
  widths: [640, 1280],
  formats: ["avif", "webp", "jpeg"],
  sizes: "(max-width: 640px) 100vw, 640px",
});
// => { sources: [{ type, srcset, sizes }, ...], img: { src } }
// `sizes` goes on each <source>; the fallback <img> is src-only.
```

Options for `pixtegaUrl`:

| Option | Meaning |
| --- | --- |
| `base` | Service origin, e.g. `"https://images.example.com"`. `""` gives relative URLs. |
| `mount` | Configured Source name, `[a-z][a-z0-9-]{0,31}`. |
| `path` | Decoded source path: `"a/b.jpg"` or `["a", "b.jpg"]`. Encoded here; do not pre-encode. |
| `width` | Integer 1..=16384, must be in the server's width allowlist. |
| `format` | `"webp"`, `"avif"`, or `"jpeg"` (no aliases). |
| `quality` | Optional. Must be in the format's quality allowlist and not equal its default; omit for the default. |
| `pathPrefix` | Server's configured prefix, default `"/images"`. |

The client cannot know your server's width and quality allowlists, so a
URL it accepts can still get a 400. It does reject everything the fixed
URL grammar rejects (bad mounts, dot segments, control characters,
non-canonical values), and it percent-encodes source paths exactly the way
the server requires.

MIT, part of the [Pixtega repository](https://github.com/kroofy/Pixtega)
under `js/pixtega`.
