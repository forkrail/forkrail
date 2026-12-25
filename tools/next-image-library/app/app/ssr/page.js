import Image from 'next/image'
export const dynamic = 'force-dynamic'
export default function Page() { return <main><h1>ssr</h1><Image src="/photo.png" width={200} height={150} alt="photo" /></main> }
