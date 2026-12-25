// EXIF sub-IFD cycles stall libexif while libvips reads an image's header, before sharp's timeout
// starts (Next.js advisory GHSA-9gj6-8569-mff3): one crafted image would hold an optimizer until
// Lambda's own timeout. So every EXIF block is rebuilt, before sharp sees the image, as a fresh
// TIFF holding only its Orientation, and a HEIF/AVIF's EXIF item is dropped (its orientation lives
// in irot/imir). Ported from Next.js 16.5.3's packages/next/src/server/image-optimizer/
// sanitize-exif.ts, as its optimizer runs it (sharp.ts: on a copy, before `sharp()`).
//
// The MIT License (MIT)
//
// Copyright (c) 2025 Vercel, Inc.
//
// Permission is hereby granted, free of charge, to any person obtaining a copy of this software
// and associated documentation files (the "Software"), to deal in the Software without
// restriction, including without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit persons to whom the
// Software is furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all copies or
// substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR IMPLIED, INCLUDING
// BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND
// NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.

import { scheduler } from 'node:timers/promises'
import zlib from 'node:zlib'

const TAG_ORIENTATION = 0x0112
const TIFF_TYPE_BYTE = 1
const TIFF_TYPE_SHORT = 3
const TIFF_TYPE_LONG = 4
const TIFF_TYPE_SBYTE = 6
const TIFF_TYPE_SSHORT = 8
const TIFF_TYPE_SLONG = 9
const TIFF_MAGIC = 0x2a
const TIFF_HEADER_SIZE = 8
const IFD_ENTRY_SIZE = 12
// A real IFD0 has a handful of entries: a crafted huge count can't make the scan long.
const MAX_ENTRIES_SCANNED = 8192

/// IFD0's Orientation (1-8) in the classic TIFF block at `buf[start, start + size)`, without
/// following any sub-IFD; undefined when absent or implausible.
function readOrientation(buf, start, size, littleEndian) {
  const rdU8 = (offset) => buf.readUInt8(start + offset)
  const rdU16 = (offset) => (littleEndian ? buf.readUInt16LE(start + offset) : buf.readUInt16BE(start + offset))
  const rdU32 = (offset) => (littleEndian ? buf.readUInt32LE(start + offset) : buf.readUInt32BE(start + offset))
  const ifd0 = rdU32(4)
  if (ifd0 + 2 > size) return undefined
  let count = rdU16(ifd0)
  const maxFit = Math.floor((size - ifd0 - 2) / IFD_ENTRY_SIZE)
  if (count > maxFit) count = maxFit
  if (count > MAX_ENTRIES_SCANNED) count = MAX_ENTRIES_SCANNED
  for (let i = 0; i < count; i++) {
    const entry = ifd0 + 2 + i * IFD_ENTRY_SIZE
    if (rdU16(entry) !== TAG_ORIENTATION) continue
    const type = rdU16(entry + 2)
    const valueCount = rdU32(entry + 4)
    let valueSize
    let readValue
    // Signed types are read at the same width: a negative value reads large and fails below.
    if (type === TIFF_TYPE_BYTE || type === TIFF_TYPE_SBYTE) {
      valueSize = 1
      readValue = rdU8
    } else if (type === TIFF_TYPE_SHORT || type === TIFF_TYPE_SSHORT) {
      valueSize = 2
      readValue = rdU16
    } else if (type === TIFF_TYPE_LONG || type === TIFF_TYPE_SLONG) {
      valueSize = 4
      readValue = rdU32
    } else {
      return undefined
    }
    if (valueCount === 0) return undefined
    const valueBytes = valueCount * valueSize
    // Past 4 bytes the value lives at an offset from the TIFF block's start.
    const valueOffset = valueBytes <= 4 ? entry + 8 : rdU32(entry + 8)
    // libvips ignores the value unless the whole declared array is there.
    if (valueOffset + valueBytes > size) return undefined
    const value = readValue(valueOffset)
    return value >= 1 && value <= 8 ? value : undefined
  }
  return undefined
}

/// Replace the TIFF block in `buf[start, end)` with a minimal little-endian TIFF holding only its
/// Orientation, the rest zeroed; true when rewritten. Never reads or writes outside the block, and
/// leaves anything but classic TIFF (BigTIFF, which libexif refuses) as it is.
function rewriteTiffBlock(buf, start, end) {
  const size = end - start
  if (size < TIFF_HEADER_SIZE) return false
  let littleEndian
  if (buf[start] === 0x49 && buf[start + 1] === 0x49) littleEndian = true
  else if (buf[start] === 0x4d && buf[start + 1] === 0x4d) littleEndian = false
  else return false
  const magic = littleEndian ? buf.readUInt16LE(start + 2) : buf.readUInt16BE(start + 2)
  if (magic !== TIFF_MAGIC) return false
  // libvips takes an IFD that ends after its last entry.
  const orientation = size >= TIFF_HEADER_SIZE + 2 + IFD_ENTRY_SIZE ? readOrientation(buf, start, size, littleEndian) : undefined
  buf.writeUInt16LE(0x4949, start)
  buf.writeUInt16LE(TIFF_MAGIC, start + 2)
  buf.writeUInt32LE(TIFF_HEADER_SIZE, start + 4)
  const ifd0 = start + TIFF_HEADER_SIZE
  if (ifd0 < end) buf.fill(0, ifd0, end)
  if (orientation !== undefined) {
    buf.writeUInt16LE(1, ifd0)
    buf.writeUInt16LE(TAG_ORIENTATION, ifd0 + 2)
    buf.writeUInt16LE(TIFF_TYPE_SHORT, ifd0 + 4)
    buf.writeUInt32LE(1, ifd0 + 6)
    buf.writeUInt16LE(orientation, ifd0 + 10)
  }
  return true
}

/// "Exif\0\0", before the TIFF block in a JPEG APP1 segment (and sometimes a WebP EXIF chunk).
function hasExifHeader(buf, at, end) {
  return end - at >= 6 && buf[at] === 0x45 && buf[at + 1] === 0x78 && buf[at + 2] === 0x69 && buf[at + 3] === 0x66 && buf[at + 4] === 0 && buf[at + 5] === 0
}

const fourCC = (s) => Buffer.from(s, 'latin1').readUInt32BE(0)
const PNG_EXIF = fourCC('eXIf')
const PNG_IEND = fourCC('IEND')
const RIFF = fourCC('RIFF')
const WEBP = fourCC('WEBP')
const WEBP_EXIF = fourCC('EXIF')
const WEBP_ANMF = fourCC('ANMF')
const ANMF_HEADER_SIZE = 16
const FTYP = fourCC('ftyp')
const MINI = fourCC('mini')
const META = fourCC('meta')
const IINF = fourCC('iinf')
const INFE = fourCC('infe')
// A real HEIF has a few hundred boxes at most.
const MAX_HEIF_BOXES_SCANNED = 8192

const JPEG_APP1 = 0xe1
const JPEG_SOS = 0xda
const JPEG_EOI = 0xd9
const JPEG_SCAN_CHUNK_SIZE = 256 * 1024

/// Markers with no length field (RSTn, TEM, SOI).
const isParameterlessMarker = (marker) => marker === 0x01 || (marker >= 0xd0 && marker <= 0xd8)

/// Every APP1 segment libjpeg's marker reader (jdmarker.c) would hand libvips, between SOI and the
/// first SOS: bytes outside a marker skipped, any run of 0xFF fill before a marker code, RSTn/TEM/SOI
/// without a length, a length below 2 with no payload.
async function sanitizeJpeg(buf) {
  const n = buf.length
  let i = 2
  let inMarkerPrefix = false
  while (i < n) {
    const scanEnd = Math.min(i + JPEG_SCAN_CHUNK_SIZE, n)
    while (i < scanEnd) {
      if (!inMarkerPrefix && buf[i] !== 0xff) {
        const next = buf.subarray(i, scanEnd).indexOf(0xff)
        if (next === -1) {
          i = scanEnd
          break
        }
        i += next
      }
      while (i < scanEnd && buf[i] === 0xff) i++
      if (i === scanEnd) {
        inMarkerPrefix = true
        break
      }
      inMarkerPrefix = false
      const marker = buf[i++]
      if (marker === 0x00) continue // a stuffed zero, no marker
      if (marker === JPEG_SOS || marker === JPEG_EOI) return // metadata is only read before the scan
      if (isParameterlessMarker(marker)) continue
      if (i + 2 > n) return
      const length = (buf[i] << 8) | buf[i + 1]
      const segmentEnd = Math.min(i + Math.max(length, 2), n)
      const payloadStart = i + 2
      if (marker === JPEG_APP1 && hasExifHeader(buf, payloadStart, segmentEnd)) rewriteTiffBlock(buf, payloadStart + 6, segmentEnd)
      i = segmentEnd
    }
    if (i < n) await scheduler.yield()
  }
}

/// PNG chunks after the signature: length(4) type(4) data crc(4); a rewritten eXIf gets its CRC.
function sanitizePng(buf) {
  let i = 8
  while (i + 12 <= buf.length) {
    const dataStart = i + 8
    const dataEnd = dataStart + buf.readUInt32BE(i)
    if (dataEnd + 4 > buf.length) break
    const type = buf.readUInt32BE(i + 4)
    if (type === PNG_EXIF && rewriteTiffBlock(buf, dataStart, dataEnd)) buf.writeUInt32BE(zlib.crc32(buf.subarray(i + 4, dataEnd)) >>> 0, dataEnd)
    if (type === PNG_IEND) break
    i = dataEnd + 4
  }
}

/// RIFF chunks after the 12-byte header: fourCC(4) size(4) data pad?. An ANMF frame's sub-chunks
/// are read in line with the top-level ones (libwebp's demuxer does), so the walk goes into it.
function sanitizeWebp(buf) {
  if (buf.readUInt32BE(8) !== WEBP) return
  let i = 12
  while (i + 8 <= buf.length) {
    const type = buf.readUInt32BE(i)
    const size = buf.readUInt32LE(i + 4)
    const dataStart = i + 8
    const dataEnd = dataStart + size
    if (dataEnd > buf.length) break
    if (type === WEBP_EXIF) rewriteTiffBlock(buf, hasExifHeader(buf, dataStart, dataEnd) ? dataStart + 6 : dataStart, dataEnd)
    i = type === WEBP_ANMF && size >= ANMF_HEADER_SIZE ? dataStart + ANMF_HEADER_SIZE : dataEnd + (size & 1)
  }
}

/// libvips hands an item to libexif when its type is "exif" in any letter case.
function isExifItemType(buf, at) {
  return at + 4 <= buf.length && (buf[at] | 0x20) === 0x65 && (buf[at + 1] | 0x20) === 0x78 && (buf[at + 2] | 0x20) === 0x69 && (buf[at + 3] | 0x20) === 0x66
}

/// Each ISOBMFF box in `buf[start, end)`, stepped as libheif does: size(4) type(4), a size of 1
/// followed by a 64-bit size, 0 running to `end`. False when `visit` says so or the budget runs out.
function walkBoxes(buf, start, end, budget, visit) {
  let i = start
  while (i + 8 <= end) {
    if (--budget.boxes < 0) return false
    let size = buf.readUInt32BE(i)
    let payload = i + 8
    if (size === 1) {
      if (i + 16 > end) break
      size = buf.readUInt32BE(i + 8) * 0x100000000 + buf.readUInt32BE(i + 12)
      payload = i + 16
    }
    const boxEnd = size === 0 ? end : Math.min(i + size, end)
    if (!visit(buf.readUInt32BE(i + 4), payload, boxEnd)) return false
    if (size === 0) break
    i += size
  }
  return true
}

/// Keep a HEIF/AVIF's EXIF item from libexif: its infe type is blanked. False when the file can't
/// be made safe (a `mini` box, which libheif expands into items no infe declares).
function sanitizeHeif(buf) {
  const budget = { boxes: MAX_HEIF_BOXES_SCANNED }
  // infe: version and flags (4), an item ID of 16 bits (v2) or 32 (v3), a protection index (2), the type.
  const visitItemEntry = (type, payload) => {
    if (type === INFE) for (const typeAt of [payload + 8, payload + 10]) if (isExifItemType(buf, typeAt)) buf.fill(0, typeAt, typeAt + 4)
    return true
  }
  // iinf: version and flags (4), an entry count of 16 bits (v0) or 32, then the infe boxes.
  const visitMetaChild = (type, payload, end) => (type !== IINF ? true : walkBoxes(buf, payload + (buf[payload] === 0 ? 6 : 8), end, budget, visitItemEntry))
  const visitFileBox = (type, payload, end) => {
    if (type === MINI) return false
    if (type !== META) return true
    return walkBoxes(buf, payload + 4, end, budget, visitMetaChild)
  }
  return walkBoxes(buf, 0, buf.length, budget, visitFileBox)
}

/// Make any EXIF IFD cycle in a JPEG, PNG, WebP or AVIF harmless before sharp reads it, keeping
/// its orientation. Changes `buffer` in place, in time linear in its size; does nothing to what it
/// can't read. An AVIF that can't be made safe is left undecodable (its `ftyp` zeroed), so the
/// source goes out as it is.
export async function sanitizeExif(buffer) {
  try {
    if (buffer.length >= 4 && buffer[0] === 0xff && buffer[1] === 0xd8) await sanitizeJpeg(buffer)
    else if (buffer.length >= 8 && buffer.readUInt32BE(0) === 0x89504e47 && buffer.readUInt32BE(4) === 0x0d0a1a0a) sanitizePng(buffer)
    else if (buffer.length >= 12 && buffer.readUInt32BE(0) === RIFF) sanitizeWebp(buffer)
    else if (buffer.length >= 12 && buffer.readUInt32BE(4) === FTYP && !sanitizeHeif(buffer)) buffer.fill(0, 4, 8)
  } catch {
    // Malformed metadata doesn't stop the optimization.
  }
}
