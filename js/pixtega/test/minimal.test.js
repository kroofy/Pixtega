import assert from "node:assert/strict";
import { test } from "node:test";

import { pixtegaSrcSet, pixtegaUrl } from "pixtega";
import { imageSrcSet, imageUrl } from "../examples/minimal.ts";

// The constants examples/minimal.ts ships with.
const config = { base: "https://images.example.com", mount: "public", pathPrefix: "/images" };

// Paths that exercise every encoding rule the server enforces: unreserved
// ASCII literal, ! ' ( ) * encoded, non-ASCII as UTF-8, spaces, nesting.
const paths = [
  "photos/example.6acca6c1.jpg",
  "a/b/c/d.png",
  "café/日本語 файл.webp",
  "it's (big)!*.jpg",
  "a~b_c-d.e.avif",
  "100%real&odd=name+x#y?.jpg",
];

test("the copyable snippet builds the same URLs as the full builder", () => {
  for (const path of paths) {
    for (const [width, format, quality] of [
      [320, "webp", undefined],
      [1920, "avif", 65],
      [640, "jpeg", 70],
    ]) {
      const expected = pixtegaUrl({ ...config, path, width, format, ...(quality === undefined ? {} : { quality }) });
      assert.equal(imageUrl(path, width, format, quality), expected, path);
    }
    assert.equal(
      imageSrcSet(path, "webp"),
      pixtegaSrcSet({ ...config, path, format: "webp", widths: [320, 640, 1280, 1920] }),
    );
  }
});
