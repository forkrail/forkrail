import Image from 'next/image'
export async function getServerSideProps() { return { props: { n: 1 } } }
export default function Old({ n }) { return <main><h1>old {n}</h1><Image src="/photo.png" width={100} height={75} alt="photo" /></main> }
