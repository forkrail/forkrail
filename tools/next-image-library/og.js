import { ImageResponse } from 'next/og'

export const dynamic = 'force-dynamic'

export async function GET() {
  return new ImageResponse(<div style={{ width: '100%', height: '100%', display: 'flex', fontSize: 80, background: 'white' }}>hi</div>, { width: 600, height: 300 })
}
