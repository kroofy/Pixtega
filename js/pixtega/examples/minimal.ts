// Minimal Pixtega URL builder: copy this into your project and set the
// constants to match your server's configuration. The docs embed this file
// verbatim, and js/pixtega/test checks it builds the same URLs as the full
// builder in js/pixtega/src/index.ts.

const BASE = "https://images.example.com"; // "" for same-origin URLs
const PATH_PREFIX = "/images"; // the server's path_prefix
const MOUNT = "public"; // a configured source mount
const WIDTHS = [320, 640, 1280, 1920]; // the server's allowed_widths

type Format = "webp" | "avif" | "jpeg";

// Percent-encode one source path segment the only way the server accepts:
// unreserved ASCII (A-Z a-z 0-9 - . _ ~) literal, every other byte as
// uppercase %XX. encodeURIComponent also leaves ! ' ( ) * literal.
function encodeSegment(segment: string): string {
  return encodeURIComponent(segment).replace(
    /[!'()*]/g,
    (c) => "%" + c.charCodeAt(0).toString(16).toUpperCase(),
  );
}

// `path` is the decoded source path, e.g. "photos/example.6acca6c1.jpg".
// Omit `quality` to use the format's default; spelling the default out is
// a 400.
export function imageUrl(path: string, width: number, format: Format, quality?: number): string {
  const transform = `w${width}` + (quality === undefined ? "" : `,q${quality}`) + `.${format}`;
  const encoded = path.split("/").map(encodeSegment).join("/");
  return `${BASE}${PATH_PREFIX}/${MOUNT}/${encoded}/${transform}`;
}

export function imageSrcSet(path: string, format: Format, widths: readonly number[] = WIDTHS): string {
  return widths.map((width) => `${imageUrl(path, width, format)} ${width}w`).join(", ");
}
