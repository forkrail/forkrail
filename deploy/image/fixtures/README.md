Images whose EXIF data loops back on itself (Orientation 6, 16x32), from Next.js 16.5.3's
test/e2e/app-dir/image-optimizer-sanitize-exif (MIT, Vercel, Inc.; deploy/release/licenses/nextjs-MIT.txt).
Read raw, each one stalls libexif inside sharp past any timeout; index.test.mjs checks that
sanitize-exif.mjs makes them safe.
