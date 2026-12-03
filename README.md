# Pixtega

[![CI](https://github.com/kroofy/Pixtega/actions/workflows/ci.yml/badge.svg)](https://github.com/kroofy/Pixtega/actions/workflows/ci.yml)
[![Mutants](https://github.com/kroofy/Pixtega/actions/workflows/mutants.yml/badge.svg)](https://github.com/kroofy/Pixtega/actions/workflows/mutants.yml)

An on-demand image derivation service. It fetches an image from a
configured Source (HTTP(S), filesystem, or S3), derives a bounded variant
(width, format, optional quality), and returns cacheable image bytes.

The Rust crate and binary are also named `pixtega`.

This README is the reference for the service's behavior and operation:
URL contract, caching, error taxonomy, configuration, and deployment.

## Documentation

The docs site sources live in [website/](website/) (a static Cloudflare
Workers assets site):

- [Home](website/public/index.html) — what Pixtega is and why
- [Getting started](website/public/docs/getting-started.html) — local and Docker
- [Configuration](website/public/docs/configuration.html) — precedence, schema, limits
- [API reference](website/public/docs/api.html) — URL grammar, caching, errors
- [AWS Lambda](website/public/docs/aws-lambda.html) — recommended serverless path

For deployment on AWS Lambda, see the step-by-step guide in
[deploy/lambda/README.md](deploy/lambda/README.md) and the `lambda` target
of the [Dockerfile](Dockerfile).

## Quick start (bundled fixtures, no network)

```bash
cargo run -- config.local.toml
# in another shell:
curl -o out.webp 'http://127.0.0.1:8080/images/fixtures/photos/example.6acca6c1.jpg/w640.webp'
```

## URL contract

```text
GET /images/{mount}/{source-path}/{transform}
```

Example:

```text
GET /images/public/photos/example.6acca6c1.jpg/w1280.webp
```

- `{mount}` selects a configured Source. Callers can never supply a
  hostname, bucket, directory, or transport.
- `{source-path}` is everything between the mount and the final segment.
  It is opaque, decoded exactly once, and strictly validated (no traversal,
  no encoded delimiters, canonical percent encoding only).
- `{transform}` is the final segment: `w{width}[,q{quality}].{format}` with
  `format` one of `webp`, `avif`, `jpeg` (no aliases). Width must be in the
  configured allowlist; quality must be in the selected format's allowlist.
  Omitting `q` uses the format's default; spelling out the default is
  rejected so each derived image has exactly one URL.
- No query parameters are defined: any non-empty query string is a 400, so
  each derived image has exactly one URL.
- `GET` and `HEAD` are supported; `HEAD` returns exactly the `GET`
  response — same status and headers, including `Content-Length` — with
  the body dropped. Anything else is 405 with `Allow: GET, HEAD`. Request
  targets over 8192 bytes are rejected.

The service never upscales: a source narrower than the requested width
keeps its original dimensions.

### Caching

| Response | Cache-Control |
| --- | --- |
| 200 | `public, max-age={success_ttl_seconds}`, plus `, s-maxage={success_shared_ttl_seconds}` when that is set and `, immutable` when `success_immutable = true` |
| 304 | same policy the matching 200 would have used |
| 404 | `public, max-age={not_found_ttl_seconds}` |
| every other error | `no-store` |

**Recommended: content-hashed source names, cached for one year.** Give
every source image a strongly identifying name — a content hash such as
`photos/example.6acca6c1.jpg` — and never overwrite it. A path then always
means the same bytes, so there is no reason to cache it for less than a
year:

```toml
success_ttl_seconds = 31536000
success_immutable = true
```

Every 200 (and 304) is then served with
`public, max-age=31536000, immutable`, and changing an image means
publishing it under a new name.

If your source paths can be overwritten, the lifetime is at your
discretion: leave `success_immutable` off and pick a `success_ttl_seconds`
you can live with. The service has no cache-busting parameter, so a changed
image at the same path is only picked up once that lifetime runs out. Never
set `success_immutable = true` for paths that can change.

A 200 carries an `ETag` when the Source exposed an object identity (S3
`ETag`/`VersionId`, HTTP `ETag`, or filesystem mtime+size+key). The tag
is that identity plus the resolved Transform plus a derivation
generation, and it is always weak (`W/"…"`): the same source and
Transform give the same picture, but not necessarily the same bytes
across libvips builds. A caller (or CDN) that sends `If-None-Match` gets
`304 Not Modified` when the tag still matches, without a source-body
fetch or encode. A HEAD the origin refuses (other than timeout) is
ignored and the service fetches instead. No identity, or a mismatch, is
a normal 200. There is no `Last-Modified`. The generation changes only
when caches should pick up new output for unchanged sources; a release
that changes it says so.

#### Behind a CDN

Browsers and the CDN can keep a 200 for different lifetimes. Keep the
year-long `immutable` policy above for browsers and give the CDN about a
day with `success_shared_ttl_seconds = 86400`, sent as `s-maxage`, which
browsers ignore. CloudFront's cache policy **Maximum TTL** must not be
lower (its one-year default is fine). Each day a requested image is
revalidated with `If-None-Match`, which costs a metadata lookup at the
source (a 304) unless the source or the generation changed. A new
release's output therefore reaches the CDN within a day without
invalidations; browsers that already hold an image
keep it until their own lifetime ends. To replace everything at the CDN
at once, invalidate `/*`.

Also recommended in front of the service:

- **Origin Shield**, so concurrent misses for the same image from many
  edge locations reach the service once.
- **An AWS WAF rate-based rule** on the distribution. The service cannot
  tell clients apart behind CloudFront; the edge can.

### Error taxonomy

Errors are JSON: `{ "error": "message" }`.

| Status | Meaning |
| --- | --- |
| 400 | invalid path, mount, query, transform, width, format, or quality |
| 404 | the Source answered authoritatively that the object is absent |
| 405 | method other than GET or HEAD |
| 500 | flatten/encode failed after a valid source was accepted |
| 502 | Source answered without a usable object: permission denied, unexpected upstream status, oversized content (including an output taller or wider than the encoder accepts: 16383 px for WebP, 16384 for AVIF, 65500 for JPEG), undecodable or unsupported image bytes |
| 504 | fetching the Source timed out, or the whole request exceeded `request_timeout_ms` |

Permission denial is always 502, never 404, so a misconfigured bucket
cannot be cached as "missing".

## Configuration

TOML, passed as the first CLI argument or via `CONFIG_FILE` (inline TOML
via `CONFIG` is also supported). The schema is closed: unknown fields stop
startup, as does any invalid value. See [config.example.toml](config.example.toml)
for the full annotated shape; every validation rule is enforced at startup
with a specific error message.

Key limits:

| Field | Range | Purpose |
| --- | --- | --- |
| `allowed_widths` | each in 1..=16384 | the closed Width Allowlist |
| `max_download_bytes` | 1..=104857600 | source size cap, enforced on the advertised length and again while streaming |
| `max_source_megapixels` | 1..=500 | decode bomb guard, checked from header metadata before decoding |
| `max_avif_source_megapixels` | 1..=`max_source_megapixels` | the same guard for AVIF sources, which decode whole at about 20 MB per megapixel (optional, defaults to `max_source_megapixels`) |
| `download_timeout_ms` | 1..=60000 | one timeout over the whole source exchange; never larger than `request_timeout_ms` |
| `request_timeout_ms` | 1..=300000 | whole-request deadline (optional, default 9000); permit wait, fetch, and processing spend from this one budget |
| `max_redirects` | 0..=10 | HTTP(S) redirect bound (same origin, same base path only) |
| `max_concurrent_derivations` | 1..=64 | process-wide fetch+process permits |
| `success_ttl_seconds` | 1..=31536000 | cache lifetime of 200s; one year is recommended with content-hashed source names |
| `success_immutable` | `true` \| `false` | add `immutable` to 200s (optional, default `false`); only for source paths that are never overwritten |
| `success_shared_ttl_seconds` | 1..=`success_ttl_seconds` | add `s-maxage` to 200s and 304s: how long a CDN keeps them before revalidating, while browsers keep `success_ttl_seconds` (optional, default: left out) |
| `not_found_ttl_seconds` | 1..=3600 | cache lifetime of 404s |

`request_timeout_ms` is the deadline for answering one request: waiting for
a `max_concurrent_derivations` permit, the source fetch (bounded by
`download_timeout_ms`, which must not exceed it), and decode/resize/encode
all spend from the same budget, and expiry is a real 504 with
`Cache-Control: no-store` — a request queued behind slow derivations can
therefore time out before its fetch or processing even starts. Keep the
deadline below any host kill deadline
(for example an AWS Lambda function timeout), so the service answers before
the host tears the response down mid-stream. A timed-out encode cannot be
cancelled: it keeps occupying its `max_concurrent_derivations` slot until
libvips returns.

Each enabled format gets its own `[formats.<name>]` block with a required
`default_quality` and an optional `allowed_qualities` list (empty or absent
means callers cannot pass `q` for that format at all).

Sources:

```toml
[[sources]]
mount = "public"          # [a-z][a-z0-9-]{0,31}, unique
key_prefix = "media"      # omitted => defaults to the mount; "" => none
transport = "http"        # or "filesystem" or "s3"
base_url = "https://images.example.test"
```

- `http`: `base_url` (http or https) plus optional `ca_certificate_file`
  (PEM, HTTPS only, resolved relative to the config file) for local fixture
  servers. Hostname verification always stays on. Use HTTPS outside
  loopback and trusted private networks; plain `http` is supported
  intentionally for local fixtures and trusted internal hops only.
- `filesystem`: `root`, resolved relative to the config file and
  canonicalized at startup. Symlinks below the root are always rejected.
- `s3`: `bucket` and `region`, plus optional `endpoint_url` and
  `force_path_style` for local S3-compatible servers. Transport failures
  that never got an HTTP response (stale connection, DNS, TLS reset) are
  retried inside `download_timeout_ms`; service errors (403, 404, 5xx)
  stay one attempt.

### Pinning sources to trusted origins

Every upstream fetch destination is fixed by the operator: callers select
only a mount, never a host. Pin each `base_url` (and S3 `endpoint_url`) to
an origin you control, over HTTPS wherever it crosses a network you do not.

On top of that, a destination policy is enforced at startup and again on
every fetch: a `base_url` or `endpoint_url` whose host is loopback,
link-local (where cloud instance-metadata endpoints live), unspecified,
RFC 1918 private, carrier-grade NAT, IPv6 unique-local, `localhost`, or a
reserved-internal name (`metadata`, `*.internal`) is a startup error. The
HTTP adapter re-checks the same policy before every connection, including
each redirect hop — redirects are additionally bounded and must stay on the
configured scheme, host, port, and base path.

For local development against fixture servers, opt out per source:

```toml
[[sources]]
mount = "dev"
transport = "http"
base_url = "http://127.0.0.1:9000"
allow_private_destinations = true   # local development only
```

The policy checks the literal configured host and does not resolve DNS, so
it cannot detect a public hostname that resolves to a private address —
another reason to point sources only at origins you control.

## S3 credentials and permissions

Credentials are never read from TOML. The adapter uses the standard AWS SDK
credential provider chain: environment variables
(`AWS_ACCESS_KEY_ID`/`AWS_SECRET_ACCESS_KEY`), shared config/credentials
files and profiles, and instance/task roles.

The service needs `s3:GetObject` on the configured prefix. With
`GetObject` alone, S3 answers a missing key with 403, which the service
reports (correctly, per the error taxonomy) as 502 source-unavailable.
Grant `s3:ListBucket` on the bucket if you want missing keys to become
cacheable 404s.

## Running

### Local (Linux)

```bash
# Debian/Ubuntu build dependencies (libvips 8.17+ required; Ubuntu 26.04+)
sudo apt-get install libvips-dev libheif-plugin-aomenc pkg-config
cargo run -- config.local.toml
```

The pinned libvips bindings (`=2.3.0`) pass argument names introduced in
libvips 8.17, so older distribution packages (e.g. Ubuntu 24.04's libvips
8.15) fail at runtime. Ubuntu splits libheif encoders into plugin packages; without
`libheif-plugin-aomenc`, AVIF encoding is unavailable and the service will
refuse to start when `[formats.avif]` is enabled (it verifies every enabled
encoder at startup).

### Local (macOS)

```bash
brew install vips pkg-config
cargo run -- config.local.toml
```

Homebrew's `vips` includes AVIF support via libheif.

### Container

```bash
docker build -t pixtega .
docker run --rm -p 8080:8080 pixtega            # serves config.example.toml
docker run --rm -p 8080:8080 \
  -v "$PWD/myconfig.toml:/config/config.toml:ro" \
  pixtega /config/config.toml
```

The image builds its own libvips with only the codecs the service uses
(JPEG, PNG, WebP, AVIF) instead of installing the distribution's, which
links every format libvips knows. On a cold page cache, starting and
answering the first request reads 20 MB from disk instead of 62 MB, and
the service idles at 25 MB of resident memory instead of 48 MB.
`scripts/bench/coldstart.sh` measures both for any image.

`docker stop` (SIGTERM) and Ctrl-C (SIGINT) are a graceful shutdown:
requests already in flight are answered, then the process exits 0.

### AWS Lambda

The `lambda` target of the same [Dockerfile](Dockerfile)
(`docker build --target lambda .`) is that image plus the AWS Lambda Web
Adapter extension, configured inline via the `CONFIG` environment
variable. The full walkthrough (ECR, IAM, Function URL, curl smoke test)
is in [deploy/lambda/README.md](deploy/lambda/README.md).

### Memory

Decoding and encoding need scratch memory in proportion to the images
being derived, and the allocator keeps it mapped for the next request
rather than returning it each time. Once no derivation has run for five
seconds the service hands that memory back to the operating system, so
resident memory after a burst settles near its idle size instead of at
the burst's peak. On glibc the service also sets the allocator's arena
count to `max_concurrent_derivations` at startup, which takes precedence
over a `MALLOC_ARENA_MAX` in the environment.

How much a derivation needs depends mostly on the source's format. A 38
megapixel JPEG, PNG, or WebP source peaks between 35 and 200 MB,
depending on the format and the output width. An AVIF source is decoded
whole whatever the output width, at about 20 MB per megapixel and twice
that with transparency, so a 38 megapixel AVIF peaks above 700 MB. If
your sources include AVIF, size memory for `max_concurrent_derivations`
of the largest at once, or lower `max_avif_source_megapixels`.
`scripts/bench/bench.sh` measures all of this for any image.

## Building URLs

There is no client package to install: copy a URL builder into your
project. [The URL builder page](https://pixtega.com/docs/url-builder.html)
has a short function to paste, checked against the full builder in
[js/pixtega/examples/minimal.ts](js/pixtega/examples/minimal.ts). The full
builder, with input validation and `<picture>` data (`pixtegaUrl`,
`pixtegaSrcSet`, `pixtegaPicture`), is the single file
[js/pixtega/src/index.ts](js/pixtega/src/index.ts). The npm packages
`pixtega` and `@pixtega/url` are no longer updated; their last release is
0.1.1.

## Observability

One structured JSON completion event per request on stdout, with status, a
stable outcome from a closed set (`success`, `rejected_request`,
`not_found`, `timeout`, `source_too_large`, `source_unavailable`,
`undecodable_source`, `flatten_failed`, `encode_failed`),
mount, output width/format, upstream status, byte counts, elapsed
milliseconds, and a `request_id`. It also says where the time went:
`identify_ms` (the `If-None-Match` lookup), `wait_ms` (waiting for a
derivation permit), `fetch_ms`, and `process_ms`, each present only when
that stage ran, and for a timeout, `timeout_phase` (`identify`, `queue`,
`fetch`, or `process`). The `request_id` is the caller's `X-Request-Id`,
else CloudFront's `X-Amz-Cf-Id`, else generated. When a source failure
carries an internal `detail` (for example `s3 dispatch failure` vs
`s3 service error: AccessDenied`), a separate
`{"event":"source_error","level":"warn","request_id":"...","detail":"..."}`
line is emitted immediately before `request_completed`. A processing
failure (undecodable source, flatten, or encode) likewise emits
`{"event":"process_error","level":"error","request_id":"...","detail":"..."}`
with the libvips diagnostic. `detail` is for logs only
and never appears in the client JSON body. Response bodies, credentials,
and query strings are never logged.

## Development

See [CONTRIBUTING.md](CONTRIBUTING.md) for build setup and PR expectations.

```bash
./scripts/check.sh   # formatting, clippy, unit + integration tests
```

Tests run entirely against loopback fixture servers (including local
S3-compatible and TLS fixtures) and need no credentials or public network
access.

Mutation testing:

```bash
cargo install cargo-mutants
cargo mutants
```

Configuration and exclusions (with reasons) live in
[.cargo/mutants.toml](.cargo/mutants.toml); the semantic-mutant manifest is
in [docs/semantic-mutants.md](docs/semantic-mutants.md).

## CI, mutation score, and releases

Full details in [docs/ci.md](docs/ci.md).

- **CI** runs `./scripts/check.sh`, `cargo-audit` on `Cargo.lock`, and
  `./scripts/container-acceptance.sh` on every PR and push to `main`.
  Dependabot covers cargo, Actions, `js/` npm, and Dockerfile `FROM`
  tags; the libvips source pin in `scripts/build-libvips.sh`, native
  Ubuntu codec packages, and Lambda adapter releases are a manual
  bump/rebuild/watch — see [docs/ci.md](docs/ci.md).
- **Mutation score**: the project threshold is ≥ 90%. The Mutants workflow
  (weekly on `main` + manual dispatch) runs the full `cargo mutants`
  suite, publishes the score in the run's job summary and a
  `mutants-report` artifact (`mutants-score.json` + the full
  `mutants.out/` report), and fails below 90%. The latest recorded score
  is in the job summary of the most recent
  [Mutants run](https://github.com/kroofy/Pixtega/actions/workflows/mutants.yml)
  (badge above).
- **Releases**: `git tag vX.Y.Z && git push origin vX.Y.Z` builds and
  pushes `ghcr.io/kroofy/pixtega` images (`X.Y.Z`, `X.Y`, `latest`, and
  the `-lambda` variant from the Dockerfile's `lambda` target) and
  creates a GitHub Release with the binary tarball and SHA256 checksums
  attached.

## License

MIT. See [LICENSE](LICENSE) and
[THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
