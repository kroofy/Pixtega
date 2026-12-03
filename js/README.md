# Pixtega URL builders

Reference JavaScript URL builders for
[Pixtega](https://github.com/kroofy/Pixtega), the on-demand image
derivation service. They are not published to npm: copy one into your
project instead (see [the URL builder docs](https://pixtega.com/docs/url-builder.html)).

- [`pixtega/src/index.ts`](pixtega/src/index.ts) — the full builder:
  `pixtegaUrl`, `pixtegaSrcSet`, `pixtegaPicture`, with input validation.
- [`pixtega/examples/minimal.ts`](pixtega/examples/minimal.ts) — a short
  version for one mount, embedded in the docs. The tests check it builds
  exactly the same URLs as the full builder.

Both build strings and never fetch. They cannot know your server's width
and quality allowlists, so a URL they build can still get a 400: a width or
quality outside the allowlist, or an explicit quality equal to the format's
default (omit `quality` to use the default).

The npm packages `pixtega` and `@pixtega/url` are no longer updated; their
last release is 0.1.1.

## Development

TypeScript source, no build step. Node 22.6+ strips types on import.

```bash
cd js
npm install
npm test
```
