import Image from 'next/image'
import hero from './hero.png'

const remote = 'https://raw.githubusercontent.com/vercel/next.js/v16.0.0/test/integration/image-optimizer/app/public/test.png'

export default function Page() {
  return (
    <main>
      <h1>home</h1>
      <Image src={hero} alt="hero" />
      <Image src="/photo.png" width={400} height={300} alt="photo" />
      <Image src="/api/pic" width={100} height={100} alt="made for each request" />
      <Image src={remote} width={100} height={100} alt="from another site" />
    </main>
  )
}
