import sharp from 'sharp'

export const dynamic = 'force-dynamic'

export async function GET() {
  const image = await sharp({ create: { width: 8, height: 8, channels: 3, background: 'red' } }).webp().toBuffer()
  return new Response(image, { headers: { 'content-type': 'image/webp' } })
}
