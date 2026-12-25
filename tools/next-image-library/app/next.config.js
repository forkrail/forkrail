// One build id for every build, so two builds of the app answer the same pages.
module.exports = {
  generateBuildId: () => 'b1',
  rewrites: async () => [{ source: '/shot', destination: '/photo.png' }],
  images: { formats: ['image/avif', 'image/webp'], remotePatterns: [{ protocol: 'https', hostname: 'raw.githubusercontent.com', pathname: '/vercel/next.js/**' }] },
}
